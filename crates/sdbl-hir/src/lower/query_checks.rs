use super::context::LoweringContext;
use super::diagnostics::direct_operands;
use crate::diagnostics::{ComplexSubqueryReason, SdblDiagnostic};
use crate::hir::{
    BinaryOp, ExprHir, FunctionKind, InValues, JoinType, LiteralValue, Name, ResolvedTable,
    SdblHir, TableRef, UnaryOp,
};
use crate::standard_fields::{virtual_table_parameters_for, ParameterSlot, VirtualTableType};
use crate::types::{MdoRef, SdblType};
use bsl_metadata::{DataLockControlMode, MdoType, QueryMetadataResolver};
use stdx::case::eq_ignore_case;
use syntax::ast::AstNode;

impl LoweringContext<'_> {
    /// Resolves virtual-table parameter slots for `mdo_type` / `vt_type`, taking
    /// `ChartOfAccounts.MaxExtDimensionCount` into account for accounting registers.
    /// When `MaxExtDimensionCount` is unknown for an accounting register, also returns the
    /// 0-ext-dimension signature so callers can avoid misclassifying a condition placed where
    /// `Субконто` sits only when extra dimensions exist.
    pub(super) fn virtual_table_param_slots(
        &self,
        mdo_type: MdoType,
        register_name: Option<&str>,
        vt_type: VirtualTableType,
    ) -> Option<(&'static [ParameterSlot], Option<&'static [ParameterSlot]>)> {
        let has_ext_dimensions = if mdo_type == MdoType::AccountingRegister {
            let resolver = self.resolver;
            resolver.and_then(|r| {
                let register = r.resolve_register(MdoType::AccountingRegister, register_name?)?;
                let chart = register.chart_of_accounts()?;
                let count = r
                    .resolve_metadata_object(MdoType::ChartOfAccounts, chart)?
                    .max_ext_dimension_count?;
                Some(count > 0)
            })
        } else {
            None
        };
        let slots = virtual_table_parameters_for(mdo_type, vt_type, has_ext_dimensions)?;
        let short_slots = if mdo_type == MdoType::AccountingRegister && has_ext_dimensions.is_none()
        {
            virtual_table_parameters_for(mdo_type, vt_type, Some(false))
        } else {
            None
        };
        Some((slots, short_slots))
    }

    /// Reports `СУММА` / `КОЛИЧЕСТВО` over the main table of an accumulation or accounting
    /// register instead of a totals virtual table (`Остатки`, `Обороты`, `ОстаткиИОбороты`,
    /// `ОборотыДтКт`). Queries filtered by `Регистратор`, filtering for inactive records, or
    /// projecting/grouping by main-table-only fields (`Регистратор`, `НомерСтроки`, `Активность`,
    /// or register attributes) are excluded because totals tables do not carry them.
    pub(super) fn check_register_totals_from_main_table(&mut self, hir: &SdblHir) {
        let single_source = hir.from.len() + hir.joins.len() == 1;

        for table in hir.all_tables() {
            let Some(mdo_type) = main_totals_register_kind(table) else {
                continue;
            };
            if !query_aggregates_table(hir, table, single_source) {
                continue;
            }
            if query_uses_main_table_only_fields(hir, table, mdo_type, self.resolver) {
                continue;
            }
            if query_filters_inactive_records(hir, table) {
                continue;
            }
            if query_filters_by_recorder(hir, table) {
                continue;
            }
            self.diagnostics.push(SdblDiagnostic::RegisterTotalsFromMainTable {
                table_name: table.full_name.clone(),
                mdo_type,
                range: table.range,
            });
        }
    }

    /// Reports `ДЛЯ ИЗМЕНЕНИЯ` in a configuration whose data lock control mode is managed.
    ///
    /// Checks the AST and external-data-source exclusion before asking the resolver for the
    /// configuration mode so queries without `FOR UPDATE` never take a Salsa dependency on
    /// `Configuration.xml` / `Configuration.mdo` or fall back to loading metadata.
    pub(super) fn for_update_under_managed_locks_diagnostics(
        &self,
        member_asts: &[syntax::ast::SdblQuery],
        members: &[&SdblHir],
    ) -> Vec<(usize, SdblDiagnostic)> {
        let mut out = Vec::new();
        let mut cached_is_managed: Option<bool> = None;

        for (index, ast) in member_asts.iter().enumerate() {
            let Some(clause) = ast
                .syntax()
                .children()
                .find(|node| node.kind() == syntax::SyntaxKind::SDBL_FOR_UPDATE)
            else {
                continue;
            };
            let Some(range) = for_update_keyword_range(&clause) else { continue };
            if for_update_targets_only_external_data_source(&clause, members) {
                continue;
            }
            let is_managed = *cached_is_managed.get_or_insert_with(|| {
                self.resolver.is_some_and(|resolver| {
                    resolver.data_lock_control_mode() == Some(DataLockControlMode::Managed)
                })
            });
            if is_managed {
                out.push((index, SdblDiagnostic::ForUpdateUnderManagedLocks { range }));
            }
        }

        out
    }

    /// Reports subqueries inside virtual-table parameters that contain explicit joins,
    /// tabular-section sources (proven by metadata), or reference dereferences (proven implicit
    /// joins).
    pub(super) fn check_complex_subqueries_in_vt_params(&mut self, hir: &SdblHir) {
        for table in hir.all_tables().filter(|t| t.is_virtual_table) {
            for param in &table.virtual_table_params {
                collect_complex_vt_subqueries(
                    param,
                    &table.full_name,
                    self.resolver,
                    &mut self.diagnostics,
                );
            }
        }
    }
}

/// The range of `ДЛЯ ИЗМЕНЕНИЯ` / `FOR UPDATE` in an `SDBL_FOR_UPDATE` clause, or `None` for a lone
/// `ДЛЯ` that the parser kept as the clause: that is a syntax error, not a lock. Lowering and
/// `ide-db` span tracking share it, so a rewrite of the clause is found under the same range.
pub fn for_update_keyword_range(clause: &syntax::SyntaxNode) -> Option<text_size::TextRange> {
    let mut tokens = syntax::ast_utils::significant_tokens(clause);
    let first = tokens.next()?;
    let second = tokens.next().filter(|token| {
        eq_ignore_case(token.text(), "ИЗМЕНЕНИЯ") || eq_ignore_case(token.text(), "UPDATE")
    })?;
    Some(text_size::TextRange::new(first.text_range().start(), second.text_range().end()))
}

/// Whether `clause` locks only `ExternalDataSource` tables, which carry their own
/// `DataLockControlMode` and `BeginTransaction` independent of the main configuration.
fn for_update_targets_only_external_data_source(
    clause: &syntax::SyntaxNode,
    members: &[&SdblHir],
) -> bool {
    let mut tokens = syntax::ast_utils::significant_tokens(clause);
    let _for_kw = tokens.next();
    let _update_kw = tokens.next();
    if let Some(target_first) = tokens.next() {
        let has_trailing_comma =
            next_non_trivia_token_kind(clause) == Some(syntax::SyntaxKind::COMMA);
        return !has_trailing_comma
            && target_first.text().parse::<MdoType>().ok() == Some(MdoType::ExternalDataSource);
    }

    let (mut has_eds, mut has_non_eds) = (false, false);
    for hir in members {
        classify_for_update_sources(hir, &mut has_eds, &mut has_non_eds);
        if has_non_eds {
            return false;
        }
    }
    has_eds && !has_non_eds
}

fn next_non_trivia_token_kind(node: &syntax::SyntaxNode) -> Option<syntax::SyntaxKind> {
    std::iter::successors(node.next_sibling_or_token(), |el| el.next_sibling_or_token()).find_map(
        |el| match el {
            syntax::SyntaxElement::Token(tok) if !tok.kind().is_trivia() => Some(tok.kind()),
            syntax::SyntaxElement::Node(child) => child
                .descendants_with_tokens()
                .filter_map(|it| it.into_token())
                .find(|tok| !tok.kind().is_trivia())
                .map(|tok| tok.kind()),
            _ => None,
        },
    )
}

fn is_external_data_source_table(table: &TableRef) -> bool {
    if table.parameter.is_some() {
        return false;
    }
    matches!(
        table.metadata,
        Some(ResolvedTable::Metadata { mdo_type: MdoType::ExternalDataSource, .. })
    ) || table
        .parts
        .first()
        .is_some_and(|p| p.as_str().parse::<MdoType>().ok() == Some(MdoType::ExternalDataSource))
}

fn classify_for_update_sources(hir: &SdblHir, has_eds: &mut bool, has_non_eds: &mut bool) {
    if hir.has_unlowered_joins {
        *has_non_eds = true;
        return;
    }
    for table in hir.all_tables() {
        for param in &table.virtual_table_params {
            classify_expr_sources(param, has_eds, has_non_eds);
        }
        if !table.subquery.is_empty() {
            for sub in &table.subquery {
                classify_for_update_sources(sub, has_eds, has_non_eds);
            }
        } else if is_external_data_source_table(table) {
            *has_eds = true;
        } else {
            *has_non_eds = true;
        }
    }
    for field in &hir.select.fields {
        classify_expr_sources(&field.expr, has_eds, has_non_eds);
    }
    for join in &hir.joins {
        if let Some(cond) = &join.condition {
            classify_expr_sources(cond, has_eds, has_non_eds);
        }
    }
    if let Some(where_expr) = &hir.where_clause {
        classify_expr_sources(where_expr, has_eds, has_non_eds);
    }
    if let Some(group_by) = &hir.group_by {
        for expr in &group_by.exprs {
            classify_expr_sources(expr, has_eds, has_non_eds);
        }
    }
    if let Some(having) = &hir.having {
        classify_expr_sources(having, has_eds, has_non_eds);
    }
    if let Some(order_by) = &hir.order_by {
        for item in &order_by.items {
            classify_expr_sources(&item.expr, has_eds, has_non_eds);
        }
    }
    for union in &hir.unions {
        classify_for_update_sources(&union.query, has_eds, has_non_eds);
    }
}

fn classify_expr_sources(expr: &ExprHir, has_eds: &mut bool, has_non_eds: &mut bool) {
    match expr {
        ExprHir::Subquery { query, .. } => {
            classify_for_update_sources(query, has_eds, has_non_eds);
        }
        ExprHir::In { expr: inner, values, .. } => {
            classify_expr_sources(inner, has_eds, has_non_eds);
            match values {
                InValues::List(items) => {
                    for item in items {
                        classify_expr_sources(item, has_eds, has_non_eds);
                    }
                }
                InValues::Subquery(query) => {
                    classify_for_update_sources(query, has_eds, has_non_eds);
                }
            }
        }
        ExprHir::BinaryOp { lhs, rhs, .. } => {
            classify_expr_sources(lhs, has_eds, has_non_eds);
            classify_expr_sources(rhs, has_eds, has_non_eds);
        }
        ExprHir::UnaryOp { expr: inner, .. }
        | ExprHir::IsNull { expr: inner, .. }
        | ExprHir::Refs { expr: inner, .. } => {
            classify_expr_sources(inner, has_eds, has_non_eds);
        }
        ExprHir::FunctionCall { args, .. } => {
            for arg in args {
                classify_expr_sources(arg, has_eds, has_non_eds);
            }
        }
        ExprHir::Case { operand, when_clauses, else_expr, .. } => {
            if let Some(op) = operand {
                classify_expr_sources(op, has_eds, has_non_eds);
            }
            for clause in when_clauses {
                classify_expr_sources(&clause.condition, has_eds, has_non_eds);
                classify_expr_sources(&clause.result, has_eds, has_non_eds);
            }
            if let Some(else_e) = else_expr {
                classify_expr_sources(else_e, has_eds, has_non_eds);
            }
        }
        ExprHir::Between { expr: inner, low, high, .. } => {
            classify_expr_sources(inner, has_eds, has_non_eds);
            classify_expr_sources(low, has_eds, has_non_eds);
            classify_expr_sources(high, has_eds, has_non_eds);
        }
        ExprHir::Like { expr: inner, pattern, escape, .. } => {
            classify_expr_sources(inner, has_eds, has_non_eds);
            classify_expr_sources(pattern, has_eds, has_non_eds);
            if let Some(esc) = escape {
                classify_expr_sources(esc, has_eds, has_non_eds);
            }
        }
        ExprHir::Tuple { elements, .. } => {
            for elem in elements {
                classify_expr_sources(elem, has_eds, has_non_eds);
            }
        }
        ExprHir::InlineTable { column, fields, .. } => {
            classify_expr_sources(column, has_eds, has_non_eds);
            for field in fields {
                classify_expr_sources(&field.expr, has_eds, has_non_eds);
            }
        }
        ExprHir::ColumnRef { .. }
        | ExprHir::Literal { .. }
        | ExprHir::Parameter { .. }
        | ExprHir::Missing { .. } => {}
    }
}

fn main_totals_register_kind(table: &TableRef) -> Option<MdoType> {
    if table.is_virtual_table || table.parts.len() != 2 || table.parameter.is_some() {
        return None;
    }
    let mdo_type = match table.metadata.as_ref() {
        Some(
            crate::hir::ResolvedTable::Register { mdo_type, .. }
            | crate::hir::ResolvedTable::Metadata { mdo_type, tabular_section: None, .. },
        ) => *mdo_type,
        Some(_) => return None,
        None => table.parts[0].parse::<MdoType>().ok()?,
    };
    matches!(mdo_type, MdoType::AccumulationRegister | MdoType::AccountingRegister)
        .then_some(mdo_type)
}

fn query_aggregates_table(hir: &SdblHir, table: &TableRef, single_source: bool) -> bool {
    hir.select.fields.iter().any(|f| expr_aggregates_table(&f.expr, table, hir, single_source))
        || hir.having.as_ref().is_some_and(|h| expr_aggregates_table(h, table, hir, single_source))
}

fn expr_aggregates_table(
    expr: &ExprHir,
    table: &TableRef,
    hir: &SdblHir,
    single_source: bool,
) -> bool {
    if let ExprHir::FunctionCall {
        function: FunctionKind::Sum | FunctionKind::Count, args, ..
    } = expr
    {
        if single_source {
            return true;
        }
        if args.iter().any(|arg| expr_references_table(arg, table, hir)) {
            return true;
        }
    }
    direct_operands(expr).into_iter().any(|op| expr_aggregates_table(op, table, hir, single_source))
}

fn expr_references_table(expr: &ExprHir, table: &TableRef, hir: &SdblHir) -> bool {
    if let ExprHir::ColumnRef { parts, .. } = expr {
        return resolve_field_for_table(parts, table, hir).is_some();
    }
    direct_operands(expr).into_iter().any(|op| expr_references_table(op, table, hir))
}

/// Resolves the field name on `table` addressed by `parts`, matching:
/// - explicit alias or implicit short name (`Т.Поле`, `Товары.Поле`);
/// - full physical path (`РегистрНакопления.Товары.Поле`) when `table` has no explicit alias;
/// - unqualified `Поле` when `table` is the sole source or uniquely owns the field in `hir`.
fn resolve_field_for_table<'a>(
    parts: &'a [Name],
    table: &TableRef,
    hir: &SdblHir,
) -> Option<&'a str> {
    if table.alias.is_none()
        && table.parts.len() == 2
        && parts.len() >= 3
        && eq_ignore_case(parts[0].as_str(), &table.parts[0])
        && eq_ignore_case(parts[1].as_str(), &table.parts[1])
    {
        return Some(parts[2].as_str());
    }
    match parts {
        [field] => {
            if hir.from.len() + hir.joins.len() == 1 {
                return Some(field.as_str());
            }
            let mut owners = hir.all_tables().filter(|t| {
                t.metadata.as_ref().is_some_and(|m| m.find_field(field.as_str()).is_some())
            });
            match (owners.next(), owners.next()) {
                (Some(owner), None) if std::ptr::eq(owner, table) => Some(field.as_str()),
                (None, _) if is_standard_main_table_only_field(field.as_str()) => {
                    let mut reg_sources =
                        hir.all_tables().filter(|t| main_totals_register_kind(t).is_some());
                    match (reg_sources.next(), reg_sources.next()) {
                        (Some(only_reg), None) if std::ptr::eq(only_reg, table) => {
                            Some(field.as_str())
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        }
        [qualifier, field, ..] => {
            let resolved = super::resolve_unique_source(hir, qualifier.as_str())?;
            std::ptr::eq(resolved, table).then_some(field.as_str())
        }
        [] => None,
    }
}

fn is_recorder_field(name: &str) -> bool {
    eq_ignore_case(name, "Регистратор") || eq_ignore_case(name, "Recorder")
}

fn is_active_field(name: &str) -> bool {
    eq_ignore_case(name, "Активность") || eq_ignore_case(name, "Active")
}

fn is_standard_main_table_only_field(name: &str) -> bool {
    is_recorder_field(name)
        || is_active_field(name)
        || eq_ignore_case(name, "НомерСтроки")
        || eq_ignore_case(name, "LineNumber")
}

fn is_register_attribute_field(
    name: &str,
    table: &TableRef,
    mdo_type: MdoType,
    resolver: Option<&dyn QueryMetadataResolver>,
) -> bool {
    let Some(resolver) = resolver else {
        return false;
    };
    let Some(reg_name) = table.parts.get(1) else {
        return false;
    };
    let Some(register) = resolver.resolve_register(mdo_type, reg_name) else {
        return false;
    };
    // Synthesized standard attributes carry `name_en` (e.g. `Период`/`Period`, which is available
    // in turnover virtual tables); only user register attributes and non-separator common
    // attributes are main-table-only beyond `is_standard_main_table_only_field`.
    register
        .attributes()
        .iter()
        .any(|attr| attr.name_en().is_none() && eq_ignore_case(name, attr.name()))
        || register
            .common_attributes()
            .iter()
            .any(|common| !common.separator && eq_ignore_case(name, &common.name))
}

fn query_uses_main_table_only_fields(
    hir: &SdblHir,
    table: &TableRef,
    mdo_type: MdoType,
    resolver: Option<&dyn QueryMetadataResolver>,
) -> bool {
    let expr_uses =
        |expr: &ExprHir| expr_reads_main_table_only_field(expr, table, hir, mdo_type, resolver);
    hir.select.fields.iter().any(|f| expr_uses(&f.expr))
        || hir.group_by.as_ref().is_some_and(|g| g.exprs.iter().any(expr_uses))
        || hir.having.as_ref().is_some_and(expr_uses)
}

fn expr_reads_main_table_only_field(
    expr: &ExprHir,
    table: &TableRef,
    hir: &SdblHir,
    mdo_type: MdoType,
    resolver: Option<&dyn QueryMetadataResolver>,
) -> bool {
    if let ExprHir::ColumnRef { parts, .. } = expr {
        return resolve_field_for_table(parts, table, hir).is_some_and(|field| {
            is_standard_main_table_only_field(field)
                || is_register_attribute_field(field, table, mdo_type, resolver)
        });
    }
    direct_operands(expr)
        .into_iter()
        .any(|op| expr_reads_main_table_only_field(op, table, hir, mdo_type, resolver))
}

fn query_filters_inactive_records(hir: &SdblHir, table: &TableRef) -> bool {
    let allows_inactive = |cond: &ExprHir| {
        expr_mentions_active(cond, table, hir)
            && eval_with_active_false(cond, table, hir) != Some(false)
    };
    if hir.where_clause.as_ref().is_some_and(allows_inactive) {
        return true;
    }
    hir.joins.iter().any(|join| {
        let Some(cond) = join.condition.as_ref() else {
            return false;
        };
        if join.join_type == JoinType::Inner {
            allows_inactive(cond)
        } else {
            // An outer-join `ON` cannot drop rows of the preserved side and totals virtual tables
            // do not carry `Активность`.
            expr_mentions_active(cond, table, hir)
        }
    })
}

fn expr_mentions_active(expr: &ExprHir, table: &TableRef, hir: &SdblHir) -> bool {
    if let ExprHir::ColumnRef { parts, .. } = expr {
        return resolve_field_for_table(parts, table, hir).is_some_and(is_active_field);
    }
    direct_operands(expr).into_iter().any(|op| expr_mentions_active(op, table, hir))
}

/// Kleene three-valued evaluation of `expr` with `table.Активность = false` and all unrelated
/// predicates unknown (`None`). Returns `Some(false)` only when inactive rows are guaranteed to
/// be rejected by the filter (e.g. `Active`, `Active = TRUE`, `NOT (Active = FALSE)`).
fn eval_with_active_false(expr: &ExprHir, table: &TableRef, hir: &SdblHir) -> Option<bool> {
    match expr {
        ExprHir::Literal { value: LiteralValue::Boolean(b), .. } => Some(*b),
        ExprHir::ColumnRef { parts, .. }
            if resolve_field_for_table(parts, table, hir).is_some_and(is_active_field) =>
        {
            Some(false)
        }
        ExprHir::UnaryOp { op: UnaryOp::Not, expr: inner, .. } => {
            eval_with_active_false(inner, table, hir).map(|b| !b)
        }
        ExprHir::BinaryOp { lhs, op: BinaryOp::And, rhs, .. } => {
            match (eval_with_active_false(lhs, table, hir), eval_with_active_false(rhs, table, hir))
            {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            }
        }
        ExprHir::BinaryOp { lhs, op: BinaryOp::Or, rhs, .. } => {
            match (eval_with_active_false(lhs, table, hir), eval_with_active_false(rhs, table, hir))
            {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            }
        }
        ExprHir::BinaryOp { lhs, op: BinaryOp::Eq, rhs, .. } => {
            match (eval_with_active_false(lhs, table, hir), eval_with_active_false(rhs, table, hir))
            {
                (Some(a), Some(b)) => Some(a == b),
                _ => None,
            }
        }
        ExprHir::BinaryOp { lhs, op: BinaryOp::Ne, rhs, .. } => {
            match (eval_with_active_false(lhs, table, hir), eval_with_active_false(rhs, table, hir))
            {
                (Some(a), Some(b)) => Some(a != b),
                _ => None,
            }
        }
        ExprHir::In { expr: inner, values: InValues::List(list), negated, .. } => {
            if list.is_empty() {
                return None;
            }
            let val = eval_with_active_false(inner, table, hir)?;
            let mut matched = false;
            let mut has_unknown = false;
            for item in list {
                match eval_with_active_false(item, table, hir) {
                    Some(v) if v == val => {
                        matched = true;
                        break;
                    }
                    Some(_) => {}
                    None => has_unknown = true,
                }
            }
            if matched {
                Some(!*negated)
            } else if has_unknown {
                None
            } else {
                Some(*negated)
            }
        }
        _ => None,
    }
}

fn query_filters_by_recorder(hir: &SdblHir, table: &TableRef) -> bool {
    if hir.where_clause.as_ref().is_some_and(|w| conjunct_filters_recorder(w, table, hir)) {
        return true;
    }
    hir.joins.iter().any(|join| {
        join.join_type == JoinType::Inner
            && join
                .condition
                .as_ref()
                .is_some_and(|cond| conjunct_filters_recorder(cond, table, hir))
    })
}

/// True when a top-level `AND` conjunct positively restricts `table`'s `Регистратор` field
/// (`=`, `В`, `МЕЖДУ`, `ССЫЛКА`), excluding negations (`<>`, `НЕ ...`, `НЕ В`).
fn conjunct_filters_recorder(expr: &ExprHir, table: &TableRef, hir: &SdblHir) -> bool {
    let is_recorder = |e: &ExprHir| {
        matches!(
            e,
            ExprHir::ColumnRef { parts, .. }
                if resolve_field_for_table(parts, table, hir).is_some_and(is_recorder_field)
        )
    };
    match expr {
        ExprHir::BinaryOp { lhs, op: BinaryOp::And, rhs, .. } => {
            conjunct_filters_recorder(lhs, table, hir) || conjunct_filters_recorder(rhs, table, hir)
        }
        ExprHir::BinaryOp { lhs, op: BinaryOp::Eq, rhs, .. } => {
            is_recorder(lhs) || is_recorder(rhs)
        }
        ExprHir::In { expr: inner, negated: false, .. }
        | ExprHir::Between { expr: inner, negated: false, .. } => is_recorder(inner),
        ExprHir::Refs { expr: inner, .. } => is_recorder(inner),
        _ => false,
    }
}

fn collect_complex_vt_subqueries(
    expr: &ExprHir,
    table_name: &str,
    resolver: Option<&dyn QueryMetadataResolver>,
    diagnostics: &mut Vec<SdblDiagnostic>,
) {
    match expr {
        ExprHir::Subquery { query, range, .. } => {
            let full_range = union_covering_range(*range, query);
            report_complex_vt_subquery(query, full_range, table_name, resolver, diagnostics);
        }
        ExprHir::In { expr: lhs, values: InValues::Subquery(query), .. } => {
            collect_complex_vt_subqueries(lhs, table_name, resolver, diagnostics);
            let full_range = union_covering_range(query.range, query);
            report_complex_vt_subquery(query, full_range, table_name, resolver, diagnostics);
        }
        _ => {
            for operand in direct_operands(expr) {
                collect_complex_vt_subqueries(operand, table_name, resolver, diagnostics);
            }
        }
    }
}

fn union_covering_range(base: text_size::TextRange, query: &SdblHir) -> text_size::TextRange {
    let end = query.unions.iter().map(|u| u.query.range.end()).fold(base.end(), std::cmp::max);
    text_size::TextRange::new(base.start(), end)
}

fn report_complex_vt_subquery(
    query: &SdblHir,
    range: text_size::TextRange,
    table_name: &str,
    resolver: Option<&dyn QueryMetadataResolver>,
    diagnostics: &mut Vec<SdblDiagnostic>,
) {
    let mut has_join = false;
    let mut has_tabular_section = false;
    let mut has_implicit_join = false;
    inspect_subquery_complexity(
        query,
        resolver,
        &mut has_join,
        &mut has_tabular_section,
        &mut has_implicit_join,
    );

    let mut reasons = Vec::new();
    if has_join {
        reasons.push(ComplexSubqueryReason::ExplicitJoin);
    }
    if has_tabular_section {
        reasons.push(ComplexSubqueryReason::TabularSection);
    }
    if has_implicit_join {
        reasons.push(ComplexSubqueryReason::ImplicitJoin);
    }

    if !reasons.is_empty() {
        diagnostics.push(SdblDiagnostic::ComplexSubqueryInVirtualTableParameters {
            table_name: table_name.to_string(),
            reasons,
            range,
        });
    }
}

fn inspect_subquery_complexity(
    sub: &SdblHir,
    resolver: Option<&dyn QueryMetadataResolver>,
    has_join: &mut bool,
    has_tabular_section: &mut bool,
    has_implicit_join: &mut bool,
) {
    if !sub.joins.is_empty() || sub.has_unlowered_joins {
        *has_join = true;
    }

    for source in sub.all_tables() {
        if resolver.is_some()
            && matches!(
                source.metadata.as_ref(),
                Some(crate::hir::ResolvedTable::Metadata { tabular_section: Some(_), .. })
            )
        {
            *has_tabular_section = true;
        }
        for nested in &source.subquery {
            inspect_subquery_complexity(
                nested,
                resolver,
                has_join,
                has_tabular_section,
                has_implicit_join,
            );
        }
        for param in &source.virtual_table_params {
            inspect_subquery_expr(
                param,
                sub,
                resolver,
                has_join,
                has_tabular_section,
                has_implicit_join,
            );
        }
    }

    for field in &sub.select.fields {
        inspect_subquery_expr(
            &field.expr,
            sub,
            resolver,
            has_join,
            has_tabular_section,
            has_implicit_join,
        );
    }
    for join in &sub.joins {
        if let Some(cond) = &join.condition {
            inspect_subquery_expr(
                cond,
                sub,
                resolver,
                has_join,
                has_tabular_section,
                has_implicit_join,
            );
        }
    }
    if let Some(where_expr) = &sub.where_clause {
        inspect_subquery_expr(
            where_expr,
            sub,
            resolver,
            has_join,
            has_tabular_section,
            has_implicit_join,
        );
    }
    if let Some(group_by) = &sub.group_by {
        for expr in &group_by.exprs {
            inspect_subquery_expr(
                expr,
                sub,
                resolver,
                has_join,
                has_tabular_section,
                has_implicit_join,
            );
        }
    }
    if let Some(having) = &sub.having {
        inspect_subquery_expr(
            having,
            sub,
            resolver,
            has_join,
            has_tabular_section,
            has_implicit_join,
        );
    }
    if let Some(order_by) = &sub.order_by {
        for item in &order_by.items {
            inspect_subquery_expr(
                &item.expr,
                sub,
                resolver,
                has_join,
                has_tabular_section,
                has_implicit_join,
            );
        }
    }
    for union in &sub.unions {
        inspect_subquery_complexity(
            &union.query,
            resolver,
            has_join,
            has_tabular_section,
            has_implicit_join,
        );
    }
}

fn inspect_subquery_expr(
    expr: &ExprHir,
    sub: &SdblHir,
    resolver: Option<&dyn QueryMetadataResolver>,
    has_join: &mut bool,
    has_tabular_section: &mut bool,
    has_implicit_join: &mut bool,
) {
    match expr {
        ExprHir::Subquery { query, .. } => {
            inspect_subquery_complexity(
                query,
                resolver,
                has_join,
                has_tabular_section,
                has_implicit_join,
            );
            return;
        }
        ExprHir::In { expr: lhs, values: InValues::Subquery(query), .. } => {
            inspect_subquery_expr(
                lhs,
                sub,
                resolver,
                has_join,
                has_tabular_section,
                has_implicit_join,
            );
            inspect_subquery_complexity(
                query,
                resolver,
                has_join,
                has_tabular_section,
                has_implicit_join,
            );
            return;
        }
        ExprHir::ColumnRef { parts, .. } => {
            if resolver.is_some()
                && !*has_implicit_join
                && column_ref_causes_implicit_join(parts, sub)
            {
                *has_implicit_join = true;
            }
            return;
        }
        ExprHir::FunctionCall {
            function: FunctionKind::Cast, cast_target, member_access, ..
        } if !member_access.is_empty() => {
            if let (Some(resolver), Some(target)) = (resolver, cast_target.as_ref()) {
                if resolver_knows_reference_target(resolver, target) {
                    *has_implicit_join = true;
                }
            }
        }
        _ => {}
    }
    for operand in direct_operands(expr) {
        inspect_subquery_expr(
            operand,
            sub,
            resolver,
            has_join,
            has_tabular_section,
            has_implicit_join,
        );
    }
}

fn resolver_knows_reference_target(resolver: &dyn QueryMetadataResolver, target: &MdoRef) -> bool {
    if target.mdo_type.is_register() {
        false
    } else {
        resolver.resolve_metadata_object(target.mdo_type, &target.name).is_some()
    }
}

fn column_ref_causes_implicit_join(parts: &[Name], sub: &SdblHir) -> bool {
    if parts.len() < 2 {
        return false;
    }

    // Match full physical table paths (`Вид.Объект.Поле.Реквизит` or
    // `Вид.Объект.ТЧ.Поле.Реквизит`) on unaliased sources first.
    for source in sub.all_tables().filter(|t| t.alias.is_none() && t.parts.len() >= 2) {
        let prefix_len = source.parts.len();
        if parts.len() >= prefix_len + 2
            && source
                .parts
                .iter()
                .zip(parts.iter())
                .all(|(s, p)| eq_ignore_case(s.as_str(), p.as_str()))
        {
            return source_field_is_proven_reference(source, parts[prefix_len].as_str());
        }
    }

    if let Some(source) = super::resolve_unique_source(sub, parts[0].as_str()) {
        if parts.len() < 3 {
            return false;
        }
        return source_field_is_proven_reference(source, parts[1].as_str());
    }

    if crate::is_mdo_type(parts[0].as_str()) {
        return false;
    }

    // Unqualified `Поле.Реквизит`: only proven when one source uniquely owns `parts[0]` as a
    // reference field.
    let mut matching_fields = sub.all_tables().filter_map(|t| {
        let field = t.metadata.as_ref()?.find_field(parts[0].as_str())?;
        Some((t, field))
    });
    match (matching_fields.next(), matching_fields.next()) {
        (Some((source, field)), None) => field_is_proven_reference(source, field),
        _ => false,
    }
}

fn source_field_is_proven_reference(source: &TableRef, field_name: &str) -> bool {
    source
        .metadata
        .as_ref()
        .and_then(|m| m.find_field(field_name))
        .is_some_and(|field| field_is_proven_reference(source, field))
}

fn field_is_proven_reference(source: &TableRef, field: &crate::hir::FieldDef) -> bool {
    if field.provisional {
        return false;
    }
    if matches!(source.metadata.as_ref(), Some(crate::hir::ResolvedTable::TempTable { .. }))
        && !field.declared_type
    {
        return false;
    }
    is_reference_deref_type(&field.ty)
}

fn is_reference_deref_type(ty: &SdblType) -> bool {
    match ty {
        SdblType::Ref(_) | SdblType::AnyRef | SdblType::AnyObjectRef { .. } => true,
        SdblType::DefinedType { underlying_type: Some(inner), .. } => {
            is_reference_deref_type(inner)
        }
        SdblType::Composite { types } => types.iter().any(is_reference_deref_type),
        _ => false,
    }
}
