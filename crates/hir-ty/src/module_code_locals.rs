//! Implicit local variables of module-level code reachable at a cursor position.
//!
//! Ownership comes from `InferOwnerResult::is_local_write`, preprocessor correlation
//! from `TextFlow::compilations`, control-flow reachability from `BodyFlow` +
//! `dataflow::reaching_defs`, and syntactic clause/open-RHS facts from the caller's
//! [`ModuleCodeCursor`].

use std::sync::Arc;

use bsl_types::builders::Builders;
use bsl_types::kind::{TypeId, TypeKind};
use cfg::NodeIndex;
use cfg_types::IdConversion;
use dataflow::reaching_defs::{
    solve_executable_with_choices, DefSite, ExecutionChoices, ReachingDefs, ReachingDefsResult,
    RecoveredBody,
};
use hir_def::body::SourceMapAt;
use hir_def::conditional_tree::{ConditionalIdx, ConditionalKind, ConditionalTree};
use hir_def::hir::{ExprIdx, StmtIdx};
use hir_def::{Body, DefWithBodyId, Expr, ExprId, LocalRange, ModuleId, Name, Stmt, StmtId};
use rustc_hash::FxHashMap;
use smol_str::SmolStr;
use stdx::case::fold_lower_per_char;
use syntax::{TextRange, TextSize};
use vfs::FileId;

use crate::body_flow::BodyFlow;
use crate::db::HirDatabase;
use crate::infer::{infer_owner, BareNameResolution, InferOwnerResult};

/// Syntactic cursor context for module-level code completion, computed from the CST
/// by the IDE layer so `hir-ty` never re-scans source text or parses tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleCodeCursor {
    pub offset: TextSize,
    /// `TextRange` of the `ASSIGN_STMT` whose RHS is still open at `offset`, if any.
    pub open_assign_range: Option<TextRange>,
    /// Enclosing compound statements (outermost to innermost) and the clause containing `offset`.
    pub enclosing_clauses: Vec<(TextRange, ModuleCodeClause)>,
}

impl ModuleCodeCursor {
    fn clause_for(&self, stmt_range: TextRange) -> Option<ModuleCodeClause> {
        self.enclosing_clauses
            .iter()
            .find_map(|&(range, clause)| (range == stmt_range).then_some(clause))
    }
}

/// Clause of a compound statement containing the completion cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleCodeClause {
    Header,
    Then,
    ElsIf(usize),
    Else,
    TryBody,
    TryExcept,
    LoopBody,
    AfterEnd,
}

/// Whether an implicit-local assignment target should be offered as a local variable.
///
/// Reuses `InferOwnerResult::is_local_write` for proven locals (which excludes object/form
/// attributes, module `Перем` declarations, and visible global exports). Still admits
/// `Indeterminate` targets when the implicit receiver surface (e.g. `Catalog.xml`) is absent,
/// provided the target is not a visible global export in scope.
pub fn is_implicit_local_write(routed: &InferOwnerResult, target: ExprId) -> bool {
    routed.is_local_write(target)
        || (!routed.is_visible_export_write(target)
            && matches!(
                routed.assignment_target_resolution(target),
                Some(BareNameResolution::Indeterminate { .. })
            ))
}

/// Implicit local variables of `DefWithBodyId::ModuleCode` visible at `cursor`,
/// paired with their reaching inferred type (`None` when `Unknown`).
pub fn module_code_locals_at(
    db: &dyn HirDatabase,
    file_id: FileId,
    cursor: &ModuleCodeCursor,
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

    // Map each local-owning implicit assignment statement to its own target name, RHS type,
    // and source range. Keying by statement (and folding per-char via ReachingDefs) keeps
    // distinct identifiers that share a whole-string `fold_lower` separate.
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

    let mut stmt_writes: FxHashMap<StmtId, (Name, TypeId, TextRange)> = FxHashMap::default();
    for (stmt_id, stmt) in body.stmts_iter() {
        if let Stmt::Assign { target, .. } = stmt {
            let target_id = ExprId::from_idx(*target);
            if let Some(&ty) = target_types.get(&target_id) {
                if let Expr::Path(name) = body.expr_idx(*target) {
                    if let Some(range) = source_map.stmt_range(stmt_id) {
                        stmt_writes.insert(stmt_id, (name.clone(), ty, range));
                    }
                }
            }
        }
    }
    if stmt_writes.is_empty() {
        return Vec::new();
    }

    let flow = BodyFlow::for_module_code(db, file_id, body_arc);
    let cfg = flow.cfg(db);
    let anchor = locate_anchor(body, source_map, &cfg, cursor);
    if matches!(anchor, Anchor::Empty) {
        return Vec::new();
    }

    let conditionals = db.conditional_tree(file_id);
    let compilations =
        routed.text_flow().compilations(body, DefWithBodyId::ModuleCode, implicit_locals);
    let cursor_cond = enclosing_conditional(&conditionals, cursor);

    // Canonical display spelling per folded name: earliest qualifying assignment in source order.
    let mut canonical_names: FxHashMap<SmolStr, (TextSize, Name)> = FxHashMap::default();
    for (name, _, range) in stmt_writes.values() {
        let start = range.start();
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
        let Some(defs) = defs_at_anchor(&reaching, anchor) else { continue };

        for def in defs.iter() {
            let DefSite::Assignment(raw_stmt) = def.def_site else { continue };
            let stmt_id = StmtId::from_raw(raw_stmt);
            let Some((_, ty, stmt_range)) = stmt_writes.get(&stmt_id) else { continue };
            if !assign_completed_before_cursor(stmt_id, *stmt_range, anchor, cursor) {
                continue;
            }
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

/// Filters out assignments that only reach the cursor via a CFG back-edge
/// (loops, `Продолжить`, backward `Перейти`) or are still open at the cursor.
fn assign_completed_before_cursor(
    stmt_id: StmtId,
    stmt_range: TextRange,
    anchor: Anchor,
    cursor: &ModuleCodeCursor,
) -> bool {
    stmt_range.end() <= cursor.offset
        && cursor.open_assign_range != Some(stmt_range)
        && !matches!(anchor, Anchor::BeforeStmt(id) if id == stmt_id)
}

#[derive(Clone, Copy)]
enum Anchor {
    Empty,
    BeforeStmt(StmtId),
    AfterStmt(StmtId),
    Header(ExprId),
    Block(NodeIndex),
}

impl Anchor {
    fn stmt_id(self) -> Option<StmtId> {
        match self {
            Anchor::BeforeStmt(id) | Anchor::AfterStmt(id) => Some(id),
            Anchor::Empty | Anchor::Header(_) | Anchor::Block(_) => None,
        }
    }
}

fn defs_at_anchor(reaching: &ReachingDefsResult, anchor: Anchor) -> Option<ReachingDefs> {
    match anchor {
        Anchor::Empty => None,
        Anchor::BeforeStmt(stmt_id) => reaching.defs_up_to_stmt(stmt_id),
        Anchor::AfterStmt(stmt_id) => reaching.defs_after_single_stmt(stmt_id),
        Anchor::Header(expr_id) => reaching.defs_at_header(expr_id),
        Anchor::Block(block) => reaching.defs_at_block(block).cloned(),
    }
}

fn locate_anchor(
    body: &Body,
    source_map: SourceMapAt<'_>,
    cfg: &cfg::ControlFlowGraph,
    cursor: &ModuleCodeCursor,
) -> Anchor {
    let ctx = AnchorCtx { body, source_map, cfg, cursor };
    ctx.in_stmts(body.body_stmts_typed(), Anchor::Empty)
}

struct AnchorCtx<'a> {
    body: &'a Body,
    source_map: SourceMapAt<'a>,
    cfg: &'a cfg::ControlFlowGraph,
    cursor: &'a ModuleCodeCursor,
}

impl<'a> AnchorCtx<'a> {
    fn in_stmts(&self, stmts: &[StmtIdx], entry_anchor: Anchor) -> Anchor {
        let offset = self.cursor.offset;
        let mut prev: Option<(StmtId, TextRange)> = None;

        for &stmt_idx in stmts {
            let stmt_id = StmtId::from_idx(stmt_idx);
            let Some(range) = self.source_map.stmt_range(stmt_id) else { continue };
            let recovered = is_recovered_expr_stmt(self.body, stmt_id);

            if offset < range.start() {
                return match prev {
                    Some((prev_id, prev_range)) => {
                        self.anchor_after_stmt(prev_id, prev_range, entry_anchor)
                    }
                    None => entry_anchor,
                };
            }

            if offset <= range.end() {
                let before_stmt = match prev {
                    Some((prev_id, prev_range)) => {
                        self.anchor_after_stmt(prev_id, prev_range, entry_anchor)
                    }
                    None => entry_anchor,
                };
                // CFG omits recovered `Stmt::Expr` nodes (`cfg/src/builder.rs`), so
                // anchor directly to the state entering the recovered placeholder.
                if recovered {
                    return before_stmt;
                }
                return self.inside_stmt(stmt_id, range, before_stmt);
            }

            if !recovered {
                prev = Some((stmt_id, range));
            }
        }

        match prev {
            None => entry_anchor,
            Some((prev_id, prev_range)) => {
                if is_compound_stmt(self.body.stmt(prev_id))
                    && self
                        .cursor
                        .clause_for(prev_range)
                        .is_some_and(|clause| clause != ModuleCodeClause::AfterEnd)
                {
                    return self.inside_stmt(prev_id, prev_range, entry_anchor);
                }
                self.anchor_after_stmt(prev_id, prev_range, entry_anchor)
            }
        }
    }

    fn anchor_after_stmt(
        &self,
        prev_id: StmtId,
        prev_range: TextRange,
        entry_anchor: Anchor,
    ) -> Anchor {
        if self.cursor.open_assign_range == Some(prev_range) {
            return Anchor::BeforeStmt(prev_id);
        }
        if is_non_fallthrough_stmt(self.body.stmt(prev_id)) {
            return Anchor::Empty;
        }
        if is_compound_stmt(self.body.stmt(prev_id)) {
            return self.cfg.stmt_continuation(prev_id).map_or(entry_anchor, Anchor::Block);
        }
        Anchor::AfterStmt(prev_id)
    }

    fn inside_stmt(&self, stmt_id: StmtId, range: TextRange, entry_anchor: Anchor) -> Anchor {
        let offset = self.cursor.offset;
        let clause = self.cursor.clause_for(range);
        if clause == Some(ModuleCodeClause::AfterEnd) {
            return self.cfg.stmt_continuation(stmt_id).map_or(entry_anchor, Anchor::Block);
        }

        let stmt_entry = self.cfg.stmt_entry(stmt_id).map_or(entry_anchor, Anchor::Block);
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
                match clause {
                    Some(ModuleCodeClause::Then) => self.in_stmts(&if_stmt.then_branch, stmt_entry),
                    Some(ModuleCodeClause::ElsIf(idx)) => if_stmt
                        .elsif_branches
                        .get(idx)
                        .map_or(stmt_entry, |(_, branch)| self.in_stmts(branch, stmt_entry)),
                    Some(ModuleCodeClause::Else) => if_stmt
                        .else_branch
                        .as_deref()
                        .map_or(stmt_entry, |branch| self.in_stmts(branch, stmt_entry)),
                    _ => stmt_entry,
                }
            }
            Stmt::PreprocIf(preproc) => match clause {
                Some(ModuleCodeClause::Then) => self.in_stmts(&preproc.then_branch, stmt_entry),
                Some(ModuleCodeClause::ElsIf(idx)) => preproc
                    .elsif_branches
                    .get(idx)
                    .map_or(stmt_entry, |(_, _, branch)| self.in_stmts(branch, stmt_entry)),
                Some(ModuleCodeClause::Else) => preproc
                    .else_branch
                    .as_deref()
                    .map_or(stmt_entry, |branch| self.in_stmts(branch, stmt_entry)),
                _ => stmt_entry,
            },
            Stmt::While { condition, body: loop_body } => {
                if let Some(hit) = header_hit(*condition) {
                    return hit;
                }
                match clause {
                    Some(ModuleCodeClause::LoopBody) => self.in_stmts(loop_body, stmt_entry),
                    _ => stmt_entry,
                }
            }
            Stmt::For { from, to, body: loop_body, .. } => {
                if let Some(hit) = header_hit(*from).or_else(|| header_hit(*to)) {
                    return hit;
                }
                match clause {
                    Some(ModuleCodeClause::LoopBody) => self.in_stmts(loop_body, stmt_entry),
                    _ => stmt_entry,
                }
            }
            Stmt::ForEach { collection, body: loop_body, .. } => {
                if let Some(hit) = header_hit(*collection) {
                    return hit;
                }
                match clause {
                    Some(ModuleCodeClause::LoopBody) => self.in_stmts(loop_body, stmt_entry),
                    _ => stmt_entry,
                }
            }
            Stmt::Try { body: protected, except } => match clause {
                Some(ModuleCodeClause::TryBody) => self.in_stmts(protected, stmt_entry),
                Some(ModuleCodeClause::TryExcept) => {
                    let except_entry =
                        self.cfg.try_except_block(stmt_id).map_or(stmt_entry, Anchor::Block);
                    self.in_stmts(except, except_entry)
                }
                _ => stmt_entry,
            },
            Stmt::Assign { .. }
                if offset == range.end() && self.cursor.open_assign_range != Some(range) =>
            {
                Anchor::AfterStmt(stmt_id)
            }
            _ => Anchor::BeforeStmt(stmt_id),
        }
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

fn is_non_fallthrough_stmt(stmt: &Stmt) -> bool {
    matches!(
        stmt,
        Stmt::Return { .. } | Stmt::Raise { .. } | Stmt::Break | Stmt::Continue | Stmt::Goto(_)
    )
}

/// Innermost conditional clause enclosing `cursor`: an `If` node's range covers
/// its `ElsIf`/`Else` siblings at the same depth, so the smallest containing range
/// selects the actual clause (mirroring `execution_env::enclosing_node`).
fn enclosing_conditional(
    tree: &ConditionalTree,
    cursor: &ModuleCodeCursor,
) -> Option<ConditionalIdx> {
    if let Some(idx) = tree
        .conditionals()
        .filter(|(_, data)| data.range.contains(cursor.offset))
        .min_by_key(|(_, data)| data.range.len())
        .map(|(idx, _)| idx)
    {
        let chain_if = tree.main_if_branch(idx).unwrap_or(idx);
        let chain_range = tree.conditional(chain_if).range;
        if cursor.clause_for(chain_range) != Some(ModuleCodeClause::AfterEnd) {
            return Some(idx);
        }
    }
    // Unterminated `#Если` at EOF: trailing whitespace sits past `data.range.end()`,
    // so resolve the innermost enclosing preprocessor clause from `cursor.enclosing_clauses`.
    cursor.enclosing_clauses.iter().rev().find_map(|&(range, clause)| {
        let (if_idx, if_data) =
            tree.conditionals().find(|(_, d)| d.kind == ConditionalKind::If && d.range == range)?;
        match clause {
            ModuleCodeClause::Then => Some(if_idx),
            ModuleCodeClause::ElsIf(i) => if_data
                .siblings
                .iter()
                .copied()
                .filter(|&sib| tree.conditional(sib).kind == ConditionalKind::ElsIf)
                .nth(i),
            ModuleCodeClause::Else => if_data
                .siblings
                .iter()
                .copied()
                .find(|&sib| tree.conditional(sib).kind == ConditionalKind::Else),
            _ => None,
        }
    })
}

fn compilation_enters_conditional(
    choices: &FxHashMap<LocalRange, bool>,
    tree: &ConditionalTree,
    mut idx: ConditionalIdx,
) -> bool {
    if choices.is_empty() {
        return true;
    }
    let choice_of = |cond_range: Option<TextRange>| {
        cond_range.and_then(|r| choices.get(&LocalRange::of_detached_node(r)).copied())
    };
    loop {
        let data = tree.conditional(idx);
        let chain_if = tree.main_if_branch(idx).unwrap_or(idx);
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
                let if_data = tree.conditional(chain_if);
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
        // Alternative clauses point `parent` to their chain head `If`; step out of the
        // entire chain via the head's parent to reach any outer enclosing directive.
        let Some(outer) = tree.parent(chain_if) else { return true };
        idx = outer;
    }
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
