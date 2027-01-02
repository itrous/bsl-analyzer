use smol_str::SmolStr;
use stdx::case::CaseExt;
use text_size::{TextRange, TextSize};

use crate::attribute_read::{resolve_column_attribute, AttributeRead};
use crate::diagnostics::SdblDiagnostic;
use crate::types::{MdoRef, SdblType};
use bsl_metadata::MdoType;

pub type Name = SmolStr;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdblHir {
    pub select: SelectHir,
    pub into_table: Option<Name>,
    /// True when the query appends to an existing temporary table (`ДОБАВИТЬ` / `ADD`, 8.3.25+)
    /// rather than creating it (`ПОМЕСТИТЬ` / `INTO`).
    pub into_append: bool,
    pub from: Vec<TableRef>,
    pub joins: Vec<JoinHir>,
    /// `lower_joins` lowers joins attached to the first `FROM` source only; when a later
    /// comma-separated source carries its own `JOIN` clauses, `from` + `joins` is not the
    /// complete source set of the query.
    pub has_unlowered_joins: bool,
    pub where_clause: Option<ExprHir>,
    pub group_by: Option<GroupByHir>,
    pub having: Option<ExprHir>,
    pub order_by: Option<OrderByHir>,
    pub unions: Vec<UnionHir>,
    pub diagnostics: Vec<SdblDiagnostic>,
    pub range: TextRange,
}

impl SdblHir {
    pub fn empty() -> Self {
        Self {
            select: SelectHir::empty(),
            into_table: None,
            into_append: false,
            from: Vec::new(),
            joins: Vec::new(),
            has_unlowered_joins: false,
            where_clause: None,
            group_by: None,
            having: None,
            order_by: None,
            unions: Vec::new(),
            diagnostics: Vec::new(),
            range: syntax::MODULE_RANGE,
        }
    }

    pub fn has_errors(&self) -> bool {
        !self.diagnostics.is_empty()
    }

    pub fn all_tables(&self) -> impl Iterator<Item = &TableRef> {
        self.from.iter().chain(self.joins.iter().map(|j| &j.table))
    }

    /// Every metadata-resolved table read anywhere in this query tree: top-level
    /// FROM/JOIN sources plus tables nested in subqueries, unions, and expression
    /// subqueries (WHERE/HAVING/SELECT/JOIN-ON/IN/CASE/virtual-table params).
    /// Unresolved (by-name-only) and temp tables carry no metadata and are absent.
    pub fn collect_resolved_tables<'a>(&'a self, out: &mut Vec<&'a ResolvedTable>) {
        for table in self.all_tables() {
            if let Some(meta) = &table.metadata {
                out.push(meta);
            }
            for param in &table.virtual_table_params {
                collect_expr_tables(param, out);
            }
            for sub in &table.subquery {
                sub.collect_resolved_tables(out);
            }
        }
        for field in &self.select.fields {
            collect_expr_tables(&field.expr, out);
        }
        for join in &self.joins {
            if let Some(cond) = &join.condition {
                collect_expr_tables(cond, out);
            }
        }
        if let Some(where_expr) = &self.where_clause {
            collect_expr_tables(where_expr, out);
        }
        if let Some(group_by) = &self.group_by {
            for expr in &group_by.exprs {
                collect_expr_tables(expr, out);
            }
        }
        if let Some(having) = &self.having {
            collect_expr_tables(having, out);
        }
        if let Some(order_by) = &self.order_by {
            for item in &order_by.items {
                collect_expr_tables(&item.expr, out);
            }
        }
        for union in &self.unions {
            union.query.collect_resolved_tables(out);
        }
    }
}

pub(crate) type AliasMap<'a> = std::collections::HashMap<String, Option<&'a ResolvedTable>>;

impl SdblHir {
    /// Metadata-object attributes read by this query, resolved per query level
    /// (correlated expression subqueries inherit outer aliases while derived tables
    /// start a fresh scope). Conservative first-hop only: an explicit `alias.field`,
    /// or an unqualified `field` that matches exactly one table in scope (ambiguous
    /// matches are skipped). Register dimension/resource/attribute columns count.
    /// Standard (platform) fields are skipped.
    pub fn collect_resolved_attributes(&self, out: &mut Vec<AttributeRead>) {
        self.collect_resolved_attributes_with_outer(&AliasMap::new(), out);
    }

    fn collect_resolved_attributes_with_outer<'a>(
        &'a self,
        outer_by_alias: &AliasMap<'a>,
        out: &mut Vec<AttributeRead>,
    ) {
        let tables: Vec<&TableRef> = self.all_tables().collect();
        let mut by_alias = outer_by_alias.clone();
        register_level_aliases(&tables, &mut by_alias);
        let resolved: Vec<&ResolvedTable> =
            tables.iter().filter_map(|t| t.metadata.as_ref()).collect();

        let mut cols: Vec<&[Name]> = Vec::new();
        let mut subqueries: Vec<&SdblHir> = Vec::new();
        for field in &self.select.fields {
            walk_level_expr(&field.expr, &mut cols, &mut subqueries, true);
        }
        for join in &self.joins {
            if let Some(cond) = &join.condition {
                walk_level_expr(cond, &mut cols, &mut subqueries, true);
            }
        }
        if let Some(where_expr) = &self.where_clause {
            walk_level_expr(where_expr, &mut cols, &mut subqueries, true);
        }
        if let Some(group_by) = &self.group_by {
            for expr in &group_by.exprs {
                walk_level_expr(expr, &mut cols, &mut subqueries, true);
            }
        }
        if let Some(having) = &self.having {
            walk_level_expr(having, &mut cols, &mut subqueries, true);
        }
        let mut order_by_cols: Vec<&[Name]> = Vec::new();
        if let Some(order_by) = &self.order_by {
            for item in &order_by.items {
                walk_level_expr(&item.expr, &mut order_by_cols, &mut subqueries, true);
            }
        }

        for parts in cols {
            if let Some(attr) = resolve_column_attribute(parts, &by_alias, &resolved) {
                out.push(attr);
            }
        }

        if !order_by_cols.is_empty() {
            // In `ORDER BY`, an unqualified name resolves to a `SELECT` output column before
            // source tables, so a result alias sharing a name with a source column does not
            // read that source column. Only explicit aliases and plain column references name
            // a result column (`raw_name` on arbitrary expressions such as `ВЫРАЗИТЬ(... КАК Тип)`
            // is only the trailing identifier token).
            let select_outputs: Vec<&str> = self
                .select
                .fields
                .iter()
                .filter_map(|field| {
                    field.alias.as_ref().or_else(|| field.expr.column_name()).map(Name::as_str)
                })
                .collect();
            for parts in order_by_cols {
                if let [field] = parts {
                    if select_outputs
                        .iter()
                        .any(|output| stdx::case::eq_ignore_case(output, field.as_str()))
                    {
                        continue;
                    }
                }
                if let Some(attr) = resolve_column_attribute(parts, &by_alias, &resolved) {
                    out.push(attr);
                }
            }
        }

        let empty = AliasMap::new();
        for table in tables {
            for sub in &table.subquery {
                sub.collect_resolved_attributes_with_outer(&empty, out);
            }
        }
        for sq in subqueries {
            sq.collect_resolved_attributes_with_outer(&by_alias, out);
        }
        for union in &self.unions {
            union.query.collect_resolved_attributes_with_outer(outer_by_alias, out);
        }
    }

    /// Every column path that dereferences past its first hop, as the object the first hop
    /// refers to and the names that follow (`Т.Номенклатура.ЕдиницаИзмерения.Вес` →
    /// `(Справочник.Номенклатура, [ЕдиницаИзмерения, Вес])`).
    pub fn collect_dereference_chains(&self, out: &mut Vec<(MdoType, String, Vec<String>)>) {
        use std::collections::HashMap;

        let mut by_alias: HashMap<String, &ResolvedTable> = HashMap::new();
        for table in self.all_tables() {
            if let Some(meta) = &table.metadata {
                by_alias.insert(table.effective_name().fold_lower(), meta);
            }
        }
        let mut cols: Vec<&[Name]> = Vec::new();
        let mut subqueries: Vec<&SdblHir> = Vec::new();
        for expr in self.level_exprs() {
            walk_level_expr(expr, &mut cols, &mut subqueries, false);
        }
        for parts in cols {
            let [alias, field, rest @ ..] = parts else { continue };
            if rest.is_empty() {
                continue;
            }
            let Some(table) = by_alias.get(&alias.as_str().fold_lower()) else { continue };
            let Some(field) = find_attr_field(table, field.as_str()) else { continue };
            if let Some(target) = referred_object(&field.ty) {
                out.push((
                    target.mdo_type,
                    target.name.clone(),
                    rest.iter().map(|name| name.as_str().to_string()).collect(),
                ));
            }
        }
        for table in self.all_tables() {
            for sub in &table.subquery {
                sub.collect_dereference_chains(out);
            }
        }
        for sq in subqueries {
            sq.collect_dereference_chains(out);
        }
        for union in &self.unions {
            union.query.collect_dereference_chains(out);
        }
    }

    /// This level's own expressions: SELECT, JOIN-ON, WHERE, GROUP BY, HAVING, ORDER BY.
    pub(crate) fn level_exprs(&self) -> impl Iterator<Item = &ExprHir> {
        self.select
            .fields
            .iter()
            .map(|field| &field.expr)
            .chain(self.joins.iter().filter_map(|join| join.condition.as_ref()))
            .chain(self.where_clause.iter())
            .chain(self.group_by.iter().flat_map(|group_by| group_by.exprs.iter()))
            .chain(self.having.iter())
            .chain(
                self.order_by
                    .iter()
                    .flat_map(|order_by| order_by.items.iter().map(|item| &item.expr)),
            )
    }
}

/// Register one query level's alias bindings: unaliased sources bind under both full and
/// short fallback names first, then explicit aliases overwrite colliding fallbacks (matching
/// `Scope::add_table`). Sources with `metadata == None` still insert `None` to shadow outer aliases.
fn register_level_aliases<'a>(tables: &[&'a TableRef], by_alias: &mut AliasMap<'a>) {
    for table in tables.iter().filter(|t| t.alias.is_none()) {
        by_alias.insert(table.effective_name().fold_lower(), table.metadata.as_ref());
        by_alias.insert(table.binding_name().fold_lower(), table.metadata.as_ref());
    }
    for table in tables.iter().filter(|t| t.alias.is_some()) {
        by_alias.insert(table.binding_name().fold_lower(), table.metadata.as_ref());
    }
}

/// The object a reference-typed field points to, looking through defined types that
/// wrap a single reference.
fn referred_object(ty: &SdblType) -> Option<&crate::types::MdoRef> {
    match ty {
        SdblType::Ref(target) => Some(target),
        SdblType::DefinedType { underlying_type: Some(underlying), .. } => {
            referred_object(underlying)
        }
        _ => None,
    }
}

impl SdblHir {
    /// Every metadata object this query tree names in an expression rather than as a
    /// source: `ЗНАЧЕНИЕ(Справочник.Серии.ПустаяСсылка)` names `Справочник.Серии`, and
    /// `ВЫРАЗИТЬ(Т.Упаковка КАК Справочник.Упаковки)` names `Справочник.Упаковки`. The
    /// query reads such an object's data, so it is a query read like a FROM table; a
    /// non-metadata `ЗНАЧЕНИЕ(ВидДвиженияНакопления.Приход)` names nothing. Names are as
    /// written: whether the object exists is the caller's question.
    pub fn collect_referenced_objects(&self, out: &mut Vec<(MdoType, String)>) {
        for table in self.all_tables() {
            for param in &table.virtual_table_params {
                collect_expr_objects(param, out);
            }
            for sub in &table.subquery {
                sub.collect_referenced_objects(out);
            }
        }
        for field in &self.select.fields {
            collect_expr_objects(&field.expr, out);
        }
        for join in &self.joins {
            if let Some(cond) = &join.condition {
                collect_expr_objects(cond, out);
            }
        }
        if let Some(where_expr) = &self.where_clause {
            collect_expr_objects(where_expr, out);
        }
        if let Some(group_by) = &self.group_by {
            for expr in &group_by.exprs {
                collect_expr_objects(expr, out);
            }
        }
        if let Some(having) = &self.having {
            collect_expr_objects(having, out);
        }
        if let Some(order_by) = &self.order_by {
            for item in &order_by.items {
                collect_expr_objects(&item.expr, out);
            }
        }
        for union in &self.unions {
            union.query.collect_referenced_objects(out);
        }
    }
}

/// The object an `ЗНАЧЕНИЕ` or `ВЫРАЗИТЬ` call names, then every nested expression.
fn collect_expr_objects(expr: &ExprHir, out: &mut Vec<(MdoType, String)>) {
    match expr {
        ExprHir::FunctionCall { function, args, cast_target, .. } => {
            if let Some(target) = cast_target {
                out.push((target.mdo_type, target.name.clone()));
            }
            if matches!(function, FunctionKind::Value | FunctionKind::Type) {
                if let Some(ExprHir::ColumnRef { parts, .. }) = args.first() {
                    let valid_len = matches!(function, FunctionKind::Value) || parts.len() == 2;
                    if valid_len {
                        if let [kind, object, ..] = parts.as_slice() {
                            if let Ok(mdo_type) = kind.as_str().parse::<MdoType>() {
                                out.push((mdo_type, object.as_str().to_string()));
                            }
                        }
                    }
                }
            }
            for arg in args {
                collect_expr_objects(arg, out);
            }
        }
        ExprHir::Subquery { query, .. } => query.collect_referenced_objects(out),
        ExprHir::In { expr: inner, values, .. } => {
            collect_expr_objects(inner, out);
            match values {
                InValues::List(items) => {
                    for item in items {
                        collect_expr_objects(item, out);
                    }
                }
                InValues::Subquery(sq) => sq.collect_referenced_objects(out),
            }
        }
        ExprHir::BinaryOp { lhs, rhs, .. } => {
            collect_expr_objects(lhs, out);
            collect_expr_objects(rhs, out);
        }
        ExprHir::UnaryOp { expr: inner, .. } | ExprHir::IsNull { expr: inner, .. } => {
            collect_expr_objects(inner, out)
        }
        ExprHir::Refs { expr: inner, target, .. } => {
            if let Some(target) = target {
                out.push((target.mdo_type, target.name.clone()));
            }
            collect_expr_objects(inner, out);
        }
        ExprHir::Case { operand, when_clauses, else_expr, .. } => {
            if let Some(op) = operand {
                collect_expr_objects(op, out);
            }
            for clause in when_clauses {
                collect_expr_objects(&clause.condition, out);
                collect_expr_objects(&clause.result, out);
            }
            if let Some(else_e) = else_expr {
                collect_expr_objects(else_e, out);
            }
        }
        ExprHir::Between { expr: inner, low, high, .. } => {
            collect_expr_objects(inner, out);
            collect_expr_objects(low, out);
            collect_expr_objects(high, out);
        }
        ExprHir::Like { expr: inner, pattern, escape, .. } => {
            collect_expr_objects(inner, out);
            collect_expr_objects(pattern, out);
            if let Some(esc) = escape {
                collect_expr_objects(esc, out);
            }
        }
        ExprHir::Tuple { elements, .. } => {
            for elem in elements {
                collect_expr_objects(elem, out);
            }
        }
        ExprHir::InlineTable { column, fields, .. } => {
            collect_expr_objects(column, out);
            for field in fields {
                collect_expr_objects(&field.expr, out);
            }
        }
        ExprHir::ColumnRef { .. }
        | ExprHir::Literal { .. }
        | ExprHir::Parameter { .. }
        | ExprHir::Missing { .. } => {}
    }
}

/// Search every field bucket of a resolved table (a register keeps dimensions,
/// resources, and attributes separate from `fields`).
pub(crate) fn find_attr_field<'a>(table: &'a ResolvedTable, col: &str) -> Option<&'a FieldDef> {
    let in_bucket = |bucket: &'a [FieldDef]| bucket.iter().find(|f| f.matches_name(col));
    match table {
        ResolvedTable::Metadata { fields, .. } | ResolvedTable::TempTable { fields, .. } => {
            in_bucket(fields)
        }
        ResolvedTable::Register { fields, dimensions, resources, attributes, .. } => {
            in_bucket(fields)
                .or_else(|| in_bucket(dimensions))
                .or_else(|| in_bucket(resources))
                .or_else(|| in_bucket(attributes))
        }
    }
}

/// Gather this query level's column-ref paths and the nested subqueries to recurse
/// into. Descends ordinary expressions but stops at subquery boundaries — those
/// resolve against their own scope.
pub(crate) fn walk_level_expr<'a>(
    expr: &'a ExprHir,
    cols: &mut Vec<&'a [Name]>,
    subqueries: &mut Vec<&'a SdblHir>,
    descend_inline_tables: bool,
) {
    match expr {
        ExprHir::ColumnRef { parts, .. } => cols.push(parts.as_slice()),
        ExprHir::Subquery { query, .. } => subqueries.push(query),
        ExprHir::In { expr: inner, values, .. } => {
            walk_level_expr(inner, cols, subqueries, descend_inline_tables);
            match values {
                InValues::List(items) => {
                    for item in items {
                        walk_level_expr(item, cols, subqueries, descend_inline_tables);
                    }
                }
                InValues::Subquery(sq) => subqueries.push(sq),
            }
        }
        ExprHir::BinaryOp { lhs, rhs, .. } => {
            walk_level_expr(lhs, cols, subqueries, descend_inline_tables);
            walk_level_expr(rhs, cols, subqueries, descend_inline_tables);
        }
        ExprHir::UnaryOp { expr: inner, .. } => {
            walk_level_expr(inner, cols, subqueries, descend_inline_tables)
        }
        ExprHir::FunctionCall { function: FunctionKind::Value | FunctionKind::Type, .. } => {}
        ExprHir::FunctionCall { args, .. } => {
            for arg in args {
                walk_level_expr(arg, cols, subqueries, descend_inline_tables);
            }
        }
        ExprHir::Case { operand, when_clauses, else_expr, .. } => {
            if let Some(op) = operand {
                walk_level_expr(op, cols, subqueries, descend_inline_tables);
            }
            for clause in when_clauses {
                walk_level_expr(&clause.condition, cols, subqueries, descend_inline_tables);
                walk_level_expr(&clause.result, cols, subqueries, descend_inline_tables);
            }
            if let Some(else_e) = else_expr {
                walk_level_expr(else_e, cols, subqueries, descend_inline_tables);
            }
        }
        ExprHir::Between { expr: inner, low, high, .. } => {
            walk_level_expr(inner, cols, subqueries, descend_inline_tables);
            walk_level_expr(low, cols, subqueries, descend_inline_tables);
            walk_level_expr(high, cols, subqueries, descend_inline_tables);
        }
        ExprHir::Like { expr: inner, pattern, escape, .. } => {
            walk_level_expr(inner, cols, subqueries, descend_inline_tables);
            walk_level_expr(pattern, cols, subqueries, descend_inline_tables);
            if let Some(esc) = escape {
                walk_level_expr(esc, cols, subqueries, descend_inline_tables);
            }
        }
        ExprHir::IsNull { expr: inner, .. } | ExprHir::Refs { expr: inner, .. } => {
            walk_level_expr(inner, cols, subqueries, descend_inline_tables)
        }
        ExprHir::Tuple { elements, .. } => {
            for elem in elements {
                walk_level_expr(elem, cols, subqueries, descend_inline_tables);
            }
        }
        ExprHir::InlineTable { column, fields, inline_columns, .. } => {
            walk_level_expr(column, cols, subqueries, descend_inline_tables);
            if descend_inline_tables {
                let mut inner_cols = Vec::new();
                for field in fields {
                    walk_level_expr(&field.expr, &mut inner_cols, subqueries, true);
                }
                cols.extend(inner_cols.into_iter().filter(|parts| {
                    parts.len() >= 2
                        && !inline_columns.iter().any(|col| col == &parts[0].as_str().fold_lower())
                }));
            }
        }
        ExprHir::Literal { .. } | ExprHir::Parameter { .. } | ExprHir::Missing { .. } => {}
    }
}

/// Recurse an expression, descending into embedded subqueries to collect their
/// metadata-resolved tables.
fn collect_expr_tables<'a>(expr: &'a ExprHir, out: &mut Vec<&'a ResolvedTable>) {
    match expr {
        ExprHir::Subquery { query, .. } => query.collect_resolved_tables(out),
        ExprHir::In { expr: inner, values, .. } => {
            collect_expr_tables(inner, out);
            match values {
                InValues::List(items) => {
                    for item in items {
                        collect_expr_tables(item, out);
                    }
                }
                InValues::Subquery(sq) => sq.collect_resolved_tables(out),
            }
        }
        ExprHir::BinaryOp { lhs, rhs, .. } => {
            collect_expr_tables(lhs, out);
            collect_expr_tables(rhs, out);
        }
        ExprHir::UnaryOp { expr: inner, .. } => collect_expr_tables(inner, out),
        ExprHir::FunctionCall { args, .. } => {
            for arg in args {
                collect_expr_tables(arg, out);
            }
        }
        ExprHir::Case { operand, when_clauses, else_expr, .. } => {
            if let Some(op) = operand {
                collect_expr_tables(op, out);
            }
            for clause in when_clauses {
                collect_expr_tables(&clause.condition, out);
                collect_expr_tables(&clause.result, out);
            }
            if let Some(else_e) = else_expr {
                collect_expr_tables(else_e, out);
            }
        }
        ExprHir::Between { expr: inner, low, high, .. } => {
            collect_expr_tables(inner, out);
            collect_expr_tables(low, out);
            collect_expr_tables(high, out);
        }
        ExprHir::Like { expr: inner, pattern, escape, .. } => {
            collect_expr_tables(inner, out);
            collect_expr_tables(pattern, out);
            if let Some(esc) = escape {
                collect_expr_tables(esc, out);
            }
        }
        ExprHir::IsNull { expr: inner, .. } | ExprHir::Refs { expr: inner, .. } => {
            collect_expr_tables(inner, out)
        }
        ExprHir::Tuple { elements, .. } => {
            for elem in elements {
                collect_expr_tables(elem, out);
            }
        }
        ExprHir::InlineTable { column, fields, .. } => {
            collect_expr_tables(column, out);
            for field in fields {
                collect_expr_tables(&field.expr, out);
            }
        }
        ExprHir::ColumnRef { .. }
        | ExprHir::Literal { .. }
        | ExprHir::Parameter { .. }
        | ExprHir::Missing { .. } => {}
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectHir {
    pub fields: Vec<FieldHir>,

    pub distinct: bool,

    pub top: Option<u32>,
}

impl SelectHir {
    pub fn empty() -> Self {
        Self { fields: Vec::new(), distinct: false, top: None }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldHir {
    pub expr: ExprHir,

    pub alias: Option<Name>,

    pub has_as_keyword: bool,

    pub has_parse_error: bool,

    pub raw_name: Option<Name>,

    pub raw_name_range: Option<TextRange>,

    pub ty: SdblType,

    pub is_asterisk: bool,

    pub asterisk_qualifier: Option<String>,

    pub diagnostic_range: TextRange,

    pub range: TextRange,
}

impl FieldHir {
    pub fn alias_or_name(&self) -> Option<&Name> {
        self.alias.as_ref().or_else(|| self.expr.column_name()).or(self.raw_name.as_ref())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    pub parts: Vec<Name>,

    pub full_name: String,

    pub alias: Option<Name>,

    pub metadata: Option<ResolvedTable>,

    pub is_virtual_table: bool,

    pub virtual_table_params: Vec<ExprHir>,

    pub subquery: Vec<Box<SdblHir>>,

    pub parameter: Option<ParameterSource>,

    pub range: TextRange,
}

/// A query parameter `&Name` standing as a data source of a `FROM` list or a join.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterSource {
    /// The parameter name without the leading `&`.
    pub name: Name,
    /// The range of the `&Name` token in the query text.
    pub range: TextRange,
}

/// A parameter source of one batch statement, with the statement facts its rules need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterSourceUse {
    pub source: ParameterSource,
    /// Some member of the statement (the main query or a `UNION` member) has `INTO`.
    pub statement_has_into: bool,
    /// The range of the statement's `TOTALS` keyword.
    pub statement_totals: Option<TextRange>,
}

impl TableRef {
    pub fn missing(range: TextRange) -> Self {
        Self {
            parts: Vec::new(),
            full_name: String::new(),
            alias: None,
            metadata: None,
            is_virtual_table: false,
            virtual_table_params: Vec::new(),
            subquery: Vec::new(),
            parameter: None,
            range,
        }
    }

    /// The implicit alias of a physical Kind.Object source is its object name.
    pub fn binding_name(&self) -> &str {
        self.alias
            .as_ref()
            .map(|name| name.as_str())
            .or_else(|| {
                (self.parts.len() == 2 && !self.is_virtual_table).then(|| self.parts[1].as_str())
            })
            .unwrap_or(&self.full_name)
    }

    pub fn effective_name(&self) -> &str {
        self.alias.as_ref().map(|a| a.as_str()).unwrap_or(&self.full_name)
    }

    pub fn is_resolved(&self) -> bool {
        self.metadata.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedTable {
    Metadata {
        mdo_type: MdoType,
        name: String,
        /// The declared name of the tabular section whose rows this table holds. `None` when
        /// the table is the object itself, or when its third segment names no declared section.
        tabular_section: Option<String>,
        fields: Vec<FieldDef>,
        field_model_complete: bool,
    },

    Register {
        mdo_type: MdoType,
        name: String,
        fields: Vec<FieldDef>,
        dimensions: Vec<FieldDef>,
        resources: Vec<FieldDef>,
        attributes: Vec<FieldDef>,
        field_model_complete: bool,
    },

    TempTable {
        name: String,
        fields: Vec<FieldDef>,
        field_model_complete: bool,
        schema_complete: bool,
    },
}

impl ResolvedTable {
    /// True only when the field set is provably exhaustive for the table's
    /// schema, so an unknown-field diagnostic on this table is false-positive
    /// safe. Default is `false` by construction: callers must opt in only on
    /// fully-modeled tables.
    pub fn field_model_complete(&self) -> bool {
        match self {
            Self::Metadata { field_model_complete, .. }
            | Self::Register { field_model_complete, .. }
            | Self::TempTable { field_model_complete, .. } => *field_model_complete,
        }
    }

    pub fn find_field(&self, name: &str) -> Option<&FieldDef> {
        self.fields().iter().find(|f| f.matches_name(name))
    }

    /// Whether this table's offer of `name` is provisional — the field may not exist at all.
    ///
    /// Asks about every entry under the name rather than the first one, so the answer does
    /// not depend on the order the offering buckets are concatenated in: a name can be
    /// offered by more than one of them, and only the offering that knows the condition
    /// carries the mark.
    pub fn column_is_provisional(&self, name: &str) -> bool {
        self.fields().iter().any(|f| f.matches_name(name) && f.provisional)
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Metadata { name, .. } => name,
            Self::Register { name, .. } => name,
            Self::TempTable { name, .. } => name,
        }
    }

    pub fn fields(&self) -> &[FieldDef] {
        match self {
            Self::Metadata { fields, .. } => fields,
            Self::Register { fields, .. } => fields,
            Self::TempTable { fields, .. } => fields,
        }
    }

    pub fn dimensions(&self) -> &[FieldDef] {
        match self {
            Self::Register { dimensions, .. } => dimensions,
            _ => &[],
        }
    }

    pub fn resources(&self) -> &[FieldDef] {
        match self {
            Self::Register { resources, .. } => resources,
            _ => &[],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldDef {
    pub name: String,

    pub name_en: Option<String>,

    pub ty: SdblType,

    pub is_standard: bool,

    /// The field is listed although it may not exist: whether the platform actually exposes it
    /// depends on object settings the metadata model does not read (a register's subordination
    /// to a recorder, its action-/base-period properties).
    ///
    /// Listing it is deliberate, but only one direction of error is safe. A rule that reports
    /// a MISSING field stays silent on a field that is listed, so over-listing costs it a
    /// false negative — acceptable. A rule that reports a field offered by SEVERAL sources
    /// gets the opposite: an over-listed field invents a collision that the platform does not
    /// see. Such rules must not count a provisional field as an occurrence.
    pub provisional: bool,

    /// The declared register member a virtual-table field is derived from: `КоличествоОстаток`
    /// of `Остатки(...)` comes from the resource `Количество`. `None` for every field that is
    /// itself declared or standard. A query reading the derived field reads that member, so
    /// the graph links the read to it rather than to a name the configuration never declares.
    pub source: Option<String>,

    /// A temporary-table column whose `ty` is the declared type of an attribute of a metadata
    /// table, copied through a plain column reference. A walk through the fields of the
    /// referenced object is sound from such a column; from a column typed by any other
    /// expression (`ВЫРАЗИТЬ(...)`, a union of differently typed parts) it is not.
    pub declared_type: bool,
}

impl FieldDef {
    pub fn new(name: impl Into<String>, ty: SdblType) -> Self {
        Self {
            name: name.into(),
            name_en: None,
            ty,
            is_standard: false,
            provisional: false,
            source: None,
            declared_type: false,
        }
    }

    pub fn standard(name: impl Into<String>, name_en: impl Into<String>, ty: SdblType) -> Self {
        Self {
            name: name.into(),
            name_en: Some(name_en.into()),
            ty,
            is_standard: true,
            provisional: false,
            source: None,
            declared_type: false,
        }
    }

    /// A standard field whose presence depends on settings the metadata model cannot see.
    /// See [`FieldDef::provisional`].
    pub fn provisional_standard(
        name: impl Into<String>,
        name_en: impl Into<String>,
        ty: SdblType,
    ) -> Self {
        Self { provisional: true, ..Self::standard(name, name_en, ty) }
    }

    pub fn new_with_names(
        name: String,
        name_en: Option<String>,
        ty: SdblType,
        is_standard: bool,
    ) -> Self {
        Self {
            name,
            name_en,
            ty,
            is_standard,
            provisional: false,
            source: None,
            declared_type: false,
        }
    }

    /// See [`FieldDef::declared_type`].
    pub fn with_declared_type(mut self) -> Self {
        self.declared_type = true;
        self
    }

    /// A field a virtual table derives from the declared member `source`.
    pub fn derived_from(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    pub fn matches_name(&self, name: &str) -> bool {
        stdx::case::eq_ignore_case(&self.name, name)
            || self.name_en.as_ref().is_some_and(|n| stdx::case::eq_ignore_case(n, name))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinHir {
    pub join_type: JoinType,

    pub table: TableRef,

    pub condition: Option<ExprHir>,

    pub range: TextRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JoinType {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

impl JoinType {
    pub fn is_outer(&self) -> bool {
        matches!(self, Self::Left | Self::Right | Self::Full)
    }
}

impl std::fmt::Display for JoinType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Inner => write!(f, "INNER"),
            Self::Left => write!(f, "LEFT"),
            Self::Right => write!(f, "RIGHT"),
            Self::Full => write!(f, "FULL"),
            Self::Cross => write!(f, "CROSS"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupByHir {
    pub exprs: Vec<ExprHir>,

    pub range: TextRange,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderByHir {
    pub items: Vec<OrderByItem>,

    pub range: TextRange,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderByItem {
    pub expr: ExprHir,

    pub direction: SortDirection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SortDirection {
    #[default]
    Asc,
    Desc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnionHir {
    pub all: bool,

    pub query: Box<SdblHir>,

    pub range: TextRange,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExprHir {
    ColumnRef {
        parts: Vec<Name>,
        ty: SdblType,
        range: TextRange,
    },

    /// Nested tabular-section projection `З.Состав.(Поле1, Поле2 КАК П)`.
    InlineTable {
        column: Box<ExprHir>,
        fields: Vec<FieldHir>,
        /// Lowercased Russian and English column names of the tabular section, so post-HIR
        /// walkers preserve inner-column shadowing over outer aliases of the same name.
        inline_columns: Vec<String>,
        ty: SdblType,
        range: TextRange,
    },

    Literal {
        value: LiteralValue,
        ty: SdblType,
        range: TextRange,
    },

    BinaryOp {
        lhs: Box<ExprHir>,
        op: BinaryOp,
        rhs: Box<ExprHir>,
        ty: SdblType,
        range: TextRange,
    },

    UnaryOp {
        op: UnaryOp,
        expr: Box<ExprHir>,
        ty: SdblType,
        range: TextRange,
    },

    FunctionCall {
        function: FunctionKind,
        args: Vec<ExprHir>,
        member_access: Vec<Name>,
        /// The object a `ВЫРАЗИТЬ(... КАК Вид.Объект)` names. Kept apart from `ty`, which a
        /// dereference through parentheses erases while the query still reads the object.
        cast_target: Option<MdoRef>,
        ty: SdblType,
        range: TextRange,
    },

    Case {
        operand: Option<Box<ExprHir>>,
        when_clauses: Vec<WhenClause>,
        else_expr: Option<Box<ExprHir>>,
        ty: SdblType,
        range: TextRange,
    },

    Subquery {
        query: Box<SdblHir>,
        ty: SdblType,
        range: TextRange,
    },

    Parameter {
        name: Name,
        ty: SdblType,
        range: TextRange,
    },

    In {
        expr: Box<ExprHir>,
        negated: bool,
        values: InValues,
        ty: SdblType,
        range: TextRange,
    },

    Between {
        expr: Box<ExprHir>,
        negated: bool,
        low: Box<ExprHir>,
        high: Box<ExprHir>,
        ty: SdblType,
        range: TextRange,
    },

    Like {
        expr: Box<ExprHir>,
        negated: bool,
        pattern: Box<ExprHir>,
        escape: Option<Box<ExprHir>>,
        ty: SdblType,
        range: TextRange,
    },

    IsNull {
        expr: Box<ExprHir>,
        negated: bool,
        ty: SdblType,
        range: TextRange,
    },

    Refs {
        expr: Box<ExprHir>,
        target: Option<MdoRef>,
        ty: SdblType,
        range: TextRange,
    },

    Tuple {
        elements: Vec<ExprHir>,
        range: TextRange,
    },

    Missing {
        range: TextRange,
    },
}

impl ExprHir {
    pub fn ty(&self) -> &SdblType {
        match self {
            Self::ColumnRef { ty, .. } => ty,
            Self::InlineTable { ty, .. } => ty,
            Self::Literal { ty, .. } => ty,
            Self::BinaryOp { ty, .. } => ty,
            Self::UnaryOp { ty, .. } => ty,
            Self::FunctionCall { ty, .. } => ty,
            Self::Case { ty, .. } => ty,
            Self::Subquery { ty, .. } => ty,
            Self::Parameter { ty, .. } => ty,
            Self::In { ty, .. } => ty,
            Self::Between { ty, .. } => ty,
            Self::Like { ty, .. } => ty,
            Self::IsNull { ty, .. } => ty,
            Self::Refs { ty, .. } => ty,
            Self::Tuple { .. } => &SdblType::Unknown,
            Self::Missing { .. } => &SdblType::Error,
        }
    }

    /// The same expression typed `new_ty`; a tuple and a missing expression carry no type.
    pub fn with_type(mut self, new_ty: SdblType) -> Self {
        match &mut self {
            Self::ColumnRef { ty, .. }
            | Self::InlineTable { ty, .. }
            | Self::Literal { ty, .. }
            | Self::BinaryOp { ty, .. }
            | Self::UnaryOp { ty, .. }
            | Self::FunctionCall { ty, .. }
            | Self::Case { ty, .. }
            | Self::Subquery { ty, .. }
            | Self::Parameter { ty, .. }
            | Self::In { ty, .. }
            | Self::Between { ty, .. }
            | Self::Like { ty, .. }
            | Self::IsNull { ty, .. }
            | Self::Refs { ty, .. } => *ty = new_ty,
            Self::Tuple { .. } | Self::Missing { .. } => {}
        }
        self
    }

    pub fn range(&self) -> TextRange {
        match self {
            Self::ColumnRef { range, .. } => *range,
            Self::InlineTable { range, .. } => *range,
            Self::Literal { range, .. } => *range,
            Self::BinaryOp { range, .. } => *range,
            Self::UnaryOp { range, .. } => *range,
            Self::FunctionCall { range, .. } => *range,
            Self::Case { range, .. } => *range,
            Self::Subquery { range, .. } => *range,
            Self::Parameter { range, .. } => *range,
            Self::In { range, .. } => *range,
            Self::Between { range, .. } => *range,
            Self::Like { range, .. } => *range,
            Self::IsNull { range, .. } => *range,
            Self::Refs { range, .. } => *range,
            Self::Tuple { range, .. } => *range,
            Self::Missing { range } => *range,
        }
    }

    pub fn column_name(&self) -> Option<&Name> {
        match self {
            Self::ColumnRef { parts, .. } => parts.last(),
            Self::InlineTable { column, .. } => column.column_name(),
            _ => None,
        }
    }

    pub fn table_alias(&self) -> Option<&Name> {
        match self {
            Self::ColumnRef { parts, .. } if parts.len() >= 2 => parts.first(),
            Self::InlineTable { column, .. } => column.table_alias(),
            _ => None,
        }
    }

    pub fn is_nested_field_access(&self) -> bool {
        match self {
            Self::ColumnRef { parts, .. } => parts.len() >= 3,
            _ => false,
        }
    }

    pub fn column_parts(&self) -> Option<&[Name]> {
        match self {
            Self::ColumnRef { parts, .. } => Some(parts),
            Self::InlineTable { column, .. } => column.column_parts(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiteralValue {
    Integer(i64),
    Float(String),
    String(String),
    Boolean(bool),
    Date { year: u16, month: u8, day: u8 },
    DateTime { year: u16, month: u8, day: u8, hour: u8, minute: u8, second: u8 },
    Null,
    Undefined,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinaryOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,

    And,
    Or,

    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

impl BinaryOp {
    pub fn is_comparison(&self) -> bool {
        matches!(self, Self::Eq | Self::Ne | Self::Lt | Self::Le | Self::Gt | Self::Ge)
    }

    pub fn is_logical(&self) -> bool {
        matches!(self, Self::And | Self::Or)
    }

    pub fn is_arithmetic(&self) -> bool {
        matches!(self, Self::Add | Self::Sub | Self::Mul | Self::Div | Self::Mod)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnaryOp {
    Not,
    Neg,
    Pos,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FunctionKind {
    Sum,
    Avg,
    Min,
    Max,
    Count,

    Substring,
    Upper,
    Lower,
    Ltrim,
    Rtrim,

    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
    BeginOfPeriod,
    EndOfPeriod,
    DateTime,
    DateDiff,

    Cast,
    Isnull,
    Type,
    ValueType,
    Presentation,
    Value,

    Ref,

    Unknown(String),
}

impl FunctionKind {
    pub fn is_aggregate(&self) -> bool {
        matches!(self, Self::Sum | Self::Avg | Self::Min | Self::Max | Self::Count)
    }

    pub fn name_ru(&self) -> &str {
        match self {
            Self::Sum => "СУММА",
            Self::Avg => "СРЕДНЕЕ",
            Self::Min => "МИНИМУМ",
            Self::Max => "МАКСИМУМ",
            Self::Count => "КОЛИЧЕСТВО",
            Self::Substring => "ПОДСТРОКА",
            Self::Upper => "ВРЕГ",
            Self::Lower => "НРЕГ",
            Self::Ltrim => "СОКРЛ",
            Self::Rtrim => "СОКРП",
            Self::Year => "ГОД",
            Self::Month => "МЕСЯЦ",
            Self::Day => "ДЕНЬ",
            Self::Hour => "ЧАС",
            Self::Minute => "МИНУТА",
            Self::Second => "СЕКУНДА",
            Self::BeginOfPeriod => "НАЧАЛОПЕРИОДА",
            Self::EndOfPeriod => "КОНЕЦПЕРИОДА",
            Self::DateTime => "ДАТАВРЕМЯ",
            Self::DateDiff => "РАЗНОСТЬДАТ",
            Self::Cast => "ВЫРАЗИТЬ",
            Self::Isnull => "ЕСТЬNULL",
            Self::Type => "ТИП",
            Self::ValueType => "ТИПЗНАЧЕНИЯ",
            Self::Presentation => "ПРЕДСТАВЛЕНИЕ",
            Self::Value => "ЗНАЧЕНИЕ",
            Self::Ref => "ССЫЛКА",
            Self::Unknown(name) => name.as_str(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhenClause {
    pub condition: ExprHir,
    pub result: ExprHir,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InValues {
    List(Vec<ExprHir>),
    Subquery(Box<SdblHir>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdblQuery {
    pub hir: SdblHir,

    pub range: TextRange,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdblPackage {
    pub(crate) queries: Vec<SdblQuery>,

    pub(crate) parameter_sources: Vec<ParameterSourceUse>,

    pub source_map: crate::source_map::SdblSourceMap,
}

impl SdblPackage {
    pub fn query_at_offset(&self, offset: TextSize) -> Option<&SdblQuery> {
        self.queries.iter().find(|q| q.range.start() <= offset && offset <= q.range.end())
    }

    pub fn queries(&self) -> &[SdblQuery] {
        &self.queries
    }

    pub fn parameter_sources(&self) -> &[ParameterSourceUse] {
        &self.parameter_sources
    }

    /// Approximate live heap bytes for Salsa's `memory_usage` report. Counts the
    /// `queries` vector backbone and the per-query [`SdblSourceMap`], which holds a
    /// `TokenInfo` for every classified token in the query and therefore scales
    /// with query size. The recursive `SdblHir` clause/expression tree owned inside
    /// each query is *not* deeply traversed — it is approximated by the source map,
    /// which it parallels — so this under-counts deeply-nested queries by a small
    /// factor.
    pub fn estimated_heap(&self) -> usize {
        let mut bytes = self.queries.len() * std::mem::size_of::<SdblQuery>();
        bytes += self.parameter_sources.len() * std::mem::size_of::<ParameterSourceUse>();
        bytes += self.source_map.estimated_heap();
        bytes
    }

    pub fn all_diagnostics(&self) -> impl Iterator<Item = &crate::diagnostics::SdblDiagnostic> {
        let mut all = Vec::new();
        for q in &self.queries {
            Self::collect_diagnostics_recursive(&q.hir, &mut all);
        }
        all.into_iter()
    }

    pub(crate) fn collect_diagnostics_recursive<'a>(
        hir: &'a SdblHir,
        diagnostics: &mut Vec<&'a crate::diagnostics::SdblDiagnostic>,
    ) {
        diagnostics.extend(hir.diagnostics.iter());

        for field in &hir.select.fields {
            Self::collect_expr_diagnostics(&field.expr, diagnostics);
        }

        for table in &hir.from {
            for param in &table.virtual_table_params {
                Self::collect_expr_diagnostics(param, diagnostics);
            }
            for subquery in &table.subquery {
                Self::collect_diagnostics_recursive(subquery, diagnostics);
            }
        }

        for join in &hir.joins {
            for param in &join.table.virtual_table_params {
                Self::collect_expr_diagnostics(param, diagnostics);
            }
            for subquery in &join.table.subquery {
                Self::collect_diagnostics_recursive(subquery, diagnostics);
            }
            if let Some(ref cond) = join.condition {
                Self::collect_expr_diagnostics(cond, diagnostics);
            }
        }

        if let Some(ref where_expr) = hir.where_clause {
            Self::collect_expr_diagnostics(where_expr, diagnostics);
        }

        if let Some(ref group_by) = hir.group_by {
            for expr in &group_by.exprs {
                Self::collect_expr_diagnostics(expr, diagnostics);
            }
        }

        if let Some(ref having) = hir.having {
            Self::collect_expr_diagnostics(having, diagnostics);
        }

        if let Some(ref order_by) = hir.order_by {
            for item in &order_by.items {
                Self::collect_expr_diagnostics(&item.expr, diagnostics);
            }
        }

        for union in &hir.unions {
            Self::collect_diagnostics_recursive(&union.query, diagnostics);
        }
    }

    fn collect_expr_diagnostics<'a>(
        expr: &'a ExprHir,
        diagnostics: &mut Vec<&'a crate::diagnostics::SdblDiagnostic>,
    ) {
        match expr {
            ExprHir::In { expr: inner, values, .. } => {
                Self::collect_expr_diagnostics(inner, diagnostics);
                match values {
                    InValues::List(items) => {
                        for item in items {
                            Self::collect_expr_diagnostics(item, diagnostics);
                        }
                    }
                    InValues::Subquery(sq) => {
                        Self::collect_diagnostics_recursive(sq, diagnostics);
                    }
                }
            }
            ExprHir::Subquery { query, .. } => {
                Self::collect_diagnostics_recursive(query, diagnostics);
            }
            ExprHir::BinaryOp { lhs, rhs, .. } => {
                Self::collect_expr_diagnostics(lhs, diagnostics);
                Self::collect_expr_diagnostics(rhs, diagnostics);
            }
            ExprHir::UnaryOp { expr: inner, .. } => {
                Self::collect_expr_diagnostics(inner, diagnostics);
            }
            ExprHir::FunctionCall { args, .. } => {
                for arg in args {
                    Self::collect_expr_diagnostics(arg, diagnostics);
                }
            }
            ExprHir::Case { operand, when_clauses, else_expr, .. } => {
                if let Some(op) = operand {
                    Self::collect_expr_diagnostics(op, diagnostics);
                }
                for clause in when_clauses {
                    Self::collect_expr_diagnostics(&clause.condition, diagnostics);
                    Self::collect_expr_diagnostics(&clause.result, diagnostics);
                }
                if let Some(else_e) = else_expr {
                    Self::collect_expr_diagnostics(else_e, diagnostics);
                }
            }
            ExprHir::Between { expr: inner, low, high, .. } => {
                Self::collect_expr_diagnostics(inner, diagnostics);
                Self::collect_expr_diagnostics(low, diagnostics);
                Self::collect_expr_diagnostics(high, diagnostics);
            }
            ExprHir::Like { expr: inner, pattern, escape, .. } => {
                Self::collect_expr_diagnostics(inner, diagnostics);
                Self::collect_expr_diagnostics(pattern, diagnostics);
                if let Some(esc) = escape {
                    Self::collect_expr_diagnostics(esc, diagnostics);
                }
            }
            ExprHir::IsNull { expr: inner, .. } | ExprHir::Refs { expr: inner, .. } => {
                Self::collect_expr_diagnostics(inner, diagnostics);
            }
            ExprHir::Tuple { elements, .. } => {
                for elem in elements {
                    Self::collect_expr_diagnostics(elem, diagnostics);
                }
            }
            ExprHir::InlineTable { column, fields, .. } => {
                Self::collect_expr_diagnostics(column, diagnostics);
                for field in fields {
                    Self::collect_expr_diagnostics(&field.expr, diagnostics);
                }
            }
            ExprHir::ColumnRef { .. }
            | ExprHir::Literal { .. }
            | ExprHir::Parameter { .. }
            | ExprHir::Missing { .. } => {}
        }
    }

    pub fn empty() -> Self {
        Self {
            queries: Vec::new(),
            parameter_sources: Vec::new(),
            source_map: crate::source_map::SdblSourceMap::new(),
        }
    }
}
