mod control_flow;
mod diagnostics;
mod expr;
mod labels;

pub use expr::{
    is_auto_style_element_type, is_style_element_type,
    parse_placeholder as parse_str_template_placeholder,
};

pub(crate) mod preproc;
mod query_fragment;
mod stmt;
pub(crate) mod utils;

#[cfg(test)]
mod tests;

use cfg_types::{IdConversion, LocalRange};
use intern::NormName;
use line_index::LineIndex;
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::Arc;
use stdx::case::CaseExt;
use syntax::ast::{self, AstNode};
use syntax::{SyntaxKind, SyntaxNode};
use text_size::{TextRange, TextSize};

use crate::body::{Body, BodyDiagnostic, BodySourceMap, LowerResult};
use crate::hir::{Binding, BindingIdx, Expr, ExprIdx, Stmt, StmtIdx};
use crate::Name;

pub(crate) struct TrackedStatement {
    range: TextRange,
    env: crate::common_module_ref::EnvScope,
    arms: Box<[(u32, u32)]>,
}

pub(crate) struct LoweringCtx {
    pub(crate) body: Body,
    pub(crate) has_torn_conditionals: bool,
    header_ranges: FxHashMap<ExprIdx, TextRange>,
    pub(crate) source_map: BodySourceMap,
    pub(crate) diagnostics: Vec<BodyDiagnostic<LocalRange>>,
    pub(crate) is_function: bool,

    pub(crate) local_vars: FxHashMap<NormName, (Name, TextRange)>,

    pub(crate) param_names: FxHashSet<NormName>,

    pub(crate) by_ref_param_names: FxHashSet<NormName>,

    pub(crate) by_value_params: FxHashMap<String, BindingIdx>,

    pub(crate) cancel_params: FxHashSet<String>,

    pub(crate) pending_sdbl: Vec<(TextRange, syntax::SdblQuery)>,

    pub(crate) loop_depth: usize,

    pub(crate) foreach_collections: Vec<(ExprIdx, String)>,

    pub(crate) client_only_until: Option<TextSize>,

    pub(crate) external_refs: Vec<crate::body::ExternalRef>,

    pub(crate) line_index: Option<Arc<LineIndex>>,

    pub(crate) statements_by_line: FxHashMap<u32, Vec<TrackedStatement>>,

    pub(crate) current_env: crate::common_module_ref::EnvScope,
    pub(crate) unterminated_expr_envs: crate::common_module_ref::EnvScope,
    pub(crate) torn_tail_envs: crate::common_module_ref::EnvScope,
    pub(crate) preproc_arm_stack: Vec<(u32, u32)>,
    pub(crate) next_preproc_directive_id: u32,

    pub(crate) in_module_code: bool,

    pub(crate) current_method_name: Option<String>,

    pub(crate) return_statements: Vec<TextRange>,

    pub(crate) is_instead_method: bool,

    pub(crate) in_except_block: bool,

    pub(crate) except_has_raise: bool,

    pub(crate) await_exprs: Vec<ExprIdx>,
    pub(crate) await_counts: FxHashMap<ExprIdx, u32>,

    pub(crate) opaque_raises: Vec<StmtIdx>,

    /// The labels of the body: the name and the statement.
    pub(crate) labels: Vec<(syntax::SyntaxToken, SyntaxNode)>,

    /// Cached summary of the enclosing `+` concatenation chain (set at its outermost `+`).
    pub(crate) concat_chain: Option<query_fragment::ConcatChain>,

    /// Canonical decimal text for numeric literals that `f64` may round or overflow.
    pub(crate) exact_number_literals: FxHashMap<ExprIdx, String>,
    pub(crate) pending_exact_number: Option<String>,
}

impl LoweringCtx {
    pub(crate) fn new(is_function: bool) -> Self {
        Self {
            body: Body::new(),
            has_torn_conditionals: false,
            header_ranges: FxHashMap::default(),
            source_map: BodySourceMap::new(),
            diagnostics: Vec::new(),
            is_function,
            local_vars: FxHashMap::default(),
            param_names: FxHashSet::default(),
            by_ref_param_names: FxHashSet::default(),
            by_value_params: FxHashMap::default(),
            cancel_params: FxHashSet::default(),
            pending_sdbl: Vec::new(),
            loop_depth: 0,
            foreach_collections: Vec::new(),
            client_only_until: None,
            external_refs: Vec::new(),
            line_index: None,
            statements_by_line: FxHashMap::default(),
            current_env: crate::common_module_ref::EnvScope::all(),
            unterminated_expr_envs: crate::common_module_ref::EnvScope::empty(),
            torn_tail_envs: crate::common_module_ref::EnvScope::empty(),
            preproc_arm_stack: Vec::new(),
            next_preproc_directive_id: 0,
            in_module_code: false,
            current_method_name: None,
            return_statements: Vec::new(),
            is_instead_method: false,
            in_except_block: false,
            except_has_raise: false,
            await_exprs: Vec::new(),
            await_counts: FxHashMap::default(),
            opaque_raises: Vec::new(),
            labels: Vec::new(),
            concat_chain: None,
            exact_number_literals: FxHashMap::default(),
            pending_exact_number: None,
        }
    }

    pub(crate) fn set_line_index(&mut self, line_index: Arc<LineIndex>) {
        self.line_index = Some(line_index);
    }

    pub(crate) fn alloc_preproc_directive_id(&mut self) -> u32 {
        let id = self.next_preproc_directive_id;
        self.next_preproc_directive_id += 1;
        id
    }

    pub(crate) fn track_statement_line(
        &mut self,
        range: TextRange,
        env: crate::common_module_ref::EnvScope,
    ) {
        let Some(ref line_index) = self.line_index else {
            return;
        };

        let line = line_index.line_col(range.start()).line;
        let arms: Box<[(u32, u32)]> = if self.preproc_arm_stack.is_empty() {
            Box::default()
        } else {
            self.preproc_arm_stack.as_slice().into()
        };
        self.statements_by_line.entry(line).or_default().push(TrackedStatement {
            range,
            env,
            arms,
        });
    }

    pub(crate) fn emit_one_statement_per_line_diagnostics(&mut self) {
        if self.line_index.is_none() {
            return;
        }

        for (_line, entries) in std::mem::take(&mut self.statements_by_line) {
            if entries.len() <= 1 {
                continue;
            }
            for (idx, entry) in entries.iter().enumerate().skip(1) {
                let mut overlap_envs = crate::common_module_ref::EnvScope::empty();
                let mut dead_overlap = false;
                for prev in &entries[..idx] {
                    if arms_conflict(&prev.arms, &entry.arms) {
                        continue;
                    }
                    if prev.env.is_dead() && entry.env.is_dead() {
                        dead_overlap = true;
                    } else if prev.env.may_overlap(entry.env) {
                        overlap_envs = overlap_envs.union(prev.env.intersect(entry.env));
                    }
                }
                if !overlap_envs.is_dead() || dead_overlap {
                    self.emit(BodyDiagnostic::OneStatementPerLine {
                        range: entry.range,
                        overlap_envs,
                    });
                }
            }
        }
    }

    pub(crate) fn emit_too_many_returns_diagnostic(
        &mut self,
        method_name: String,
        method_name_range: TextRange,
    ) {
        const MIN_THRESHOLD: usize = 2;

        let returns = std::mem::take(&mut self.return_statements);
        if returns.len() > MIN_THRESHOLD {
            self.emit(BodyDiagnostic::TooManyReturns { method_name, method_name_range, returns });
        }
    }

    pub(crate) fn register_param(&mut self, name: &str) {
        self.param_names.insert(NormName::intern(name));
    }

    pub(crate) fn register_local_var(&mut self, name: Name, range: TextRange) {
        let key = NormName::intern(name.as_str());
        self.local_vars.insert(key, (name, range));
    }

    pub(crate) fn without_concat_chain<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let saved = self.concat_chain.take();
        let result = f(self);
        self.concat_chain = saved;
        result
    }

    pub(crate) fn with_binary_concat_chain<T>(
        &mut self,
        node: &SyntaxNode,
        is_add: bool,
        f: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let saved = if is_add {
            if self.concat_chain.is_none() {
                self.concat_chain = Some(query_fragment::analyze_concat_chain(node));
                Some(None)
            } else {
                None
            }
        } else {
            Some(self.concat_chain.take())
        };
        let result = f(self);
        if let Some(prev) = saved {
            self.concat_chain = prev;
        }
        result
    }

    // Lowering runs on a tree rooted at the lowered node itself, so every
    // range read off it is already relative to that root; these three and
    // `emit` are where that fact is stamped into the type.
    pub(crate) fn alloc_expr(&mut self, expr: Expr, range: TextRange) -> ExprIdx {
        let id = self.body.exprs.alloc(expr);
        self.source_map.record_expr(id, LocalRange::of_detached_node(range));
        id
    }

    // The HIR root loses directives before the first operand or after the
    // last. Use the actual clause delimiters, not those inside opaque arms.
    fn record_header(&mut self, node: &SyntaxNode, expr: ExprIdx) {
        if self.has_torn_conditionals {
            let end = node
                .children_with_tokens()
                .find(|e| matches!(e.kind(), SyntaxKind::KW_THEN | SyntaxKind::KW_DO))
                .map_or(node.text_range().end(), |e| e.text_range().end());
            self.header_ranges.insert(expr, TextRange::new(node.text_range().start(), end));
        }
    }

    pub(crate) fn alloc_stmt(&mut self, stmt: Stmt, range: TextRange) -> StmtIdx {
        let id = self.body.stmts.alloc(stmt);
        self.source_map.record_stmt(id, LocalRange::of_detached_node(range));
        id
    }

    pub(crate) fn alloc_binding(&mut self, binding: Binding, range: TextRange) -> BindingIdx {
        let id = self.body.bindings.alloc(binding);
        self.source_map.record_binding(id, LocalRange::of_detached_node(range));
        id
    }

    pub(crate) fn missing_expr(&mut self) -> ExprIdx {
        self.body.exprs.alloc(Expr::Missing)
    }

    pub(crate) fn mark_recovered_rec(&mut self, root: ExprIdx) {
        if !self.body.recovered_exprs.insert(root) {
            return;
        }
        let children: Vec<ExprIdx> = collect_child_exprs(&self.body.exprs[root]);
        for child in children {
            self.mark_recovered_rec(child);
        }
    }

    pub(crate) fn enter_loop(&mut self) {
        self.loop_depth += 1;
    }

    pub(crate) fn leave_loop(&mut self) {
        if self.loop_depth > 0 {
            self.loop_depth -= 1;
        }
    }

    pub(crate) fn in_loop(&self) -> bool {
        self.loop_depth > 0
    }

    pub(crate) fn enter_foreach(&mut self, collection_expr: ExprIdx, collection_text: String) {
        self.foreach_collections.push((collection_expr, collection_text));
    }

    pub(crate) fn leave_foreach(&mut self) {
        self.foreach_collections.pop();
    }

    pub(crate) fn matches_foreach_collection(&self, expr: ExprIdx) -> Option<&str> {
        use crate::body::lower::utils::exprs_are_equal;

        for (collection_expr, collection_text) in self.foreach_collections.iter().rev() {
            if exprs_are_equal(self, *collection_expr, expr) {
                return Some(collection_text.as_str());
            }
        }
        None
    }

    pub(crate) fn is_client_only_at(&self, range: TextRange) -> bool {
        self.client_only_until.is_some_and(|end| range.start() < end)
    }

    pub(crate) fn emit(&mut self, diagnostic: BodyDiagnostic) {
        self.diagnostics.push(diagnostic.map_range(LocalRange::of_detached_node));
    }
}

/// Lower one method taken from any tree: the node is re-rooted first, so the
/// result's positions are relative to the method wherever it sat.
pub fn lower_method(method_node: &SyntaxNode, is_function: bool) -> LowerResult {
    let root = crate::method_syntax::detach(method_node);
    lower_method_with_externals(&root, is_function, None)
}

fn collect_child_exprs(expr: &Expr) -> Vec<ExprIdx> {
    match expr {
        Expr::Missing | Expr::Literal(_) | Expr::Path(_) => Vec::new(),
        Expr::BinaryOp { lhs, rhs, .. } => vec![*lhs, *rhs],
        Expr::UnaryOp { expr, .. } | Expr::Await { expr } => vec![*expr],
        Expr::Ternary { condition, then_expr, else_expr } => {
            vec![*condition, *then_expr, *else_expr]
        }
        Expr::Call { callee, args } => {
            let mut out = Vec::with_capacity(1 + args.len());
            out.push(*callee);
            out.extend(args.iter().copied());
            out
        }
        Expr::MethodCall { receiver, args, .. } => {
            let mut out = Vec::with_capacity(1 + args.len());
            out.push(*receiver);
            out.extend(args.iter().copied());
            out
        }
        Expr::Index { base, index } => vec![*base, *index],
        Expr::Field { base, .. } => vec![*base],
        Expr::New { args, .. } => args.to_vec(),
        Expr::Array(elems) => elems.to_vec(),
    }
}

/// Аннотация расширения (`&После("…")`, `&Вместо("…")`) место выполнения не
/// меняет: его задаёт директива, поэтому считается только она. Если заголовок
/// разорван `#Если`, строго клиентской остаётся лишь выбранная ветка до конца
/// разорванной группы, а общее тело после неё проверяется как серверное.
fn client_only_until(method_node: &SyntaxNode, has_torn_conditionals: bool) -> Option<TextSize> {
    let mut directives = method_node
        .children()
        .filter_map(ast::Annotation::cast)
        .filter_map(|ann| ann.kind_token())
        .filter(|token| token.kind().is_compilation_directive());

    let directive = directives.next()?;
    if directive.kind() != SyntaxKind::ANN_AT_CLIENT || directives.next().is_some() {
        return None;
    }

    if has_torn_conditionals {
        let header_end = method_node
            .children_with_tokens()
            .filter_map(|el| el.into_token())
            .find(|tok| matches!(tok.kind(), SyntaxKind::KW_PROCEDURE | SyntaxKind::KW_FUNCTION))
            .map_or_else(|| method_node.text_range().end(), |tok| tok.text_range().end());
        let header_range = TextRange::new(method_node.text_range().start(), header_end);
        // shortcut: `TornGroups::overlap_end` merges enclosing torn groups clipped
        // at the detached method start; two nested torn `#Если` groups both
        // splitting the same method header extend the client-only prefix to the
        // outer `#КонецЕсли` rather than the inner one.
        if let Some(torn_end) =
            crate::conditional_tree::TornGroups::new(method_node).overlap_end(header_range)
        {
            return Some(torn_end);
        }
    }

    Some(method_node.text_range().end())
}

fn is_global_context_collision_8312(name: &str) -> bool {
    const COLLISION_METHODS: &[&str] = &[
        "проверитьбит",
        "проверитьпобитовоймаске",
        "установитьбит",
        "побитовоеи",
        "побитовоеили",
        "побитовоене",
        "побитовоеине",
        "побитовоеисключительноеили",
        "побитовыйсдвигвлево",
        "побитовыйсдвигвправо",
        "checkbit",
        "checkbybitmask",
        "setbit",
        "bitwiseand",
        "bitwiseor",
        "bitwisenot",
        "bitwiseandnot",
        "bitwisexor",
        "bitwiseshiftleft",
        "bitwiseshiftright",
    ];

    COLLISION_METHODS.contains(&name.fold_lower().as_str())
}

fn is_around_annotation_method(method_node: &SyntaxNode) -> bool {
    has_annotation(method_node, SyntaxKind::ANN_AROUND)
}

fn is_change_and_validate_method(method_node: &SyntaxNode) -> bool {
    has_annotation(method_node, SyntaxKind::ANN_CHANGE_AND_VALIDATE)
}

fn has_annotation(method_node: &SyntaxNode, kind: SyntaxKind) -> bool {
    let annotations: Vec<_> = method_node
        .children()
        .filter(|child| {
            matches!(child.kind(), SyntaxKind::ANNOTATION | SyntaxKind::COMPILER_DIRECTIVE)
        })
        .collect();

    annotations.iter().any(|ann| {
        ann.descendants_with_tokens()
            .filter_map(|el| el.into_token())
            .any(|token| token.kind() == kind)
    })
}

fn check_function_returns_same_primitive(ctx: &mut LoweringCtx, method_node: &SyntaxNode) {
    use crate::hir::{Expr, Literal, Stmt};

    if let Some(name_token) = method_node
        .children_with_tokens()
        .filter_map(|el| el.into_token())
        .find(|tok| tok.kind() == SyntaxKind::IDENT)
    {
        let name = name_token.text().fold_lower();
        if name.starts_with("подключаемый_") || name.starts_with("attachable_") {
            return;
        }
    }

    let mut return_literals: Vec<&Literal> = Vec::new();

    for (stmt_id, _) in ctx.body.stmts.iter() {
        if let Stmt::Return { value: Some(expr_id) } = &ctx.body.stmts[stmt_id] {
            if let Expr::Literal(lit) = &ctx.body.exprs[*expr_id] {
                return_literals.push(lit);
            } else {
                return;
            }
        }
    }

    if return_literals.len() < 2 {
        return;
    }

    let first = return_literals[0];
    let all_same = return_literals[1..].iter().all(|lit| literals_equal(first, lit));

    if all_same {
        if let Some(name_token) = method_node
            .children_with_tokens()
            .filter_map(|el| el.into_token())
            .find(|tok| tok.kind() == SyntaxKind::IDENT)
        {
            ctx.emit(BodyDiagnostic::FunctionReturnsSamePrimitive {
                range: name_token.text_range(),
            });
        }
    }
}

fn literals_equal(a: &crate::hir::Literal, b: &crate::hir::Literal) -> bool {
    use crate::hir::Literal;

    match (a, b) {
        (Literal::Number(a), Literal::Number(b)) => (a - b).abs() < f64::EPSILON,
        (Literal::String(a), Literal::String(b)) => stdx::case::eq_case_folded(a, b),
        (Literal::Date(a), Literal::Date(b)) => a == b,
        (Literal::Bool(a), Literal::Bool(b)) => a == b,
        (Literal::Undefined, Literal::Undefined) => true,
        (Literal::Null, Literal::Null) => true,
        _ => false,
    }
}

/// `method_node` must be the root of its tree (see `method_syntax::detach`):
/// every range recorded below is taken as relative to it.
pub fn lower_method_with_externals(
    method_node: &SyntaxNode,
    is_function: bool,
    line_index: Option<Arc<LineIndex>>,
) -> LowerResult {
    let mut ctx = LoweringCtx::new(is_function);

    if let Some(li) = line_index {
        ctx.set_line_index(li);
    }

    record_omissions(&mut ctx, method_node);

    ctx.client_only_until = client_only_until(method_node, ctx.has_torn_conditionals);
    ctx.is_instead_method = is_around_annotation_method(method_node);

    let name_token =
        method_node.children_with_tokens().filter_map(|el| el.into_token()).find(|tok| {
            let k = tok.kind();
            if k == SyntaxKind::IDENT {
                return true;
            }
            k.is_keyword()
                && !matches!(
                    k,
                    SyntaxKind::KW_PROCEDURE
                        | SyntaxKind::KW_END_PROCEDURE
                        | SyntaxKind::KW_FUNCTION
                        | SyntaxKind::KW_END_FUNCTION
                        | SyntaxKind::KW_ASYNC
                        | SyntaxKind::KW_EXPORT
                )
        });

    if let Some(ref token) = name_token {
        ctx.current_method_name = Some(token.text().to_string());
    }

    if let Some(ref token) = name_token {
        if token.kind().is_keyword() {
            ctx.emit(BodyDiagnostic::ReservedWordAsMethodName {
                name: token.text().to_string(),
                range: token.text_range(),
            });
        }
    }

    if let Some(ref token) = name_token {
        let name_text = token.text();

        if is_function && name_text.fold_lower().starts_with("получить") {
            ctx.emit(BodyDiagnostic::FunctionNameStartsWithGet {
                name: name_text.to_string(),
                range: token.text_range(),
            });
        }

        // The 8.3.27 compiler rejects a function declared as `Найти` with «Ожидается имя
        // функции». No other built-in name is known to be rejected, so the set is this one
        // RU/EN pair rather than the platform's global function catalog.
        if is_function
            && token.kind() == SyntaxKind::IDENT
            && matches!(name_text.fold_lower().as_str(), "найти" | "find")
        {
            ctx.emit(BodyDiagnostic::BuiltinFunctionNameAsDeclaration {
                name: name_text.to_string(),
                range: token.text_range(),
            });
        }

        if is_global_context_collision_8312(name_text) {
            ctx.emit(BodyDiagnostic::GlobalContextMethodCollision8312 {
                method_name: name_text.to_string(),
                range: token.text_range(),
            });
        }
    }

    if let Some(param_list) = method_node.children().find(|n| n.kind() == SyntaxKind::PARAM_LIST) {
        let params = stmt::lower_params(&mut ctx, &param_list);
        ctx.body.params = params.into_boxed_slice();
    }

    if let Some(stmt_list) = method_node.children().find(|n| n.kind() == SyntaxKind::STMT_LIST) {
        let stmts = stmt::lower_stmt_list(&mut ctx, &stmt_list);
        ctx.body.body_stmts = stmts.into_boxed_slice();

        if is_function {
            let has_return = control_flow::has_return_stmt(&stmt_list);
            let name_range = name_token
                .as_ref()
                .map(|t| t.text_range())
                .unwrap_or_else(|| method_node.text_range());

            if !has_return {
                ctx.emit(BodyDiagnostic::FunctionShouldHaveReturn { range: name_range });
            }

            if has_return {
                ctx.emit(BodyDiagnostic::MissingReturn { range: name_range });
            }
        }
    }

    if is_function {
        check_function_returns_same_primitive(&mut ctx, method_node);
    }

    // The text of a `&ИзменениеИКонтроль` method is the base configuration's: the platform
    // compares it with the original, so a label left there is not the extension's to remove.
    if !is_change_and_validate_method(method_node) {
        labels::emit_labels_without_goto(&mut ctx, method_node);
    }

    ctx.emit_one_statement_per_line_diagnostics();

    if let Some(ref token) = name_token {
        ctx.emit_too_many_returns_diagnostic(token.text().to_string(), token.text_range());
    }

    let referenced_externals = collect_referenced_externals(&ctx.body);

    mark_torn_expressions(&mut ctx, method_node);
    finalize_await_exprs(&mut ctx);
    let size_lines = compute_method_size_lines(method_node, ctx.line_index.as_deref());

    LowerResult {
        body: Arc::new(ctx.body),
        source_map: ctx.source_map,
        diagnostics: ctx.diagnostics,
        referenced_externals,
        external_refs: ctx
            .external_refs
            .into_iter()
            .map(|r| r.map_range(LocalRange::of_detached_node))
            .collect(),
        size_lines,
    }
}

fn compute_method_size_lines(method_node: &SyntaxNode, line_index: Option<&LineIndex>) -> u32 {
    let Some(line_index) = line_index else { return 0 };
    let method_range = method_node.text_range();
    let start_line = line_index.line_col(method_range.start()).line as usize;
    let end_line = line_index.line_col(method_range.end()).line as usize;
    end_line.saturating_sub(start_line) as u32
}

// A module directive can wrap entire methods. Their omissions belong to
// separate bodies, just like their statements. A torn group is valid syntax,
// so keep it distinct from parser recovery.
fn record_omissions(ctx: &mut LoweringCtx, node: &SyntaxNode) {
    let mut walk = node.preorder();
    while let Some(event) = walk.next() {
        let syntax::WalkEvent::Enter(child) = event else { continue };
        match child.kind() {
            SyntaxKind::PROCEDURE_DEF | SyntaxKind::FUNCTION_DEF
                if node.kind() == SyntaxKind::PRE_IF_DIR =>
            {
                walk.skip_subtree()
            }
            SyntaxKind::ERROR => ctx.body.lowering_incomplete = true,
            SyntaxKind::PRE_INSERT_DIR => ctx.body.has_extension_insert = true,
            SyntaxKind::PRE_TORN_IF_PART => ctx.has_torn_conditionals = true,
            _ => {}
        }
    }
}

// A header is evaluated separately from the statements in its branches.
// A split anywhere in its condition affects the whole expression tree.
fn mark_torn_expressions(ctx: &mut LoweringCtx, root: &SyntaxNode) {
    use crate::body::events::{BodyEvents, EvalPoint};
    if !ctx.has_torn_conditionals {
        return;
    }
    let groups = crate::conditional_tree::TornGroups::new(root);
    let mut torn = vec![false; ctx.body.expr_count()];
    for stmt in BodyEvents::collect(&ctx.body).stmts() {
        for tree in &stmt.roots {
            let range = match tree.point {
                EvalPoint::Stmt(id) => ctx.source_map.stmt_range(id).map(LocalRange::in_root),
                EvalPoint::Header(id) => ctx.header_ranges.get(&id.to_idx()).copied(),
            };
            if range.is_none_or(|r| groups.overlaps(r)) {
                for id in &tree.nodes {
                    torn[id.into_raw().into_u32() as usize] = true;
                }
            }
        }
    }
    ctx.body.torn_exprs = Some(torn.into_boxed_slice());
}

fn finalize_await_exprs(ctx: &mut LoweringCtx) {
    if !ctx.await_exprs.is_empty() {
        ctx.await_exprs.sort_unstable();
        ctx.await_exprs.dedup();
        ctx.body.await_exprs = Some(std::mem::take(&mut ctx.await_exprs).into_boxed_slice());
    }
    if !ctx.opaque_raises.is_empty() {
        ctx.opaque_raises.sort_unstable();
        ctx.opaque_raises.dedup();
        ctx.body.opaque_raises = Some(std::mem::take(&mut ctx.opaque_raises).into_boxed_slice());
    }
}

fn arms_conflict(a: &[(u32, u32)], b: &[(u32, u32)]) -> bool {
    a.iter().any(|&(dir_a, arm_a)| b.iter().any(|&(dir_b, arm_b)| dir_a == dir_b && arm_a != arm_b))
}

pub(crate) fn is_compound_block_stmt(node: &SyntaxNode) -> bool {
    matches!(
        node.kind(),
        SyntaxKind::IF_STMT
            | SyntaxKind::WHILE_STMT
            | SyntaxKind::FOR_STMT
            | SyntaxKind::FOR_EACH_STMT
            | SyntaxKind::TRY_STMT
    )
}

pub fn lower_module_code(root: &SyntaxNode, line_index: Option<Arc<LineIndex>>) -> LowerResult {
    let mut ctx = LoweringCtx::new(false);
    ctx.in_module_code = true;

    if let Some(li) = line_index {
        ctx.set_line_index(li);
    }

    let mut stmts = Vec::new();

    for node in root.children() {
        if matches!(
            node.kind(),
            SyntaxKind::ERROR | SyntaxKind::PRE_TORN_IF_PART | SyntaxKind::PRE_INSERT_DIR
        ) {
            record_omissions(&mut ctx, &node);
        }
        if node.kind() == SyntaxKind::PRE_IF_DIR {
            record_omissions(&mut ctx, &node);
            if let Some(stmt) = preproc::lower_preproc_if(&mut ctx, &node) {
                let stmt_id = ctx.alloc_stmt(stmt, node.text_range());
                stmts.push(stmt_id);
            } else {
                ctx.body.lowering_incomplete = true;
            }
            continue;
        }
        if matches!(
            node.kind(),
            SyntaxKind::PRE_INSERT_DIR | SyntaxKind::PRE_DELETE_DIR | SyntaxKind::PRE_TORN_IF_PART
        ) {
            preproc::apply_inline_directive_state(&mut ctx, &node);
            continue;
        }
        // Flat region markers are skipped; module-level code that used to live
        // inside a region container is now a direct sibling here.
        if !control_flow::is_statement_node(&node) {
            continue;
        }

        if node.kind() == SyntaxKind::VAR_DEF {
            ctx.unterminated_expr_envs = ctx.unterminated_expr_envs.without(ctx.current_env);
            ctx.torn_tail_envs = ctx.torn_tail_envs.without(ctx.current_env);
            continue;
        }

        record_omissions(&mut ctx, &node);
        let line_env = preproc::line_tracking_env(&ctx, &node);
        let stmt_id = stmt::lower_stmt(&mut ctx, &node);
        preproc::advance_unterminated_state(&mut ctx, &node);
        if let Some(stmt_id) = stmt_id {
            stmts.push(stmt_id);

            // A compound block statement shares its header line with its first
            // body statement, which is tracked during lowering; tracking the
            // header too would double-count it as a second statement on the line.
            if let Some(env) = line_env {
                if !stmt::should_skip_one_statement_per_line(&node)
                    && !is_compound_block_stmt(&node)
                {
                    ctx.track_statement_line(node.text_range(), env);
                }
            }

            if !stmt::should_skip_semicolon_check(&node) && !stmt::has_trailing_semicolon(&node) {
                let range = stmt::last_token_range(&node);
                ctx.emit(BodyDiagnostic::MissingSemicolon {
                    range,
                    uncovered_envs: ctx.current_env,
                });
            }
        }
    }

    ctx.body.body_stmts = stmts.into_boxed_slice();
    mark_torn_expressions(&mut ctx, root);
    finalize_await_exprs(&mut ctx);
    labels::emit_labels_without_goto(&mut ctx, root);

    ctx.emit_one_statement_per_line_diagnostics();

    let referenced_externals = collect_referenced_externals(&ctx.body);

    LowerResult {
        body: Arc::new(ctx.body),
        source_map: ctx.source_map,
        diagnostics: ctx.diagnostics,
        referenced_externals,
        external_refs: ctx
            .external_refs
            .into_iter()
            .map(|r| r.map_range(LocalRange::of_detached_node))
            .collect(),
        size_lines: 0,
    }
}

fn collect_referenced_externals(body: &Body) -> FxHashSet<NormName> {
    let mut referenced = FxHashSet::default();
    let mut declared = FxHashSet::default();

    for &param_id in body.params.iter() {
        let binding = &body.bindings[param_id];
        declared.insert(NormName::intern(binding.name.as_str()));
    }

    fn collect_declared(body: &Body, stmt_id: StmtIdx, declared: &mut FxHashSet<NormName>) {
        match body.stmt_idx(stmt_id) {
            Stmt::VarDecl { bindings } => {
                for &binding_id in bindings.iter() {
                    let binding = &body.bindings[binding_id];
                    declared.insert(NormName::intern(binding.name.as_str()));
                }
            }
            Stmt::For { var, body: loop_body, .. } => {
                let binding = &body.bindings[*var];
                declared.insert(NormName::intern(binding.name.as_str()));
                for &s in loop_body.iter() {
                    collect_declared(body, s, declared);
                }
            }
            Stmt::ForEach { var, body: loop_body, .. } => {
                let binding = &body.bindings[*var];
                declared.insert(NormName::intern(binding.name.as_str()));
                for &s in loop_body.iter() {
                    collect_declared(body, s, declared);
                }
            }
            Stmt::If(if_stmt) => {
                for &s in if_stmt.then_branch.iter() {
                    collect_declared(body, s, declared);
                }
                for (_, branch) in if_stmt.elsif_branches.iter() {
                    for &s in branch.iter() {
                        collect_declared(body, s, declared);
                    }
                }
                if let Some(ref else_stmts) = if_stmt.else_branch {
                    for &s in else_stmts.iter() {
                        collect_declared(body, s, declared);
                    }
                }
            }
            Stmt::While { body: loop_body, .. } => {
                for &s in loop_body.iter() {
                    collect_declared(body, s, declared);
                }
            }
            Stmt::Try { body: try_body, except } => {
                for &s in try_body.iter() {
                    collect_declared(body, s, declared);
                }
                for &s in except.iter() {
                    collect_declared(body, s, declared);
                }
            }
            _ => {}
        }
    }

    for &stmt_id in body.body_stmts.iter() {
        collect_declared(body, stmt_id, &mut declared);
    }

    for (_, expr) in body.exprs.iter() {
        if let Expr::Path(name) = expr {
            referenced.insert(NormName::intern(name.as_str()));
        }
    }

    referenced.retain(|name| !declared.contains(name));

    referenced
}
