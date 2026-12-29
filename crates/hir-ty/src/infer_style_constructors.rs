use dataflow::reaching_defs::{DefSite, ReachingDefsResult};
use hir_def::body::events::{EvalPoint, WriteKind};

use super::*;

fn is_style_element_name(name: &str) -> bool {
    stdx::case::eq_ignore_case(name, "Цвет")
        || stdx::case::eq_ignore_case(name, "Color")
        || stdx::case::eq_ignore_case(name, "Шрифт")
        || stdx::case::eq_ignore_case(name, "Font")
        || stdx::case::eq_ignore_case(name, "Рамка")
        || stdx::case::eq_ignore_case(name, "Border")
}

fn is_style_element_new(body: &Body, expr: &Expr) -> bool {
    match expr {
        Expr::New { type_name: Some(name), .. } => is_style_element_name(name.as_str()),
        Expr::New { type_name: None, args } => args
            .first()
            .is_some_and(|arg| matches!(body.expr_idx(*arg), Expr::Literal(Literal::String(s)) if is_style_element_name(s))),
        _ => false,
    }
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
    defs: &ReachingDefsResult,
    var_name: &str,
    point: EvalPoint,
) -> Option<Vec<dataflow::reaching_defs::Definition>> {
    match point {
        EvalPoint::Stmt(stmt) => defs.defs_for_var_at_stmt(var_name, stmt),
        EvalPoint::Header(header) => defs.defs_for_var_at_header(var_name, header),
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
                (is_style_element_new(&self.body, expr) && !self.body.is_torn_expression(id))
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
            require_known_on_every_path: true,
            ..PathWalk::default()
        };

        let mut proven = Vec::new();
        for new_expr in candidates {
            if self.constructor_decorates_spreadsheet(new_expr, local_writes, &own_defs, &mut walk)
            {
                proven.push(new_expr);
            }
        }
        proven.sort_unstable_by_key(|id| id.into_raw());
        proven.into_boxed_slice()
    }

    fn constructor_decorates_spreadsheet(
        &self,
        new_expr: ExprId,
        local_writes: &FxHashSet<ExprId>,
        own_defs: &ReachingDefsResult,
        walk: &mut PathWalk,
    ) -> bool {
        let Some((assign_stmt, target)) = self.assign_storing(new_expr) else {
            return false;
        };
        if self.body.is_torn_expression(target) {
            return false;
        }
        match self.body.expr(target) {
            Expr::Field { .. } => self.is_spreadsheet_property_target(target, walk),
            Expr::Path(var_name) => {
                if !local_writes.contains(&target)
                    || self.param_names.contains(&NormName::intern(var_name.as_str()))
                {
                    return false;
                }
                self.all_reached_reads_decorate_spreadsheet(assign_stmt, var_name, own_defs, walk)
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

    fn is_spreadsheet_property_target(&self, target: ExprId, walk: &mut PathWalk) -> bool {
        if self.body.is_torn_expression(target) {
            return false;
        }
        let Expr::Field { base, .. } = self.body.expr(target) else {
            return false;
        };
        let base = ExprId::from_idx(*base);
        if self.body.is_torn_expression(base) {
            return false;
        }
        self.types_on_every_path(base, walk)
            .is_some_and(|types| types_are_spreadsheet_parts(self.db, &types))
    }

    fn all_reached_reads_decorate_spreadsheet(
        &self,
        assign_stmt: StmtId,
        var_name: &Name,
        own_defs: &ReachingDefsResult,
        walk: &mut PathWalk,
    ) -> bool {
        let mut reached_reads = 0usize;
        for stmt_events in own_defs.events().stmts() {
            if stmt_events.execute {
                let Some(defs) = own_defs.defs_for_var_at_stmt(var_name.as_str(), stmt_events.stmt)
                else {
                    if stmt_events
                        .roots
                        .first()
                        .is_some_and(|r| own_defs.proves_unreachable(r.root))
                    {
                        continue;
                    }
                    return false;
                };
                if defs
                    .iter()
                    .any(|def| def.def_site == DefSite::Assignment(assign_stmt.into_raw()))
                {
                    return false;
                }
            }
            for root in stmt_events.roots.iter() {
                for &node in root.nodes.iter() {
                    if stmt_events
                        .write
                        .is_some_and(|w| w.kind == WriteKind::Direct && w.target == node)
                    {
                        continue;
                    }
                    if !matches!(self.body.expr(node), Expr::Path(name) if name.eq_ignore_case(var_name))
                    {
                        continue;
                    }
                    let Some(defs) = defs_at_point(own_defs, var_name.as_str(), root.point) else {
                        if own_defs.proves_unreachable(node) {
                            continue;
                        }
                        return false;
                    };
                    if !defs
                        .iter()
                        .any(|def| def.def_site == DefSite::Assignment(assign_stmt.into_raw()))
                    {
                        continue;
                    }
                    reached_reads += 1;
                    let EvalPoint::Stmt(sink_stmt) = root.point else {
                        return false;
                    };
                    let Stmt::Assign { target: sink_target, value: sink_value } =
                        self.body.stmt(sink_stmt)
                    else {
                        return false;
                    };
                    if !yields_non_torn(&self.body, ExprId::from_idx(*sink_value), node)
                        || !self
                            .is_spreadsheet_property_target(ExprId::from_idx(*sink_target), walk)
                    {
                        return false;
                    }
                }
            }
        }
        reached_reads > 0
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
        let empty_union = db.intern_type(TypeKind::Union(Arc::from([])));
        let only_undefined = db.intern_type(TypeKind::Union(Arc::from([undefined])));
        let range_or_undefined = db.intern_type(TypeKind::Union(Arc::from([undefined, range])));
        let range_or_string = db.intern_type(TypeKind::Union(Arc::from([range, string])));

        assert!(!is_spreadsheet_part_type(&db, empty_union));
        assert!(!is_spreadsheet_part_type(&db, only_undefined));
        assert!(!is_spreadsheet_part_type(&db, undefined));
        assert!(is_spreadsheet_part_type(&db, range));
        assert!(is_spreadsheet_part_type(&db, range_or_undefined));
        assert!(!is_spreadsheet_part_type(&db, range_or_string));
    }
}
