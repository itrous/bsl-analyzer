//! Implicit local variables of module-level code reachable at a cursor offset.
//!
//! Module-level statements execute once from top to bottom, so an assignment
//! establishes a local variable at `offset` only when it declares an actual local
//! (not an implicit receiver attribute or global export), finishes strictly before
//! `offset`, lies on a feasible control-flow path, and compiles in an environment
//! compatible with `offset`.

use bsl_types::builders::Builders;
use bsl_types::kind::{TypeId, TypeKind};
use cfg_types::IdConversion;
use hir_def::body::SourceMapAt;
use hir_def::hir::{ExprIdx, PreprocIfStmt, StmtIdx};
use hir_def::{Body, DefWithBodyId, Expr, ExprId, IfStmt, ModuleId, Name, Stmt, StmtId};
use rustc_hash::FxHashMap;
use syntax::{NodeOrToken, SyntaxKind, SyntaxNode, TextRange, TextSize};
use vfs::FileId;

use crate::db::HirDatabase;
use crate::infer::{
    infer_owner, owner_possible_env_modes, BareNameOrigin, BareNameResolution, CompileEnvScope,
    InferOwnerResult, PreprocBranchCursor, PreprocBranchState,
};

/// Whether an assignment target in `routed.implicit_locals()` actually declares a
/// local variable rather than writing to an implicit receiver member or global.
pub fn assignment_declares_implicit_local(routed: &InferOwnerResult, target: ExprId) -> bool {
    matches!(
        routed.assignment_target_resolution(target),
        Some(
            BareNameResolution::Resolved {
                origin: BareNameOrigin::FlowLocal | BareNameOrigin::Builtin,
                ..
            } | BareNameResolution::Absent
                | BareNameResolution::Indeterminate { .. }
        )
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
    let routed = infer_owner(db, file_id, DefWithBodyId::ModuleCode);
    let implicit_locals = routed.implicit_locals();
    if implicit_locals.is_empty() {
        return Vec::new();
    }

    let mut writes: FxHashMap<ExprId, (&str, &Name, TypeId)> = FxHashMap::default();
    for (lower, info) in implicit_locals {
        for assignment in &info.assignments {
            if assignment_declares_implicit_local(&routed, assignment.target) {
                writes.insert(assignment.target, (lower.as_str(), &info.name, assignment.ty));
            }
        }
    }
    if writes.is_empty() {
        return Vec::new();
    }

    let body = code.body();
    let source_map = code.source_map();
    let parse = db.parse_ref(file_id);
    let root = parse.syntax_node();

    let initial_state = initial_module_code_state(db, file_id);
    let cursor_state =
        find_cursor_state(body, source_map, &root, body.body_stmts_typed(), initial_state, offset);
    if cursor_state.in_dead_branch || cursor_state.in_dead_mode {
        return Vec::new();
    }

    let walker = ModuleCodeWalker {
        db,
        body,
        source_map,
        root: &root,
        writes: &writes,
        cursor_scope: scope_of(cursor_state),
        unknown: db.unknown(),
    };
    let mut env = LocalEnv::default();
    walker.walk_stmts(body.body_stmts_typed(), initial_state, Some(offset), &mut env);

    env.into_values()
        .map(|(name, ty)| {
            let known = (!matches!(db.lookup_type(ty), TypeKind::Unknown)).then_some(ty);
            (name.clone(), known)
        })
        .collect()
}

type LocalEnv<'a> = FxHashMap<&'a str, (&'a Name, TypeId)>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    Continue,
    Stopped,
    Exited,
}

struct ModuleCodeWalker<'a> {
    db: &'a dyn HirDatabase,
    body: &'a Body,
    source_map: SourceMapAt<'a>,
    root: &'a SyntaxNode,
    writes: &'a FxHashMap<ExprId, (&'a str, &'a Name, TypeId)>,
    cursor_scope: CompileEnvScope,
    unknown: TypeId,
}

impl<'a> ModuleCodeWalker<'a> {
    fn walk_stmts(
        &self,
        stmts: &[StmtIdx],
        state: PreprocBranchState,
        limit: Option<TextSize>,
        env: &mut LocalEnv<'a>,
    ) -> Flow {
        for &stmt_idx in stmts {
            let flow = self.walk_stmt(stmt_idx, state, limit, env);
            if flow != Flow::Continue {
                return flow;
            }
        }
        Flow::Continue
    }

    fn walk_stmt(
        &self,
        stmt_idx: StmtIdx,
        state: PreprocBranchState,
        limit: Option<TextSize>,
        env: &mut LocalEnv<'a>,
    ) -> Flow {
        let stmt_id = StmtId::from_idx(stmt_idx);
        let stmt_range = self.source_map.stmt_range(stmt_id);
        if let (Some(offset), Some(range)) = (limit, stmt_range) {
            if range.start() >= offset {
                return Flow::Stopped;
            }
        }

        match self.body.stmt_idx(stmt_idx) {
            Stmt::Assign { target, value } => {
                if let (Some(offset), Some(range)) = (limit, stmt_range) {
                    if !self.assign_completed_before(range, *value, offset) {
                        return Flow::Stopped;
                    }
                }
                if !state.in_dead_branch && !state.in_dead_mode {
                    let target_id = ExprId::from_idx(*target);
                    if let Some(&(key, name, ty)) = self.writes.get(&target_id) {
                        env.insert(key, (name, ty));
                    }
                }
                Flow::Continue
            }
            Stmt::PreprocIf(preproc) => self.walk_preproc_if(preproc, state, limit, env),
            Stmt::If(if_stmt) => self.walk_if(if_stmt, stmt_range, state, limit, env),
            Stmt::Try { body: protected, except } => {
                self.walk_try(protected, except, stmt_range, state, limit, env)
            }
            Stmt::While { body: loop_body, .. } => {
                self.walk_loop(loop_body, stmt_range, SyntaxKind::WHILE_STMT, state, limit, env)
            }
            Stmt::For { body: loop_body, .. } => {
                self.walk_loop(loop_body, stmt_range, SyntaxKind::FOR_STMT, state, limit, env)
            }
            Stmt::ForEach { body: loop_body, .. } => {
                self.walk_loop(loop_body, stmt_range, SyntaxKind::FOR_EACH_STMT, state, limit, env)
            }
            Stmt::Return { .. } | Stmt::Raise { .. } => {
                if let (Some(offset), Some(range)) = (limit, stmt_range) {
                    if offset < range.end() {
                        return Flow::Stopped;
                    }
                }
                Flow::Exited
            }
            _ => {
                if let (Some(offset), Some(range)) = (limit, stmt_range) {
                    if offset < range.end() {
                        return Flow::Stopped;
                    }
                }
                Flow::Continue
            }
        }
    }

    fn assign_completed_before(
        &self,
        stmt_range: TextRange,
        value: ExprIdx,
        offset: TextSize,
    ) -> bool {
        if offset < stmt_range.end() {
            return false;
        }
        let value_range = self.source_map.expr_range(ExprId::from_idx(value));
        if offset == stmt_range.end() {
            return value_range.is_some_and(|vr| vr.end() < offset);
        }
        // `А = 1 + $0` ends `ASSIGN_STMT` right after `+` while trailing whitespace sits
        // outside the node; an incomplete RHS without a semicolon is still being typed.
        if expr_ends_with_missing(self.body, value) {
            let has_semicolon =
                syntax_node_at_range(self.root, stmt_range, SyntaxKind::ASSIGN_STMT)
                    .is_some_and(|node| has_direct_token(&node, SyntaxKind::SEMICOLON));
            if !has_semicolon {
                return false;
            }
        }
        true
    }

    fn walk_preproc_if(
        &self,
        preproc: &PreprocIfStmt,
        state: PreprocBranchState,
        limit: Option<TextSize>,
        env: &mut LocalEnv<'a>,
    ) -> Flow {
        let full_range = preproc.full_range.lift(hir_def::MethodOffset::ZERO);
        let mut cursor = PreprocBranchCursor::new(
            state.definite,
            state.possible,
            state.server_true,
            state.server_false,
            state.in_dead_branch,
            state.in_dead_mode,
        );

        let then_state = cursor.enter_in_mode(Some(&preproc.condition), None);
        let mut elsif_states = Vec::with_capacity(preproc.elsif_branches.len());
        for idx in 0..preproc.elsif_branches.len() {
            elsif_states.push(cursor.enter_in_mode(preproc.elsif_conditions.get(idx), None));
        }
        let else_state = cursor.enter_else();

        if let Some(offset) = limit {
            if !compound_completed_before(
                self.root,
                full_range,
                SyntaxKind::PRE_IF_DIR,
                SyntaxKind::PRE_END_IF,
                offset,
            ) {
                match locate_preproc_branch(self.root, preproc, full_range, offset) {
                    BranchAtCursor::Header => return Flow::Stopped,
                    BranchAtCursor::Then => {
                        if !then_state.in_dead_branch && !then_state.in_dead_mode {
                            self.walk_stmts(&preproc.then_branch, then_state, limit, env);
                        }
                        return Flow::Stopped;
                    }
                    BranchAtCursor::ElsIf(idx) => {
                        let branch_state = elsif_states[idx];
                        if !branch_state.in_dead_branch && !branch_state.in_dead_mode {
                            self.walk_stmts(
                                &preproc.elsif_branches[idx].2,
                                branch_state,
                                limit,
                                env,
                            );
                        }
                        return Flow::Stopped;
                    }
                    BranchAtCursor::Else => {
                        if let Some(else_branch) = &preproc.else_branch {
                            if !else_state.in_dead_branch && !else_state.in_dead_mode {
                                self.walk_stmts(else_branch, else_state, limit, env);
                            }
                        }
                        return Flow::Stopped;
                    }
                }
            }
        }

        let mut branches: Vec<LocalEnv<'a>> = Vec::new();
        let mut consider = |stmts: &[StmtIdx], branch_state: PreprocBranchState| {
            if branch_state.in_dead_branch || branch_state.in_dead_mode {
                return;
            }
            if !scope_of(branch_state).may_overlap(self.cursor_scope) {
                return;
            }
            let mut branch_env = env.clone();
            if self.walk_stmts(stmts, branch_state, None, &mut branch_env) != Flow::Exited {
                branches.push(branch_env);
            }
        };

        consider(&preproc.then_branch, then_state);
        for (idx, (_, _, stmts)) in preproc.elsif_branches.iter().enumerate() {
            consider(stmts, elsif_states[idx]);
        }
        if let Some(else_branch) = &preproc.else_branch {
            consider(else_branch, else_state);
        } else if !else_state.in_dead_branch
            && !else_state.in_dead_mode
            && scope_of(else_state).may_overlap(self.cursor_scope)
        {
            branches.push(env.clone());
        }

        if !branches.is_empty() {
            *env = self.join_envs(branches);
        }
        Flow::Continue
    }

    fn walk_if(
        &self,
        if_stmt: &IfStmt,
        stmt_range: Option<TextRange>,
        state: PreprocBranchState,
        limit: Option<TextSize>,
        env: &mut LocalEnv<'a>,
    ) -> Flow {
        if let (Some(offset), Some(range)) = (limit, stmt_range) {
            if !compound_completed_before(
                self.root,
                range,
                SyntaxKind::IF_STMT,
                SyntaxKind::KW_END_IF,
                offset,
            ) {
                match locate_if_branch(self.root, range, offset) {
                    BranchAtCursor::Header => return Flow::Stopped,
                    BranchAtCursor::Then => {
                        self.walk_stmts(&if_stmt.then_branch, state, limit, env);
                        return Flow::Stopped;
                    }
                    BranchAtCursor::ElsIf(idx) => {
                        if let Some((_, branch)) = if_stmt.elsif_branches.get(idx) {
                            self.walk_stmts(branch, state, limit, env);
                        }
                        return Flow::Stopped;
                    }
                    BranchAtCursor::Else => {
                        if let Some(else_branch) = &if_stmt.else_branch {
                            self.walk_stmts(else_branch, state, limit, env);
                        }
                        return Flow::Stopped;
                    }
                }
            }
        }

        let mut branches = Vec::new();
        let mut run_branch = |stmts: &[StmtIdx]| {
            let mut branch_env = env.clone();
            if self.walk_stmts(stmts, state, None, &mut branch_env) != Flow::Exited {
                branches.push(branch_env);
            }
        };

        run_branch(&if_stmt.then_branch);
        for (_, branch) in if_stmt.elsif_branches.iter() {
            run_branch(branch);
        }
        if let Some(else_branch) = &if_stmt.else_branch {
            run_branch(else_branch);
        } else {
            branches.push(env.clone());
        }

        if branches.is_empty() {
            return Flow::Exited;
        }
        *env = self.join_envs(branches);
        Flow::Continue
    }

    fn walk_try(
        &self,
        protected: &[StmtIdx],
        except: &[StmtIdx],
        stmt_range: Option<TextRange>,
        state: PreprocBranchState,
        limit: Option<TextSize>,
        env: &mut LocalEnv<'a>,
    ) -> Flow {
        if let (Some(offset), Some(range)) = (limit, stmt_range) {
            if !compound_completed_before(
                self.root,
                range,
                SyntaxKind::TRY_STMT,
                SyntaxKind::KW_END_TRY,
                offset,
            ) {
                let in_except = syntax_node_at_range(self.root, range, SyntaxKind::TRY_STMT)
                    .and_then(|node| direct_token_range(&node, SyntaxKind::KW_EXCEPT))
                    .is_some_and(|kw| offset >= kw.end());
                if in_except {
                    let mut after_try = env.clone();
                    self.walk_stmts(protected, state, None, &mut after_try);
                    *env = self.join_envs(vec![std::mem::take(env), after_try]);
                    self.walk_stmts(except, state, limit, env);
                } else {
                    self.walk_stmts(protected, state, limit, env);
                }
                return Flow::Stopped;
            }
        }

        let before = env.clone();
        let mut after_try = env.clone();
        let try_flow = self.walk_stmts(protected, state, None, &mut after_try);

        let mut after_except = self.join_envs(vec![before, after_try.clone()]);
        let except_flow = self.walk_stmts(except, state, None, &mut after_except);

        let mut exits = Vec::new();
        if try_flow != Flow::Exited {
            exits.push(after_try);
        }
        if except_flow != Flow::Exited {
            exits.push(after_except);
        }
        if exits.is_empty() {
            return Flow::Exited;
        }
        *env = self.join_envs(exits);
        Flow::Continue
    }

    fn walk_loop(
        &self,
        loop_body: &[StmtIdx],
        stmt_range: Option<TextRange>,
        kind: SyntaxKind,
        state: PreprocBranchState,
        limit: Option<TextSize>,
        env: &mut LocalEnv<'a>,
    ) -> Flow {
        if let (Some(offset), Some(range)) = (limit, stmt_range) {
            if !compound_completed_before(self.root, range, kind, SyntaxKind::KW_END_DO, offset) {
                let in_body = syntax_node_at_range(self.root, range, kind)
                    .and_then(|node| direct_token_range(&node, SyntaxKind::KW_DO))
                    .is_some_and(|kw| offset >= kw.end());
                if in_body {
                    self.walk_stmts(loop_body, state, limit, env);
                }
                return Flow::Stopped;
            }
        }

        let mut after_body = env.clone();
        self.walk_stmts(loop_body, state, None, &mut after_body);
        *env = self.join_envs(vec![std::mem::take(env), after_body]);
        Flow::Continue
    }

    fn join_envs(&self, branches: Vec<LocalEnv<'a>>) -> LocalEnv<'a> {
        let mut iter = branches.into_iter();
        let Some(mut merged) = iter.next() else {
            return LocalEnv::default();
        };
        for branch in iter {
            for (key, (name, ty)) in branch {
                merged
                    .entry(key)
                    .and_modify(|(_, existing)| *existing = self.join_types(*existing, ty))
                    .or_insert((name, ty));
            }
        }
        merged
    }

    fn join_types(&self, left: TypeId, right: TypeId) -> TypeId {
        if left == right {
            return left;
        }
        if left == self.unknown || right == self.unknown {
            return self.unknown;
        }
        let mut members = Vec::new();
        push_union_members(self.db, left, &mut members);
        push_union_members(self.db, right, &mut members);
        if members.len() == 1 {
            members[0]
        } else {
            self.db.union(members)
        }
    }
}

fn push_union_members(db: &dyn HirDatabase, ty: TypeId, out: &mut Vec<TypeId>) {
    match db.lookup_type(ty) {
        TypeKind::Union(parts) => {
            for &part in parts.iter() {
                if !out.contains(&part) {
                    out.push(part);
                }
            }
        }
        _ => {
            if !out.contains(&ty) {
                out.push(ty);
            }
        }
    }
}

fn initial_module_code_state(db: &dyn HirDatabase, file_id: FileId) -> PreprocBranchState {
    let (possible_env, initial_st, initial_sf) =
        owner_possible_env_modes(db, file_id, DefWithBodyId::ModuleCode);
    let opts = db.env_options_for_file(file_id);
    let metadata = db.module_metadata(ModuleId::new(file_id));
    let body_env = db.file_compilation_context(file_id).map_or_else(
        || hir_def::execution_env::module_code_env(&metadata, &opts),
        |context| context.module_environment(&metadata),
    );
    let initial_dead_branch = possible_env.is_some_and(|p| p.is_empty());
    let initial_dead_mode = initial_dead_branch || (initial_st.is_empty() && initial_sf.is_empty());
    PreprocBranchState {
        definite: body_env,
        possible: possible_env.unwrap_or(hir_def::execution_env::EnvFlags::EMPTY),
        server_true: initial_st,
        server_false: initial_sf,
        in_dead_branch: initial_dead_branch,
        in_dead_mode: initial_dead_mode,
    }
}

fn scope_of(state: PreprocBranchState) -> CompileEnvScope {
    CompileEnvScope {
        definite: state.definite,
        possible: (!state.possible.is_empty()).then_some(state.possible),
        server_true: state.server_true,
        server_false: state.server_false,
        dead_mode: state.in_dead_mode || state.in_dead_branch,
    }
}

fn find_cursor_state(
    body: &Body,
    source_map: SourceMapAt<'_>,
    root: &SyntaxNode,
    stmts: &[StmtIdx],
    state: PreprocBranchState,
    offset: TextSize,
) -> PreprocBranchState {
    for &stmt_idx in stmts {
        let stmt_id = StmtId::from_idx(stmt_idx);
        let Some(range) = source_map.stmt_range(stmt_id) else { continue };
        if range.start() >= offset {
            break;
        }
        match body.stmt_idx(stmt_idx) {
            Stmt::PreprocIf(preproc) => {
                let full_range = preproc.full_range.lift(hir_def::MethodOffset::ZERO);
                if compound_completed_before(
                    root,
                    full_range,
                    SyntaxKind::PRE_IF_DIR,
                    SyntaxKind::PRE_END_IF,
                    offset,
                ) {
                    continue;
                }
                let mut cursor = PreprocBranchCursor::new(
                    state.definite,
                    state.possible,
                    state.server_true,
                    state.server_false,
                    state.in_dead_branch,
                    state.in_dead_mode,
                );
                let then_state = cursor.enter_in_mode(Some(&preproc.condition), None);
                let mut elsif_states = Vec::with_capacity(preproc.elsif_branches.len());
                for idx in 0..preproc.elsif_branches.len() {
                    elsif_states
                        .push(cursor.enter_in_mode(preproc.elsif_conditions.get(idx), None));
                }
                let else_state = cursor.enter_else();
                return match locate_preproc_branch(root, preproc, full_range, offset) {
                    BranchAtCursor::Header => state,
                    BranchAtCursor::Then => find_cursor_state(
                        body,
                        source_map,
                        root,
                        &preproc.then_branch,
                        then_state,
                        offset,
                    ),
                    BranchAtCursor::ElsIf(idx) => find_cursor_state(
                        body,
                        source_map,
                        root,
                        &preproc.elsif_branches[idx].2,
                        elsif_states[idx],
                        offset,
                    ),
                    BranchAtCursor::Else => {
                        preproc.else_branch.as_deref().map_or(else_state, |branch| {
                            find_cursor_state(body, source_map, root, branch, else_state, offset)
                        })
                    }
                };
            }
            Stmt::If(if_stmt) => {
                if compound_completed_before(
                    root,
                    range,
                    SyntaxKind::IF_STMT,
                    SyntaxKind::KW_END_IF,
                    offset,
                ) {
                    continue;
                }
                return match locate_if_branch(root, range, offset) {
                    BranchAtCursor::Header => state,
                    BranchAtCursor::Then => find_cursor_state(
                        body,
                        source_map,
                        root,
                        &if_stmt.then_branch,
                        state,
                        offset,
                    ),
                    BranchAtCursor::ElsIf(idx) => {
                        if_stmt.elsif_branches.get(idx).map_or(state, |(_, branch)| {
                            find_cursor_state(body, source_map, root, branch, state, offset)
                        })
                    }
                    BranchAtCursor::Else => {
                        if_stmt.else_branch.as_deref().map_or(state, |branch| {
                            find_cursor_state(body, source_map, root, branch, state, offset)
                        })
                    }
                };
            }
            Stmt::Try { body: protected, except } => {
                if compound_completed_before(
                    root,
                    range,
                    SyntaxKind::TRY_STMT,
                    SyntaxKind::KW_END_TRY,
                    offset,
                ) {
                    continue;
                }
                let in_except = syntax_node_at_range(root, range, SyntaxKind::TRY_STMT)
                    .and_then(|node| direct_token_range(&node, SyntaxKind::KW_EXCEPT))
                    .is_some_and(|kw| offset >= kw.end());
                let branch = if in_except { except } else { protected };
                return find_cursor_state(body, source_map, root, branch, state, offset);
            }
            Stmt::While { body: loop_body, .. } => {
                if !compound_completed_before(
                    root,
                    range,
                    SyntaxKind::WHILE_STMT,
                    SyntaxKind::KW_END_DO,
                    offset,
                ) {
                    return find_cursor_state(body, source_map, root, loop_body, state, offset);
                }
            }
            Stmt::For { body: loop_body, .. } => {
                if !compound_completed_before(
                    root,
                    range,
                    SyntaxKind::FOR_STMT,
                    SyntaxKind::KW_END_DO,
                    offset,
                ) {
                    return find_cursor_state(body, source_map, root, loop_body, state, offset);
                }
            }
            Stmt::ForEach { body: loop_body, .. } => {
                if !compound_completed_before(
                    root,
                    range,
                    SyntaxKind::FOR_EACH_STMT,
                    SyntaxKind::KW_END_DO,
                    offset,
                ) {
                    return find_cursor_state(body, source_map, root, loop_body, state, offset);
                }
            }
            _ => {}
        }
    }
    state
}

#[derive(Clone, Copy)]
enum BranchAtCursor {
    Header,
    Then,
    ElsIf(usize),
    Else,
}

fn locate_preproc_branch(
    root: &SyntaxNode,
    preproc: &PreprocIfStmt,
    full_range: TextRange,
    offset: TextSize,
) -> BranchAtCursor {
    let header_end = preproc.directive_range.lift(hir_def::MethodOffset::ZERO).end();
    if offset <= header_end {
        return BranchAtCursor::Header;
    }
    if let Some(node) = syntax_node_at_range(root, full_range, SyntaxKind::PRE_IF_DIR) {
        if let Some(else_node) = node.children().find(|c| c.kind() == SyntaxKind::PRE_ELSE_CLAUSE) {
            if offset >= else_node.text_range().start() {
                return BranchAtCursor::Else;
            }
        }
        let mut last_elsif = None;
        for (idx, elsif_node) in
            node.children().filter(|c| c.kind() == SyntaxKind::PRE_ELSIF_CLAUSE).enumerate()
        {
            if offset >= elsif_node.text_range().start() {
                last_elsif = Some(idx);
            }
        }
        if let Some(idx) = last_elsif {
            let elsif_header_end = preproc
                .elsif_branches
                .get(idx)
                .map(|(_, dir, _)| dir.lift(hir_def::MethodOffset::ZERO).end());
            if elsif_header_end.is_some_and(|end| offset <= end) {
                return BranchAtCursor::Header;
            }
            return BranchAtCursor::ElsIf(idx);
        }
    }
    BranchAtCursor::Then
}

fn locate_if_branch(root: &SyntaxNode, range: TextRange, offset: TextSize) -> BranchAtCursor {
    let Some(node) = syntax_node_at_range(root, range, SyntaxKind::IF_STMT) else {
        return BranchAtCursor::Header;
    };
    if let Some(else_node) = node.children().find(|c| c.kind() == SyntaxKind::ELSE_CLAUSE) {
        if offset >= else_node.text_range().start() {
            return BranchAtCursor::Else;
        }
    }
    let mut last_elsif = None;
    for (idx, elsif_node) in
        node.children().filter(|c| c.kind() == SyntaxKind::ELSIF_CLAUSE).enumerate()
    {
        if offset >= elsif_node.text_range().start() {
            last_elsif = Some((idx, elsif_node));
        }
    }
    if let Some((idx, elsif_node)) = last_elsif {
        let past_then = direct_token_range(&elsif_node, SyntaxKind::KW_THEN)
            .is_some_and(|kw| offset >= kw.end());
        return if past_then { BranchAtCursor::ElsIf(idx) } else { BranchAtCursor::Header };
    }
    let past_then =
        direct_token_range(&node, SyntaxKind::KW_THEN).is_some_and(|kw| offset >= kw.end());
    if past_then {
        BranchAtCursor::Then
    } else {
        BranchAtCursor::Header
    }
}

fn compound_completed_before(
    root: &SyntaxNode,
    range: TextRange,
    node_kind: SyntaxKind,
    closing_kind: SyntaxKind,
    offset: TextSize,
) -> bool {
    if offset < range.end() {
        return false;
    }
    let Some(node) = syntax_node_at_range(root, range, node_kind) else {
        return true;
    };
    has_direct_token(&node, closing_kind)
}

fn syntax_node_at_range(
    root: &SyntaxNode,
    range: TextRange,
    kind: SyntaxKind,
) -> Option<SyntaxNode> {
    let start_node = match root.covering_element(range) {
        NodeOrToken::Node(node) => node,
        NodeOrToken::Token(token) => token.parent()?,
    };
    start_node.ancestors().find(|node| node.kind() == kind && node.text_range() == range)
}

fn direct_token_range(node: &SyntaxNode, kind: SyntaxKind) -> Option<TextRange> {
    node.children_with_tokens()
        .filter_map(|el| el.into_token())
        .find(|tok| tok.kind() == kind)
        .map(|tok| tok.text_range())
}

fn has_direct_token(node: &SyntaxNode, kind: SyntaxKind) -> bool {
    direct_token_range(node, kind).is_some()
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
