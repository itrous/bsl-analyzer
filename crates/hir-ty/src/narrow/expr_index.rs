//! Inverted expression-to-CFG-vertex index for O(1) narrowing lookups.

use bsl_types::builders::Builders;
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::TypeId;
use hir_def::body::events::{for_each_expr_child, for_each_stmt_expr_root};
use hir_def::body::Body;
use hir_def::{IdConversion, Name};
use rustc_hash::FxHashMap;

use super::expr_guards::{
    containing_expr_root, expr_hazard_before_read, expr_rebound_before_read,
    expr_rebound_before_read_with, expression_holds_call_in_set, narrowed_expr_type,
    refine_by_expr_guards,
};
use super::solution::NarrowSolution;
use super::{arm_set_from_type_id, fold_name, ty_difference, ExprIdx, NarrowValue, StmtIdx};

/// The vertex whose roots cover the expression, the statement of that vertex holding it when the
/// vertex is a basic block, and the root expression of that evaluation tree.
pub(super) fn containing_vertex(
    body: &Body,
    cfg: &cfg::ControlFlowGraph,
    expr_idx: ExprIdx,
) -> Option<(cfg::NodeIndex, Option<StmtIdx>, ExprIdx)> {
    use cfg::CfgVertex;

    for (node_idx, vertex) in cfg.vertices() {
        let mut stmt = None;
        let mut matched_root = None;
        match vertex {
            CfgVertex::BasicBlock(bb) => {
                for stmt_id in bb.statements() {
                    let stmt_idx = stmt_id.to_idx();
                    if let Some(root) = stmt_root_covering_expr(body, stmt_idx, expr_idx) {
                        stmt = Some(stmt_idx);
                        matched_root = Some(root);
                        break;
                    }
                }
            }
            CfgVertex::Conditional(v) => {
                let root = v.condition.to_idx();
                if expr_covers_expr(body, root, expr_idx) {
                    matched_root = Some(root);
                }
            }
            CfgVertex::WhileHeader(v) => {
                let root = v.condition.to_idx();
                if expr_covers_expr(body, root, expr_idx) {
                    matched_root = Some(root);
                }
            }
            CfgVertex::LoopEntry(v) => {
                for root_id in v.roots() {
                    let root = root_id.to_idx();
                    if expr_covers_expr(body, root, expr_idx) {
                        matched_root = Some(root);
                        break;
                    }
                }
            }
            CfgVertex::ForHeader(_)
            | CfgVertex::ForEachHeader(_)
            | CfgVertex::Try
            | CfgVertex::PreprocCondition(_)
            | CfgVertex::Exit => {}
        }
        if let Some(root) = matched_root {
            return Some((node_idx, stmt, root));
        }
    }
    None
}

fn stmt_root_covering_expr(body: &Body, stmt_idx: StmtIdx, target: ExprIdx) -> Option<ExprIdx> {
    let mut found = None;
    for_each_stmt_expr_root(body, stmt_idx, &mut |root| {
        if found.is_none() && expr_covers_expr(body, root, target) {
            found = Some(root);
        }
    });
    found
}

pub(crate) fn expr_covers_expr(body: &Body, root: ExprIdx, target: ExprIdx) -> bool {
    if root == target {
        return true;
    }
    let mut found = false;
    for_each_expr_child(body, root, &mut |child| {
        if !found {
            found = expr_covers_expr(body, child, target);
        }
    });
    found
}

/// A vertex, the statement holding the expression in a basic block, and its root expression.
pub(super) type VertexSite = (cfg::NodeIndex, Option<StmtIdx>, ExprIdx);

/// Inverted [`containing_vertex`]: every expression of a body mapped to its
/// CFG vertex and evaluation root in one pass. `containing_vertex` walks all vertices per lookup,
/// which is fine for a one-off query but quadratic when a caller resolves
/// narrowed types for every path expression of a body (semantic
/// highlighting).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NarrowExprIndex {
    expr_to_vertex: FxHashMap<ExprIdx, VertexSite>,
}

impl NarrowExprIndex {
    pub(crate) fn heap_bytes(&self) -> usize {
        stdx::heap::map_table_bytes::<ExprIdx, VertexSite>(self.expr_to_vertex.len())
    }
    /// First vertex in `cfg.vertices()` order whose roots cover the
    /// expression — the same winner `containing_vertex` picks.
    pub fn build(body: &Body, cfg: &cfg::ControlFlowGraph) -> Self {
        use cfg::CfgVertex;

        let mut expr_to_vertex = FxHashMap::default();
        for (node_idx, vertex) in cfg.vertices() {
            let mut add_tree = |root: ExprIdx| {
                collect_expr_tree(body, root, (node_idx, None, root), &mut expr_to_vertex);
            };
            match vertex {
                CfgVertex::BasicBlock(bb) => {
                    for stmt_id in bb.statements() {
                        let stmt_idx = stmt_id.to_idx();
                        for_each_stmt_expr_root(body, stmt_idx, &mut |root| {
                            collect_expr_tree(
                                body,
                                root,
                                (node_idx, Some(stmt_idx), root),
                                &mut expr_to_vertex,
                            );
                        });
                    }
                }
                CfgVertex::Conditional(v) => add_tree(v.condition.to_idx()),
                CfgVertex::WhileHeader(v) => add_tree(v.condition.to_idx()),
                CfgVertex::LoopEntry(v) => {
                    for root in v.roots() {
                        add_tree(root.to_idx());
                    }
                }
                CfgVertex::ForHeader(_)
                | CfgVertex::ForEachHeader(_)
                | CfgVertex::Try
                | CfgVertex::PreprocCondition(_)
                | CfgVertex::Exit => {}
            }
        }
        Self { expr_to_vertex }
    }

    pub fn vertex_of(&self, expr: ExprIdx) -> Option<cfg::NodeIndex> {
        self.expr_to_vertex.get(&expr).map(|(node, _, _)| *node)
    }

    pub(crate) fn site_of(&self, expr: ExprIdx) -> Option<VertexSite> {
        self.expr_to_vertex.get(&expr).copied()
    }

    /// Whether `expr_idx` sits in a CFG vertex proven unreachable in every compilation class.
    pub(crate) fn is_unreachable(&self, result: &NarrowSolution, expr_idx: ExprIdx) -> bool {
        let Some((node, _, _)) = self.site_of(expr_idx) else {
            return false;
        };
        result.result.block_in(node).is_some_and(|state| state.unreachable)
    }

    /// Whether `expr_idx` reads a value whose flow-insensitive `base` and unnarrowed flow arms
    /// (`Opaque`/`Base`) are exclusively `Неопределено`, while every executable path to this
    /// point proved `name <> Неопределено` since the last possible write/rebind.
    pub(crate) fn is_undefined_guard_exhausted(
        &self,
        db: &dyn TypeKernelDb,
        result: &NarrowSolution,
        body: &Body,
        expr_idx: ExprIdx,
        name: &Name,
        base: TypeId,
    ) -> bool {
        let base_arms = arm_set_from_type_id(db, base);
        if base_arms.is_empty() || !ty_difference(db, &base_arms, db.undefined()).is_empty() {
            return false;
        }
        let Some((node, stmt, root)) = self.site_of(expr_idx) else {
            return false;
        };
        if !result.is_not_undefined_at(node, stmt, root, name) {
            return false;
        }
        let lone_undefined_flow = matches!(
            result.get_value_at(node, stmt, root, name),
            Some(NarrowValue::Opaque(arms) | NarrowValue::Base(arms))
                if !arms.is_empty() && ty_difference(db, arms, db.undefined()).is_empty()
        );
        if !lone_undefined_flow {
            return false;
        }
        if expr_rebound_before_read_with(
            body,
            stmt,
            root,
            expr_idx,
            name,
            result,
            &result.arg_rebound_calls,
        ) {
            return false;
        }
        let folded = fold_name(name);
        let is_by_ref = result.by_ref_params.contains(&folded);
        let is_own_module = result.own_module_vars.contains(&folded);
        let is_call_mutable_module = result.call_mutable_module_vars.contains(&folded);
        if (is_by_ref || is_call_mutable_module)
            && !result.not_undefined_mutating_calls.is_empty()
            && expr_hazard_before_read(
                body,
                stmt,
                root,
                expr_idx,
                name,
                &result.shadowed_guards,
                &|node| {
                    expression_holds_call_in_set(body, node, &result.not_undefined_mutating_calls)
                },
            )
        {
            return false;
        }
        if is_by_ref || is_own_module {
            if result.by_ref_params.iter().any(|alias| {
                alias != &folded
                    && expr_rebound_before_read_with(
                        body,
                        stmt,
                        root,
                        expr_idx,
                        alias,
                        result,
                        &result.arg_rebound_calls,
                    )
            }) {
                return false;
            }
            if is_by_ref
                && result.own_module_vars.iter().any(|alias| {
                    alias != &folded
                        && expr_rebound_before_read_with(
                            body,
                            stmt,
                            root,
                            expr_idx,
                            alias,
                            result,
                            &result.arg_rebound_calls,
                        )
                })
            {
                return false;
            }
        }
        true
    }

    /// Indexed equivalent of [`super::narrowed_type_at`] without per-lookup scans of the
    /// whole CFG or expression arena.
    pub fn narrowed_type_at<DB: TypeKernelDb + ?Sized>(
        &self,
        db: &DB,
        result: &NarrowSolution,
        body: &Body,
        expr_idx: ExprIdx,
        name: &Name,
    ) -> Option<TypeId> {
        let (node, stmt, root) = self.site_of(expr_idx)?;
        let arms = result.get_arms_at(node, stmt, root, name)?;
        if expr_rebound_before_read(body, stmt, root, expr_idx, name, result) {
            return None;
        }
        narrowed_expr_type(db, body, expr_idx, arms)
    }

    /// Indexed equivalent of [`refine_by_expr_guards`].
    #[allow(
        clippy::too_many_arguments,
        reason = "the caller supplies flow/base types and the two predicates directly"
    )]
    pub(crate) fn refine_by_expr_guards(
        &self,
        db: &dyn TypeKernelDb,
        body: &Body,
        expr_idx: ExprIdx,
        name: &Name,
        flow_ty: TypeId,
        raw_base: TypeId,
        may_have_been_rebound: &mut dyn FnMut(&Name, ExprIdx) -> bool,
        guard_shadowed: &mut dyn FnMut(&Name) -> bool,
    ) -> TypeId {
        let root = self
            .site_of(expr_idx)
            .map(|(_, _, root)| root)
            .unwrap_or_else(|| containing_expr_root(body, expr_idx));
        refine_by_expr_guards(
            db,
            body,
            root,
            expr_idx,
            name,
            flow_ty,
            raw_base,
            may_have_been_rebound,
            guard_shadowed,
        )
    }
}

fn collect_expr_tree(
    body: &Body,
    root: ExprIdx,
    node: VertexSite,
    out: &mut FxHashMap<ExprIdx, VertexSite>,
) {
    out.entry(root).or_insert(node);
    for_each_expr_child(body, root, &mut |child| collect_expr_tree(body, child, node, out));
}
