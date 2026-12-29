use dataflow::reaching_defs::{DefSite, ReachingDefsResult, StatementReadIndex};
use hir_def::body::events::{EvalPoint, WriteKind};
use hir_def::body::lower::{is_auto_style_element_type, is_style_element_type};

use super::*;

fn is_style_element_candidate(body: &Body, expr: &Expr) -> bool {
    let (name, expected_auto_args, args) = match expr {
        Expr::New { type_name: Some(name), args } => (name.as_str(), 0usize, args),
        Expr::New { type_name: None, args } => {
            let Some(first) = args.first() else { return false };
            let Expr::Literal(Literal::String(name)) = body.expr_idx(*first) else {
                return false;
            };
            (name.as_str(), 1usize, args)
        }
        _ => return false,
    };
    if !is_style_element_type(name) {
        return false;
    }
    !(is_auto_style_element_type(name) && args.len() == expected_auto_args)
}

fn is_eval_call(body: &Body, expr: ExprId) -> bool {
    let Expr::Call { callee, .. } = body.expr(expr) else { return false };
    matches!(
        body.expr_idx(*callee),
        Expr::Path(name)
            if stdx::case::eq_ignore_case(name.as_str(), "Вычислить")
                || stdx::case::eq_ignore_case(name.as_str(), "Eval")
    )
}

/// Whether every non-`Undefined` member of `id` is a spreadsheet document or a part of one
/// (cell range, drawing, header or footer), with at least one such member present.
pub(crate) fn is_spreadsheet_part_type(db: &dyn TypeKernelDb, id: TypeId) -> bool {
    const PARTS: [(&str, &str); 4] = [
        ("ТабличныйДокумент", "SpreadsheetDocument"),
        ("ОбластьЯчеекТабличногоДокумента", "SpreadsheetDocumentRange"),
        ("РисунокТабличногоДокумента", "SpreadsheetDocumentDrawing"),
        ("КолонтитулТабличногоДокумента", "SpreadsheetDocumentHeaderFooter"),
    ];
    match db.lookup_type(id) {
        TypeKind::PlatformObject(object) => PARTS.iter().any(|(ru, en)| {
            stdx::case::eq_ignore_case(&object.name, ru)
                || stdx::case::eq_ignore_case(&object.name, en)
        }),
        TypeKind::Union(members) => {
            let mut saw_part = false;
            for &member in members.iter() {
                if matches!(db.lookup_type(member), TypeKind::Undefined) {
                    continue;
                }
                if !is_spreadsheet_part_type(db, member) {
                    return false;
                }
                saw_part = true;
            }
            saw_part
        }
        _ => false,
    }
}

fn types_are_spreadsheet_parts(db: &dyn TypeKernelDb, types: &[TypeId]) -> bool {
    let mut saw_part = false;
    for &ty in types {
        if matches!(db.lookup_type(ty), TypeKind::Undefined) {
            continue;
        }
        if !is_spreadsheet_part_type(db, ty) {
            return false;
        }
        saw_part = true;
    }
    saw_part
}

/// Whether `expr` yields `wanted` directly or through non-torn `?(…)` branches.
fn yields_non_torn(body: &Body, expr: ExprId, wanted: ExprId) -> bool {
    if body.is_torn_expression(expr) {
        return false;
    }
    if expr == wanted {
        return true;
    }
    matches!(
        body.expr(expr),
        Expr::Ternary { then_expr, else_expr, .. }
            if yields_non_torn(body, ExprId::from_idx(*then_expr), wanted)
                || yields_non_torn(body, ExprId::from_idx(*else_expr), wanted)
    )
}

fn defs_at_point(
    own_defs: &ReachingDefsResult,
    read_index: &StatementReadIndex,
    var_name: &str,
    point: EvalPoint,
) -> Option<Vec<dataflow::reaching_defs::Definition>> {
    match point {
        EvalPoint::Stmt(stmt) => read_index.before(var_name, stmt),
        EvalPoint::Header(header) => own_defs.defs_for_var_at_header(var_name, header),
    }
}

struct VarUseSummary {
    /// Reads reached by each assignment statement, stored as `(read_expr, read_point)`.
    reads_by_def: FxHashMap<StmtId, Vec<(ExprId, EvalPoint)>>,
    /// Assignment statements whose value may be read dynamically by `Выполнить` or `Вычислить`/`Eval`.
    dynamic_tainted_defs: FxHashSet<StmtId>,
    /// True if any reachable read or dynamic-eval point could not have its reaching defs proved.
    has_unproved_point: bool,
}

struct LocalFlowIndex {
    read_index: StatementReadIndex,
    /// Per variable: `(read_expr, read_point)` for every non-direct-write `Expr::Path`.
    reads_by_var: FxHashMap<NormName, Vec<(ExprId, EvalPoint)>>,
    /// Points where `Stmt::Execute` or `Вычислить`/`Eval` can inspect local variables by name.
    dynamic_eval_points: Vec<(EvalPoint, Option<ExprId>)>,
    /// Per variable inverted map built at most once per variable name.
    var_summaries: FxHashMap<NormName, VarUseSummary>,
}

impl LocalFlowIndex {
    fn new(body: &Body, own_defs: Arc<ReachingDefsResult>) -> Self {
        let mut reads_by_var: FxHashMap<NormName, Vec<(ExprId, EvalPoint)>> = FxHashMap::default();
        let mut dynamic_eval_points = Vec::new();
        for stmt_events in own_defs.events().stmts() {
            if stmt_events.execute {
                let sample = stmt_events.roots.first().map(|r| r.root);
                dynamic_eval_points.push((EvalPoint::Stmt(stmt_events.stmt), sample));
            }
            for root in stmt_events.roots.iter() {
                let mut root_has_eval = false;
                for &node in root.nodes.iter() {
                    if !root_has_eval && is_eval_call(body, node) {
                        dynamic_eval_points.push((root.point, Some(node)));
                        root_has_eval = true;
                    }
                    if stmt_events
                        .write
                        .is_some_and(|w| w.kind == WriteKind::Direct && w.target == node)
                    {
                        continue;
                    }
                    if let Expr::Path(name) = body.expr(node) {
                        reads_by_var
                            .entry(NormName::intern(name.as_str()))
                            .or_default()
                            .push((node, root.point));
                    }
                }
            }
        }
        let read_index = StatementReadIndex::new(own_defs);
        Self { read_index, reads_by_var, dynamic_eval_points, var_summaries: FxHashMap::default() }
    }

    fn summary_for(&mut self, var_name: &Name, own_defs: &ReachingDefsResult) -> &VarUseSummary {
        let key = NormName::intern(var_name.as_str());
        self.var_summaries.entry(key).or_insert_with(|| {
            let mut summary = VarUseSummary {
                reads_by_def: FxHashMap::default(),
                dynamic_tainted_defs: FxHashSet::default(),
                has_unproved_point: false,
            };
            for &(point, sample_expr) in &self.dynamic_eval_points {
                let Some(defs) =
                    defs_at_point(own_defs, &self.read_index, var_name.as_str(), point)
                else {
                    if sample_expr.is_some_and(|e| own_defs.proves_unreachable(e)) {
                        continue;
                    }
                    summary.has_unproved_point = true;
                    return summary;
                };
                for def in defs {
                    if let DefSite::Assignment(raw) = def.def_site {
                        summary.dynamic_tainted_defs.insert(StmtId::from_raw(raw));
                    }
                }
            }
            if let Some(reads) = self.reads_by_var.get(&key) {
                for &(node, point) in reads {
                    let Some(defs) =
                        defs_at_point(own_defs, &self.read_index, var_name.as_str(), point)
                    else {
                        if own_defs.proves_unreachable(node) {
                            continue;
                        }
                        summary.has_unproved_point = true;
                        return summary;
                    };
                    for def in defs {
                        if let DefSite::Assignment(raw) = def.def_site {
                            summary
                                .reads_by_def
                                .entry(StmtId::from_raw(raw))
                                .or_default()
                                .push((node, point));
                        }
                    }
                }
            }
            summary
        })
    }
}

impl<'db> InferenceContext<'db> {
    /// Style constructors (`Новый Цвет/Шрифт/Рамка`) proven to go exclusively to properties of a
    /// spreadsheet document or its parts on every reaching path (directly or through a private
    /// local variable). Sorted for binary search.
    pub(super) fn spreadsheet_style_constructors(
        &mut self,
        local_writes: &FxHashSet<ExprId>,
    ) -> Box<[ExprId]> {
        let candidates: Vec<ExprId> = self
            .body
            .exprs_iter()
            .filter_map(|(id, expr)| {
                (is_style_element_candidate(&self.body, expr) && !self.body.is_torn_expression(id))
                    .then_some(id)
            })
            .collect();
        if candidates.is_empty() || hir_def::body::events::hir_suppressed(&self.body) {
            return Box::default();
        }
        let Some(own_defs) = self.executable_reaching_defs() else {
            return Box::default();
        };
        self.global_export_map();
        let mut walk = PathWalk {
            inferred_leaves: true,
            own_defs: Some(Arc::clone(&own_defs)),
            weigh_possible_writes: true,
            reject_shared_vars: true,
            reject_by_ref_params: true,
            reject_torn_exprs: true,
            require_known_on_every_path: true,
            ..PathWalk::default()
        };
        let mut local_flow: Option<LocalFlowIndex> = None;

        let mut proven = Vec::new();
        for new_expr in candidates {
            if self.constructor_decorates_spreadsheet(
                new_expr,
                local_writes,
                &own_defs,
                &mut local_flow,
                &mut walk,
            ) {
                proven.push(new_expr);
            }
        }
        proven.sort_unstable_by_key(|id| id.into_raw());
        proven.into_boxed_slice()
    }

    fn constructor_decorates_spreadsheet(
        &mut self,
        new_expr: ExprId,
        local_writes: &FxHashSet<ExprId>,
        own_defs: &Arc<ReachingDefsResult>,
        local_flow: &mut Option<LocalFlowIndex>,
        walk: &mut PathWalk,
    ) -> bool {
        let Some((assign_stmt, target)) = self.assign_storing(new_expr) else {
            return false;
        };
        if self.body.is_torn_expression(target) {
            return false;
        }
        match self.body.expr(target).clone() {
            Expr::Field { .. } => self.is_spreadsheet_property_target(target, walk),
            Expr::Path(var_name) => {
                // Any torn `#Если` in the body drops alternate branches, so an unseen read of the
                // local variable could exist outside the surviving AST.
                if self.body.has_torn_conditionals()
                    || !local_writes.contains(&target)
                    || self.param_names.contains(&NormName::intern(var_name.as_str()))
                {
                    return false;
                }
                let flow = local_flow
                    .get_or_insert_with(|| LocalFlowIndex::new(&self.body, Arc::clone(own_defs)));
                let summary = flow.summary_for(&var_name, own_defs);
                if summary.has_unproved_point || summary.dynamic_tainted_defs.contains(&assign_stmt)
                {
                    return false;
                }
                let Some(reads) = summary.reads_by_def.get(&assign_stmt) else {
                    return false;
                };
                if reads.is_empty() {
                    return false;
                }
                let reads: Vec<(ExprId, EvalPoint)> = reads.clone();
                reads.into_iter().all(|(node, point)| {
                    let EvalPoint::Stmt(sink_stmt) = point else {
                        return false;
                    };
                    let Stmt::Assign { target: sink_target, value: sink_value } =
                        *self.body.stmt(sink_stmt)
                    else {
                        return false;
                    };
                    yields_non_torn(&self.body, ExprId::from_idx(sink_value), node)
                        && self.is_spreadsheet_property_target(ExprId::from_idx(sink_target), walk)
                })
            }
            _ => false,
        }
    }

    fn assign_storing(&self, expr: ExprId) -> Option<(StmtId, ExprId)> {
        self.body.stmts_iter().find_map(|(stmt_id, stmt)| match stmt {
            Stmt::Assign { target, value }
                if yields_non_torn(&self.body, ExprId::from_idx(*value), expr) =>
            {
                Some((stmt_id, ExprId::from_idx(*target)))
            }
            _ => None,
        })
    }

    fn is_spreadsheet_property_target(&mut self, target: ExprId, walk: &mut PathWalk) -> bool {
        if self.body.is_torn_expression(target) {
            return false;
        }
        let Expr::Field { base, .. } = *self.body.expr(target) else {
            return false;
        };
        let base = ExprId::from_idx(base);
        if self.body.is_torn_expression(base) || self.receiver_may_hold_open_result(base) {
            return false;
        }
        self.types_on_every_path(base, walk)
            .is_some_and(|types| types_are_spreadsheet_parts(self.db, &types))
    }
}

#[cfg(test)]
mod tests {
    use super::is_spreadsheet_part_type;
    use bsl_types::builders::Builders;
    use bsl_types::intern::TypeKernelDb;
    use bsl_types::kind::TypeKind;
    use bsl_types::testing::InMemoryDb;
    use std::sync::Arc;

    #[test]
    fn union_requires_at_least_one_spreadsheet_part_and_rejects_other_types() {
        let db = InMemoryDb::new();
        let undefined = db.intern_type(TypeKind::Undefined);
        let string = db.string(None, false);
        let range = db.platform_object("ОбластьЯчеекТабличногоДокумента".to_string());
        let undefined_or_string = db.intern_type(TypeKind::Union(Arc::from([undefined, string])));
        let range_or_undefined = db.intern_type(TypeKind::Union(Arc::from([undefined, range])));
        let range_or_string = db.intern_type(TypeKind::Union(Arc::from([range, string])));

        assert!(matches!(db.lookup_type(undefined_or_string), TypeKind::Union(_)));
        assert!(matches!(db.lookup_type(range_or_undefined), TypeKind::Union(_)));
        assert!(matches!(db.lookup_type(range_or_string), TypeKind::Union(_)));
        assert!(!is_spreadsheet_part_type(&db, db.unknown()));
        assert!(!is_spreadsheet_part_type(&db, undefined));
        assert!(!is_spreadsheet_part_type(&db, undefined_or_string));
        assert!(is_spreadsheet_part_type(&db, range));
        assert!(is_spreadsheet_part_type(&db, range_or_undefined));
        assert!(!is_spreadsheet_part_type(&db, range_or_string));
    }
}
