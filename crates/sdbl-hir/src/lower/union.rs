use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

use super::context::LoweringContext;
use super::resolve_unique_source;
use crate::diagnostics::SdblDiagnostic;
use crate::hir::{ExprHir, Name, SdblHir, TableRef};

impl LoweringContext<'_> {
    /// Members of a `ОБЪЕДИНИТЬ` chain whose column count differs from the first member's, as
    /// `(member index, diagnostic)` pairs.
    ///
    /// The platform rejects a union whose parts select a different number of columns. The rule
    /// speaks only when the count of EVERY part is known exactly: a part whose count is not
    /// provable (`*` over a source the lowering cannot enumerate, a text with a syntax error)
    /// silences the whole chain, because a false error on a legal query costs more than a
    /// missed one. Type compatibility of the united columns is a different question and is
    /// not asked here.
    pub(super) fn union_field_count_mismatches(
        &self,
        members: &[&SdblHir],
    ) -> Vec<(usize, SdblDiagnostic)> {
        if self.graph_only || !self.syntax_clean || members.len() < 2 {
            return Vec::new();
        }
        let mut cache = FxHashMap::default();
        let Some(counts) =
            members.iter().map(|m| select_column_count(m, &mut cache)).collect::<Option<Vec<_>>>()
        else {
            return Vec::new();
        };
        let expected = counts[0];
        if !counts[1..].iter().any(|count| *count != expected) {
            return Vec::new();
        }
        let mut params = Vec::new();
        let mut seen_names = FxHashSet::default();
        let mut visited = FxHashSet::default();
        for member in members {
            collect_unaliased_parameters(member, &mut visited, &mut seen_names, &mut params);
        }
        let parameters: Arc<[Name]> = Arc::from(params);
        counts
            .iter()
            .enumerate()
            .skip(1)
            .filter(|(_, count)| **count != expected)
            .filter_map(|(index, count)| {
                let fields = &members[index].select.fields;
                let range = text_size::TextRange::new(
                    fields.first()?.range.start(),
                    fields.last()?.range.end(),
                );
                Some((
                    index,
                    SdblDiagnostic::UnionFieldCountMismatch {
                        expected,
                        actual: *count,
                        parameters: Arc::clone(&parameters),
                        range,
                    },
                ))
            })
            .collect()
    }
}

/// Collects deduplicated bare unaliased `&Parameter` names from `hir`'s select list and from any
/// derived tables expanded into it through `*` / `Source.*`, mirroring [`select_column_count`].
pub(super) fn collect_unaliased_parameters(
    hir: &SdblHir,
    visited: &mut FxHashSet<*const SdblHir>,
    seen_names: &mut FxHashSet<Name>,
    out: &mut Vec<Name>,
) {
    if !visited.insert(std::ptr::from_ref(hir)) {
        return;
    }
    for field in &hir.select.fields {
        if field.is_asterisk {
            match field.asterisk_qualifier.as_deref() {
                Some(qualifier) => {
                    if let Some(sub) = resolve_unique_source(hir, qualifier)
                        .and_then(|table| table.subquery.first())
                    {
                        collect_unaliased_parameters(sub, visited, seen_names, out);
                    }
                }
                None => {
                    for table in hir.all_tables() {
                        if let Some(sub) = table.subquery.first() {
                            collect_unaliased_parameters(sub, visited, seen_names, out);
                        }
                    }
                }
            }
            continue;
        }
        // Only a bare `&Param` spanning the entire field expression can be replaced with a column
        // list; parenthesised expressions or member access (`(&Obj).Code`) lower to the inner
        // `ExprHir::Parameter` with a strictly narrower range.
        if field.alias.is_none() {
            if let ExprHir::Parameter { name, range, .. } = &field.expr {
                if *range == field.diagnostic_range && seen_names.insert(name.clone()) {
                    out.push(name.clone());
                }
            }
        }
    }
}

/// The number of result columns of a query, or `None` when it cannot be proven.
pub(super) fn select_column_count(
    hir: &SdblHir,
    cache: &mut FxHashMap<*const SdblHir, Option<usize>>,
) -> Option<usize> {
    let key = std::ptr::from_ref(hir);
    if let Some(&cached) = cache.get(&key) {
        return cached;
    }
    let result = compute_select_column_count(hir, cache);
    cache.insert(key, result);
    result
}

fn compute_select_column_count(
    hir: &SdblHir,
    cache: &mut FxHashMap<*const SdblHir, Option<usize>>,
) -> Option<usize> {
    if hir.select.fields.is_empty() {
        return None;
    }
    let mut total: usize = 0;
    for field in &hir.select.fields {
        if field.has_parse_error {
            return None;
        }
        let width = if field.is_asterisk {
            asterisk_column_count(hir, field.asterisk_qualifier.as_deref(), cache)?
        } else {
            1
        };
        total = total.checked_add(width)?;
    }
    Some(total)
}

/// What `*` or `Источник.*` expands to. Only a derived table is enumerable: its columns are
/// exactly the select list of the nested query. A metadata table's expansion also carries
/// platform-synthesised columns the field model does not list exhaustively, and a temporary
/// table's model drops unnamed columns, so neither is counted.
fn asterisk_column_count(
    hir: &SdblHir,
    qualifier: Option<&str>,
    cache: &mut FxHashMap<*const SdblHir, Option<usize>>,
) -> Option<usize> {
    if hir.has_unlowered_joins {
        return None;
    }
    match qualifier {
        Some(qualifier) => {
            let source = resolve_unique_source(hir, qualifier)?;
            derived_table_column_count(source, cache)
        }
        None => {
            let mut sources = hir.all_tables().peekable();
            sources.peek()?;
            sources.try_fold(0usize, |acc, table| {
                acc.checked_add(derived_table_column_count(table, cache)?)
            })
        }
    }
}

fn derived_table_column_count(
    table: &TableRef,
    cache: &mut FxHashMap<*const SdblHir, Option<usize>>,
) -> Option<usize> {
    select_column_count(table.subquery.first()?, cache)
}

const MAX_EXPANDED_UNION_COLS: usize = 512;

/// Expands a query's output column types in positional order, unfolding `*` / `Source.*` over
/// derived tables. Checks column count with memoization first and enforces a cap so repeated
/// derived asterisks (`D.*, D.*, ...`) never explode memory. For unqualified `*`, expands only
/// when the query has a single unambiguous source (no `JOIN`s or comma sources whose order
/// diverges from `all_tables()`).
pub(super) fn expand_member_field_types(hir: &SdblHir) -> Option<Vec<crate::types::SdblType>> {
    let mut count_cache = FxHashMap::default();
    let count = select_column_count(hir, &mut count_cache)?;
    if count > MAX_EXPANDED_UNION_COLS {
        return None;
    }
    let mut type_cache = FxHashMap::default();
    expand_member_field_types_cached(hir, &mut count_cache, &mut type_cache)
}

fn expand_member_field_types_cached(
    hir: &SdblHir,
    count_cache: &mut FxHashMap<*const SdblHir, Option<usize>>,
    type_cache: &mut FxHashMap<*const SdblHir, Option<Vec<crate::types::SdblType>>>,
) -> Option<Vec<crate::types::SdblType>> {
    let key = std::ptr::from_ref(hir);
    if let Some(cached) = type_cache.get(&key) {
        return cached.clone();
    }
    let count = select_column_count(hir, count_cache)?;
    if count > MAX_EXPANDED_UNION_COLS {
        type_cache.insert(key, None);
        return None;
    }
    let result = compute_expanded_member_field_types(hir, count_cache, type_cache);
    type_cache.insert(key, result.clone());
    result
}

fn compute_expanded_member_field_types(
    hir: &SdblHir,
    count_cache: &mut FxHashMap<*const SdblHir, Option<usize>>,
    type_cache: &mut FxHashMap<*const SdblHir, Option<Vec<crate::types::SdblType>>>,
) -> Option<Vec<crate::types::SdblType>> {
    if hir.select.fields.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for field in &hir.select.fields {
        if field.has_parse_error {
            return None;
        }
        if field.is_asterisk {
            if hir.has_unlowered_joins {
                return None;
            }
            let expanded = match field.asterisk_qualifier.as_deref() {
                Some(qualifier) => {
                    let source = resolve_unique_source(hir, qualifier)?;
                    derived_table_field_types_cached(source, count_cache, type_cache)?
                }
                None => {
                    if hir.from.len() != 1 || !hir.joins.is_empty() {
                        return None;
                    }
                    derived_table_field_types_cached(&hir.from[0], count_cache, type_cache)?
                }
            };
            if out.len().checked_add(expanded.len())? > MAX_EXPANDED_UNION_COLS {
                return None;
            }
            out.extend(expanded);
        } else {
            if out.len() >= MAX_EXPANDED_UNION_COLS {
                return None;
            }
            out.push(field.ty.clone());
        }
    }
    Some(out)
}

fn derived_table_field_types_cached(
    table: &TableRef,
    count_cache: &mut FxHashMap<*const SdblHir, Option<usize>>,
    type_cache: &mut FxHashMap<*const SdblHir, Option<Vec<crate::types::SdblType>>>,
) -> Option<Vec<crate::types::SdblType>> {
    if table.subquery.is_empty() {
        return None;
    }
    let mut expanded_members: Vec<Vec<crate::types::SdblType>> =
        Vec::with_capacity(table.subquery.len());
    for sub in &table.subquery {
        expanded_members.push(expand_member_field_types_cached(
            sub.as_ref(),
            count_cache,
            type_cache,
        )?);
    }
    let width = expanded_members.first()?.len();
    if expanded_members.iter().any(|m| m.len() != width) {
        return None;
    }
    Some(
        (0..width)
            .map(|col| {
                crate::types::SdblType::merge_union(expanded_members.iter().map(|m| m[col].clone()))
            })
            .collect(),
    )
}

/// Builds output `FieldDef`s for a `UNION` statement (both temporary tables and derived tables).
/// Column types are aligned by expanded output position across every union member; when any
/// member contains an unexpandable `*` or widths differ, column types degrade conservatively to
/// `SdblType::Unknown` so no shifted index ever claims a wrong concrete type.
pub(super) fn merge_union_fields(members: &[&SdblHir]) -> Vec<crate::hir::FieldDef> {
    let Some(first) = members.first() else {
        return Vec::new();
    };
    let mut count_cache = FxHashMap::default();
    let aligned_types: Option<Vec<crate::types::SdblType>> = (|| {
        let counts: Vec<usize> = members
            .iter()
            .map(|m| select_column_count(m, &mut count_cache))
            .collect::<Option<_>>()?;
        let width = *counts.first()?;
        if width > MAX_EXPANDED_UNION_COLS || counts.iter().any(|&c| c != width) {
            return None;
        }
        let mut type_cache = FxHashMap::default();
        let all: Vec<Vec<crate::types::SdblType>> = members
            .iter()
            .map(|m| expand_member_field_types_cached(m, &mut count_cache, &mut type_cache))
            .collect::<Option<_>>()?;
        if all.iter().any(|m| m.len() != width) {
            return None;
        }
        Some(
            (0..width)
                .map(|col| crate::types::SdblType::merge_union(all.iter().map(|m| m[col].clone())))
                .collect(),
        )
    })();

    // If the first member itself has an asterisk, we cannot map `FieldDef` names to expanded
    // positional slots without duplicating `*` expansion of names; keep `Unknown` on non-asterisk
    // fields in that case.
    let first_has_asterisk = first.select.fields.iter().any(|f| f.is_asterisk);
    first
        .select
        .fields
        .iter()
        .enumerate()
        .filter_map(|(idx, field)| {
            let name = field.alias_or_name()?;
            let ty = if first_has_asterisk {
                crate::types::SdblType::Unknown
            } else {
                aligned_types
                    .as_ref()
                    .and_then(|cols| cols.get(idx).cloned())
                    .unwrap_or(crate::types::SdblType::Unknown)
            };
            Some(crate::hir::FieldDef::new(name.as_str(), ty))
        })
        .collect()
}
