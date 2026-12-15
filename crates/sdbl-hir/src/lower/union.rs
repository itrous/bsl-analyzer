use stdx::case::CaseExt;

use super::context::LoweringContext;
use crate::diagnostics::SdblDiagnostic;
use crate::hir::{SdblHir, TableRef};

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
        if !self.syntax_clean || members.len() < 2 {
            return Vec::new();
        }
        let Some(counts) =
            members.iter().map(|m| select_column_count(m)).collect::<Option<Vec<_>>>()
        else {
            return Vec::new();
        };
        let expected = counts[0];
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
                    SdblDiagnostic::UnionFieldCountMismatch { expected, actual: *count, range },
                ))
            })
            .collect()
    }
}

/// The number of result columns of a query, or `None` when it cannot be proven.
fn select_column_count(hir: &SdblHir) -> Option<usize> {
    if hir.select.fields.is_empty() {
        return None;
    }
    let mut total = 0;
    for field in &hir.select.fields {
        if field.has_parse_error {
            return None;
        }
        total += if field.is_asterisk {
            asterisk_column_count(hir, field.asterisk_qualifier.as_deref())?
        } else {
            1
        };
    }
    Some(total)
}

/// What `*` or `Источник.*` expands to. Only a derived table is enumerable: its columns are
/// exactly the select list of the nested query. A metadata table's expansion also carries
/// platform-synthesised columns the field model does not list exhaustively, and a temporary
/// table's model drops unnamed columns, so neither is counted.
fn asterisk_column_count(hir: &SdblHir, qualifier: Option<&str>) -> Option<usize> {
    let sources = || hir.from.iter().chain(hir.joins.iter().map(|join| &join.table));
    match qualifier {
        Some(qualifier) => {
            let wanted = qualifier.fold_lower();
            let mut named = sources().filter(|t| t.binding_name().fold_lower() == wanted);
            let source = named.next()?;
            if named.next().is_some() {
                return None;
            }
            derived_table_column_count(source)
        }
        None => sources().map(derived_table_column_count).sum(),
    }
}

fn derived_table_column_count(table: &TableRef) -> Option<usize> {
    select_column_count(table.subquery.first()?)
}
