//! Implicit local variables of module-level code reachable at a cursor offset.
//!
//! Ownership comes from `InferOwnerResult::is_local_write`, preprocessor correlation
//! from `TextFlow::compilations`, and control-flow reachability from `BodyFlow` +
//! `dataflow::reaching_defs`.

use std::sync::Arc;

use bsl_types::builders::Builders;
use bsl_types::kind::{TypeId, TypeKind};
use cfg_types::IdConversion;
use dataflow::reaching_defs::{
    solve_executable_with_choices, DefSite, ExecutionChoices, ReachingDefs, ReachingDefsResult,
    RecoveredBody,
};
use hir_def::body::SourceMapAt;
use hir_def::conditional_tree::{ConditionalIdx, ConditionalKind, ConditionalTree};
use hir_def::hir::{ExprIdx, StmtIdx};
use hir_def::{
    Body, DefWithBodyId, Expr, ExprId, LocalRange, MethodOffset, ModuleId, Name, Stmt, StmtId,
};
use rustc_hash::FxHashMap;
use smol_str::SmolStr;
use stdx::case::fold_lower_per_char;
use syntax::{TextRange, TextSize};
use vfs::FileId;

use crate::body_flow::BodyFlow;
use crate::db::HirDatabase;
use crate::infer::{infer_owner, BareNameResolution, InferOwnerResult};

/// Whether an implicit-local assignment target should be offered as a local variable.
///
/// Reuses `InferOwnerResult::is_local_write` for proven locals (which excludes object/form
/// attributes, module `Перем` declarations, and visible global exports), and still admits
/// `Indeterminate` targets when the implicit receiver surface (e.g. `Form.xml`) is absent
/// so standalone form/object modules keep completing their own assignments.
pub fn is_implicit_local_write(routed: &InferOwnerResult, target: ExprId) -> bool {
    routed.is_local_write(target)
        || matches!(
            routed.assignment_target_resolution(target),
            Some(BareNameResolution::Indeterminate { .. })
        )
}

/// Implicit local variables of `DefWithBodyId::ModuleCode` visible at `offset`,
/// paired with their reaching inferred type (`None` when `Unknown`).
pub fn module_code_locals_at(
    db: &dyn HirDatabase,
    file_id: FileId,
    offset: TextSize,
) -> Vec<(Name, Option<TypeId>)> {
    let bodies = db.module_bodies_ref(ModuleId::new(file_id));
    let Some(code) = bodies.module_code_result() else {
        return Vec::new();
    };
    let Some(body_arc) = bodies.module_code_arc() else {
        return Vec::new();
    };
    let routed = infer_owner(db, file_id, DefWithBodyId::ModuleCode);
    let implicit_locals = routed.implicit_locals();
    if implicit_locals.is_empty() {
        return Vec::new();
    }

    let body = code.body();
    let source_map = code.source_map();

    // Map each local-owning implicit assignment statement to its own target name and RHS type.
    // Keying by statement (and later folding per-char via ReachingDefs) keeps distinct
    // identifiers that share a whole-string `fold_lower` separate.
    let mut target_types: FxHashMap<ExprId, TypeId> = FxHashMap::default();
    for info in implicit_locals.values() {
        for assignment in &info.assignments {
            if is_implicit_local_write(&routed, assignment.target) {
                target_types.insert(assignment.target, assignment.ty);
            }
        }
    }
    if target_types.is_empty() {
        return Vec::new();
    }

    let mut stmt_writes: FxHashMap<StmtId, (Name, TypeId)> = FxHashMap::default();
    for (stmt_id, stmt) in body.stmts_iter() {
        if let Stmt::Assign { target, .. } = stmt {
            let target_id = ExprId::from_idx(*target);
            if let Some(&ty) = target_types.get(&target_id) {
                if let Expr::Path(name) = body.expr_idx(*target) {
                    stmt_writes.insert(stmt_id, (name.clone(), ty));
                }
            }
        }
    }
    if stmt_writes.is_empty() {
        return Vec::new();
    }

    let text = db.file_text_ref(file_id);
    let conditionals = db.conditional_tree(file_id);
    let anchor = locate_anchor(body, source_map, text, &conditionals, offset);
    if matches!(anchor, Anchor::Empty) {
        return Vec::new();
    }

    let flow = BodyFlow::for_module_code(db, file_id, body_arc);
    let cfg = flow.cfg(db);
    let compilations =
        routed.text_flow().compilations(body, DefWithBodyId::ModuleCode, implicit_locals);
    let cursor_cond = enclosing_conditional(&conditionals, offset);

    // Canonical display spelling per folded name: earliest qualifying assignment in source order.
    let mut canonical_names: FxHashMap<SmolStr, (TextSize, Name)> = FxHashMap::default();
    for (&stmt_id, (name, _)) in &stmt_writes {
        let start = source_map.stmt_range(stmt_id).map_or(TextSize::from(u32::MAX), |r| r.start());
        let key = SmolStr::new(fold_lower_per_char(name.as_str()));
        canonical_names
            .entry(key)
            .and_modify(|(best_start, best_name)| {
                if start < *best_start {
                    *best_start = start;
                    *best_name = name.clone();
                }
            })
            .or_insert_with(|| (start, name.clone()));
    }

    let mut collected_types: FxHashMap<SmolStr, Vec<TypeId>> = FxHashMap::default();
    let unknown = db.unknown();

    for compilation in &compilations {
        if let Some(stmt_id) = anchor.stmt_id() {
            if compilation.excluded.contains(&stmt_id) {
                continue;
            }
        }
        if let Some(cond_idx) = cursor_cond {
            if !compilation_enters_conditional(&compilation.choices, &conditionals, cond_idx) {
                continue;
            }
        }

        let reaching: Option<Arc<ReachingDefsResult>> = if compilation.choices.is_empty() {
            flow.executable_reaching_defs(db)
        } else {
            solve_executable_with_choices(
                Arc::clone(&cfg),
                body_arc,
                flow.events(db),
                false,
                RecoveredBody::Solve,
                ExecutionChoices {
                    branches: Some(compilation.choices.clone()),
                    argument_may_write: &|_| false,
                },
                &mut |_| true,
            )
        };
        let Some(reaching) = reaching else { continue };
        let Some(defs) = defs_at_anchor(&reaching, &cfg, anchor) else { continue };

        for def in defs.iter() {
            let DefSite::Assignment(raw_stmt) = def.def_site else { continue };
            let stmt_id = StmtId::from_raw(raw_stmt);
            let Some((_, ty)) = stmt_writes.get(&stmt_id) else { continue };
            collected_types.entry(def.var_name.clone()).or_default().push(*ty);
        }
    }

    collected_types
        .into_iter()
        .filter_map(|(key, types)| {
            let (_, name) = canonical_names.get(&key)?;
            let ty = join_reaching_types(db, unknown, types);
            Some((name.clone(), ty))
        })
        .collect()
}

#[derive(Clone, Copy)]
enum Anchor {
    Empty,
    BeforeStmt(StmtId),
    AfterStmt(StmtId),
    Header(ExprId),
    Exit,
}

impl Anchor {
    fn stmt_id(self) -> Option<StmtId> {
        match self {
            Anchor::BeforeStmt(id) | Anchor::AfterStmt(id) => Some(id),
            Anchor::Empty | Anchor::Header(_) | Anchor::Exit => None,
        }
    }
}

fn defs_at_anchor(
    reaching: &ReachingDefsResult,
    cfg: &cfg::ControlFlowGraph,
    anchor: Anchor,
) -> Option<ReachingDefs> {
    match anchor {
        Anchor::Empty => None,
        Anchor::BeforeStmt(stmt_id) => reaching.defs_up_to_stmt(stmt_id),
        Anchor::AfterStmt(stmt_id) => reaching.defs_after_single_stmt(stmt_id),
        Anchor::Header(expr_id) => reaching.defs_at_header(expr_id),
        Anchor::Exit => reaching.defs_at_block(cfg.exit()).cloned(),
    }
}

fn locate_anchor(
    body: &Body,
    source_map: SourceMapAt<'_>,
    text: &str,
    conditionals: &ConditionalTree,
    offset: TextSize,
) -> Anchor {
    let ctx = AnchorCtx { body, source_map, text, conditionals };
    ctx.in_stmts(body.body_stmts_typed(), offset, Anchor::Empty, true)
}

struct AnchorCtx<'a> {
    body: &'a Body,
    source_map: SourceMapAt<'a>,
    text: &'a str,
    conditionals: &'a ConditionalTree,
}

impl<'a> AnchorCtx<'a> {
    fn in_stmts(
        &self,
        stmts: &[StmtIdx],
        offset: TextSize,
        entry_anchor: Anchor,
        at_root: bool,
    ) -> Anchor {
        let mut prev: Option<(StmtId, TextRange)> = None;

        for &stmt_idx in stmts {
            let stmt_id = StmtId::from_idx(stmt_idx);
            let Some(range) = self.source_map.stmt_range(stmt_id) else { continue };
            let recovered = is_recovered_expr_stmt(self.body, stmt_id);

            if offset < range.start() {
                return match prev {
                    Some((prev_id, prev_range)) => anchor_after_stmt(
                        self.body,
                        self.text,
                        prev_id,
                        prev_range,
                        offset,
                        (!recovered).then_some(stmt_id),
                    ),
                    None => entry_anchor,
                };
            }

            if offset <= range.end() {
                let before_stmt = prev.map_or(entry_anchor, |(prev_id, prev_range)| {
                    if is_compound_stmt(self.body.stmt(prev_id)) {
                        compound_entry_anchor(self.body, stmt_id).unwrap_or(entry_anchor)
                    } else {
                        anchor_after_stmt(self.body, self.text, prev_id, prev_range, offset, None)
                    }
                });
                // CFG omits recovered `Stmt::Expr` nodes (`cfg/src/builder.rs`), so
                // anchor directly to the state entering the recovered placeholder.
                if recovered {
                    return before_stmt;
                }
                return self.inside_stmt(stmt_id, offset, before_stmt);
            }

            if !recovered {
                prev = Some((stmt_id, range));
            }
        }

        match prev {
            None => entry_anchor,
            Some((prev_id, prev_range)) => {
                if let Stmt::Assign { value, .. } = self.body.stmt(prev_id) {
                    if assign_still_open_at(self.body, *value, self.text, prev_range, offset) {
                        return Anchor::BeforeStmt(prev_id);
                    }
                }
                if is_compound_stmt(self.body.stmt(prev_id)) {
                    // An unterminated compound block at the tail of the file owns trailing
                    // whitespace past its last parsed token; keep the cursor inside its last branch.
                    if !compound_has_closing_tail(self.body.stmt(prev_id), self.text, prev_range) {
                        return self.inside_stmt(prev_id, offset, entry_anchor);
                    }
                    if at_root {
                        return Anchor::Exit;
                    }
                    return entry_anchor;
                }
                if at_root {
                    Anchor::Exit
                } else {
                    Anchor::AfterStmt(prev_id)
                }
            }
        }
    }

    fn inside_stmt(&self, stmt_id: StmtId, offset: TextSize, entry_anchor: Anchor) -> Anchor {
        let header_hit = |expr_idx: ExprIdx| {
            let expr_id = ExprId::from_idx(expr_idx);
            self.source_map
                .expr_range(expr_id)
                .is_some_and(|r| r.start() <= offset && offset <= r.end())
                .then_some(Anchor::Header(expr_id))
        };

        match self.body.stmt(stmt_id) {
            Stmt::If(if_stmt) => {
                if let Some(hit) = header_hit(if_stmt.condition) {
                    return hit;
                }
                for (cond, _) in if_stmt.elsif_branches.iter() {
                    if let Some(hit) = header_hit(*cond) {
                        return hit;
                    }
                }
                if let Some(branch) = branch_containing_offset(
                    self.source_map,
                    std::iter::once(if_stmt.then_branch.as_ref())
                        .chain(if_stmt.elsif_branches.iter().map(|(_, b)| b.as_ref()))
                        .chain(if_stmt.else_branch.as_deref()),
                    offset,
                ) {
                    return self.in_stmts(branch, offset, entry_anchor, false);
                }
                entry_anchor
            }
            Stmt::PreprocIf(preproc) => {
                if let Some(cond_idx) = enclosing_conditional(self.conditionals, offset) {
                    let cond = self.conditionals.conditional(cond_idx);
                    if offset <= cond.directive_range.end() {
                        return entry_anchor;
                    }
                    let branch = match cond.kind {
                        ConditionalKind::If => Some(preproc.then_branch.as_ref()),
                        ConditionalKind::Else => preproc.else_branch.as_deref(),
                        ConditionalKind::ElsIf => preproc
                            .elsif_branches
                            .iter()
                            .find(|(_, dir, _)| {
                                dir.lift(MethodOffset::ZERO) == cond.directive_range
                            })
                            .map(|(_, _, b)| b.as_ref()),
                    };
                    if let Some(branch) = branch {
                        return self.in_stmts(branch, offset, entry_anchor, false);
                    }
                }
                if let Some(branch) = branch_containing_offset(
                    self.source_map,
                    std::iter::once(preproc.then_branch.as_ref())
                        .chain(preproc.elsif_branches.iter().map(|(_, _, b)| b.as_ref()))
                        .chain(preproc.else_branch.as_deref()),
                    offset,
                ) {
                    return self.in_stmts(branch, offset, entry_anchor, false);
                }
                entry_anchor
            }
            Stmt::While { condition, body: loop_body } => {
                if let Some(hit) = header_hit(*condition) {
                    return hit;
                }
                self.in_stmts(loop_body, offset, entry_anchor, false)
            }
            Stmt::For { from, to, body: loop_body, .. } => {
                if let Some(hit) = header_hit(*from).or_else(|| header_hit(*to)) {
                    return hit;
                }
                self.in_stmts(loop_body, offset, entry_anchor, false)
            }
            Stmt::ForEach { collection, body: loop_body, .. } => {
                if let Some(hit) = header_hit(*collection) {
                    return hit;
                }
                self.in_stmts(loop_body, offset, entry_anchor, false)
            }
            Stmt::Try { body: protected, except } => {
                if let Some(branch) = branch_containing_offset(
                    self.source_map,
                    [protected.as_ref(), except.as_ref()].into_iter(),
                    offset,
                ) {
                    return self.in_stmts(branch, offset, entry_anchor, false);
                }
                entry_anchor
            }
            _ => Anchor::BeforeStmt(stmt_id),
        }
    }
}

fn anchor_after_stmt(
    body: &Body,
    text: &str,
    prev_id: StmtId,
    prev_range: TextRange,
    offset: TextSize,
    next_stmt: Option<StmtId>,
) -> Anchor {
    if let Stmt::Assign { value, .. } = body.stmt(prev_id) {
        if assign_still_open_at(body, *value, text, prev_range, offset) {
            return Anchor::BeforeStmt(prev_id);
        }
    }
    if let Some(next_id) = next_stmt {
        if !is_compound_stmt(body.stmt(next_id)) {
            return Anchor::BeforeStmt(next_id);
        }
    }
    if is_compound_stmt(body.stmt(prev_id)) {
        next_stmt.map_or(Anchor::Exit, Anchor::BeforeStmt)
    } else {
        Anchor::AfterStmt(prev_id)
    }
}

fn branch_containing_offset<'a>(
    source_map: SourceMapAt<'_>,
    branches: impl Iterator<Item = &'a [StmtIdx]>,
    offset: TextSize,
) -> Option<&'a [StmtIdx]> {
    for branch in branches {
        let Some(&first) = branch.first() else { continue };
        let Some(&last) = branch.last() else { continue };
        let Some(first_range) = source_map.stmt_range(StmtId::from_idx(first)) else { continue };
        let Some(last_range) = source_map.stmt_range(StmtId::from_idx(last)) else { continue };
        if first_range.start() <= offset && offset <= last_range.end() {
            return Some(branch);
        }
    }
    None
}

fn compound_entry_anchor(body: &Body, stmt_id: StmtId) -> Option<Anchor> {
    match body.stmt(stmt_id) {
        Stmt::If(if_stmt) => Some(Anchor::Header(ExprId::from_idx(if_stmt.condition))),
        Stmt::While { condition, .. } => Some(Anchor::Header(ExprId::from_idx(*condition))),
        Stmt::For { from, .. } => Some(Anchor::Header(ExprId::from_idx(*from))),
        Stmt::ForEach { collection, .. } => Some(Anchor::Header(ExprId::from_idx(*collection))),
        _ => None,
    }
}

fn is_recovered_expr_stmt(body: &Body, stmt_id: StmtId) -> bool {
    matches!(body.stmt(stmt_id), Stmt::Expr(expr) if body.is_recovered(ExprId::from_idx(*expr)))
}

fn is_compound_stmt(stmt: &Stmt) -> bool {
    matches!(
        stmt,
        Stmt::If(_)
            | Stmt::PreprocIf(_)
            | Stmt::While { .. }
            | Stmt::For { .. }
            | Stmt::ForEach { .. }
            | Stmt::Try { .. }
    )
}

fn compound_has_closing_tail(stmt: &Stmt, text: &str, range: TextRange) -> bool {
    let slice = text.get(usize::from(range.start())..usize::from(range.end())).unwrap_or("");
    let tail = slice.trim_end_matches(|c: char| c.is_whitespace() || c == ';');
    let last_word =
        tail.rsplit(|c: char| !(c.is_alphanumeric() || c == '_' || c == '#')).next().unwrap_or("");
    let lower = fold_lower_per_char(last_word);
    match stmt {
        Stmt::If(_) => matches!(lower.as_str(), "конецесли" | "endif"),
        Stmt::PreprocIf(_) => matches!(lower.as_str(), "#конецесли" | "#endif"),
        Stmt::While { .. } | Stmt::For { .. } | Stmt::ForEach { .. } => {
            matches!(lower.as_str(), "конеццикла" | "enddo")
        }
        Stmt::Try { .. } => matches!(lower.as_str(), "конецпопытки" | "endtry"),
        _ => true,
    }
}

fn assign_still_open_at(
    body: &Body,
    value: ExprIdx,
    text: &str,
    stmt_range: TextRange,
    offset: TextSize,
) -> bool {
    let end: usize = stmt_range.end().into();
    let off: usize = offset.into();
    let Some(gap) = text.get(end..off) else { return false };
    if gap.contains(';') {
        return false;
    }
    if !gap.contains('\n') {
        return true;
    }
    let stmt_text = text.get(usize::from(stmt_range.start())..end).unwrap_or("");
    expr_ends_with_missing(body, value) || has_unclosed_delimiters(stmt_text)
}

fn expr_ends_with_missing(body: &Body, expr: ExprIdx) -> bool {
    match body.expr_idx(expr) {
        Expr::Missing => true,
        Expr::BinaryOp { rhs, .. } => expr_ends_with_missing(body, *rhs),
        Expr::UnaryOp { expr: inner, .. } => expr_ends_with_missing(body, *inner),
        Expr::Ternary { else_expr, .. } => expr_ends_with_missing(body, *else_expr),
        _ => false,
    }
}

fn has_unclosed_delimiters(snippet: &str) -> bool {
    let mut parens = 0i32;
    let mut brackets = 0i32;
    let mut in_string = false;
    for ch in snippet.chars() {
        if ch == '"' {
            in_string = !in_string;
            continue;
        }
        if in_string {
            continue;
        }
        match ch {
            '(' => parens += 1,
            ')' => parens -= 1,
            '[' => brackets += 1,
            ']' => brackets -= 1,
            _ => {}
        }
    }
    parens > 0 || brackets > 0
}

/// Innermost conditional clause enclosing `offset`: an `If` node's range covers
/// its `ElsIf`/`Else` siblings at the same depth, so the smallest containing range
/// selects the actual clause (mirroring `execution_env::enclosing_node`).
fn enclosing_conditional(tree: &ConditionalTree, offset: TextSize) -> Option<ConditionalIdx> {
    tree.conditionals()
        .filter(|(_, data)| data.range.contains(offset))
        .min_by_key(|(_, data)| data.range.len())
        .map(|(idx, _)| idx)
}

fn compilation_enters_conditional(
    choices: &FxHashMap<LocalRange, bool>,
    tree: &ConditionalTree,
    mut idx: ConditionalIdx,
) -> bool {
    if choices.is_empty() {
        return true;
    }
    loop {
        let data = tree.conditional(idx);
        let choice_of = |cond_range: Option<TextRange>| {
            cond_range.and_then(|r| choices.get(&LocalRange::of_detached_node(r)).copied())
        };
        match data.kind {
            ConditionalKind::If => {
                if choice_of(data.condition_range) == Some(false) {
                    return false;
                }
            }
            ConditionalKind::ElsIf | ConditionalKind::Else => {
                if data.kind == ConditionalKind::ElsIf
                    && choice_of(data.condition_range) == Some(false)
                {
                    return false;
                }
                if let Some(if_idx) = find_if_head(tree, idx) {
                    let if_data = tree.conditional(if_idx);
                    if choice_of(if_data.condition_range) == Some(true) {
                        return false;
                    }
                    for &sib in &if_data.siblings {
                        if sib == idx {
                            break;
                        }
                        if choice_of(tree.conditional(sib).condition_range) == Some(true) {
                            return false;
                        }
                    }
                }
            }
        }
        let Some(parent) = data.parent else { return true };
        idx = parent;
    }
}

fn find_if_head(tree: &ConditionalTree, clause: ConditionalIdx) -> Option<ConditionalIdx> {
    tree.conditionals()
        .find(|(_, data)| data.kind == ConditionalKind::If && data.siblings.contains(&clause))
        .map(|(idx, _)| idx)
}

fn join_reaching_types(
    db: &dyn HirDatabase,
    unknown: TypeId,
    types: Vec<TypeId>,
) -> Option<TypeId> {
    if types.is_empty() || types.contains(&unknown) {
        return None;
    }
    let ty = if types.len() == 1 { types[0] } else { db.union(types) };
    (!matches!(db.lookup_type(ty), TypeKind::Unknown)).then_some(ty)
}
