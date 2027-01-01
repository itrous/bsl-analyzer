//! Query texts a body completes by later assignments: `Текст = Текст + "..."`.
//!
//! The appended literal is no query by itself, so [`Body::sdbl_exprs`] does not hold it.
//! The metadata graph reads the names it adds from the joined text built here. Diagnostics
//! and IDE features never see these texts: they have no place in the source.
//!
//! Control flow is tracked as a bounded set of concrete execution [`World`]s (at most
//! [`world::MAX_WORLDS`]). Because each world holds one exact binding per variable and one
//! exact `Query` object cell per alias, branch correlations (swaps, disjoint transfers, mixed
//! preprocessor types, per-environment initialization) stay exact without flat-map
//! approximations.

mod world;

use intern::NormName;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::body::lower::utils::looks_like_sdbl;
use crate::body::Body;
use crate::common_module_ref::EnvScope;
use crate::hir::{BinaryOp, Expr, ExprIdx, Literal, Stmt, StmtIdx};
use crate::query_text::{
    expr_path_key, is_query_new, is_static_string_expr, is_text_property,
    query_constructor_text_arg, static_text,
};

use self::world::{
    drain_evicted_texts, narrow_worlds, select_worlds, ExitBucket, QueryObjId, QueryText,
    WalkTargets, World,
};

/// Stands for an operand known only at run time. Using a Unicode letter (`\p{L}`) outside
/// 1C identifier alphabets keeps it fused with adjacent name fragments in the SDBL lexer
/// (`"Справочник." + Вид + "Настройки"` and `"Справочник.Настройки" + Имя` never resolve to
/// `Настройки` or `Настройки__`), while remaining a valid SDBL identifier token so later
/// clauses in the same query still parse.
pub(crate) const UNKNOWN_OPERAND: &str = "\u{2135}";

/// Cap on bytes emitted from worlds evicted when a single statement has more than
/// [`world::MAX_WORLDS`] distinct live branches.
const MAX_EVICTED_BYTES: usize = 64 * 1024;

/// Maximum recursion depth when forking worlds on nested `?(...)` ternaries.
const MAX_TERNARY_DEPTH: usize = 4;

/// Cap on total second-pass walks of `Пока Истина` loops within a single body.
///
/// shortcut: prevents `2^depth` re-traversal on deeply nested infinite loops while still
/// running a second iteration for all ordinary `Пока Истина` loops.
const MAX_LOOP_SECOND_PASSES: usize = 16;

/// The texts that grow from a recognised query literal by appending to its holder.
///
/// Statements are followed in order. Alternative branches of `Если` and `#Если` each start
/// from the worlds before the statement (narrowed by `#Если` environment scope), so pieces
/// from incompatible alternatives or preprocessor environments are never joined.
pub(crate) fn appended_query_texts(body: &Body, method_env: EnvScope) -> Vec<String> {
    if method_env.is_dead() || body.sdbl_exprs.is_empty() {
        return Vec::new();
    }
    let track_defined_locals = body.stmts_iter().any(|(_, stmt)| matches!(stmt, Stmt::Try { .. }));
    let param_names: Vec<NormName> = if track_defined_locals {
        body.params
            .iter()
            .map(|&param| NormName::intern(body.binding_idx(param).name.as_str()))
            .collect()
    } else {
        Vec::new()
    };
    let all_goto_targets: FxHashSet<NormName> = body
        .stmts_iter()
        .filter_map(|(_, stmt)| match stmt {
            Stmt::Goto(name) => Some(NormName::intern(name.as_str())),
            _ => None,
        })
        .collect();
    let mut collector = Collector {
        body,
        finished: Vec::new(),
        finished_seen: FxHashSet::default(),
        deferred_overwrites: None,
        evicted_bytes: 0,
        next_query_obj_id: 1,
        loop_second_passes: 0,
        origin_depth: 0,
        track_defined_locals,
        param_names: param_names.clone(),
        all_goto_targets,
        pending_gotos: FxHashMap::default(),
    };
    let mut worlds = vec![World::new(method_env, &param_names, 0)];
    collector.walk(&body.body_stmts, method_env, &mut worlds, WalkTargets::default());
    collector.finish_worlds(worlds);
    collector.finished
}

struct Collector<'a> {
    body: &'a Body,
    finished: Vec<String>,
    finished_seen: FxHashSet<String>,
    /// When `Some`, overwrites and evictions during a `Пока Истина` second pass are buffered
    /// here so texts carried out via `break_exit2` are not emitted prematurely while true exits
    /// (`Возврат`) still emit directly to `finished`.
    deferred_overwrites: Option<Vec<String>>,
    evicted_bytes: usize,
    next_query_obj_id: QueryObjId,
    loop_second_passes: usize,
    origin_depth: usize,
    track_defined_locals: bool,
    param_names: Vec<NormName>,
    all_goto_targets: FxHashSet<NormName>,
    pending_gotos: FxHashMap<NormName, Vec<(EnvScope, FxHashSet<NormName>)>>,
}

impl Collector<'_> {
    fn alloc_query_obj_id(&mut self) -> QueryObjId {
        let id = self.next_query_obj_id;
        self.next_query_obj_id += 1;
        id
    }

    fn push_origin_scope(&mut self, worlds: &mut [World]) -> (usize, usize) {
        let depth = self.origin_depth;
        self.origin_depth += 1;
        for (i, w) in worlds.iter_mut().enumerate() {
            w.origins.push(i as u8);
        }
        (depth, worlds.len().max(1))
    }

    fn finish_origin_scope(
        &mut self,
        branches: Vec<Vec<World>>,
        depth: usize,
        origin_count: usize,
    ) -> Vec<World> {
        let mut selected = self.merge_world_branches(branches, Some(depth), origin_count);
        for w in &mut selected {
            w.origins.truncate(depth);
        }
        self.origin_depth = depth;
        selected
    }

    fn walk(
        &mut self,
        stmts: &[StmtIdx],
        scope_env: EnvScope,
        worlds: &mut Vec<World>,
        mut targets: WalkTargets<'_>,
    ) {
        let body = self.body;
        for &stmt in stmts {
            match body.stmt_idx(stmt) {
                Stmt::Label(name) => {
                    let label = NormName::intern(name.as_str());
                    let pending = self.pending_gotos.remove(&label).unwrap_or_default();
                    let mut remaining = Vec::new();
                    let mut incoming_worlds = Vec::new();
                    for (goto_env, mut goto_locals) in pending {
                        let env = goto_env.intersect(scope_env);
                        let rem = goto_env.without(scope_env);
                        if !rem.is_dead() {
                            remaining.push((rem, goto_locals.clone()));
                        }
                        if !env.is_dead() {
                            if self.track_defined_locals {
                                goto_locals.extend(self.param_names.iter().copied());
                            }
                            let mut w = World::new(env, &self.param_names, self.origin_depth);
                            if self.track_defined_locals {
                                w.defined_locals = goto_locals;
                            }
                            incoming_worlds.push(w);
                        }
                    }
                    if !remaining.is_empty() {
                        self.pending_gotos.insert(label, remaining);
                    }
                    if !incoming_worlds.is_empty() {
                        let fallthrough = std::mem::take(worlds);
                        let mut revived = Vec::new();
                        for w in fallthrough {
                            let mut fresh = World::new(w.env, &self.param_names, 0);
                            fresh.origins = w.origins.clone();
                            if self.track_defined_locals {
                                fresh.defined_locals = w.defined_locals.clone();
                            }
                            self.finish_world(w);
                            revived.push(fresh);
                        }
                        revived.extend(incoming_worlds);
                        *worlds = self.merge_world_branches(vec![revived], None, 1);
                    } else if !worlds.is_empty() && self.all_goto_targets.contains(&label) {
                        let fallthrough = std::mem::take(worlds);
                        for w in fallthrough {
                            let mut fresh = World::new(w.env, &self.param_names, 0);
                            fresh.origins = w.origins.clone();
                            self.finish_world(w);
                            worlds.push(fresh);
                        }
                    }
                }
                Stmt::If(if_stmt) => {
                    if worlds.is_empty() && self.pending_gotos.is_empty() {
                        continue;
                    }
                    self.record_throwing_worlds(targets.except_entry.as_mut(), worlds, |w| {
                        expr_may_throw(body, if_stmt.condition, w)
                    });
                    let (depth, origin_count) = self.push_origin_scope(worlds);
                    let entry = worlds.clone();
                    let mut branches: Vec<Vec<World>> = Vec::new();

                    let mut then_worlds = entry.clone();
                    self.walk(
                        &if_stmt.then_branch,
                        scope_env,
                        &mut then_worlds,
                        targets.reborrow(),
                    );
                    branches.push(then_worlds);

                    for (cond, branch) in if_stmt.elsif_branches.iter() {
                        self.record_throwing_worlds(targets.except_entry.as_mut(), &entry, |w| {
                            expr_may_throw(body, *cond, w)
                        });
                        let mut elsif_worlds = entry.clone();
                        self.walk(branch, scope_env, &mut elsif_worlds, targets.reborrow());
                        branches.push(elsif_worlds);
                    }

                    if let Some(else_branch) = &if_stmt.else_branch {
                        let mut else_worlds = entry;
                        self.walk(else_branch, scope_env, &mut else_worlds, targets.reborrow());
                        branches.push(else_worlds);
                    } else {
                        branches.push(entry);
                    }

                    *worlds = self.finish_origin_scope(branches, depth, origin_count);
                }
                Stmt::PreprocIf(preproc) => {
                    if worlds.is_empty() && self.pending_gotos.is_empty() {
                        continue;
                    }
                    let (depth, origin_count) = self.push_origin_scope(worlds);
                    let entry = worlds.clone();
                    let mut rem = scope_env;
                    let mut branches: Vec<Vec<World>> = Vec::new();

                    let then_scope = rem.take_branch(&preproc.condition);
                    self.walk_preproc_arm(
                        &preproc.then_branch,
                        then_scope,
                        &entry,
                        targets.reborrow(),
                        &mut branches,
                    );

                    for (idx, (_, _, branch)) in preproc.elsif_branches.iter().enumerate() {
                        let elsif_scope = match preproc.elsif_conditions.get(idx) {
                            Some(cond) => rem.take_branch(cond),
                            None => rem,
                        };
                        self.walk_preproc_arm(
                            branch,
                            elsif_scope,
                            &entry,
                            targets.reborrow(),
                            &mut branches,
                        );
                    }

                    if let Some(else_branch) = &preproc.else_branch {
                        self.walk_preproc_arm(
                            else_branch,
                            rem,
                            &entry,
                            targets.reborrow(),
                            &mut branches,
                        );
                    } else if !rem.is_dead() {
                        branches.push(narrow_worlds(&entry, rem));
                    }

                    *worlds = self.finish_origin_scope(branches, depth, origin_count);
                }
                Stmt::Try { body: try_body, except } => {
                    if worlds.is_empty() && self.pending_gotos.is_empty() {
                        continue;
                    }
                    let (depth, origin_count) = self.push_origin_scope(worlds);
                    let mut try_worlds = worlds.clone();
                    let mut local_except = Vec::new();
                    let try_targets = WalkTargets {
                        break_exit: targets.break_exit.as_mut().map(ExitBucket::reborrow),
                        continue_exit: targets.continue_exit.as_mut().map(ExitBucket::reborrow),
                        except_entry: Some(ExitBucket {
                            worlds: &mut local_except,
                            origin_depth: depth + 1,
                            origin_count,
                        }),
                    };
                    self.walk(try_body, scope_env, &mut try_worlds, try_targets);
                    let mut except_worlds = local_except;
                    if !except_worlds.is_empty() || !self.pending_gotos.is_empty() {
                        self.walk(except, scope_env, &mut except_worlds, targets.reborrow());
                    }
                    *worlds = self.finish_origin_scope(
                        vec![try_worlds, except_worlds],
                        depth,
                        origin_count,
                    );
                }
                Stmt::While { condition, body: loop_body } => {
                    if worlds.is_empty() && self.pending_gotos.is_empty() {
                        continue;
                    }
                    self.record_throwing_worlds(targets.except_entry.as_mut(), worlds, |w| {
                        expr_may_throw(body, *condition, w)
                    });
                    let infinite =
                        matches!(body.expr_idx(*condition), Expr::Literal(Literal::Bool(true)));
                    self.walk_loop(
                        loop_body,
                        scope_env,
                        worlds,
                        targets.except_entry.as_mut(),
                        infinite,
                    );
                }
                Stmt::For { var, from, to, body: loop_body } => {
                    if worlds.is_empty() && self.pending_gotos.is_empty() {
                        continue;
                    }
                    self.record_throwing_worlds(targets.except_entry.as_mut(), worlds, |w| {
                        expr_may_throw(body, *from, w) || expr_may_throw(body, *to, w)
                    });
                    let var_name = NormName::intern(body.binding_idx(*var).name.as_str());
                    for w in worlds.iter_mut() {
                        self.release_path(&[var_name], w);
                        if self.track_defined_locals {
                            w.defined_locals.insert(var_name);
                        }
                    }
                    self.walk_loop(
                        loop_body,
                        scope_env,
                        worlds,
                        targets.except_entry.as_mut(),
                        false,
                    );
                }
                Stmt::ForEach { var, collection, body: loop_body } => {
                    if worlds.is_empty() && self.pending_gotos.is_empty() {
                        continue;
                    }
                    self.record_throwing_worlds(targets.except_entry.as_mut(), worlds, |w| {
                        expr_may_throw(body, *collection, w)
                    });
                    let var_name = NormName::intern(body.binding_idx(*var).name.as_str());
                    for w in worlds.iter_mut() {
                        self.release_path(&[var_name], w);
                        if self.track_defined_locals {
                            w.defined_locals.insert(var_name);
                        }
                    }
                    self.walk_loop(
                        loop_body,
                        scope_env,
                        worlds,
                        targets.except_entry.as_mut(),
                        false,
                    );
                }
                _ if worlds.is_empty() => {}
                Stmt::VarDecl { bindings } => {
                    if self.track_defined_locals {
                        for &binding in bindings.iter() {
                            let name = NormName::intern(body.binding_idx(binding).name.as_str());
                            for w in worlds.iter_mut() {
                                w.defined_locals.insert(name);
                            }
                        }
                    }
                }
                Stmt::Assign { target, value } => {
                    let target_throws = !matches!(body.expr_idx(*target), Expr::Path(_));
                    self.record_throwing_worlds(targets.except_entry.as_mut(), worlds, |w| {
                        target_throws || expr_may_throw(body, *value, w)
                    });
                    self.assign_all(*target, *value, worlds);
                }
                Stmt::Expr(expr) => {
                    self.record_throwing_worlds(targets.except_entry.as_mut(), worlds, |w| {
                        expr_may_throw(body, *expr, w)
                    });
                }
                Stmt::Execute { .. } | Stmt::AddHandler { .. } | Stmt::RemoveHandler { .. } => {
                    self.record_throwing_worlds(targets.except_entry.as_mut(), worlds, |_| true);
                }
                Stmt::Raise { .. } => {
                    let prev = std::mem::take(worlds);
                    if let Some(bucket) = targets.except_entry.as_mut() {
                        self.merge_into_bucket(bucket, prev);
                    } else {
                        self.finish_worlds(prev);
                    }
                }
                Stmt::Break => {
                    let prev = std::mem::take(worlds);
                    if let Some(bucket) = targets.break_exit.as_mut() {
                        self.merge_into_bucket(bucket, prev);
                    } else {
                        self.finish_worlds(prev);
                    }
                }
                Stmt::Continue => {
                    let prev = std::mem::take(worlds);
                    if let Some(bucket) = targets.continue_exit.as_mut() {
                        self.merge_into_bucket(bucket, prev);
                    } else {
                        self.finish_worlds(prev);
                    }
                }
                Stmt::Return { value } => {
                    if let Some(expr) = value {
                        self.record_throwing_worlds(targets.except_entry.as_mut(), worlds, |w| {
                            expr_may_throw(body, *expr, w)
                        });
                    }
                    let prev = std::mem::take(worlds);
                    self.finish_worlds(prev);
                }
                Stmt::Goto(name) => {
                    let label = NormName::intern(name.as_str());
                    let prev = std::mem::take(worlds);
                    let mut arrived = Vec::with_capacity(prev.len());
                    for w in prev {
                        arrived.push((w.env, w.defined_locals.clone()));
                        self.finish_world(w);
                    }
                    self.pending_gotos.entry(label).or_default().extend(arrived);
                }
            }
        }
    }

    fn walk_preproc_arm(
        &mut self,
        stmts: &[StmtIdx],
        arm_scope: EnvScope,
        entry: &[World],
        targets: WalkTargets<'_>,
        branches: &mut Vec<Vec<World>>,
    ) {
        if arm_scope.is_dead() {
            return;
        }
        let mut branch_worlds = narrow_worlds(entry, arm_scope);
        if !branch_worlds.is_empty() || !self.pending_gotos.is_empty() {
            self.walk(stmts, arm_scope, &mut branch_worlds, targets);
        }
        branches.push(branch_worlds);
    }

    fn walk_loop(
        &mut self,
        loop_body: &[StmtIdx],
        scope_env: EnvScope,
        worlds: &mut Vec<World>,
        mut except_entry: Option<&mut ExitBucket<'_>>,
        infinite: bool,
    ) {
        let (depth, origin_count) = self.push_origin_scope(worlds);
        let entry = worlds.clone();
        let mut body_worlds = entry.clone();
        let mut break_exit = Vec::new();
        let mut continue_exit = Vec::new();
        let targets = WalkTargets {
            break_exit: Some(ExitBucket {
                worlds: &mut break_exit,
                origin_depth: depth + 1,
                origin_count,
            }),
            continue_exit: Some(ExitBucket {
                worlds: &mut continue_exit,
                origin_depth: depth + 1,
                origin_count,
            }),
            except_entry: except_entry.as_deref_mut().map(ExitBucket::reborrow),
        };
        self.walk(loop_body, scope_env, &mut body_worlds, targets);

        if infinite {
            let mut break_exit2 = Vec::new();
            let has_back_edge = !body_worlds.is_empty() || !continue_exit.is_empty();
            if has_back_edge && self.loop_second_passes < MAX_LOOP_SECOND_PASSES {
                self.loop_second_passes += 1;
                let mut iter2_worlds = self.merge_world_branches(
                    vec![body_worlds, continue_exit],
                    Some(depth),
                    origin_count,
                );
                let mut continue_exit2 = Vec::new();
                let prev_deferred = self.deferred_overwrites.replace(Vec::new());
                let targets2 = WalkTargets {
                    break_exit: Some(ExitBucket {
                        worlds: &mut break_exit2,
                        origin_depth: depth + 1,
                        origin_count,
                    }),
                    continue_exit: Some(ExitBucket {
                        worlds: &mut continue_exit2,
                        origin_depth: depth + 1,
                        origin_count,
                    }),
                    except_entry: except_entry.map(ExitBucket::reborrow),
                };
                self.walk(loop_body, scope_env, &mut iter2_worlds, targets2);
                let pass2_overwrites =
                    std::mem::replace(&mut self.deferred_overwrites, prev_deferred)
                        .unwrap_or_default();
                for text in pass2_overwrites {
                    let carried_out = break_exit2.iter().any(|w| {
                        w.vars
                            .values()
                            .chain(w.query_texts.values())
                            .any(|q| q.text.starts_with(&text))
                    });
                    if !carried_out {
                        self.emit_overwrite_text(text);
                    }
                }
                if break_exit.is_empty() && break_exit2.is_empty() {
                    self.finish_worlds(iter2_worlds);
                    self.finish_worlds(continue_exit2);
                }
            } else if break_exit.is_empty() {
                self.finish_worlds(body_worlds);
                self.finish_worlds(continue_exit);
            }
            *worlds = self.finish_origin_scope(vec![break_exit, break_exit2], depth, origin_count);
        } else {
            *worlds = self.finish_origin_scope(
                vec![entry, body_worlds, break_exit, continue_exit],
                depth,
                origin_count,
            );
        }
    }

    fn record_throwing_worlds(
        &mut self,
        dest: Option<&mut ExitBucket<'_>>,
        worlds: &[World],
        pred: impl Fn(&World) -> bool,
    ) {
        let Some(bucket) = dest else { return };
        let throwing: Vec<World> = worlds.iter().filter(|w| pred(w)).cloned().collect();
        if !throwing.is_empty() {
            self.merge_into_bucket(bucket, throwing);
        }
    }

    fn merge_into_bucket(&mut self, bucket: &mut ExitBucket<'_>, mut incoming: Vec<World>) {
        if incoming.is_empty() {
            return;
        }
        for w in &mut incoming {
            w.origins.truncate(bucket.origin_depth);
        }
        let origin_depth = bucket.origin_depth.checked_sub(1);
        if bucket.worlds.is_empty() {
            *bucket.worlds =
                self.merge_world_branches(vec![incoming], origin_depth, bucket.origin_count);
            return;
        }
        let existing = std::mem::take(bucket.worlds);
        *bucket.worlds =
            self.merge_world_branches(vec![existing, incoming], origin_depth, bucket.origin_count);
    }

    fn merge_world_branches(
        &mut self,
        branches: Vec<Vec<World>>,
        origin_depth: Option<usize>,
        origin_count: usize,
    ) -> Vec<World> {
        let non_empty: Vec<Vec<World>> = branches.into_iter().filter(|b| !b.is_empty()).collect();
        if non_empty.is_empty() {
            return Vec::new();
        }

        let (mut selected, evicted) = select_worlds(non_empty, origin_depth, origin_count);
        for world in evicted {
            for text in drain_evicted_texts(world, &mut selected) {
                if self.evicted_bytes + text.text.len() <= MAX_EVICTED_BYTES {
                    self.evicted_bytes += text.text.len();
                    self.finish_overwrite(text);
                }
            }
        }
        selected
    }

    fn assign_all(&mut self, target: ExprIdx, value: ExprIdx, worlds: &mut Vec<World>) {
        let is_ternary = matches!(self.body.expr_idx(value), Expr::Ternary { .. })
            || matches!(
                self.body.expr_idx(value),
                Expr::New { type_name, args }
                    if query_constructor_text_arg(self.body, type_name.as_ref(), args)
                        .is_some_and(|arg| matches!(self.body.expr_idx(arg), Expr::Ternary { .. }))
            );
        if !is_ternary {
            for world in worlds.iter_mut() {
                self.assign_leaf(target, value, world);
            }
            return;
        }

        let (depth, origin_count) = self.push_origin_scope(worlds);
        let mut branch_a = Vec::new();
        let mut branch_b = Vec::new();
        for world in std::mem::take(worlds) {
            let (left, right) = self.assign_expr_fork(target, value, world, 0);
            branch_a.extend(left);
            branch_b.extend(right);
        }
        *worlds = self.finish_origin_scope(vec![branch_a, branch_b], depth, origin_count);
    }

    fn assign_expr_fork(
        &mut self,
        target: ExprIdx,
        value: ExprIdx,
        world: World,
        depth: usize,
    ) -> (Vec<World>, Vec<World>) {
        if depth < MAX_TERNARY_DEPTH {
            if let Expr::Ternary { then_expr, else_expr, .. } = self.body.expr_idx(value) {
                let left = self.assign_expr_list(target, *then_expr, world.clone(), depth + 1);
                let right = self.assign_expr_list(target, *else_expr, world, depth + 1);
                return (left, right);
            }
            if let Expr::New { type_name, args } = self.body.expr_idx(value) {
                if let Some(arg) = query_constructor_text_arg(self.body, type_name.as_ref(), args) {
                    if let Expr::Ternary { then_expr, else_expr, .. } = self.body.expr_idx(arg) {
                        let left = self.assign_query_ctor_arg(
                            target,
                            *then_expr,
                            world.clone(),
                            depth + 1,
                        );
                        let right =
                            self.assign_query_ctor_arg(target, *else_expr, world, depth + 1);
                        return (left, right);
                    }
                }
            }
        }
        let mut w = world;
        self.assign_leaf(target, value, &mut w);
        (vec![w], Vec::new())
    }

    fn assign_expr_list(
        &mut self,
        target: ExprIdx,
        value: ExprIdx,
        world: World,
        depth: usize,
    ) -> Vec<World> {
        let (mut left, right) = self.assign_expr_fork(target, value, world, depth);
        left.extend(right);
        left
    }

    fn known_query_text_owner(&self, target: ExprIdx, world: &World) -> Option<QueryObjId> {
        let Expr::Field { base, field } = self.body.expr_idx(target) else { return None };
        if !is_text_property(field) {
            return None;
        }
        let owner_path = expr_path_key(self.body, *base)?;
        world.queries.get(&owner_path).copied()
    }

    fn assign_query_ctor_arg(
        &mut self,
        target: ExprIdx,
        arg: ExprIdx,
        mut world: World,
        depth: usize,
    ) -> Vec<World> {
        if let Some(obj_id) = self.known_query_text_owner(target, &world) {
            if let Some(old) = world.query_texts.shift_remove(&obj_id) {
                self.finish_overwrite(old);
            }
            return vec![world];
        }
        if depth < MAX_TERNARY_DEPTH {
            if let Expr::Ternary { then_expr, else_expr, .. } = self.body.expr_idx(arg) {
                let mut left =
                    self.assign_query_ctor_arg(target, *then_expr, world.clone(), depth + 1);
                left.extend(self.assign_query_ctor_arg(target, *else_expr, world, depth + 1));
                return left;
            }
        }
        let Some(target_path) = expr_path_key(self.body, target) else { return vec![world] };
        if self.track_defined_locals {
            if let Expr::Path(name) = self.body.expr_idx(target) {
                world.defined_locals.insert(NormName::intern(name.as_str()));
            }
        }
        let seed = self.seed_from_expr(arg, &world, true);
        self.release_path(&target_path, &mut world);
        let obj_id = self.alloc_query_obj_id();
        world.queries.insert(target_path, obj_id);
        if let Some(text) = seed {
            world.query_texts.insert(obj_id, text);
        }
        vec![world]
    }

    fn assign_leaf(&mut self, target: ExprIdx, value: ExprIdx, world: &mut World) {
        let Some(target_path) = expr_path_key(self.body, target) else { return };
        if self.track_defined_locals {
            if let Expr::Path(name) = self.body.expr_idx(target) {
                world.defined_locals.insert(NormName::intern(name.as_str()));
            }
        }

        let operands = self.operands(value);

        // Bilingual `.Текст` / `.Text` property on a known `Query` instance.
        if let Some(obj_id) = self.known_query_text_owner(target, world) {
            if operands.len() > 1 && self.expr_is_query_obj_text(operands[0], world, obj_id) {
                let suffix = self.joined_text(&operands[1..]);
                if let Some(q) = world.query_texts.get_mut(&obj_id) {
                    q.push_str(&suffix);
                }
                return;
            }
            if operands.len() == 1 && self.expr_is_query_obj_text(operands[0], world, obj_id) {
                return;
            }
            let seed = self.seed_from_expr(value, world, true);
            if let Some(old) = world.query_texts.shift_remove(&obj_id) {
                self.finish_overwrite(old);
            }
            if let Some(text) = seed {
                world.query_texts.insert(obj_id, text);
            }
            return;
        }

        // Constructor `Запрос = Новый Запрос(...)` / `Новый("Запрос", ...)`.
        if let Expr::New { type_name, args } = self.body.expr_idx(value) {
            if is_query_new(self.body, type_name.as_ref(), args) {
                let seed = query_constructor_text_arg(self.body, type_name.as_ref(), args)
                    .and_then(|arg| self.seed_from_expr(arg, world, true));
                self.release_path(&target_path, world);
                let obj_id = self.alloc_query_obj_id();
                world.queries.insert(target_path, obj_id);
                if let Some(text) = seed {
                    world.query_texts.insert(obj_id, text);
                }
                return;
            }
        }

        // Query object reference assignment: `Копия = Запрос` shares the same `QueryObjId`.
        if let Some(src_path) = expr_path_key(self.body, value) {
            if let Some(&src_id) = world.queries.get(&src_path) {
                if src_path == target_path {
                    return;
                }
                self.release_path_keeping_obj(&target_path, Some(src_id), world);
                world.queries.insert(target_path, src_id);
                return;
            }
        }

        // Ordinary variable or non-Query property self-append (`Текст = Текст + ...`).
        if operands.len() > 1
            && expr_path_key(self.body, operands[0]).as_ref() == Some(&target_path)
        {
            let suffix = self.joined_text(&operands[1..]);
            if let Some(q) = world.vars.get_mut(&target_path) {
                q.push_str(&suffix);
            }
            return;
        }
        if operands.len() == 1
            && expr_path_key(self.body, operands[0]).as_ref() == Some(&target_path)
        {
            return;
        }

        let seed = self.seed_from_expr(value, world, false);
        self.release_path(&target_path, world);
        if let Some(text) = seed {
            world.vars.insert(target_path, text);
        }
    }

    fn expr_is_query_obj_text(&self, expr: ExprIdx, world: &World, obj_id: QueryObjId) -> bool {
        self.known_query_text_owner(expr, world) == Some(obj_id)
    }

    fn seed_from_expr(
        &self,
        expr: ExprIdx,
        world: &World,
        target_is_query_text: bool,
    ) -> Option<QueryText> {
        let operands = self.operands(expr);
        if operands.len() == 1 {
            if let Some(copied) = self.read_held_text(operands[0], world) {
                return Some(copied);
            }
        } else if target_is_query_text {
            if let Some(mut copied) = self.read_held_text(operands[0], world) {
                copied.push_str(&self.joined_text(&operands[1..]));
                return Some(copied);
            }
        }

        if self.body.sdbl_exprs.iter().any(|(literal, ..)| operands.contains(literal)) {
            let text = self.joined_text(&operands);
            // `Сообщение = Причина + "ВЫБРАТЬ ..."` holds a query but is not one.
            if looks_like_sdbl(&text) {
                return Some(QueryText::new(text, false));
            }
        }
        None
    }

    fn read_held_text(&self, expr: ExprIdx, world: &World) -> Option<QueryText> {
        if let Some(obj_id) = self.known_query_text_owner(expr, world) {
            return world.query_texts.get(&obj_id).map(|q| QueryText {
                text: q.text.clone(),
                lex_tail: q.lex_tail,
                // Source cell remains responsible for emitting its own prior appends.
                appended: false,
            });
        }
        let path = expr_path_key(self.body, expr)?;
        world.vars.get(&path).map(|q| QueryText {
            text: q.text.clone(),
            lex_tail: q.lex_tail,
            appended: false,
        })
    }

    fn release_path(&mut self, prefix: &[NormName], world: &mut World) {
        self.release_path_keeping_obj(prefix, None, world);
    }

    fn release_path_keeping_obj(
        &mut self,
        prefix: &[NormName],
        keep_obj: Option<QueryObjId>,
        world: &mut World,
    ) {
        let mut dropped = Vec::new();
        world.vars.retain(|path, text| {
            if path.starts_with(prefix) {
                dropped.push(text.clone());
                false
            } else {
                true
            }
        });
        let mut removed_objs = Vec::new();
        world.queries.retain(|path, &mut obj_id| {
            if path.starts_with(prefix) {
                removed_objs.push(obj_id);
                false
            } else {
                true
            }
        });
        for obj_id in removed_objs {
            if keep_obj != Some(obj_id) && !world.query_obj_referenced(obj_id) {
                if let Some(text) = world.query_texts.shift_remove(&obj_id) {
                    dropped.push(text);
                }
            }
        }
        for text in dropped {
            self.finish_overwrite(text);
        }
    }

    fn finish_worlds(&mut self, worlds: Vec<World>) {
        for world in worlds {
            self.finish_world(world);
        }
    }

    fn finish_world(&mut self, world: World) {
        for text in world.vars.into_values() {
            self.finish_text(text);
        }
        for text in world.query_texts.into_values() {
            self.finish_text(text);
        }
    }

    fn finish_overwrite(&mut self, query: QueryText) {
        if !query.appended {
            return;
        }
        self.emit_overwrite_text(query.text);
    }

    fn emit_overwrite_text(&mut self, text: String) {
        if let Some(buf) = &mut self.deferred_overwrites {
            buf.push(text);
        } else {
            self.record_finished(text);
        }
    }

    fn finish_text(&mut self, query: QueryText) {
        if query.appended {
            self.record_finished(query.text);
        }
    }

    fn record_finished(&mut self, text: String) {
        if self.finished_seen.insert(text.clone()) {
            self.finished.push(text);
        }
    }

    fn operands(&self, expr: ExprIdx) -> Vec<ExprIdx> {
        let Expr::BinaryOp { lhs, rhs, op: BinaryOp::Add } = self.body.expr_idx(expr) else {
            return vec![expr];
        };
        let mut operands = self.operands(*lhs);
        operands.extend(self.operands(*rhs));
        operands
    }

    fn joined_text(&self, operands: &[ExprIdx]) -> String {
        operands
            .iter()
            .map(|&operand| static_text(self.body, operand).unwrap_or(UNKNOWN_OPERAND))
            .collect()
    }
}

fn expr_may_throw(body: &Body, expr: ExprIdx, world: &World) -> bool {
    match body.expr_idx(expr) {
        Expr::Missing | Expr::Literal(_) => false,
        Expr::Path(name) => !world.defined_locals.contains(&NormName::intern(name.as_str())),
        Expr::Field { .. } => static_text(body, expr).is_none(),
        Expr::BinaryOp { lhs, rhs, op: BinaryOp::Add } => {
            !(is_static_string_expr(body, *lhs) && is_static_string_expr(body, *rhs))
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::world::MAX_WORLDS;
    use super::*;

    #[test]
    fn conditional_rebinds_and_nested_infinite_loops_stay_bounded() {
        let block = "Если Флаг Тогда Копия = Q; Если Имя Тогда Q = Новый Запрос; КонецЕсли; \
                     Q.Text = \"SELECT 2 AS N\"; КонецЕсли;\n";
        let code = format!(
            "Процедура Тест(Флаг, Имя)\nQ = Новый Запрос(\"SELECT 1 AS N\");\n{}КонецПроцедуры",
            block.repeat(8)
        );
        let parse = parser::parse(&code);
        let bodies = crate::ModuleBodies::from_parse(&parse);
        let (_, lower) = bodies.iter_lower_results().next().expect("one method");
        let body = lower.body();
        let mut collector = Collector {
            body,
            finished: Vec::new(),
            finished_seen: FxHashSet::default(),
            deferred_overwrites: None,
            evicted_bytes: 0,
            next_query_obj_id: 1,
            loop_second_passes: 0,
            origin_depth: 0,
            track_defined_locals: false,
            param_names: Vec::new(),
            all_goto_targets: FxHashSet::default(),
            pending_gotos: FxHashMap::default(),
        };
        let mut worlds = vec![World::new(EnvScope::all(), &[], 0)];
        collector.walk(&body.body_stmts, EnvScope::all(), &mut worlds, WalkTargets::default());
        assert!(worlds.len() <= MAX_WORLDS, "too many worlds: {}", worlds.len());

        let nested = format!(
            "Процедура Тест(Флаг)\n{}Q = Новый Запрос(\"SELECT 1 AS N\");\n{}КонецПроцедуры",
            "Пока Истина Цикл\n".repeat(16),
            "Если Флаг Тогда Прервать; КонецЕсли; КонецЦикла;\n".repeat(16)
        );
        let parse_nested = parser::parse(&nested);
        let bodies_nested = crate::ModuleBodies::from_parse(&parse_nested);
        let (_, lower_nested) = bodies_nested.iter_lower_results().next().expect("one method");
        let body_nested = lower_nested.body();
        let mut collector_nested = Collector {
            body: body_nested,
            finished: Vec::new(),
            finished_seen: FxHashSet::default(),
            deferred_overwrites: None,
            evicted_bytes: 0,
            next_query_obj_id: 1,
            loop_second_passes: 0,
            origin_depth: 0,
            track_defined_locals: false,
            param_names: Vec::new(),
            all_goto_targets: FxHashSet::default(),
            pending_gotos: FxHashMap::default(),
        };
        let mut nested_worlds = vec![World::new(EnvScope::all(), &[], 0)];
        collector_nested.walk(
            &body_nested.body_stmts,
            EnvScope::all(),
            &mut nested_worlds,
            WalkTargets::default(),
        );
        assert!(
            collector_nested.next_query_obj_id < 256,
            "nested infinite loops exploded: next_query_obj_id={}",
            collector_nested.next_query_obj_id
        );
    }
}
