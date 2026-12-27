use sdbl_hir::{ExprHir, ResolvedTable, SdblHir, SdblPackage};
use syntax::TextRange;

#[derive(Debug, Clone, Default)]
pub(crate) struct QueryOutputPolicy {
    pub preserve_aliases: Vec<(TextRange, String)>,
    pub incomplete: Vec<TextRange>,
}

struct OutputPolicyInputs<'a> {
    references: &'a [TextRange],
    changed_references: &'a [TextRange],
    containers: &'a [TextRange],
    object_target: bool,
}

/// An implicit field name is an output contract, independently of its metadata origin.
pub(crate) fn metadata_query_output_policy(
    package: &SdblPackage,
    field_references: &[TextRange],
    changed_references: &[TextRange],
    container_references: &[TextRange],
    object_target: bool,
) -> QueryOutputPolicy {
    let inputs = OutputPolicyInputs {
        references: field_references,
        changed_references,
        containers: container_references,
        object_target,
    };
    let mut policy = QueryOutputPolicy::default();
    let mut covered_sources = Vec::new();
    let mut union_enclosing_end = None;
    for query in package.queries() {
        let defines_output_names = !union_enclosing_end.is_some_and(|end| query.range.end() <= end);
        if defines_output_names {
            union_enclosing_end = Some(query.range.end());
        }
        visit_query(&query.hir, &inputs, defines_output_names, &mut covered_sources, &mut policy);
    }
    policy.incomplete.extend(
        container_references
            .iter()
            .copied()
            .filter(|reference| !covered_sources.contains(reference)),
    );
    policy.preserve_aliases.sort_by_key(|(range, name)| (range.start(), range.end(), name.clone()));
    policy.preserve_aliases.dedup();
    policy.incomplete.sort_by_key(|range| (range.start(), range.end()));
    policy.incomplete.dedup();
    policy
}

fn visit_query(
    query: &SdblHir,
    inputs: &OutputPolicyInputs<'_>,
    defines_output_names: bool,
    covered: &mut Vec<TextRange>,
    policy: &mut QueryOutputPolicy,
) {
    let target_tables = query
        .all_tables()
        .filter(|table| {
            matches!(
                table.metadata.as_ref(),
                Some(ResolvedTable::Metadata { .. } | ResolvedTable::Register { .. })
            ) && inputs.containers.iter().any(|reference| table.range.contains_range(*reference))
        })
        .collect::<Vec<_>>();
    covered.extend(inputs.containers.iter().copied().filter(|reference| {
        target_tables.iter().any(|table| table.range.contains_range(*reference))
    }));
    if inputs.object_target {
        for table in &target_tables {
            if table.alias.is_some() {
                continue;
            }
            let matching = inputs
                .references
                .iter()
                .filter(|reference| table.range.contains_range(**reference))
                .copied()
                .collect::<Vec<_>>();
            if table.parts.len() == 2
                && !table.is_virtual_table
                && matching.len() == 1
                && crate::rename::is_valid_identifier(table.binding_name())
            {
                policy.preserve_aliases.push((matching[0], table.binding_name().to_string()));
            } else {
                policy.incomplete.push(table.range);
            }
        }
        visit_object_select_fields(&query.select.fields, inputs, defines_output_names, policy);
    } else {
        visit_member_select_fields(
            &query.select.fields,
            &target_tables,
            None,
            inputs,
            defines_output_names,
            covered,
            policy,
        );
    }
    for table in query.all_tables() {
        for (index, subquery) in table.subquery.iter().enumerate() {
            visit_query(subquery, inputs, index == 0, covered, policy);
        }
    }
    for union in &query.unions {
        visit_query(&union.query, inputs, false, covered, policy);
    }
}

fn visit_object_select_fields(
    fields: &[sdbl_hir::FieldHir],
    inputs: &OutputPolicyInputs<'_>,
    defines_output_names: bool,
    policy: &mut QueryOutputPolicy,
) {
    for field in fields {
        if let ExprHir::InlineTable { fields: nested, .. } = &field.expr {
            visit_object_select_fields(nested, inputs, defines_output_names, policy);
        }
        if !defines_output_names || field.alias.is_some() {
            continue;
        }
        // An unaliased expression whose implicit output token is the renamed object
        // (such as CAST(... AS Catalog.X) or X REFS Catalog.X) changes its output column name.
        if field.raw_name_range.is_some_and(|range| inputs.changed_references.contains(&range)) {
            policy.incomplete.push(field.range);
        }
    }
}

fn visit_member_select_fields(
    fields: &[sdbl_hir::FieldHir],
    target_tables: &[&sdbl_hir::TableRef],
    inline_target_container: Option<bool>,
    inputs: &OutputPolicyInputs<'_>,
    defines_output_names: bool,
    covered: &mut Vec<TextRange>,
    policy: &mut QueryOutputPolicy,
) {
    for field in fields {
        if field.is_asterisk
            && ((inline_target_container == Some(true) && defines_output_names)
                || target_tables.iter().any(|table| {
                    field.asterisk_qualifier.as_ref().is_none_or(|qualifier| {
                        stdx::case::eq_ignore_case(qualifier, table.binding_name())
                    })
                }))
        {
            policy.incomplete.push(field.range);
            continue;
        }
        if let ExprHir::InlineTable { column, fields: nested, .. } = &field.expr {
            let col_range = column.range();
            let nested_is_target =
                inputs.containers.iter().any(|reference| col_range.contains_range(*reference));
            if nested_is_target {
                covered.extend(
                    inputs
                        .containers
                        .iter()
                        .copied()
                        .filter(|reference| col_range.contains_range(*reference)),
                );
            }
            // Renaming the tabular section itself inside an unaliased `З.Состав.(...)`
            // changes the outer output column name and cannot splice `AS` before `.(...)`.
            if field.alias.is_none()
                && defines_output_names
                && inputs.changed_references.iter().any(|reference| {
                    reference.end() == col_range.end() && col_range.contains_range(*reference)
                })
            {
                policy.incomplete.push(field.range);
            }
            visit_member_select_fields(
                nested,
                &[],
                Some(nested_is_target),
                inputs,
                defines_output_names,
                covered,
                policy,
            );
            continue;
        }
        if field.alias.is_some() {
            continue;
        }
        if let ExprHir::ColumnRef { parts, range, .. } = &field.expr {
            let in_inline_table = inline_target_container.is_some();
            let is_plain_column = *range == field.diagnostic_range
                && field.raw_name_range.is_some_and(|raw| raw.end() == range.end());
            // Inside `З.Состав.(Товар.Артикул)`, an unaliased multi-part path produces a
            // concatenated column name (`ТоварАртикул`), so preserving only `parts.last()` would
            // silently alter the contract; mark it incomplete instead.
            let can_preserve_single_name = !in_inline_table || parts.len() == 1;
            if is_plain_column && can_preserve_single_name {
                if in_inline_table && !defines_output_names {
                    continue;
                }
                let Some(name) = parts.last() else { continue };
                if !crate::rename::is_valid_identifier(name.as_str()) {
                    if inputs.references.iter().any(|reference| range.contains_range(*reference)) {
                        policy.incomplete.push(*range);
                    }
                    continue;
                }
                if let Some(reference) = inputs.references.iter().find(|reference| {
                    reference.end() == range.end() && range.contains_range(**reference)
                }) {
                    policy.preserve_aliases.push((*reference, name.to_string()));
                }
                continue;
            }
            if defines_output_names
                && inputs.changed_references.iter().any(|reference| {
                    if in_inline_table && parts.len() > 1 {
                        range.contains_range(*reference)
                    } else {
                        reference.end() == range.end() && range.contains_range(*reference)
                    }
                })
            {
                policy.incomplete.push(field.range);
                continue;
            }
        }
        // Any other unaliased expression whose implicit output token changes (such as
        // `ВЫРАЗИТЬ(...).Поле`, `(...).Поле`, or `ЗНАЧЕНИЕ(Перечисление.X.Y)`) cannot be
        // compensated with an inline alias without changing the output column contract.
        if defines_output_names
            && field.raw_name_range.is_some_and(|range| inputs.changed_references.contains(&range))
        {
            policy.incomplete.push(field.range);
        }
    }
}
