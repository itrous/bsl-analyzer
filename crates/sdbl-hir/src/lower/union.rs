use rustc_hash::FxHashMap;

use super::context::LoweringContext;
use super::resolve_unique_source;
use crate::diagnostics::SdblDiagnostic;
use crate::hir::{ExprHir, SdblHir, TableRef};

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
        let parameters: Vec<_> = members
            .iter()
            .flat_map(|member| &member.select.fields)
            .filter(|field| field.alias.is_none())
            .filter_map(|field| match &field.expr {
                ExprHir::Parameter { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect();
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
                        parameters: parameters.clone(),
                        range,
                    },
                ))
            })
            .collect()
    }
}

/// The number of result columns of a query, or `None` when it cannot be proven.
fn select_column_count(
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
