use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::{eq_ignore_case, CaseExt};
use syntax::ast::AstNode;
use syntax::SyntaxKind;
use text_size::TextRange;

use super::context::LoweringContext;
use super::diagnostics::direct_operands;
use crate::diagnostics::{GroupingErrorKind, SdblDiagnostic};
use crate::hir::{
    BinaryOp, ExprHir, FunctionKind, InValues, Name, ResolvedTable, SdblHir, TableRef, UnaryOp,
};
use crate::types::{MdoRef, SdblType};

impl LoweringContext<'_> {
    /// Runs current-level semantic checks on a lowered `SELECT` query:
    /// - `IN (SELECT ...)` operand/column arity;
    /// - aggregate placement in `WHERE` / `JOIN ON` and ungrouped fields;
    /// - expression type compatibility in comparisons, `LIKE`, `BETWEEN`, boolean conditions,
    ///   and numeric aggregates.
    pub(super) fn check_query_semantics(
        &mut self,
        hir: &SdblHir,
        query_ast: &syntax::ast::SdblQuery,
    ) {
        if self.graph_only || !self.syntax_clean {
            return;
        }
        self.check_in_subquery_arity(hir);
        self.check_grouping_and_aggregates(hir, query_ast);
        self.check_expression_types(hir);
    }

    fn check_in_subquery_arity(&mut self, hir: &SdblHir) {
        let mut cache = FxHashMap::default();
        for_each_level_expr(hir, &mut |expr| {
            self.walk_in_subquery_arity(expr, &mut cache);
        });
    }

    fn walk_in_subquery_arity(
        &mut self,
        expr: &ExprHir,
        cache: &mut FxHashMap<*const SdblHir, Option<usize>>,
    ) {
        if let ExprHir::In { expr: lhs, values: InValues::Subquery(subquery), .. } = expr {
            self.walk_in_subquery_arity(lhs, cache);
            let expected = match lhs.as_ref() {
                ExprHir::Tuple { elements, .. } => elements.len(),
                _ => 1,
            };
            if expected == 0 {
                return;
            }
            let Some(actual) = super::union::select_column_count(subquery, cache) else {
                return;
            };
            if actual != expected {
                let fields = &subquery.select.fields;
                let range = if actual > expected
                    && fields.get(expected).is_some()
                    && !fields[..=expected].iter().any(|f| f.is_asterisk)
                {
                    fields[expected].range
                } else if let (Some(first), Some(last)) = (fields.first(), fields.last()) {
                    TextRange::new(first.range.start(), last.range.end())
                } else {
                    subquery.range
                };
                let mut params = Vec::new();
                let mut seen_names = FxHashSet::default();
                collect_lhs_parameters(lhs, &mut seen_names, &mut params);
                let mut visited = FxHashSet::default();
                super::union::collect_unaliased_parameters(
                    subquery,
                    &mut visited,
                    &mut seen_names,
                    &mut params,
                );
                for union_member in &subquery.unions {
                    super::union::collect_unaliased_parameters(
                        &union_member.query,
                        &mut visited,
                        &mut seen_names,
                        &mut params,
                    );
                }
                self.diagnostics.push(SdblDiagnostic::InSubqueryFieldCountMismatch {
                    expected,
                    actual,
                    parameters: Arc::from(params),
                    range,
                });
            }
            return;
        }
        for child in direct_operands(expr) {
            self.walk_in_subquery_arity(child, cache);
        }
    }

    fn check_grouping_and_aggregates(&mut self, hir: &SdblHir, query_ast: &syntax::ast::SdblQuery) {
        if let Some(where_expr) = &hir.where_clause {
            self.check_no_aggregates_in_expr(where_expr, false);
        }
        for join in &hir.joins {
            if let Some(cond) = &join.condition {
                self.check_no_aggregates_in_expr(cond, true);
            }
        }

        // DCS `{...}` extensions can inject or rewrite `GROUP BY` externally.
        if query_ast.syntax().descendants().any(|n| n.kind() == SyntaxKind::SDBL_QUERY_EXTENSION) {
            return;
        }

        let aggregates_rows = hir.group_by.is_some()
            || hir.select.fields.iter().any(|f| !f.is_asterisk && expr_has_aggregate(&f.expr))
            || hir.having.as_ref().is_some_and(expr_has_aggregate);
        if !aggregates_rows {
            return;
        }

        let group_exprs = hir.group_by.as_ref().map(|g| g.exprs.as_slice()).unwrap_or(&[]);

        for field in &hir.select.fields {
            if field.has_parse_error {
                continue;
            }
            if field.is_asterisk {
                self.check_grouped_asterisk(field, group_exprs, hir);
                continue;
            }
            self.check_ungrouped_refs(&field.expr, group_exprs, hir);
        }
        if let Some(having) = &hir.having {
            self.check_ungrouped_refs(having, group_exprs, hir);
        }
    }

    /// Checks known named columns expanded from `*` / `Source.*` over a derived table when the
    /// query groups or aggregates rows. Unenumerable sources stay silent.
    fn check_grouped_asterisk(
        &mut self,
        field: &crate::hir::FieldHir,
        group_exprs: &[ExprHir],
        hir: &SdblHir,
    ) {
        let source = match field.asterisk_qualifier.as_deref() {
            Some(qualifier) => super::resolve_unique_source(hir, qualifier),
            None if hir.from.len() == 1 && hir.joins.is_empty() => Some(&hir.from[0]),
            None => None,
        };
        let Some(table) = source else {
            return;
        };
        let is_enumerable = !table.subquery.is_empty()
            || self
                .scope
                .find_temp_table(table.full_name.as_str())
                .is_some_and(|tt| tt.schema_complete);
        if !is_enumerable {
            return;
        }
        let Some(ResolvedTable::TempTable { fields, .. }) = table.metadata.as_ref() else {
            return;
        };
        let alias = table.binding_name();
        for col in fields {
            if col.provisional {
                continue;
            }
            let parts = [Name::from(alias), Name::from(col.name.as_str())];
            if !column_ref_covered_by_group(&parts, group_exprs, hir, &self.scope) {
                let field_name = if alias.is_empty() {
                    col.name.clone()
                } else {
                    format!("{alias}.{}", col.name)
                };
                self.diagnostics.push(SdblDiagnostic::GroupingError {
                    kind: GroupingErrorKind::FieldNotInGroupBy { field_name },
                    range: field.range,
                });
            }
        }
    }

    fn check_no_aggregates_in_expr(&mut self, expr: &ExprHir, in_join_on: bool) {
        if let ExprHir::FunctionCall { function, range, .. } = expr {
            if function.is_aggregate() {
                let function_name = function.name_ru().to_string();
                let kind = if in_join_on {
                    GroupingErrorKind::AggregateInJoinOn { function_name }
                } else {
                    GroupingErrorKind::AggregateInWhere { function_name }
                };
                self.diagnostics.push(SdblDiagnostic::GroupingError { kind, range: *range });
                return;
            }
        }
        for child in direct_operands(expr) {
            self.check_no_aggregates_in_expr(child, in_join_on);
        }
    }

    fn check_ungrouped_refs(&mut self, expr: &ExprHir, group_exprs: &[ExprHir], hir: &SdblHir) {
        if group_exprs.iter().any(|g| exprs_structurally_equal(expr, g, hir, &self.scope)) {
            return;
        }
        match expr {
            ExprHir::ColumnRef { parts, range, .. } => {
                // Correlated reference to an enclosing query's source acts as a constant at the
                // inner query's grouping level.
                if self.scope.is_outer_correlated_column(parts) {
                    return;
                }
                // In 1C SDBL, grouping by a reference (`T.Ref`) also covers attributes
                // dereferenced through it (`T.Ref.Description`).
                if column_ref_covered_by_group(parts, group_exprs, hir, &self.scope) {
                    return;
                }
                let field_name = parts.iter().map(|p| p.as_str()).collect::<Vec<_>>().join(".");
                self.diagnostics.push(SdblDiagnostic::GroupingError {
                    kind: GroupingErrorKind::FieldNotInGroupBy { field_name },
                    range: *range,
                });
            }
            ExprHir::FunctionCall { function, args, .. } => {
                // Aggregates consume ungrouped columns; `VALUE(...)` and `TYPE(...)` carry
                // constant metadata paths rather than table columns.
                if function.is_aggregate()
                    || matches!(function, FunctionKind::Value | FunctionKind::Type)
                {
                    return;
                }
                let skip_arg = period_unit_arg_index(function);
                for (idx, arg) in args.iter().enumerate() {
                    if skip_arg == Some(idx) {
                        continue;
                    }
                    self.check_ungrouped_refs(arg, group_exprs, hir);
                }
            }
            ExprHir::InlineTable { .. } => {}
            _ => {
                for child in direct_operands(expr) {
                    self.check_ungrouped_refs(child, group_exprs, hir);
                }
            }
        }
    }

    fn check_expression_types(&mut self, hir: &SdblHir) {
        if let Some(where_expr) = &hir.where_clause {
            self.check_boolean_condition(where_expr, "условии ГДЕ");
        }
        if let Some(having) = &hir.having {
            self.check_boolean_condition(having, "условии ИМЕЮЩИЕ");
        }
        for join in &hir.joins {
            if let Some(cond) = &join.condition {
                self.check_boolean_condition(cond, "условии соединения ПО");
            }
        }
        for_each_level_expr(hir, &mut |expr| {
            self.walk_expression_types(expr);
        });
    }

    fn check_boolean_condition(&mut self, expr: &ExprHir, context: &str) {
        let ty = expr.ty();
        if !ty.is_unknown_or_error() && !ty.is_compatible_with(&SdblType::Boolean) {
            self.diagnostics.push(SdblDiagnostic::TypeMismatch {
                expected: SdblType::Boolean,
                actual: ty.clone(),
                context: context.to_string(),
                range: expr.range(),
            });
        }
    }

    fn walk_expression_types(&mut self, expr: &ExprHir) {
        match expr {
            ExprHir::BinaryOp { lhs, op, rhs, .. } => {
                if op.is_logical() {
                    self.check_boolean_condition(lhs, "логической операции");
                    self.check_boolean_condition(rhs, "логической операции");
                } else if op.is_comparison()
                    && !lhs.ty().is_unlimited_string()
                    && !rhs.ty().is_unlimited_string()
                    && !lhs.ty().is_unknown_or_error()
                    && !rhs.ty().is_unknown_or_error()
                    && !lhs.ty().is_compatible_with(rhs.ty())
                {
                    self.diagnostics.push(SdblDiagnostic::TypeMismatch {
                        expected: lhs.ty().clone(),
                        actual: rhs.ty().clone(),
                        context: format!("операции сравнения «{}»", comparison_op_symbol(*op)),
                        range: rhs.range(),
                    });
                }
            }
            ExprHir::UnaryOp { op: UnaryOp::Not, expr: inner, .. } => {
                self.check_boolean_condition(inner, "операции НЕ");
            }
            ExprHir::Case { operand: None, when_clauses, .. } => {
                for clause in when_clauses {
                    self.check_boolean_condition(&clause.condition, "условии КОГДА");
                }
            }
            ExprHir::Like { expr: lhs, pattern, escape, .. } => {
                self.check_string_operand(lhs, "левом операнде операции ПОДОБНО");
                self.check_string_operand(pattern, "шаблоне операции ПОДОБНО");
                if let Some(esc) = escape {
                    self.check_string_operand(esc, "спецсимволе операции ПОДОБНО");
                }
            }
            ExprHir::Between { expr: val, low, high, .. } => {
                if !val.ty().is_unknown_or_error() && !val.ty().is_unlimited_string() {
                    if !low.ty().is_unknown_or_error()
                        && !low.ty().is_unlimited_string()
                        && !val.ty().is_compatible_with(low.ty())
                    {
                        self.diagnostics.push(SdblDiagnostic::TypeMismatch {
                            expected: val.ty().clone(),
                            actual: low.ty().clone(),
                            context: "операции МЕЖДУ".to_string(),
                            range: low.range(),
                        });
                    }
                    if !high.ty().is_unknown_or_error()
                        && !high.ty().is_unlimited_string()
                        && !val.ty().is_compatible_with(high.ty())
                    {
                        self.diagnostics.push(SdblDiagnostic::TypeMismatch {
                            expected: val.ty().clone(),
                            actual: high.ty().clone(),
                            context: "операции МЕЖДУ".to_string(),
                            range: high.range(),
                        });
                    }
                }
            }
            ExprHir::FunctionCall {
                function: function @ (FunctionKind::Sum | FunctionKind::Avg),
                args,
                ..
            } => {
                if let Some(arg) = args.first() {
                    let ty = arg.ty();
                    if !ty.is_unknown_or_error()
                        && !ty.is_unlimited_string()
                        && !ty.is_compatible_with(&SdblType::number())
                    {
                        self.diagnostics.push(SdblDiagnostic::TypeMismatch {
                            expected: SdblType::number(),
                            actual: ty.clone(),
                            context: format!("аргументе функции {}", function.name_ru()),
                            range: arg.range(),
                        });
                    }
                }
            }
            _ => {}
        }

        for child in direct_operands(expr) {
            self.walk_expression_types(child);
        }
    }

    fn check_string_operand(&mut self, expr: &ExprHir, context: &str) {
        let ty = expr.ty();
        if !ty.is_unknown_or_error() && !ty.is_compatible_with(&SdblType::string()) {
            self.diagnostics.push(SdblDiagnostic::TypeMismatch {
                expected: SdblType::string(),
                actual: ty.clone(),
                context: context.to_string(),
                range: expr.range(),
            });
        }
    }
}

fn collect_lhs_parameters(lhs: &ExprHir, seen_names: &mut FxHashSet<Name>, out: &mut Vec<Name>) {
    match lhs {
        ExprHir::Parameter { name, .. } => {
            if seen_names.insert(name.clone()) {
                out.push(name.clone());
            }
        }
        ExprHir::Tuple { elements, .. } => {
            for elem in elements {
                collect_lhs_parameters(elem, seen_names, out);
            }
        }
        _ => {}
    }
}

fn comparison_op_symbol(op: BinaryOp) -> &'static str {
    match op {
        BinaryOp::Eq => "=",
        BinaryOp::Ne => "<>",
        BinaryOp::Lt => "<",
        BinaryOp::Le => "<=",
        BinaryOp::Gt => ">",
        BinaryOp::Ge => ">=",
        _ => "=",
    }
}

fn expr_has_aggregate(expr: &ExprHir) -> bool {
    if let ExprHir::FunctionCall { function, .. } = expr {
        if function.is_aggregate() {
            return true;
        }
    }
    direct_operands(expr).into_iter().any(expr_has_aggregate)
}

fn for_each_level_expr(hir: &SdblHir, f: &mut impl FnMut(&ExprHir)) {
    for expr in hir.level_exprs() {
        f(expr);
    }
    for table in hir.all_tables() {
        for param in &table.virtual_table_params {
            f(param);
        }
    }
}

/// Matches a leading source qualifier of `parts` against a table in `hir`:
/// either the full unaliased metadata path (`Справочник.Товары.Код`), or a single-segment
/// alias/short table name (`Т.Код` / `Товары.Код`).
fn find_source_prefix<'a>(
    parts: &'a [Name],
    hir: &'a SdblHir,
) -> Option<(&'a TableRef, &'a [Name])> {
    for table in hir.all_tables() {
        if crate::scope::table_matches_full_path_prefix(table, parts) {
            return Some((table, &parts[table.parts.len()..]));
        }
    }
    if parts.len() >= 2 {
        if let Some(source) = super::resolve_unique_source(hir, parts[0].as_str()) {
            return Some((source, &parts[1..]));
        }
    }
    None
}

/// Canonical `(source_table, field_chain)` for a `ColumnRef` inside `hir`.
fn normalize_column_ref<'a>(
    parts: &'a [Name],
    hir: &'a SdblHir,
) -> (Option<&'a TableRef>, &'a [Name]) {
    if let Some((source, rest)) = find_source_prefix(parts, hir) {
        return (Some(source), rest);
    }
    if parts.len() == 1 {
        if hir.from.len() == 1 && hir.joins.is_empty() {
            return (Some(&hir.from[0]), parts);
        }
        let mut owners = hir.all_tables().filter(|t| {
            t.metadata.as_ref().is_some_and(|m| m.find_field(parts[0].as_str()).is_some())
        });
        if let (Some(owner), None) = (owners.next(), owners.next()) {
            return (Some(owner), parts);
        }
    }
    (None, parts)
}

fn sources_compatible(a: Option<&TableRef>, b: Option<&TableRef>) -> bool {
    match (a, b) {
        (Some(sa), Some(sb)) => std::ptr::eq(sa, sb),
        // When metadata is unavailable, an unqualified reference cannot be disproven against a
        // known source alias of the same query.
        (None, Some(_)) | (Some(_), None) | (None, None) => true,
    }
}

fn column_refs_equal(pa: &[Name], pb: &[Name], hir: &SdblHir, scope: &crate::Scope<'_>) -> bool {
    if pa.len() == pb.len()
        && pa.iter().zip(pb.iter()).all(|(x, y)| eq_ignore_case(x.as_str(), y.as_str()))
    {
        return true;
    }
    let (sa, ca) = normalize_column_ref(pa, hir);
    let (sb, cb) = normalize_column_ref(pb, hir);
    sources_compatible(sa, sb) && scope.field_chains_equivalent(sa.or(sb), ca, cb)
}

fn column_ref_covered_by_group(
    parts: &[Name],
    group_exprs: &[ExprHir],
    hir: &SdblHir,
    scope: &crate::Scope<'_>,
) -> bool {
    let (sa, ca) = normalize_column_ref(parts, hir);
    if ca.is_empty() {
        return false;
    }
    group_exprs.iter().any(|g| {
        let ExprHir::ColumnRef { parts: gp, .. } = g else {
            return false;
        };
        let (sb, cb) = normalize_column_ref(gp, hir);
        !cb.is_empty()
            && ca.len() >= cb.len()
            && sources_compatible(sa, sb)
            && scope.field_chains_equivalent(sa.or(sb), &ca[..cb.len()], cb)
    })
}

fn canonical_function_key(func: &FunctionKind) -> String {
    match func {
        FunctionKind::Unknown(name) => match name.fold_lower().as_str() {
            "началопериода" | "beginofperiod" => "beginofperiod".to_string(),
            "конецпериода" | "endofperiod" => "endofperiod".to_string(),
            "добавитькдате" | "dateadd" => "dateadd".to_string(),
            "разностьдат" | "datediff" | "datedifference" => "datediff".to_string(),
            "датавремя" | "datetime" => "datetime".to_string(),
            "квартал" | "quarter" => "quarter".to_string(),
            "деньгода" | "dayofyear" => "dayofyear".to_string(),
            "неделя" | "week" => "week".to_string(),
            "деньнедели" | "weekday" => "weekday".to_string(),
            "час" | "hour" => "hour".to_string(),
            "минута" | "minute" => "minute".to_string(),
            "секунда" | "second" => "second".to_string(),
            "декада" | "tendays" => "tendays".to_string(),
            "полугодие" | "halfyear" => "halfyear".to_string(),
            "лев" | "left" => "left".to_string(),
            "прав" | "right" => "right".to_string(),
            "сокрл" | "triml" => "triml".to_string(),
            "сокрп" | "trimr" => "trimr".to_string(),
            "сокрлп" | "trimall" => "trimall".to_string(),
            "длинастроки" | "stringlength" => "stringlength".to_string(),
            "стрнайти" | "strfind" => "strfind".to_string(),
            "стрзаменить" | "strreplace" => "strreplace".to_string(),
            "строка" | "string" => "string".to_string(),
            "окр" | "round" => "round".to_string(),
            "цел" | "int" => "int".to_string(),
            "типзначения" | "valuetype" => "valuetype".to_string(),
            "представлениессылки" | "refpresentation" => {
                "refpresentation".to_string()
            }
            "уникальныйидентификатор" | "uuid" => "uuid".to_string(),
            "размерхранимыхданных" | "storeddatasize" => {
                "storeddatasize".to_string()
            }
            other => other.to_string(),
        },
        other => other.name_ru().fold_lower(),
    }
}

fn canonical_period_unit(expr: &ExprHir) -> Option<&'static str> {
    let ExprHir::ColumnRef { parts, .. } = expr else {
        return None;
    };
    let [unit] = parts.as_slice() else {
        return None;
    };
    Some(match unit.as_str().fold_lower().as_str() {
        "секунда" | "second" => "second",
        "минута" | "minute" => "minute",
        "час" | "hour" => "hour",
        "день" | "day" => "day",
        "неделя" | "week" => "week",
        "декада" | "tendays" => "tendays",
        "месяц" | "month" => "month",
        "квартал" | "quarter" => "quarter",
        "полугодие" | "halfyear" => "halfyear",
        "год" | "year" => "year",
        _ => return None,
    })
}

fn period_unit_arg_index(func: &FunctionKind) -> Option<usize> {
    match func {
        FunctionKind::BeginOfPeriod | FunctionKind::EndOfPeriod => Some(1),
        FunctionKind::DateDiff => Some(2),
        FunctionKind::Unknown(_) => match canonical_function_key(func).as_str() {
            "beginofperiod" | "endofperiod" | "dateadd" => Some(1),
            "datediff" => Some(2),
            _ => None,
        },
        _ => None,
    }
}

fn mdo_refs_equal(a: &MdoRef, b: &MdoRef) -> bool {
    a.mdo_type == b.mdo_type && eq_ignore_case(&a.name, &b.name)
}

fn option_mdo_refs_equal(a: Option<&MdoRef>, b: Option<&MdoRef>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => mdo_refs_equal(x, y),
        _ => false,
    }
}

fn exprs_structurally_equal(
    a: &ExprHir,
    b: &ExprHir,
    hir: &SdblHir,
    scope: &crate::Scope<'_>,
) -> bool {
    match (a, b) {
        (ExprHir::ColumnRef { parts: pa, .. }, ExprHir::ColumnRef { parts: pb, .. }) => {
            column_refs_equal(pa, pb, hir, scope)
        }
        (
            ExprHir::Literal { value: va, ty: ta, .. },
            ExprHir::Literal { value: vb, ty: tb, .. },
        ) => va == vb && ta == tb,
        (ExprHir::Parameter { name: na, .. }, ExprHir::Parameter { name: nb, .. }) => {
            eq_ignore_case(na.as_str(), nb.as_str())
        }
        (
            ExprHir::BinaryOp { lhs: la, op: oa, rhs: ra, .. },
            ExprHir::BinaryOp { lhs: lb, op: ob, rhs: rb, .. },
        ) => {
            oa == ob
                && exprs_structurally_equal(la, lb, hir, scope)
                && exprs_structurally_equal(ra, rb, hir, scope)
        }
        (ExprHir::UnaryOp { op: oa, expr: ea, .. }, ExprHir::UnaryOp { op: ob, expr: eb, .. }) => {
            oa == ob && exprs_structurally_equal(ea, eb, hir, scope)
        }
        (
            ExprHir::FunctionCall {
                function: fa,
                args: aa,
                member_access: ma,
                cast_target: ca,
                ty: ta,
                ..
            },
            ExprHir::FunctionCall {
                function: fb,
                args: ab,
                member_access: mb,
                cast_target: cb,
                ty: tb,
                ..
            },
        ) => {
            let cast_matches = if matches!(fa, FunctionKind::Cast) {
                option_mdo_refs_equal(ca.as_ref(), cb.as_ref())
                    && (!ma.is_empty() || ta.eq_ignore_case(tb))
            } else {
                option_mdo_refs_equal(ca.as_ref(), cb.as_ref())
            };
            let period_idx = period_unit_arg_index(fa);
            canonical_function_key(fa) == canonical_function_key(fb)
                && cast_matches
                && aa.len() == ab.len()
                && ma.len() == mb.len()
                && aa.iter().zip(ab.iter()).enumerate().all(|(i, (x, y))| {
                    if matches!(fa, FunctionKind::Value | FunctionKind::Type) {
                        if let (
                            ExprHir::ColumnRef { parts: pa, .. },
                            ExprHir::ColumnRef { parts: pb, .. },
                        ) = (x, y)
                        {
                            return metadata_value_paths_equal(pa, pb);
                        }
                    }
                    if period_idx == Some(i) {
                        if let (Some(ua), Some(ub)) =
                            (canonical_period_unit(x), canonical_period_unit(y))
                        {
                            return ua == ub;
                        }
                    }
                    exprs_structurally_equal(x, y, hir, scope)
                })
                && ma.iter().zip(mb.iter()).all(|(x, y)| eq_ignore_case(x.as_str(), y.as_str()))
        }
        (
            ExprHir::Case { operand: oa, when_clauses: wa, else_expr: ea, .. },
            ExprHir::Case { operand: ob, when_clauses: wb, else_expr: eb, .. },
        ) => {
            option_exprs_equal(oa.as_deref(), ob.as_deref(), hir, scope)
                && option_exprs_equal(ea.as_deref(), eb.as_deref(), hir, scope)
                && wa.len() == wb.len()
                && wa.iter().zip(wb.iter()).all(|(x, y)| {
                    exprs_structurally_equal(&x.condition, &y.condition, hir, scope)
                        && exprs_structurally_equal(&x.result, &y.result, hir, scope)
                })
        }
        (
            ExprHir::IsNull { expr: ea, negated: na, .. },
            ExprHir::IsNull { expr: eb, negated: nb, .. },
        ) => na == nb && exprs_structurally_equal(ea, eb, hir, scope),
        (
            ExprHir::Refs { expr: ea, target: ta, .. },
            ExprHir::Refs { expr: eb, target: tb, .. },
        ) => {
            option_mdo_refs_equal(ta.as_ref(), tb.as_ref())
                && exprs_structurally_equal(ea, eb, hir, scope)
        }
        (
            ExprHir::Between { expr: ea, negated: na, low: la, high: ha, .. },
            ExprHir::Between { expr: eb, negated: nb, low: lb, high: hb, .. },
        ) => {
            na == nb
                && exprs_structurally_equal(ea, eb, hir, scope)
                && exprs_structurally_equal(la, lb, hir, scope)
                && exprs_structurally_equal(ha, hb, hir, scope)
        }
        (
            ExprHir::Like { expr: ea, negated: na, pattern: pa, escape: esa, .. },
            ExprHir::Like { expr: eb, negated: nb, pattern: pb, escape: esb, .. },
        ) => {
            na == nb
                && exprs_structurally_equal(ea, eb, hir, scope)
                && exprs_structurally_equal(pa, pb, hir, scope)
                && option_exprs_equal(esa.as_deref(), esb.as_deref(), hir, scope)
        }
        (
            ExprHir::In { expr: ea, negated: na, values: InValues::List(va), .. },
            ExprHir::In { expr: eb, negated: nb, values: InValues::List(vb), .. },
        ) => {
            na == nb
                && va.len() == vb.len()
                && exprs_structurally_equal(ea, eb, hir, scope)
                && va.iter().zip(vb.iter()).all(|(x, y)| exprs_structurally_equal(x, y, hir, scope))
        }
        (ExprHir::Tuple { elements: ea, .. }, ExprHir::Tuple { elements: eb, .. }) => {
            ea.len() == eb.len()
                && ea.iter().zip(eb.iter()).all(|(x, y)| exprs_structurally_equal(x, y, hir, scope))
        }
        _ => false,
    }
}

fn metadata_value_paths_equal(a: &[Name], b: &[Name]) -> bool {
    if a.len() != b.len() || a.is_empty() {
        return false;
    }
    if a.len() == 1 {
        let ta = super::expr::classify_primitive_cast_target(a[0].as_str(), &[]);
        if ta != SdblType::Unknown {
            return ta == super::expr::classify_primitive_cast_target(b[0].as_str(), &[]);
        }
    }
    let head_eq = eq_ignore_case(a[0].as_str(), b[0].as_str())
        || matches!(
            (
                a[0].as_str().parse::<bsl_metadata::MdoType>(),
                b[0].as_str().parse::<bsl_metadata::MdoType>(),
            ),
            (Ok(ma), Ok(mb)) if ma == mb
        );
    if !head_eq {
        return false;
    }
    a[1..].iter().zip(b[1..].iter()).enumerate().all(|(idx, (x, y))| {
        if eq_ignore_case(x.as_str(), y.as_str()) {
            return true;
        }
        // `VALUE(Catalog.Items.EmptyRef)` / `ЗНАЧЕНИЕ(Справочник.Items.ПустаяСсылка)`.
        idx == 1
            && ((eq_ignore_case(x.as_str(), "пустаяссылка")
                && eq_ignore_case(y.as_str(), "emptyref"))
                || (eq_ignore_case(x.as_str(), "emptyref")
                    && eq_ignore_case(y.as_str(), "пустаяссылка")))
    })
}

fn option_exprs_equal(
    a: Option<&ExprHir>,
    b: Option<&ExprHir>,
    hir: &SdblHir,
    scope: &crate::Scope<'_>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => exprs_structurally_equal(x, y, hir, scope),
        _ => false,
    }
}
