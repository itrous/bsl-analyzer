use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};
use sdbl_hir;
use stdx::case::CaseExt;
use syntax::ast_utils::{active_children, significant_tokens};
use syntax::{SyntaxKind, SyntaxNode, SyntaxToken, TextRange};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Blocker,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Suspicious, MetadataTag::Sql],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub(crate) fn dispatch(
    config: &DiagnosticsConfig,
    diag: &sdbl_hir::SdblDiagnostic,
    mapper: &crate::sdbl_utils::SdblPositionMapper,
    query_text: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if let sdbl_hir::SdblDiagnostic::QueryToMissingMetadata { table_name, range } = diag {
        let code = DiagnosticCode::QueryToMissingMetadata;
        diagnostics.push(Diagnostic {
            code,
            message: format!(
                "Источник запроса \"{}\" не разрешается в таблицу метаданных конфигурации",
                table_name
            ),
            severity: config.severity(code),
            range: mapper.map_range(*range, query_text),
            tags: config.tags(code),
            fixes: vec![],
        });
    }
}

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    crate::sdbl_utils::collect_sdbl_via_dispatch(
        ctx,
        DiagnosticCode::QueryToMissingMetadata,
        dispatch,
    )
}

/// Whether the query of the literal at `literal_range` is a template the module completes by
/// `СтрЗаменить` / `StrReplace` before it runs, replacing a whole segment of `table_name`.
///
/// Such a template parses cleanly, so its placeholder would otherwise be reported as a missing
/// table forever. The replacements are tied to this query: their first argument is the literal
/// itself or the variable the literal is assigned to, used later in the same method only by
/// such replacements, and every one whose result is used replaces a whole segment of the path.
/// The search string must equal the segment, case included, as the platform searches: a
/// substring match would silence real misses whose name merely contains it.
pub(crate) fn is_substituted_template(
    root: &SyntaxNode,
    literal_range: TextRange,
    table_name: &str,
) -> bool {
    let Some(literal) = literal_node(root, literal_range) else { return false };
    let text = enclosing_text(&literal);
    let Some(parent) = text.parent() else { return false };
    let calls: Vec<SyntaxNode> = match parent.kind() {
        SyntaxKind::ARG_LIST if active_children(&parent).next().as_ref() == Some(&text) => {
            parent.parent().filter(is_str_replace).into_iter().collect()
        }
        SyntaxKind::ASSIGN_STMT => {
            let mut sides = active_children(&parent);
            let (Some(target), Some(value)) = (sides.next(), sides.next()) else { return false };
            if value != text {
                return false;
            }
            let scope = parent
                .ancestors()
                .find(|node| {
                    matches!(node.kind(), SyntaxKind::PROCEDURE_DEF | SyntaxKind::FUNCTION_DEF)
                })
                .unwrap_or_else(|| root.clone());
            match template_replacements(&scope, &parent, &folded(&target)) {
                Some(calls) => calls,
                None => return false,
            }
        }
        _ => return false,
    };
    // Each used result may be the text that runs, so every one of them has to replace a whole
    // segment of this path, and by something other than the search string itself.
    let mut used = calls.iter().filter(|call| result_is_used(call)).peekable();
    used.peek().is_some()
        && used.all(|call| {
            let Some(search) = argument(call, 1).and_then(|arg| string_literal(&arg)) else {
                return false;
            };
            table_name.split('.').any(|segment| segment == search)
                && argument(call, 2).and_then(|arg| string_literal(&arg)).as_ref() != Some(&search)
        })
}

fn literal_node(root: &SyntaxNode, literal_range: TextRange) -> Option<SyntaxNode> {
    root.covering_element(literal_range)
        .ancestors()
        .find(|node| node.kind() == SyntaxKind::LITERAL && node.text_range() == literal_range)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueryRewriteStatus {
    Rewritten,
    ExecutedUnmodified,
    Other,
}

/// Classifies the fate of the query text written by the literal at `literal_range`:
/// - `Rewritten`: the same method later assigns the same holder (from `holder = "..."` or
///   `Запрос = Новый Запрос("...")`) from an expression that reads the holder
///   (`Запрос.Текст = СтрЗаменить(...)`, `Текст = Текст + ...`) before the original text is
///   executed or otherwise read;
/// - `ExecutedUnmodified`: the query object owning the literal executes (`Выполнить` / `Execute` /
///   `ВыполнитьПакет` / `ExecuteBatch`) before any rewrite or non-parameter use;
/// - `Other`: neither is proven structurally.
///
/// The check is intentionally structural and conservative (no symbolic execution of loops,
/// aliases or dataflow): it climbs enclosing statement lists so mutually exclusive branches of
/// an `Если` are never visited, stops if the holder or its query object is read/executed or
/// overwritten before a rewrite, and ignores statically no-op rewrites (self-assignment,
/// empty concatenation, or `СтрЗаменить` whose literal search string cannot match `query_text`
/// or equals its literal replacement).
// shortcut: does not track variable aliases or loop-carried rewrites; upgrade to HIR dataflow if real modules need it
pub(crate) fn query_rewrite_status(
    root: &SyntaxNode,
    literal_range: TextRange,
    query_text: &str,
) -> QueryRewriteStatus {
    let Some(literal) = literal_node(root, literal_range) else {
        return QueryRewriteStatus::Other;
    };
    let text = enclosing_text(&literal);
    let Some((assignment, holder)) = extract_rewrite_holder(&text) else {
        return QueryRewriteStatus::Other;
    };
    let target = RewriteTarget::new(&holder);
    let scope = assignment
        .ancestors()
        .find(|node| matches!(node.kind(), SyntaxKind::PROCEDURE_DEF | SyntaxKind::FUNCTION_DEF))
        .unwrap_or_else(|| root.clone());

    let mut current = assignment;
    let mut saw_holder_read = false;
    loop {
        let Some(parent) = current.parent() else { return QueryRewriteStatus::Other };
        let outcome = match parent.kind() {
            SyntaxKind::STMT_LIST
            | SyntaxKind::SOURCE_FILE
            | SyntaxKind::PRE_INSERT_DIR
            | SyntaxKind::PRE_ELSIF_CLAUSE
            | SyntaxKind::PRE_ELSE_CLAUSE => {
                let following = active_children(&parent).skip_while(|c| c != &current).skip(1);
                scan_stmts(following, &target, query_text)
            }
            SyntaxKind::PRE_IF_DIR
                if !matches!(
                    current.kind(),
                    SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE
                ) =>
            {
                let following = active_children(&parent)
                    .skip_while(|c| c != &current)
                    .skip(1)
                    .take_while(|c| {
                        !matches!(
                            c.kind(),
                            SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE
                        )
                    });
                scan_stmts(following, &target, query_text)
            }
            _ => ScanOutcome::Continue,
        };
        match outcome {
            ScanOutcome::Rewritten => {
                return if saw_holder_read {
                    QueryRewriteStatus::Other
                } else {
                    QueryRewriteStatus::Rewritten
                };
            }
            ScanOutcome::Executed => return QueryRewriteStatus::ExecutedUnmodified,
            ScanOutcome::HolderRead => saw_holder_read = true,
            ScanOutcome::Used | ScanOutcome::Overwritten => return QueryRewriteStatus::Other,
            ScanOutcome::Continue => {}
        }
        if parent == scope {
            return QueryRewriteStatus::Other;
        }
        current = parent;
    }
}

struct RewriteTarget {
    holders: Vec<String>,
    /// Full path of the query object before `.текст`/`.text` (e.g. `контекст.запрос`).
    query_owner: Option<String>,
    owner: String,
    has_owner: bool,
}

impl RewriteTarget {
    fn new(holder: &str) -> Self {
        let mut holders = vec![holder.to_string()];
        for (from, to) in [(".текст", ".text"), (".text", ".текст")] {
            if let Some(stem) = holder.strip_suffix(from) {
                holders.push(format!("{stem}{to}"));
            }
        }
        let query_owner = holder
            .strip_suffix(".текст")
            .or_else(|| holder.strip_suffix(".text"))
            .map(str::to_string);
        let owner = holder.split('.').next().unwrap_or(holder).to_string();
        let has_owner = owner != holder;
        Self { holders, query_owner, owner, has_owner }
    }

    fn is_holder(&self, folded_name: &str) -> bool {
        self.holders.iter().any(|h| h == folded_name)
    }

    fn is_owner(&self, folded_name: &str) -> bool {
        self.has_owner
            && (self.owner == folded_name || self.query_owner.as_deref() == Some(folded_name))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanOutcome {
    Continue,
    HolderRead,
    Rewritten,
    Overwritten,
    Used,
    Executed,
}

/// Extracts `(enclosing ASSIGN_STMT, folded holder)` from either `holder = text` or
/// `query = Новый Запрос(text)` / `New Query(text)`.
fn extract_rewrite_holder(text: &SyntaxNode) -> Option<(SyntaxNode, String)> {
    let parent = text.parent()?;
    match parent.kind() {
        SyntaxKind::ASSIGN_STMT => {
            let mut sides = active_children(&parent);
            let (target, value) = (sides.next()?, sides.next()?);
            (value == *text).then(|| (parent, folded(&target)))
        }
        SyntaxKind::ARG_LIST if active_children(&parent).next().as_ref() == Some(text) => {
            let new_expr = parent.parent().filter(|n| n.kind() == SyntaxKind::NEW_EXPR)?;
            if !is_query_constructor(&new_expr) {
                return None;
            }
            let wrapped = unwrap_up(&new_expr);
            let assignment = wrapped.parent().filter(|p| p.kind() == SyntaxKind::ASSIGN_STMT)?;
            let mut sides = active_children(&assignment);
            let (target, value) = (sides.next()?, sides.next()?);
            (value == wrapped).then(|| (assignment, format!("{}.текст", folded(&target))))
        }
        _ => None,
    }
}

fn is_query_constructor(new_expr: &SyntaxNode) -> bool {
    new_expr
        .children_with_tokens()
        .filter_map(|el| el.into_token())
        .find(|tok| tok.kind() == SyntaxKind::IDENT)
        .is_some_and(|tok| matches!(tok.text().fold_lower().as_str(), "запрос" | "query"))
}

fn scan_stmts(
    stmts: impl Iterator<Item = SyntaxNode>,
    target: &RewriteTarget,
    query_text: &str,
) -> ScanOutcome {
    let mut saw_holder_read = false;
    for stmt in stmts {
        match scan_stmt(&stmt, target, query_text) {
            ScanOutcome::Continue => {}
            ScanOutcome::HolderRead => saw_holder_read = true,
            ScanOutcome::Rewritten => {
                return if saw_holder_read { ScanOutcome::Used } else { ScanOutcome::Rewritten };
            }
            outcome @ (ScanOutcome::Executed | ScanOutcome::Used | ScanOutcome::Overwritten) => {
                return outcome;
            }
        }
    }
    if saw_holder_read {
        ScanOutcome::HolderRead
    } else {
        ScanOutcome::Continue
    }
}

fn scan_stmt(stmt: &SyntaxNode, target: &RewriteTarget, query_text: &str) -> ScanOutcome {
    match stmt.kind() {
        SyntaxKind::ASSIGN_STMT => {
            let mut sides = active_children(stmt);
            let (Some(lhs), Some(rhs)) = (sides.next(), sides.next()) else {
                return ScanOutcome::Continue;
            };
            let lhs_name = folded(&lhs);
            if target.is_holder(&lhs_name) {
                if reads_holder(&rhs, target) {
                    if is_noop_rewrite(&rhs, target, query_text) {
                        ScanOutcome::Continue
                    } else {
                        ScanOutcome::Rewritten
                    }
                } else if mentions_owner(&rhs, target) {
                    classify_owner_mentions(&rhs, target)
                } else {
                    ScanOutcome::Overwritten
                }
            } else if target.is_owner(&lhs_name) {
                if mentions_owner(&rhs, target) {
                    match classify_owner_mentions(&rhs, target) {
                        ScanOutcome::Executed => ScanOutcome::Executed,
                        _ => ScanOutcome::Used,
                    }
                } else {
                    ScanOutcome::Overwritten
                }
            } else {
                classify_owner_mentions(&rhs, target)
            }
        }
        SyntaxKind::CALL_STMT => {
            if is_benign_owner_call(stmt, target) {
                ScanOutcome::Continue
            } else {
                classify_owner_mentions(stmt, target)
            }
        }
        SyntaxKind::IF_STMT => scan_if_stmt(stmt, target, query_text),
        SyntaxKind::WHILE_STMT | SyntaxKind::FOR_STMT | SyntaxKind::FOR_EACH_STMT => {
            // Check header expressions before the body; a rewrite inside a loop may not run on
            // zero iterations, while an overwrite inside does not guarantee killing the holder.
            let mut saw_holder_read = false;
            for child in active_children(stmt) {
                if child.kind() == SyntaxKind::STMT_LIST {
                    match scan_stmts(active_children(&child), target, query_text) {
                        ScanOutcome::Rewritten => {
                            return if saw_holder_read {
                                ScanOutcome::Used
                            } else {
                                ScanOutcome::Rewritten
                            };
                        }
                        outcome @ (ScanOutcome::Used | ScanOutcome::Executed) => return outcome,
                        ScanOutcome::HolderRead => saw_holder_read = true,
                        ScanOutcome::Overwritten | ScanOutcome::Continue => {}
                    }
                } else {
                    match classify_owner_mentions(&child, target) {
                        outcome @ (ScanOutcome::Used | ScanOutcome::Executed) => return outcome,
                        ScanOutcome::HolderRead => saw_holder_read = true,
                        _ => {}
                    }
                }
            }
            if saw_holder_read {
                ScanOutcome::HolderRead
            } else {
                ScanOutcome::Continue
            }
        }
        SyntaxKind::TRY_STMT => {
            let mut saw_rewritten = false;
            let mut saw_holder_read = false;
            for child in active_children(stmt) {
                let outcome = match child.kind() {
                    SyntaxKind::STMT_LIST => {
                        scan_stmts(active_children(&child), target, query_text)
                    }
                    SyntaxKind::EXCEPT_CLAUSE => child
                        .children()
                        .find(|c| c.kind() == SyntaxKind::STMT_LIST)
                        .map_or(ScanOutcome::Continue, |list| {
                            scan_stmts(active_children(&list), target, query_text)
                        }),
                    _ => ScanOutcome::Continue,
                };
                match outcome {
                    outcome @ (ScanOutcome::Used | ScanOutcome::Executed) => return outcome,
                    ScanOutcome::Rewritten => saw_rewritten = true,
                    ScanOutcome::HolderRead => saw_holder_read = true,
                    ScanOutcome::Overwritten | ScanOutcome::Continue => {}
                }
            }
            if saw_rewritten {
                if saw_holder_read {
                    ScanOutcome::Used
                } else {
                    ScanOutcome::Rewritten
                }
            } else if saw_holder_read {
                ScanOutcome::HolderRead
            } else {
                ScanOutcome::Continue
            }
        }
        SyntaxKind::PRE_IF_DIR => scan_pre_if_dir(stmt, target, query_text),
        SyntaxKind::PRE_INSERT_DIR | SyntaxKind::STMT_LIST => {
            scan_stmts(active_children(stmt), target, query_text)
        }
        SyntaxKind::PRE_REGION_DIR
        | SyntaxKind::EMPTY_STMT
        | SyntaxKind::LABEL_STMT
        | SyntaxKind::PROCEDURE_DEF
        | SyntaxKind::FUNCTION_DEF
        | SyntaxKind::VAR_DEF => ScanOutcome::Continue,
        _ => classify_owner_mentions(stmt, target),
    }
}

fn scan_if_stmt(if_stmt: &SyntaxNode, target: &RewriteTarget, query_text: &str) -> ScanOutcome {
    let mut saw_rewritten = false;
    let mut saw_holder_read = false;
    let mut has_else = false;
    let mut all_overwritten = true;

    for child in active_children(if_stmt) {
        match child.kind() {
            SyntaxKind::STMT_LIST => {
                match scan_stmts(active_children(&child), target, query_text) {
                    outcome @ (ScanOutcome::Used | ScanOutcome::Executed) => return outcome,
                    ScanOutcome::Rewritten => {
                        saw_rewritten = true;
                        all_overwritten = false;
                    }
                    ScanOutcome::HolderRead => {
                        saw_holder_read = true;
                        all_overwritten = false;
                    }
                    ScanOutcome::Overwritten => {}
                    ScanOutcome::Continue => all_overwritten = false,
                }
            }
            SyntaxKind::ELSIF_CLAUSE => {
                for part in active_children(&child) {
                    if part.kind() == SyntaxKind::STMT_LIST {
                        match scan_stmts(active_children(&part), target, query_text) {
                            outcome @ (ScanOutcome::Used | ScanOutcome::Executed) => {
                                return outcome;
                            }
                            ScanOutcome::Rewritten => {
                                saw_rewritten = true;
                                all_overwritten = false;
                            }
                            ScanOutcome::HolderRead => {
                                saw_holder_read = true;
                                all_overwritten = false;
                            }
                            ScanOutcome::Overwritten => {}
                            ScanOutcome::Continue => all_overwritten = false,
                        }
                    } else {
                        match classify_owner_mentions(&part, target) {
                            outcome @ (ScanOutcome::Used | ScanOutcome::Executed) => {
                                return outcome;
                            }
                            ScanOutcome::HolderRead => saw_holder_read = true,
                            _ => {}
                        }
                    }
                }
            }
            SyntaxKind::ELSE_CLAUSE => {
                has_else = true;
                let outcome = active_children(&child)
                    .find(|c| c.kind() == SyntaxKind::STMT_LIST)
                    .map_or(ScanOutcome::Continue, |list| {
                        scan_stmts(active_children(&list), target, query_text)
                    });
                match outcome {
                    outcome @ (ScanOutcome::Used | ScanOutcome::Executed) => return outcome,
                    ScanOutcome::Rewritten => {
                        saw_rewritten = true;
                        all_overwritten = false;
                    }
                    ScanOutcome::HolderRead => {
                        saw_holder_read = true;
                        all_overwritten = false;
                    }
                    ScanOutcome::Overwritten => {}
                    ScanOutcome::Continue => all_overwritten = false,
                }
            }
            _ => match classify_owner_mentions(&child, target) {
                outcome @ (ScanOutcome::Used | ScanOutcome::Executed) => return outcome,
                ScanOutcome::HolderRead => saw_holder_read = true,
                _ => {}
            },
        }
    }

    if saw_rewritten {
        if saw_holder_read {
            ScanOutcome::Used
        } else {
            ScanOutcome::Rewritten
        }
    } else if has_else && all_overwritten {
        ScanOutcome::Overwritten
    } else if saw_holder_read {
        ScanOutcome::HolderRead
    } else {
        ScanOutcome::Continue
    }
}

fn scan_pre_if_dir(pre_if: &SyntaxNode, target: &RewriteTarget, query_text: &str) -> ScanOutcome {
    let mut saw_rewritten = false;
    let mut saw_holder_read = false;
    let mut main_stmts = Vec::new();
    let mut branches = Vec::new();
    for child in active_children(pre_if) {
        match child.kind() {
            SyntaxKind::PRE_EXPR => {}
            SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE => branches.push(child),
            _ => main_stmts.push(child),
        }
    }
    match scan_stmts(main_stmts.into_iter(), target, query_text) {
        outcome @ (ScanOutcome::Used | ScanOutcome::Executed) => return outcome,
        ScanOutcome::Rewritten => saw_rewritten = true,
        ScanOutcome::HolderRead => saw_holder_read = true,
        ScanOutcome::Overwritten | ScanOutcome::Continue => {}
    }
    for branch in branches {
        let stmts = active_children(&branch).filter(|c| c.kind() != SyntaxKind::PRE_EXPR);
        match scan_stmts(stmts, target, query_text) {
            outcome @ (ScanOutcome::Used | ScanOutcome::Executed) => return outcome,
            ScanOutcome::Rewritten => saw_rewritten = true,
            ScanOutcome::HolderRead => saw_holder_read = true,
            ScanOutcome::Overwritten | ScanOutcome::Continue => {}
        }
    }
    if saw_rewritten {
        if saw_holder_read {
            ScanOutcome::Used
        } else {
            ScanOutcome::Rewritten
        }
    } else if saw_holder_read {
        ScanOutcome::HolderRead
    } else {
        ScanOutcome::Continue
    }
}

fn classify_owner_mentions(node: &SyntaxNode, target: &RewriteTarget) -> ScanOutcome {
    if !target.has_owner {
        return if mentions_owner(node, target) {
            ScanOutcome::Used
        } else {
            ScanOutcome::Continue
        };
    }
    let mut saw_holder_read = false;
    for tok in node.descendants_with_tokens().filter_map(|el| el.into_token()) {
        if !tok.kind().is_name_token()
            || tok.text().fold_lower() != target.owner
            || is_member_name(&tok)
        {
            continue;
        }
        if is_execute_call_at(&tok, target) {
            return ScanOutcome::Executed;
        }
        if is_holder_read_at(&tok, target) {
            saw_holder_read = true;
            continue;
        }
        return ScanOutcome::Used;
    }
    if saw_holder_read {
        ScanOutcome::HolderRead
    } else {
        ScanOutcome::Continue
    }
}

fn is_execute_call_at(tok: &SyntaxToken, target: &RewriteTarget) -> bool {
    let Some(query_owner) = target.query_owner.as_deref() else {
        return false;
    };
    let tok_start = tok.text_range().start();
    tok.parent_ancestors()
        .find(|node| {
            node.kind() == SyntaxKind::CALL_EXPR
                && active_children(node).next().is_some_and(|callee| {
                    let callee = unwrap_down(&callee);
                    significant_tokens(&callee)
                        .next()
                        .is_some_and(|first| first.text_range().start() == tok_start)
                        && is_owner_execute_callee(&folded(&callee), query_owner)
                })
        })
        .is_some_and(|call| {
            active_children(&call)
                .find(|n| n.kind() == SyntaxKind::ARG_LIST)
                .is_none_or(|args| !mentions_owner(&args, target))
        })
}

fn is_owner_execute_callee(callee_name: &str, query_owner: &str) -> bool {
    callee_name.strip_prefix(query_owner).and_then(|rest| rest.strip_prefix('.')).is_some_and(
        |method| {
            matches!(
                method,
                "выполнить"
                    | "execute"
                    | "выполнитьпакет"
                    | "executebatch"
                    | "выполнитьпакетспромежуточнымиданными"
                    | "executebatchwithintermediatedata"
            )
        },
    )
}

fn is_holder_read_at(tok: &SyntaxToken, target: &RewriteTarget) -> bool {
    let tok_start = tok.text_range().start();
    let outermost_field = tok
        .parent_ancestors()
        .take_while(|node| {
            matches!(
                node.kind(),
                SyntaxKind::IDENT
                    | SyntaxKind::FIELD_EXPR
                    | SyntaxKind::EXPR
                    | SyntaxKind::PAREN_EXPR
            )
        })
        .filter(|node| {
            node.kind() == SyntaxKind::FIELD_EXPR
                && significant_tokens(node)
                    .next()
                    .is_some_and(|first| first.text_range().start() == tok_start)
        })
        .last();
    outermost_field.is_some_and(|node| target.is_holder(&folded(&node)))
}

/// `Запрос.УстановитьПараметр(...)` / `SetParameter(...)` configures parameters without executing
/// or reading `Запрос.Текст`, unless an argument itself reads the holder/owner.
fn is_benign_owner_call(call_stmt: &SyntaxNode, target: &RewriteTarget) -> bool {
    let Some(query_owner) = target.query_owner.as_deref() else {
        return false;
    };
    let Some(call) = active_children(call_stmt)
        .next()
        .map(|n| unwrap_down(&n))
        .filter(|n| n.kind() == SyntaxKind::CALL_EXPR)
    else {
        return false;
    };
    let Some(callee) = active_children(&call).next() else { return false };
    let callee_name = folded(&unwrap_down(&callee));
    let is_set_param = callee_name == format!("{query_owner}.установитьпараметр")
        || callee_name == format!("{query_owner}.setparameter");
    if !is_set_param {
        return false;
    }
    active_children(&call)
        .find(|n| n.kind() == SyntaxKind::ARG_LIST)
        .is_none_or(|args| !mentions_owner(&args, target))
}

fn reads_holder(expr: &SyntaxNode, target: &RewriteTarget) -> bool {
    expr.descendants().any(|node| {
        target.is_holder(&folded(&node))
            && node.first_token().is_none_or(|first| !is_member_name(&first))
    })
}

fn mentions_owner(node: &SyntaxNode, target: &RewriteTarget) -> bool {
    node.descendants_with_tokens().filter_map(|el| el.into_token()).any(|tok| {
        tok.kind().is_name_token()
            && tok.text().fold_lower() == target.owner
            && !is_member_name(&tok)
    })
}

/// Recognises statically no-op rewrites so they do not hide real query diagnostics:
/// - `holder = holder`
/// - `holder = holder + ""` / `"" + holder`
/// - `holder = СтрЗаменить(holder, search, replacement)` where `search` is a literal that is
///   empty, equals literal `replacement`, or does not occur (case-sensitively) in `query_text`.
fn is_noop_rewrite(rhs: &SyntaxNode, target: &RewriteTarget, query_text: &str) -> bool {
    let expr = unwrap_down(rhs);
    if target.is_holder(&folded(&expr)) {
        return true;
    }
    if is_str_replace(&expr)
        && argument(&expr, 0).is_some_and(|arg| target.is_holder(&folded(&arg)))
    {
        if let Some(search) = argument(&expr, 1).and_then(|arg| string_literal(&arg)) {
            if search.is_empty() || !query_text.contains(&search) {
                return true;
            }
            if argument(&expr, 2).and_then(|arg| string_literal(&arg)).as_ref() == Some(&search) {
                return true;
            }
        }
        return false;
    }
    if is_concatenation(&expr) {
        let mut operands = Vec::new();
        collect_concat_operands(&expr, &mut operands);
        let mut holder_count = 0usize;
        let all_holder_or_empty = operands.iter().all(|op| {
            if target.is_holder(&folded(op)) {
                holder_count += 1;
                true
            } else {
                string_literal(op).is_some_and(|s| s.is_empty())
            }
        });
        if all_holder_or_empty && holder_count == 1 {
            return true;
        }
    }
    false
}

fn collect_concat_operands(concat: &SyntaxNode, out: &mut Vec<SyntaxNode>) {
    for child in active_children(concat) {
        let op = unwrap_down(&child);
        if is_concatenation(&op) {
            collect_concat_operands(&op, out);
        } else {
            out.push(op);
        }
    }
}

fn string_literal(node: &SyntaxNode) -> Option<String> {
    (node.kind() == SyntaxKind::LITERAL)
        .then(|| crate::sdbl_utils::extract_string_content(node))
        .flatten()
}

/// The replacements that read the text `assignment` stores in `holder`, or `None` when the text
/// is also read some other way — passed to a query, concatenated, returned — and so may run as
/// written. The text lives until the holder or its owner is assigned again in the same block of
/// statements; that assignment's own value still reads it, as `Текст = СтрЗаменить(Текст, ...)`
/// does. An assignment in a nested branch or loop may not run, so the text outlives it.
fn template_replacements(
    scope: &SyntaxNode,
    assignment: &SyntaxNode,
    holder: &str,
) -> Option<Vec<SyntaxNode>> {
    let owner = holder.split('.').next().unwrap_or(holder);
    let is_overwrite = |target: &SyntaxNode| {
        let target = folded(target);
        target == holder || target == owner
    };
    let after = assignment.text_range().end();
    let until = scope
        .descendants()
        .filter(|stmt| {
            stmt.kind() == SyntaxKind::ASSIGN_STMT
                && stmt.text_range().start() >= after
                && stmt.parent() == assignment.parent()
        })
        .find(|stmt| active_children(stmt).next().is_some_and(|target| is_overwrite(&target)))
        .map_or(scope.text_range().end(), |stmt| stmt.text_range().end());
    let mut calls = Vec::new();
    for token in scope.descendants_with_tokens().filter_map(|element| element.into_token()) {
        let start = token.text_range().start();
        if start < after
            || start >= until
            || !token.kind().is_name_token()
            || token.text().fold_lower() != owner
            || is_member_name(&token)
        {
            continue;
        }
        let written = token
            .parent_ancestors()
            .find(|node| node.kind() == SyntaxKind::ASSIGN_STMT)
            .and_then(|stmt| active_children(&stmt).next())
            .is_some_and(|target| target.text_range().contains(start) && is_overwrite(&target));
        if written {
            continue;
        }
        let call = token
            .parent_ancestors()
            .find(|node| node.kind() == SyntaxKind::ARG_LIST)
            .and_then(|args| args.parent())
            .filter(|call| {
                is_str_replace(call)
                    && result_is_used(call)
                    && argument(call, 0).is_some_and(|arg| {
                        arg.text_range().contains(start) && folded(&arg) == holder
                    })
            })?;
        calls.push(call);
    }
    Some(calls)
}

/// A name after a dot is a member of something else, not the variable of the same name.
fn is_member_name(token: &SyntaxToken) -> bool {
    std::iter::successors(token.prev_token(), |prev| prev.prev_token())
        .find(|prev| !prev.kind().is_trivia())
        .is_some_and(|prev| prev.kind() == SyntaxKind::DOT)
}

/// `СтрЗаменить` returns the new text; called as a statement it changes nothing.
fn result_is_used(call: &SyntaxNode) -> bool {
    unwrap_up(call).parent().map(|parent| parent.kind()) != Some(SyntaxKind::CALL_STMT)
}

/// The whole text expression the literal belongs to: itself, or the constant concatenation it
/// is a piece of, with any wrapping parentheses.
fn enclosing_text(literal: &SyntaxNode) -> SyntaxNode {
    let mut current = unwrap_up(literal);
    while let Some(parent) = current.parent().filter(is_concatenation) {
        current = unwrap_up(&parent);
    }
    current
}

fn is_concatenation(node: &SyntaxNode) -> bool {
    node.kind() == SyntaxKind::BINARY_EXPR
        && node
            .children_with_tokens()
            .filter_map(|element| element.into_token())
            .any(|token| token.kind() == SyntaxKind::PLUS)
}

/// The outermost `EXPR` or parentheses wrapper whose only content is `node`.
fn unwrap_up(node: &SyntaxNode) -> SyntaxNode {
    let mut current = node.clone();
    while let Some(parent) = current
        .parent()
        .filter(|parent| matches!(parent.kind(), SyntaxKind::EXPR | SyntaxKind::PAREN_EXPR))
    {
        current = parent;
    }
    current
}

/// The node an `EXPR` or parentheses wrapper stands for.
fn unwrap_down(node: &SyntaxNode) -> SyntaxNode {
    let mut current = node.clone();
    while matches!(current.kind(), SyntaxKind::EXPR | SyntaxKind::PAREN_EXPR) {
        match active_children(&current).next() {
            Some(child) => current = child,
            None => break,
        }
    }
    current
}

/// The global `СтрЗаменить` / `StrReplace`, called by its bare name.
fn is_str_replace(call: &SyntaxNode) -> bool {
    call.kind() == SyntaxKind::CALL_EXPR
        && active_children(call).next().is_some_and(|callee| {
            let name = folded(&unwrap_down(&callee));
            name == "стрзаменить" || name == "strreplace"
        })
}

fn argument(call: &SyntaxNode, index: usize) -> Option<SyntaxNode> {
    let args = active_children(call).find(|node| node.kind() == SyntaxKind::ARG_LIST)?;
    active_children(&args).nth(index).map(|arg| unwrap_down(&arg))
}

/// The node's significant text, case-folded: `Шаблон` and `шаблон` name one variable.
fn folded(node: &SyntaxNode) -> String {
    significant_tokens(node).map(|token| token.text().to_string()).collect::<String>().fold_lower()
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{check_diagnostics_snapshot_for, check_snapshot_with_config_xml};
    use crate::DiagnosticCode;
    use expect_test::expect;
    #[test]
    fn test_no_metadata_no_diagnostics() {
        let code = r#"
Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ Т.Поле ИЗ Справочник.НесуществующийСправочник КАК Т";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::QueryToMissingMetadata,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_diagnostic_properties() {
        let code = r#"
Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ Т.Поле ИЗ Справочник.Валюты КАК Т";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::QueryToMissingMetadata,
            expect![[r#""#]],
        );
    }

    #[test]
    fn track3_existing_common_module_reference_with_config_xml_snapshot() {
        let config_xml = r#"
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Configuration uuid="00000000-0000-0000-0000-000000000000">
        <Properties>
            <Name>TestConfiguration</Name>
        </Properties>
        <ChildObjects>
            <CommonModule>ЗапросыМетаданных</CommonModule>
        </ChildObjects>
    </Configuration>
</MetaDataObject>
"#;
        let common_module = r#"
#Область ПрограммныйИнтерфейс
Процедура Тест() Экспорт
КонецПроцедуры
#КонецОбласти
"#;

        check_snapshot_with_config_xml(
            r#"
#Область ПрограммныйИнтерфейс
// Проверяет ссылку на существующий общий модуль в запросе.
Процедура Тест() Экспорт
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ Модуль.Ссылка КАК Ссылка ИЗ ОбщийМодуль.ЗапросыМетаданных КАК Модуль";
КонецПроцедуры
#КонецОбласти
"#,
            config_xml,
            &[("ЗапросыМетаданных", common_module)],
            expect![[r#"
                QueryToMissingMetadata @ 6:57..6:86
                  message: Источник запроса "ОбщийМодуль.ЗапросыМетаданных" не разрешается в таблицу метаданных конфигурации
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn track3_missing_common_module_reference_with_config_xml_snapshot() {
        let config_xml = r#"
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Configuration uuid="00000000-0000-0000-0000-000000000000">
        <Properties>
            <Name>TestConfiguration</Name>
        </Properties>
        <ChildObjects>
            <CommonModule>ЗапросыМетаданных</CommonModule>
        </ChildObjects>
    </Configuration>
</MetaDataObject>
"#;
        let common_module = r#"
#Область ПрограммныйИнтерфейс
Процедура Тест() Экспорт
КонецПроцедуры
#КонецОбласти
"#;

        check_snapshot_with_config_xml(
            r#"
#Область ПрограммныйИнтерфейс
// Проверяет ссылку на отсутствующий общий модуль в запросе.
Процедура Тест() Экспорт
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ Модуль.Ссылка КАК Ссылка ИЗ ОбщийМодуль.НесуществующийМодуль КАК Модуль";
КонецПроцедуры
#КонецОбласти
"#,
            config_xml,
            &[("ЗапросыМетаданных", common_module)],
            expect![[r#"
                QueryToMissingMetadata @ 6:57..6:89
                  message: Источник запроса "ОбщийМодуль.НесуществующийМодуль" не разрешается в таблицу метаданных конфигурации
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn track3_bilingual_common_module_references_with_config_xml_snapshot() {
        let config_xml = r#"
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Configuration uuid="00000000-0000-0000-0000-000000000000">
        <Properties>
            <Name>TestConfiguration</Name>
        </Properties>
        <ChildObjects>
            <CommonModule>ЗапросыМетаданных</CommonModule>
            <CommonModule>MetadataQueries</CommonModule>
        </ChildObjects>
    </Configuration>
</MetaDataObject>
"#;
        let common_module = r#"
#Область ПрограммныйИнтерфейс
Процедура Тест() Экспорт
КонецПроцедуры
#КонецОбласти
"#;

        check_snapshot_with_config_xml(
            r#"
#Область ПрограммныйИнтерфейс
// Проверяет русские и английские ссылки на общие модули.
Процедура Тест() Экспорт
    Запрос = Новый Запрос;
    Запрос.Текст =
        "ВЫБРАТЬ Русский.Ссылка КАК РусскаяСсылка
        |ИЗ ОбщийМодуль.ЗапросыМетаданных КАК Русский
        |
        |ОБЪЕДИНИТЬ ВСЕ
        |
        |SELECT English.Ref AS EnglishRef
        |FROM CommonModule.MetadataQueries AS English";
КонецПроцедуры
#КонецОбласти
"#,
            config_xml,
            &[("ЗапросыМетаданных", common_module), ("MetadataQueries", common_module)],
            expect![[r#"
                QueryToMissingMetadata @ 8:13..8:42
                  message: Источник запроса "ОбщийМодуль.ЗапросыМетаданных" не разрешается в таблицу метаданных конфигурации
                  severity: Blocker
                QueryToMissingMetadata @ 13:15..13:43
                  message: Источник запроса "CommonModule.MetadataQueries" не разрешается в таблицу метаданных конфигурации
                  severity: Blocker"#]],
        );
    }

    const DOCUMENT_CONFIG_XML: &str = r#"
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Configuration uuid="00000000-0000-0000-0000-000000000000">
        <Properties>
            <Name>TestConfiguration</Name>
        </Properties>
        <ChildObjects>
            <Document>РеализацияТоваров</Document>
        </ChildObjects>
    </Configuration>
</MetaDataObject>
"#;

    #[test]
    fn a_template_table_name_substituted_in_the_module_is_not_a_missing_table() {
        let diagnostics = crate::test_utils::check_with_config_xml(
            r#"
Процедура Тест(КлючЗначение) Экспорт
    Шаблон =
    "ВЫБРАТЬ
    |	Товары.Ссылка КАК Ссылка
    |ИЗ
    |	Документ.ИмяВидаДокумента.Товары КАК Товары";

    Блок = СтрЗаменить(Шаблон, "ИмяВидаДокумента", КлючЗначение.Ключ);
КонецПроцедуры
"#,
            DOCUMENT_CONFIG_XML,
            &[],
        );
        let found: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::QueryToMissingMetadata)
            .collect();
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn the_same_literal_without_the_substitution_is_still_reported() {
        let diagnostics = crate::test_utils::check_with_config_xml(
            r#"
Процедура Тест(КлючЗначение) Экспорт
    Шаблон =
    "ВЫБРАТЬ
    |	Товары.Ссылка КАК Ссылка
    |ИЗ
    |	Документ.ИмяВидаДокумента.Товары КАК Товары";
КонецПроцедуры
"#,
            DOCUMENT_CONFIG_XML,
            &[],
        );
        let found: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::QueryToMissingMetadata)
            .collect();
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn the_substitution_is_recognised_whatever_case_its_name_is_written_in() {
        let diagnostics = crate::test_utils::check_with_config_xml(
            r#"
Процедура Тест(КлючЗначение) Экспорт
    Шаблон =
    "ВЫБРАТЬ
    |	Товары.Ссылка КАК Ссылка
    |ИЗ
    |	Документ.ИмяВидаДокумента.Товары КАК Товары";

    Блок = стрзаменить(Шаблон, "ИмяВидаДокумента", КлючЗначение.Ключ);
КонецПроцедуры
"#,
            DOCUMENT_CONFIG_XML,
            &[],
        );
        let found: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::QueryToMissingMetadata)
            .collect();
        assert!(found.is_empty(), "{found:?}");
    }

    fn missing_tables(source: &str) -> Vec<crate::Diagnostic> {
        crate::test_utils::check_with_config_xml(source, DOCUMENT_CONFIG_XML, &[])
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::QueryToMissingMetadata)
            .collect()
    }

    #[test]
    fn a_replacement_of_another_template_leaves_a_separate_query_reported() {
        let found = missing_tables(
            r#"
Процедура Тест(КлючЗначение) Экспорт
    Шаблон = "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Документ.ИмяВидаДокумента.Товары КАК Т";
    Блок = СтрЗаменить(Шаблон, "ИмяВидаДокумента", КлючЗначение.Ключ);
    Запрос = Новый Запрос("ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Документ.ИмяВидаДокумента.Товары КАК Т");
КонецПроцедуры
"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn a_replacement_of_unrelated_text_does_not_hide_the_query() {
        let found = missing_tables(
            r#"
Процедура Тест() Экспорт
    Шаблон = "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Документ.ИмяВидаДокумента.Товары КАК Т";
    Иное = СтрЗаменить("abc", "ИмяВидаДокумента", "X");
КонецПроцедуры
"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn a_replacement_whose_result_is_dropped_does_not_complete_the_query() {
        let found = missing_tables(
            r#"
Процедура Тест(Имя) Экспорт
    ТекстЗапроса = "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Документ.ИмяВидаДокумента.Товары КАК Т";
    СтрЗаменить(ТекстЗапроса, "ИмяВидаДокумента", Имя);
КонецПроцедуры
"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn a_search_string_in_another_case_does_not_match_the_placeholder() {
        let found = missing_tables(
            r#"
Процедура Тест() Экспорт
    Шаблон = "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Документ.ИмяВидаДокумента.Товары КАК Т";
    Блок = СтрЗаменить(Шаблон, "имявидадокумента", "РеализацияТоваров");
КонецПроцедуры
"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn a_literal_passed_straight_to_the_replacement_is_a_template() {
        let found = missing_tables(
            r#"
Процедура Тест(Имя) Экспорт
    Текст = СтрЗаменить("ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Документ.ИмяВидаДокумента.Товары КАК Т", "ИмяВидаДокумента", Имя);
КонецПроцедуры
"#,
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_template_also_run_as_written_is_still_reported() {
        let found = missing_tables(
            r#"
Процедура Тест() Экспорт
    Шаблон = "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Документ.ИмяВидаДокумента.Товары КАК Т";
    Результат = СтрЗаменить(Шаблон, "ИмяВидаДокумента", "РеализацияТоваров");
    Запрос = Новый Запрос(Шаблон);
    Запрос.Выполнить();
КонецПроцедуры
"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn a_query_text_replaced_in_place_is_a_template() {
        let found = missing_tables(
            r#"
Процедура Тест(Имя) Экспорт
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Документ.ИмяВидаДокумента.Товары КАК Т";
    Запрос.Текст = СтрЗаменить(Запрос.Текст, "ИмяВидаДокумента", Имя);
    Запрос.Выполнить();
КонецПроцедуры
"#,
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_template_replaced_once_per_key_is_a_template() {
        let found = missing_tables(
            r#"
Процедура Тест(Виды) Экспорт
    Шаблон = "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Документ.ИмяВидаДокумента.Товары КАК Т";
    Тексты = Новый Массив;
    Для Каждого КлючЗначение Из Виды Цикл
        Тексты.Добавить(СтрЗаменить(Шаблон, "ИмяВидаДокумента", КлючЗначение.Ключ));
    КонецЦикла;
КонецПроцедуры
"#,
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_replacement_that_keeps_the_text_does_not_complete_the_template() {
        let found = missing_tables(
            r#"
Процедура Тест() Экспорт
    Текст = СтрЗаменить("ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Документ.ИмяВидаДокумента.Товары КАК Т", "ИмяВидаДокумента", "ИмяВидаДокумента");
КонецПроцедуры
"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn an_overwrite_in_a_branch_does_not_end_the_template() {
        let found = missing_tables(
            r#"
Процедура Тест(Флаг) Экспорт
    Шаблон = "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Документ.ИмяВидаДокумента.Товары КАК Т";
    Блок = СтрЗаменить(Шаблон, "ИмяВидаДокумента", "РеализацияТоваров");
    Если Флаг Тогда
        Шаблон = "";
    КонецЕсли;
    Запрос = Новый Запрос(Шаблон);
КонецПроцедуры
"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn an_overwrite_in_the_same_block_ends_the_template() {
        let found = missing_tables(
            r#"
Процедура Тест() Экспорт
    Шаблон = "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Документ.ИмяВидаДокумента.Товары КАК Т";
    Блок = СтрЗаменить(Шаблон, "ИмяВидаДокумента", "РеализацияТоваров");
    Шаблон = "";
    Запрос = Новый Запрос(Шаблон);
КонецПроцедуры
"#,
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_replacement_that_keeps_the_text_beside_one_that_changes_it_is_still_reported() {
        let found = missing_tables(
            r#"
Процедура Тест() Экспорт
    Шаблон = "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Документ.ИмяВидаДокумента.Товары КАК Т";
    Исправленный = СтрЗаменить(Шаблон, "ИмяВидаДокумента", "РеализацияТоваров");
    Неизмененный = СтрЗаменить(Шаблон, "ИмяВидаДокумента", "ИмяВидаДокумента");
    Запрос = Новый Запрос(Неизмененный);
КонецПроцедуры
"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn a_template_also_replaced_elsewhere_is_still_reported() {
        let found = missing_tables(
            r#"
Процедура Тест() Экспорт
    Шаблон = "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Документ.ИмяВидаДокумента.Товары КАК Т";
    Исправленный = СтрЗаменить(Шаблон, "ИмяВидаДокумента", "РеализацияТоваров");
    БезИзменений = СтрЗаменить(Шаблон, "НесуществующийФрагмент", "X");
    Запрос = Новый Запрос(БезИзменений);
КонецПроцедуры
"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
    }
}
