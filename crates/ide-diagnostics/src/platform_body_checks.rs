//! Per-body platform-fact diagnostics evaluated over lowered HIR [`Body`].
//!
//! Keeps `hir-def/src/body/lower` purely syntactic (free of `bsl-platform`
//! lookups) while evaluating all platform-registry diagnostics in a single
//! HIR pass per body through the [`hir::platform_facts`] facade.

use hir::platform_facts::{
    bare_string_literal, capability_entry, capability_replacement, constructed_type_name,
    deprecated_entry, security_category_of_constructor, security_category_of_global,
    type_ctor_literal, CapabilityCategory, CapabilityEntryKind, DisplayKind, ElementKind,
    LifecycleGroup, Lookup, SecurityCategory,
};
use hir::{
    for_each_expr_child, for_each_stmt_expr_root, BinaryOp, Body, BodySourceMap,
    DeprecatedKind8312, Expr, ExprId, ExprIdx, IdConversion, InferOwnerResult, Literal, LocalRange,
    Stmt, StmtId, StmtIdx,
};
use stdx::case::CaseExt;
use syntax::ast_utils::{active_children, field_tail_name_token};
use syntax::{SyntaxKind, SyntaxNode, TextRange};

use crate::handlers::deprecated_platform_facts::{
    is_deprecated_8312, managed_form_type_fact, matches_deprecated_method, matches_global_function,
};
use crate::{handlers, BodyContext, Diagnostic, DiagnosticCode};

pub(crate) const PLATFORM_BODY_DIAGNOSTICS: &[DiagnosticCode] = &[
    DiagnosticCode::CodeAfterAsyncCall,
    DiagnosticCode::DeprecatedPlatformApi,
    DiagnosticCode::FileSystemAccess,
    DiagnosticCode::FormDataToValue,
    DiagnosticCode::GetFormMethod,
    DiagnosticCode::OSUsersMethod,
    DiagnosticCode::TempFilesDir,
    DiagnosticCode::UnsafeSafeModeMethodCall,
    DiagnosticCode::UseSystemInformation,
    DiagnosticCode::UsingModalWindows,
    DiagnosticCode::UsingObjectNotAvailableUnix,
];

pub(crate) fn collect_body_platform_diagnostics(
    ctx: &BodyContext,
    acc: &mut Vec<Diagnostic<LocalRange>>,
) {
    if !ctx.config.any_enabled(PLATFORM_BODY_DIAGNOSTICS) {
        return;
    }

    let body = ctx.body();
    let has_no_context = !hir::method_has_form_context(ctx.decl());
    let check_async =
        !ctx.is_module_code() && !ctx.is_disabled_with_metadata(DiagnosticCode::CodeAfterAsyncCall);
    let check_unix_guards =
        !ctx.is_disabled_with_metadata(DiagnosticCode::UsingObjectNotAvailableUnix);

    let mut walker = PlatformBodyWalker {
        ctx,
        body,
        has_no_context,
        check_async,
        check_unix_guards,
        type_ctor_only: false,
        infer: None,
        async_calls: Vec::new(),
        acc,
    };

    for param_id in body.params() {
        if let Some(default_expr) = body.binding(param_id).default_value {
            walker.walk_expr(default_expr, false, false);
        }
    }

    walker.walk_stmts(body.body_stmts_typed(), false);
    walker.emit_async_call_diagnostics();
}

/// Re-evaluate body platform diagnostics that depend on a paired base module:
/// `Тип("...")` / `Новый(Тип("..."))` shadowing and `CodeAfterAsyncCall`
/// reachability under routed compilation modes.
pub(crate) fn collect_body_base_sensitive_platform_diagnostics(
    ctx: &BodyContext,
    acc: &mut Vec<Diagnostic<LocalRange>>,
) {
    let check_unix = !ctx.is_disabled_with_metadata(DiagnosticCode::UsingObjectNotAvailableUnix);
    let check_sys = !ctx.is_disabled_with_metadata(DiagnosticCode::UseSystemInformation);
    let check_deprecated = !ctx.is_disabled_with_metadata(DiagnosticCode::DeprecatedPlatformApi);
    let check_async =
        !ctx.is_module_code() && !ctx.is_disabled_with_metadata(DiagnosticCode::CodeAfterAsyncCall);
    if !check_unix && !check_sys && !check_deprecated && !check_async {
        return;
    }

    let body = ctx.body();
    let has_type_ctor = (check_unix || check_sys || check_deprecated)
        && body.exprs_iter().any(|(id, _)| type_ctor_literal(body, id.to_idx()).is_some());
    let has_async = check_async
        && body.exprs_iter().any(|(_, expr)| {
            let Expr::Call { callee, .. } = expr else { return false };
            let Expr::Path(name) = body.expr_idx(*callee) else { return false };
            capability_entry(
                CapabilityCategory::AsyncCall,
                CapabilityEntryKind::GlobalMethod,
                name.as_str(),
            )
            .is_some()
        });
    if !has_type_ctor && !has_async {
        return;
    }

    let mut walker = PlatformBodyWalker {
        ctx,
        body,
        has_no_context: false,
        check_async: has_async,
        check_unix_guards: check_unix && has_type_ctor,
        type_ctor_only: true,
        infer: None,
        async_calls: Vec::new(),
        acc,
    };
    if has_type_ctor {
        for param_id in body.params() {
            if let Some(default_expr) = body.binding(param_id).default_value {
                walker.walk_expr(default_expr, false, false);
            }
        }
    }
    walker.walk_stmts(body.body_stmts_typed(), false);
    walker.emit_async_call_diagnostics();
}

/// Collect `UsingSynchronousCalls` candidates from one lowered body (used by
/// file-level `collect_module_hir_diagnostics` because dispatch depends on the
/// module's call summary).
pub(crate) fn for_each_synchronous_call(
    body: &Body,
    source_map: &BodySourceMap,
    mut on_call: impl FnMut(&str, &'static str, LocalRange),
) {
    for (expr_id, expr) in body.exprs_iter() {
        let Expr::Call { callee, .. } = expr else { continue };
        let Expr::Path(name) = body.expr_idx(*callee) else { continue };
        let Some(replacement) =
            capability_replacement(CapabilityCategory::SynchronousCall, name.as_str())
        else {
            continue;
        };
        if let Some(range) = source_map.expr_range(expr_id) {
            on_call(name.as_str(), replacement, range);
        }
    }
}

struct PlatformBodyWalker<'a, 'b> {
    ctx: &'a BodyContext<'a>,
    body: &'a Body,
    has_no_context: bool,
    check_async: bool,
    check_unix_guards: bool,
    type_ctor_only: bool,
    infer: Option<InferOwnerResult>,
    async_calls: Vec<(StmtId, &'a str)>,
    acc: &'b mut Vec<Diagnostic<LocalRange>>,
}

impl<'a, 'b> PlatformBodyWalker<'a, 'b> {
    fn walk_stmts(&mut self, stmts: &[StmtIdx], in_platform_guard: bool) {
        for &stmt_idx in stmts {
            let stmt_id = StmtId::from_idx(stmt_idx);
            match self.body.stmt(stmt_id) {
                Stmt::Expr(expr) => {
                    if self.check_async {
                        self.record_async_call_candidate(stmt_id, *expr);
                    }
                    self.walk_expr(*expr, in_platform_guard, false);
                }
                Stmt::If(if_stmt) => {
                    let guarded = in_platform_guard
                        || (self.check_unix_guards
                            && expr_has_platform_type_check(self.body, if_stmt.condition));
                    self.walk_expr(if_stmt.condition, guarded, false);

                    self.walk_stmts(&if_stmt.then_branch, guarded);

                    for (elsif_cond, elsif_body) in &if_stmt.elsif_branches {
                        let elsif_guarded = guarded
                            || (self.check_unix_guards
                                && expr_has_platform_type_check(self.body, *elsif_cond));
                        self.walk_expr(*elsif_cond, elsif_guarded, false);
                        self.walk_stmts(elsif_body, elsif_guarded);
                    }
                    if let Some(else_body) = &if_stmt.else_branch {
                        self.walk_stmts(else_body, guarded);
                    }
                }
                Stmt::PreprocIf(pre_if) => {
                    for branch in pre_if.branches() {
                        self.walk_stmts(branch.stmts, in_platform_guard);
                    }
                }
                Stmt::While { condition, body } => {
                    self.walk_expr(*condition, in_platform_guard, false);
                    self.walk_stmts(body, in_platform_guard);
                }
                Stmt::For { from, to, body, .. } => {
                    self.walk_expr(*from, in_platform_guard, false);
                    self.walk_expr(*to, in_platform_guard, false);
                    self.walk_stmts(body, in_platform_guard);
                }
                Stmt::ForEach { collection, body, .. } => {
                    self.walk_expr(*collection, in_platform_guard, false);
                    self.walk_stmts(body, in_platform_guard);
                }
                Stmt::Try { body, except } => {
                    self.walk_stmts(body, in_platform_guard);
                    self.walk_stmts(except, in_platform_guard);
                }
                _ => {
                    for_each_stmt_expr_root(self.body, stmt_idx, &mut |expr| {
                        self.walk_expr(expr, in_platform_guard, false);
                    });
                }
            }
        }
    }

    fn walk_expr(&mut self, expr_idx: ExprIdx, in_platform_guard: bool, is_call_callee: bool) {
        let expr_id = ExprId::from_idx(expr_idx);
        match self.body.expr_idx(expr_idx) {
            Expr::Call { callee, args } => {
                if self.type_ctor_only {
                    self.check_type_ctor_call(expr_id, args);
                } else {
                    let callee_id = ExprId::from_idx(*callee);
                    let call_range = self.ctx.source_map().expr_range(expr_id);
                    match self.body.expr_idx(*callee) {
                        Expr::Path(name) => {
                            let callee_range =
                                self.ctx.source_map().expr_range(callee_id).or(call_range);
                            if let (Some(call_range), Some(callee_range)) =
                                (call_range, callee_range)
                            {
                                self.check_bare_global_call(
                                    expr_id,
                                    name.as_str(),
                                    args,
                                    call_range,
                                    callee_range,
                                );
                            }
                        }
                        Expr::Field { base, field } => {
                            self.check_member_call(callee_id, *base, field.as_str());
                        }
                        _ => {}
                    }
                }
                self.walk_expr(*callee, in_platform_guard, true);
                for &arg in args.iter() {
                    self.walk_expr(arg, in_platform_guard, false);
                }
            }
            Expr::MethodCall { receiver, method, args } if !self.type_ctor_only => {
                self.check_member_call(expr_id, *receiver, method.as_str());
                self.walk_expr(*receiver, in_platform_guard, false);
                for &arg in args.iter() {
                    self.walk_expr(arg, in_platform_guard, false);
                }
            }
            Expr::Field { base, field } if !self.type_ctor_only => {
                if !is_call_callee {
                    if let Some(object_name) = leftmost_ident(self.body, *base) {
                        if let Some(kind) =
                            is_deprecated_attribute_8312(object_name, field.as_str(), false)
                        {
                            if let Some(range) = self.member_token_range(expr_id) {
                                self.push_opt(handlers::deprecated_attributes_8312::from_hir(
                                    field.as_str(),
                                    kind,
                                    Some(object_name),
                                    range,
                                    self.ctx,
                                ));
                            }
                        }
                    }
                }
                self.walk_expr(*base, in_platform_guard, false);
            }
            Expr::New { type_name, args } => {
                if let Some(range) = self.ctx.source_map().expr_range(expr_id) {
                    self.check_new_expr(
                        type_name.as_ref().map(|n| n.as_str()),
                        args,
                        range,
                        in_platform_guard,
                    );
                }
                for &arg in args.iter() {
                    self.walk_expr(arg, in_platform_guard, false);
                }
            }
            _ => {
                for_each_expr_child(self.body, expr_idx, &mut |child| {
                    self.walk_expr(child, in_platform_guard, false);
                });
            }
        }
    }

    fn is_platform_type_ctor_call(&mut self, call_id: ExprId) -> bool {
        self.infer.get_or_insert_with(|| self.ctx.infer()).is_platform_type_ctor_call(call_id)
    }

    fn check_type_ctor_call(&mut self, call_id: ExprId, args: &[hir::ExprIdx]) {
        let Some((_, content)) = type_ctor_literal(self.body, call_id.to_idx()) else {
            return;
        };
        let Some(fact) = managed_form_type_fact(content) else {
            return;
        };
        if !self.is_platform_type_ctor_call(call_id) {
            return;
        }
        if let Some(str_range) = self.string_arg_range(ExprId::from_idx(args[0])) {
            self.push_opt(handlers::deprecated_type_managed_form::from_hir(
                content, fact, str_range, self.ctx,
            ));
        }
    }

    fn check_bare_global_call(
        &mut self,
        call_id: ExprId,
        name: &str,
        args: &[hir::ExprIdx],
        call_range: LocalRange,
        callee_range: LocalRange,
    ) {
        if let Some(entry) = deprecated_entry(Lookup::global_method(name)) {
            if is_deprecated_8312(entry) && entry.display == DisplayKind::GlobalMethod {
                self.push_opt(handlers::deprecated_attributes_8312::from_hir(
                    name,
                    DeprecatedKind8312::GlobalMethod,
                    None,
                    callee_range,
                    self.ctx,
                ));
            }
            if matches_global_function(entry, LifecycleGroup::DateTime) {
                self.push_opt(handlers::deprecated_current_date::from_hir(
                    name,
                    entry,
                    callee_range,
                    self.ctx,
                ));
            }
            if matches_global_function(entry, LifecycleGroup::StringSearch) {
                self.push_opt(handlers::deprecated_find::from_hir(
                    name,
                    entry,
                    callee_range,
                    self.ctx,
                ));
            }
            if matches_global_function(entry, LifecycleGroup::UserNotification) {
                self.push_opt(handlers::deprecated_message::from_hir(
                    name,
                    entry,
                    callee_range,
                    self.ctx,
                ));
            }
            if matches_deprecated_method(entry) {
                self.push_opt(handlers::deprecated_method::from_hir(
                    name, entry, call_range, self.ctx,
                ));
            }
        }

        if capability_entry(
            CapabilityCategory::TemporaryFilesDirectory,
            CapabilityEntryKind::GlobalMethod,
            name,
        )
        .is_some()
        {
            self.push_opt(handlers::temp_files_dir::from_hir(name, callee_range, self.ctx));
        }

        self.check_type_ctor_call(call_id, args);

        if let Some(category) = security_category_of_global(name) {
            match category {
                SecurityCategory::OsUsers => {
                    self.push_opt(handlers::os_users_method::from_hir(callee_range, self.ctx));
                }
                SecurityCategory::SafeModeQuery
                    if self.call_is_unsafe_safe_mode_context(call_range) =>
                {
                    self.push_opt(handlers::unsafe_safe_mode_method_call::from_hir(
                        callee_range,
                        self.ctx,
                    ));
                }
                _ => {}
            }
        }

        if !self.has_no_context
            && capability_entry(
                CapabilityCategory::FormDataToValue,
                CapabilityEntryKind::GlobalMethod,
                name,
            )
            .is_some()
        {
            self.push_opt(handlers::form_data_to_value::from_hir(callee_range, self.ctx));
        }

        if capability_entry(CapabilityCategory::GetForm, CapabilityEntryKind::GlobalMethod, name)
            .is_some()
        {
            self.push_opt(handlers::get_form_method::from_hir(name, callee_range, self.ctx));
        }

        if let Some(replacement) = capability_replacement(CapabilityCategory::ModalWindow, name) {
            self.push_opt(handlers::using_modal_windows::from_hir(
                name,
                replacement,
                call_range,
                self.ctx,
            ));
        }
    }

    fn check_member_call(
        &mut self,
        field_or_call_id: ExprId,
        base_idx: ExprIdx,
        method_name: &str,
    ) {
        if capability_entry(
            CapabilityCategory::GetForm,
            CapabilityEntryKind::AnyReceiverMethod,
            method_name,
        )
        .is_some()
        {
            if let Some(range) = self.member_token_range(field_or_call_id) {
                self.push_opt(handlers::get_form_method::from_hir(method_name, range, self.ctx));
            }
        }

        if let Some(object_name) = leftmost_ident(self.body, base_idx) {
            if let Some(kind) = is_deprecated_attribute_8312(object_name, method_name, true) {
                if let Some(range) = self.member_token_range(field_or_call_id) {
                    self.push_opt(handlers::deprecated_attributes_8312::from_hir(
                        method_name,
                        kind,
                        Some(object_name),
                        range,
                        self.ctx,
                    ));
                }
            }
        }
    }

    fn check_new_expr(
        &mut self,
        type_name: Option<&str>,
        args: &[ExprIdx],
        range: LocalRange,
        in_platform_guard: bool,
    ) {
        if !self.type_ctor_only {
            if let Some(name) = type_name {
                if security_category_of_constructor(name) == Some(SecurityCategory::FileSystem) {
                    self.push_opt(handlers::file_system_access::from_hir(range, self.ctx));
                }
            }
        }

        let resolved_type_name: Option<&str> = if let Some(name) = type_name {
            (!self.type_ctor_only).then_some(name)
        } else {
            let Some(&first) = args.first() else { return };
            if self.type_ctor_only && bare_string_literal(self.body, first).is_some() {
                return;
            }
            constructed_type_name(self.body, first, |_| {
                !self.is_platform_type_ctor_call(ExprId::from_idx(first))
            })
        };

        let Some(resolved) = resolved_type_name else { return };

        if capability_entry(
            CapabilityCategory::SystemInformation,
            CapabilityEntryKind::Type,
            resolved,
        )
        .is_some()
        {
            self.push_opt(handlers::use_system_information::from_hir(range, self.ctx));
        }

        if !in_platform_guard
            && capability_entry(
                CapabilityCategory::UnixUnavailableObject,
                CapabilityEntryKind::Type,
                resolved,
            )
            .is_some()
        {
            self.push_opt(handlers::using_object_not_available_unix::from_hir(
                resolved, range, self.ctx,
            ));
        }
    }

    fn record_async_call_candidate(&mut self, stmt_id: StmtId, expr_idx: ExprIdx) {
        if self.body.is_recovered(ExprId::from_idx(expr_idx)) {
            return;
        }
        let Expr::Call { callee, .. } = self.body.expr_idx(expr_idx) else { return };
        let Expr::Path(name) = self.body.expr_idx(*callee) else { return };
        if capability_entry(
            CapabilityCategory::AsyncCall,
            CapabilityEntryKind::GlobalMethod,
            name.as_str(),
        )
        .is_some()
        {
            self.async_calls.push((stmt_id, name.as_str()));
        }
    }

    fn emit_async_call_diagnostics(&mut self) {
        if self.async_calls.is_empty() {
            return;
        }
        let targets: Vec<StmtId> = self.async_calls.iter().map(|&(stmt_id, _)| stmt_id).collect();
        let modes = self.ctx.owner_compilation_modes();
        let flagged = self.ctx.cfg().stmts_with_following_code(self.body, &targets, modes);
        let calls = std::mem::take(&mut self.async_calls);
        for (stmt_id, name) in calls {
            if !flagged.contains(&stmt_id) {
                continue;
            }
            let Some(stmt_range) = self.ctx.source_map().stmt_range(stmt_id) else { continue };
            let extended = self.extend_stmt_range_with_semicolon(stmt_range);
            self.push_opt(handlers::code_after_async_call::from_hir(name, extended, self.ctx));
        }
    }

    fn member_token_range(&self, expr_id: ExprId) -> Option<LocalRange> {
        let range = self.ctx.source_map().expr_range(expr_id)?;
        let node = self.covering_syntax_node(range)?;
        let field_node = if node.kind() == SyntaxKind::FIELD_EXPR {
            node
        } else {
            node.descendants().find(|n| n.kind() == SyntaxKind::FIELD_EXPR)?
        };
        let token = field_tail_name_token(&field_node)?;
        Some(self.ctx.token_range(&token))
    }

    fn string_arg_range(&self, expr_id: ExprId) -> Option<LocalRange> {
        let range = self.ctx.source_map().expr_range(expr_id)?;
        let node = self.covering_syntax_node(range)?;
        let tok = node
            .descendants_with_tokens()
            .filter_map(|el| el.into_token())
            .find(|tok| tok.kind() == SyntaxKind::STRING);
        Some(tok.map_or(range, |t| self.ctx.token_range(&t)))
    }

    fn extend_stmt_range_with_semicolon(&self, range: LocalRange) -> LocalRange {
        let Some(node) = self.covering_syntax_node(range) else {
            return range;
        };
        let stmt_node =
            node.ancestors().find(|n| n.kind() == SyntaxKind::CALL_STMT).unwrap_or(node);
        let raw = range.in_root();
        let extended =
            syntax::trailing_semicolon(&stmt_node).map_or(raw, |tok| raw.cover(tok.text_range()));
        LocalRange::of_detached_node(extended)
    }

    fn call_is_unsafe_safe_mode_context(&self, call_range: LocalRange) -> bool {
        let Some(node) = self.covering_syntax_node(call_range) else {
            return false;
        };
        let call_node = if node.kind() == SyntaxKind::CALL_EXPR {
            node
        } else if let Some(found) = node.ancestors().find(|n| n.kind() == SyntaxKind::CALL_EXPR) {
            found
        } else {
            return false;
        };
        is_unsafe_safe_mode_context(&call_node)
    }

    fn covering_syntax_node(&self, range: LocalRange) -> Option<SyntaxNode> {
        let raw: TextRange = range.in_root();
        if raw.end() > self.ctx.root().text_range().end() {
            return None;
        }
        match self.ctx.root().covering_element(raw) {
            syntax::NodeOrToken::Node(n) => Some(n),
            syntax::NodeOrToken::Token(t) => t.parent(),
        }
    }

    fn push_opt(&mut self, diag: Option<Diagnostic<LocalRange>>) {
        if let Some(d) = diag {
            self.acc.push(d);
        }
    }
}

fn mentions_platform_marker(s: &str) -> bool {
    let lower = s.fold_lower();
    lower.contains("linux") || lower.contains("windows") || lower.contains("macos")
}

fn is_platform_enum_value(s: &str) -> bool {
    let lower = s.fold_lower();
    matches!(lower.as_str(), "linux" | "windows" | "macos")
        || lower.starts_with("linux_")
        || lower.starts_with("windows_")
        || lower.starts_with("macos_")
}

fn expr_has_platform_type_check(body: &Body, root: ExprIdx) -> bool {
    expr_has_platform_type_check_inner(body, root, false)
}

fn expr_has_platform_type_check_inner(body: &Body, root: ExprIdx, in_ordering_cmp: bool) -> bool {
    let (matches_here, child_ordering_cmp) = match body.expr_idx(root) {
        Expr::Literal(Literal::String(s)) => {
            (mentions_platform_marker(s.as_str()), in_ordering_cmp)
        }
        Expr::Path(name) => (!in_ordering_cmp && mentions_platform_marker(name.as_str()), false),
        Expr::Field { field, .. } => (
            if in_ordering_cmp {
                is_platform_enum_value(field.as_str())
            } else {
                mentions_platform_marker(field.as_str())
            },
            in_ordering_cmp,
        ),
        Expr::MethodCall { method, .. } => (mentions_platform_marker(method.as_str()), false),
        Expr::Call { callee, .. } => {
            let callee_hit = match body.expr_idx(*callee) {
                Expr::Path(name) => mentions_platform_marker(name.as_str()),
                Expr::Field { field, .. } => mentions_platform_marker(field.as_str()),
                _ => false,
            };
            (callee_hit, false)
        }
        Expr::Ternary { condition, then_expr, else_expr } => {
            return expr_has_platform_type_check_inner(body, *condition, false)
                || expr_has_platform_type_check_inner(body, *then_expr, in_ordering_cmp)
                || expr_has_platform_type_check_inner(body, *else_expr, in_ordering_cmp);
        }
        Expr::BinaryOp { op, .. } => (
            false,
            in_ordering_cmp
                || matches!(op, BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge),
        ),
        _ => (false, in_ordering_cmp),
    };
    if matches_here {
        return true;
    }
    let mut found = false;
    for_each_expr_child(body, root, &mut |child| {
        if !found && expr_has_platform_type_check_inner(body, child, child_ordering_cmp) {
            found = true;
        }
    });
    found
}

fn leftmost_ident(body: &Body, root: ExprIdx) -> Option<&str> {
    match body.expr_idx(root) {
        Expr::Path(name) => return Some(name.as_str()),
        Expr::New { type_name: Some(name), .. } => return Some(name.as_str()),
        _ => {}
    }
    let mut found = None;
    for_each_expr_child(body, root, &mut |child| {
        if found.is_none() {
            found = leftmost_ident(body, child);
        }
    });
    found
}

fn is_deprecated_attribute_8312(
    object: &str,
    member: &str,
    is_call: bool,
) -> Option<DeprecatedKind8312> {
    if is_call
        && deprecated_entry(Lookup::new(ElementKind::Method, Some(object), member))
            .is_some_and(is_deprecated_8312)
    {
        return Some(DeprecatedKind8312::Method);
    }

    if !is_call
        && deprecated_entry(Lookup::new(ElementKind::Attribute, Some(object), member))
            .is_some_and(is_deprecated_8312)
    {
        return Some(DeprecatedKind8312::Attribute);
    }

    if !is_call
        && deprecated_entry(Lookup::new(ElementKind::EnumValue, Some(object), member))
            .is_some_and(is_deprecated_8312)
    {
        return Some(DeprecatedKind8312::EnumValue);
    }

    if deprecated_entry(Lookup::new(ElementKind::EnumName, Some(object), member))
        .is_some_and(is_deprecated_8312)
        || deprecated_entry(Lookup::new(ElementKind::EnumName, None, object))
            .is_some_and(is_deprecated_8312)
    {
        return Some(DeprecatedKind8312::EnumName);
    }

    None
}

fn is_unsafe_safe_mode_context(call_node: &SyntaxNode) -> bool {
    let mut current = call_node.parent();

    while let Some(node) = current {
        match node.kind() {
            SyntaxKind::UNARY_EXPR
                if node
                    .children_with_tokens()
                    .filter_map(|el| el.into_token())
                    .any(|tok| tok.kind() == SyntaxKind::KW_NOT) =>
            {
                return true;
            }
            SyntaxKind::BINARY_EXPR => {
                let has_comparison =
                    node.children_with_tokens().filter_map(|el| el.into_token()).any(|tok| {
                        matches!(
                            tok.kind(),
                            SyntaxKind::EQ
                                | SyntaxKind::NEQ
                                | SyntaxKind::LT
                                | SyntaxKind::LE
                                | SyntaxKind::GT
                                | SyntaxKind::GE
                        )
                    });
                if has_comparison {
                    return false;
                }
                let has_boolean = node
                    .children_with_tokens()
                    .filter_map(|el| el.into_token())
                    .any(|tok| matches!(tok.kind(), SyntaxKind::KW_AND | SyntaxKind::KW_OR));
                if has_boolean {
                    return true;
                }
            }
            SyntaxKind::PAREN_EXPR | SyntaxKind::EXPR => {}
            SyntaxKind::IF_STMT | SyntaxKind::ELSIF_CLAUSE => {
                if let Some(cond) = active_children(&node).find(|n| n.kind() == SyntaxKind::EXPR) {
                    let call_range = call_node.text_range();
                    let contains_call = cond
                        .descendants()
                        .any(|n| n.kind() == SyntaxKind::CALL_EXPR && n.text_range() == call_range);
                    if contains_call {
                        let has_comparison = cond.descendants().any(|n| {
                            n.kind() == SyntaxKind::BINARY_EXPR
                                && n.children_with_tokens().filter_map(|el| el.into_token()).any(
                                    |tok| {
                                        matches!(
                                            tok.kind(),
                                            SyntaxKind::EQ
                                                | SyntaxKind::NEQ
                                                | SyntaxKind::LT
                                                | SyntaxKind::LE
                                                | SyntaxKind::GT
                                                | SyntaxKind::GE
                                        )
                                    },
                                )
                        });
                        return !has_comparison;
                    }
                }
                return false;
            }
            SyntaxKind::ASSIGN_STMT
            | SyntaxKind::ARG_LIST
            | SyntaxKind::CALL_EXPR
            | SyntaxKind::CALL_STMT => {
                return false;
            }
            SyntaxKind::STMT_LIST
            | SyntaxKind::PROCEDURE_DEF
            | SyntaxKind::FUNCTION_DEF
            | SyntaxKind::SOURCE_FILE => {
                break;
            }
            _ => {}
        }
        current = node.parent();
    }

    false
}
