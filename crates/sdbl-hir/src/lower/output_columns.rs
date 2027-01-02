//! The columns a query offers to whoever reads its result: the outer query of a nested one, or
//! the queries after `ПОМЕСТИТЬ`.
//!
//! The naming follows the platform (measured on 8.3.27.2490 by running the queries): an alias
//! names its column; a column without one is named by its path behind the source, glued
//! together (`Т.Родитель.Код` is `РодительКод`); a repeated name gets the first free number,
//! and aliases are taken first; only a column without an alias answers to both spellings of a
//! standard field.

use rustc_hash::FxHashSet;
use stdx::case::CaseExt;

use syntax::ast::AstNode;

use crate::hir::{ExprHir, FieldDef, Name, SdblHir, TableRef};

/// The columns of `hir` and whether their set is known in full, so that a name absent from it
/// is provably absent. `trust_types` is false when the result is a union: the same column of
/// another part may be typed differently, and the first part alone would speak for all of them.
pub(super) fn output_columns(
    hir: &SdblHir,
    query: &syntax::ast::SdblQuery,
    trust_types: bool,
) -> (Vec<FieldDef>, bool) {
    let mut complete = projection_is_closed(hir, query);
    let mut taken: FxHashSet<String> = hir
        .select
        .fields
        .iter()
        .filter_map(|field| field.alias.as_ref().map(|alias| alias.fold_lower()))
        .collect();

    let mut columns = Vec::new();
    for field in &hir.select.fields {
        let mut name_en = None;
        let name = match (&field.alias, &field.expr) {
            (Some(alias), _) => alias.to_string(),
            (None, ExprHir::ColumnRef { parts, .. }) => {
                let (name, en) = match source_column(hir, parts) {
                    Some(known) => known,
                    None => {
                        complete = false;
                        (path_behind_source(hir, parts).concat(), None)
                    }
                };
                let number = (0u32..)
                    .map(|n| if n == 0 { String::new() } else { n.to_string() })
                    .find(|n| !taken.contains(&format!("{name}{n}").fold_lower()))
                    .unwrap_or_default();
                name_en = en.map(|en| format!("{en}{number}"));
                let name = format!("{name}{number}");
                taken.insert(name.fold_lower());
                name
            }
            (None, _) => match field.alias_or_name() {
                Some(name) => name.to_string(),
                None => continue,
            },
        };

        let mut column = FieldDef::new(name, field.ty.clone());
        column.name_en = name_en;
        if trust_types && super::copies_declared_attribute(hir, &field.expr) {
            column = column.with_declared_type();
        }
        columns.push(column);
    }
    (columns, complete)
}

/// How many leading parts of a column reference name its source rather than a field.
fn qualifier_len(hir: &SdblHir, parts: &[Name]) -> usize {
    if parts.len() < 2 {
        return 0;
    }
    if super::resolve_unique_source(hir, &parts[0]).is_some() {
        return 1;
    }
    full_name_source(hir, parts).map_or(0, |source| source.parts.len())
}

/// The unaliased source whose full name, `Справочник.Валюты`, opens the reference.
fn full_name_source<'a>(hir: &'a SdblHir, parts: &[Name]) -> Option<&'a TableRef> {
    hir.all_tables().find(|source| {
        source.alias.is_none()
            && !source.parts.is_empty()
            && source.parts.len() < parts.len()
            && source.parts.iter().zip(parts).all(|(a, b)| stdx::case::eq_ignore_case(a, b))
    })
}

fn path_behind_source<'a>(hir: &SdblHir, parts: &'a [Name]) -> &'a [Name] {
    &parts[qualifier_len(hir, parts)..]
}

/// Both names of the column an unaliased reference to a single field produces, or `None` when
/// they cannot be proven: a dereference, or a field the source model does not list.
fn source_column(hir: &SdblHir, parts: &[Name]) -> Option<(String, Option<String>)> {
    let [column] = path_behind_source(hir, parts) else { return None };
    let found = |source: &TableRef| {
        if source.parameter.is_some() {
            return Some((column.to_string(), None));
        }
        let field = source.metadata.as_ref()?.find_field(column)?;
        Some((field.name.clone(), field.name_en.clone()))
    };
    match qualifier_len(hir, parts) {
        0 => {
            let mut sources = hir.all_tables().filter_map(found);
            let first = sources.next()?;
            sources.next().is_none().then_some(first)
        }
        1 => found(super::resolve_unique_source(hir, &parts[0])?),
        _ => found(full_name_source(hir, parts)?),
    }
}

/// True when the `SELECT` fully fixes its column set: no `*`, no inline-table expansion, no
/// parse error, no `{...}` DCS query extension, and every projected field has either an
/// explicit alias or a bare column reference (not parenthesized or member-dereferenced).
fn projection_is_closed(hir: &SdblHir, query: &syntax::ast::SdblQuery) -> bool {
    let query_node = query.syntax();
    if hir.select.fields.is_empty()
        || query_node.descendants().any(|n| {
            matches!(n.kind(), syntax::SyntaxKind::ERROR | syntax::SyntaxKind::SDBL_QUERY_EXTENSION)
        })
    {
        return false;
    }
    let Some(fl) = query.field_list() else {
        return false;
    };
    let ast_fields: Vec<_> = fl.fields().collect();
    if ast_fields.len() != hir.select.fields.len() {
        return false;
    }
    hir.select.fields.iter().zip(ast_fields.iter()).all(|(f, ast_field)| {
        if f.is_asterisk || f.has_parse_error || matches!(f.expr, ExprHir::InlineTable { .. }) {
            return false;
        }
        if f.alias.is_some() {
            return true;
        }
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
    })
}
