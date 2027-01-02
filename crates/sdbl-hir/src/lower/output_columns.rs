//! The columns a query offers to whoever reads its result: the outer query of a nested one,
//! the queries after `ПОМЕСТИТЬ`, or `УПОРЯДОЧИТЬ ПО` / `ИТОГИ`.
//!
//! The naming follows the platform (verified on 8.3.27): an alias names its column; a column
//! without one is named by its path behind the source, glued together (`Т.Родитель.Код` is
//! `РодительКод`); a repeated name gets the first free number, and aliases are taken first;
//! only a bare column reference without an alias answers to both spellings of a standard field,
//! and the platform numbers the Russian and English spellings independently against taken names.

use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::CaseExt;

use syntax::ast::AstNode;

use crate::hir::{ExprHir, FieldDef, JoinHir, Name, SdblHir, SelectHir, TableRef};

/// The columns of `hir` and whether their set is known in full, so that a name absent from it
/// is provably absent. `trust_types` is false when the result is a union: the same column of
/// another part may be typed differently, and the first part alone would speak for all of them.
pub(super) fn output_columns(
    hir: &SdblHir,
    query: &syntax::ast::SdblQuery,
    trust_types: bool,
) -> (Vec<FieldDef>, bool) {
    let (indexed, complete) = output_columns_indexed(hir, query, trust_types);
    (indexed.into_iter().map(|(_, field)| field).collect(), complete)
}

/// Like [`output_columns`], preserving each emitted column's 0-based index in `hir.select.fields`
/// so `UNION` type merging stays aligned even when an unnamed expression (e.g. a literal) is
/// omitted from the named list.
pub(super) fn output_columns_indexed(
    hir: &SdblHir,
    query: &syntax::ast::SdblQuery,
    trust_types: bool,
) -> (Vec<(usize, FieldDef)>, bool) {
    output_columns_for_tables_indexed(&hir.from, &hir.joins, &hir.select, query, trust_types)
}

fn output_columns_for_tables_indexed(
    from: &[TableRef],
    joins: &[JoinHir],
    select: &SelectHir,
    query: &syntax::ast::SdblQuery,
    trust_types: bool,
) -> (Vec<(usize, FieldDef)>, bool) {
    let tables: Vec<&TableRef> = from.iter().chain(joins.iter().map(|j| &j.table)).collect();
    let ast_fields = matching_ast_fields(select, query);
    let query_opaque = select.fields.is_empty()
        || ast_fields.is_none()
        || query.syntax().descendants().any(|n| {
            matches!(n.kind(), syntax::SyntaxKind::ERROR | syntax::SyntaxKind::SDBL_QUERY_EXTENSION)
        });
    let mut complete = !query_opaque;
    // Once an opaque or unprovable item precedes a field, auto-assigned numbers may shift, so
    // subsequent unaliased columns stay provisional and do not carry `declared_type`.
    let mut open_prefix = query_opaque;

    let mut taken: FxHashSet<String> = select
        .fields
        .iter()
        .filter_map(|field| field.alias.as_ref().map(|alias| alias.fold_lower()))
        .collect();
    let mut next_number: FxHashMap<String, u32> = FxHashMap::default();

    let mut columns = Vec::new();
    for (index, field) in select.fields.iter().enumerate() {
        let is_bare_col = ast_fields
            .as_ref()
            .and_then(|fields| fields.get(index))
            .is_some_and(is_bare_column_ref);

        if field.is_asterisk
            || field.has_parse_error
            || matches!(field.expr, ExprHir::InlineTable { .. })
        {
            complete = false;
            open_prefix = true;
            if let Some(alias) = &field.alias {
                columns.push((index, FieldDef::new(alias.as_str(), field.ty.clone())));
            }
            continue;
        }

        let mut name_en = None;
        let mut provisional = false;
        let name = match (&field.alias, &field.expr) {
            (Some(alias), _) => alias.to_string(),
            (None, ExprHir::ColumnRef { parts, .. }) if is_bare_col => {
                let (base_ru, base_en) = match source_column(&tables, parts) {
                    Some(known) => {
                        if known.provisional {
                            complete = false;
                            open_prefix = true;
                        }
                        (known.name, known.name_en)
                    }
                    None => {
                        complete = false;
                        open_prefix = true;
                        (path_behind_source(&tables, parts).concat(), None)
                    }
                };
                provisional = open_prefix;
                let name = claim_free_name(&base_ru, &mut taken, &mut next_number);
                name_en = base_en
                    .filter(|en| !stdx::case::eq_ignore_case(en, &base_ru))
                    .map(|en| claim_free_name(&en, &mut taken, &mut next_number));
                name
            }
            (None, _) => {
                complete = false;
                open_prefix = true;
                let Some(raw) = field.alias_or_name() else {
                    continue;
                };
                provisional = true;
                claim_free_name(raw.as_str(), &mut taken, &mut next_number)
            }
        };

        // A provisional column's auto-assigned name may actually belong to an unexpanded `*` or
        // opaque column of a different type, so its type is unknown rather than proven.
        let ty = if provisional { crate::SdblType::Unknown } else { field.ty.clone() };
        let mut column = FieldDef::new(name, ty);
        column.name_en = name_en;
        column.provisional = provisional;
        if trust_types
            && !provisional
            && is_bare_col
            && super::copies_declared_attribute_in(&tables, &field.expr)
        {
            column = column.with_declared_type();
        }
        columns.push((index, column));
    }
    (columns, complete)
}

/// Claims `base`, `base1`, `base2`, … using a per-base cursor so repeated columns stay O(N)
/// overall while still skipping numbers reserved earlier by explicit aliases or other columns.
fn claim_free_name(
    base: &str,
    taken: &mut FxHashSet<String>,
    next_number: &mut FxHashMap<String, u32>,
) -> String {
    let key = base.fold_lower();
    let mut n = next_number.get(&key).copied().unwrap_or(0);
    loop {
        let candidate = if n == 0 { base.to_owned() } else { format!("{base}{n}") };
        n += 1;
        if taken.insert(candidate.fold_lower()) {
            next_number.insert(key, n);
            return candidate;
        }
    }
}

/// How many leading parts of a column reference name its source rather than a field.
fn qualifier_len(tables: &[&TableRef], parts: &[Name]) -> usize {
    if parts.len() < 2 {
        return 0;
    }
    if super::resolve_unique_source_in(tables, &parts[0]).is_some() {
        return 1;
    }
    full_name_source(tables, parts).map_or(0, |source| source.parts.len())
}

/// The unaliased source whose full name (`Справочник.Валюты`, `РегистрНакопления.Х.Остатки`)
/// is the longest unique prefix of `parts`.
fn full_name_source<'a>(tables: &[&'a TableRef], parts: &[Name]) -> Option<&'a TableRef> {
    let mut best: Option<&'a TableRef> = None;
    let mut ambiguous = false;
    for &source in tables {
        if source.alias.is_some()
            || source.parts.is_empty()
            || source.parts.len() >= parts.len()
            || !source.parts.iter().zip(parts).all(|(a, b)| stdx::case::eq_ignore_case(a, b))
        {
            continue;
        }
        match best {
            Some(current) if source.parts.len() < current.parts.len() => {}
            Some(current) if source.parts.len() == current.parts.len() => ambiguous = true,
            _ => {
                best = Some(source);
                ambiguous = false;
            }
        }
    }
    (!ambiguous).then_some(best).flatten()
}

fn path_behind_source<'a>(tables: &[&TableRef], parts: &'a [Name]) -> &'a [Name] {
    &parts[qualifier_len(tables, parts)..]
}

struct SourceColumn {
    name: String,
    name_en: Option<String>,
    provisional: bool,
}

/// Both names of the column an unaliased reference to a single field produces, together with
/// whether the source column itself is provisional, or `None` when it is a dereference or not
/// listed by a unique source.
fn source_column(tables: &[&TableRef], parts: &[Name]) -> Option<SourceColumn> {
    let [column] = path_behind_source(tables, parts) else { return None };
    let found = |source: &TableRef| -> Option<SourceColumn> {
        if source.parameter.is_some() {
            return Some(SourceColumn {
                name: column.to_string(),
                name_en: None,
                provisional: false,
            });
        }
        let field = source.metadata.as_ref()?.find_field(column)?;
        Some(SourceColumn {
            name: field.name.clone(),
            name_en: field.name_en.clone(),
            provisional: field.provisional,
        })
    };
    match qualifier_len(tables, parts) {
        0 => {
            let mut sources = tables.iter().copied().filter_map(found);
            let first = sources.next()?;
            sources.next().is_none().then_some(first)
        }
        1 => found(super::resolve_unique_source_in(tables, &parts[0])?),
        _ => found(full_name_source(tables, parts)?),
    }
}

fn matching_ast_fields(
    select: &SelectHir,
    query: &syntax::ast::SdblQuery,
) -> Option<Vec<syntax::ast::SdblSelectedField>> {
    let ast_fields: Vec<_> = query.field_list()?.fields().collect();
    (ast_fields.len() == select.fields.len()).then_some(ast_fields)
}

fn is_bare_column_ref(ast_field: &syntax::ast::SdblSelectedField) -> bool {
    let Some(expr_node) = ast_field.expression() else {
        return false;
    };
    let mut refs =
        expr_node.descendants().filter(|n| n.kind() == syntax::SyntaxKind::SDBL_COLUMN_REF);
    matches!(
        (refs.next(), refs.next()),
        (Some(col_ref), None)
            if syntax::ast_utils::same_significant_tokens(&expr_node, &col_ref)
    )
}
