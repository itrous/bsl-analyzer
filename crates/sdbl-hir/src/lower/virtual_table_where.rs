use crate::diagnostics::SdblDiagnostic;
use crate::hir::{BinaryOp, ExprHir, ResolvedTable, SdblHir, TableRef};
use stdx::case::eq_ignore_case;
use syntax::ast::AstNode;
use syntax::SyntaxKind;
use text_size::TextRange;

use super::context::LoweringContext;
use super::diagnostics::collect_join_operands;

impl LoweringContext<'_> {
    /// #std657: reports a virtual table whose condition parameter is left empty while a top-level
    /// `WHERE` conjunct filters directly on its dimensions without referencing other outer tables,
    /// computed output columns, subqueries, or implicit dot-dereference joins (std657 §2.1).
    pub(super) fn check_virtual_table_dimension_filters_in_where(
        &mut self,
        hir: &SdblHir,
        query: &syntax::ast::SdblQuery,
        empty_condition_vts: &[(TextRange, Vec<String>)],
    ) {
        let Some(where_expr) = &hir.where_clause else {
            return;
        };
        let Some(where_node) = query.where_clause().map(|w| w.syntax().clone()) else {
            return;
        };
        if empty_condition_vts.is_empty() || hir.has_unlowered_joins {
            return;
        }

        let mut join_operands = Vec::new();
        if !hir.joins.is_empty() {
            let first_source = query.from_clause().and_then(|from| from.data_sources().next());
            let (Some(first_source), Some(base)) = (first_source, hir.from.first()) else {
                return;
            };
            if collect_join_operands(&first_source, base, hir, &mut join_operands).is_none()
                || join_operands.len() != hir.joins.len()
            {
                return;
            }
        }

        let eligible: Vec<(&TableRef, &[String])> = hir
            .all_tables()
            .filter_map(|table| {
                let (_, slots) = empty_condition_vts.iter().find(|(r, _)| *r == table.range)?;
                if join_operands.iter().any(|op| op.makes_optional(table)) {
                    return None;
                }
                matches!(
                    table.metadata.as_ref(),
                    Some(ResolvedTable::Register { dimensions, .. }) if !dimensions.is_empty()
                )
                .then_some((table, slots.as_slice()))
            })
            .collect();
        if eligible.is_empty() {
            return;
        }

        let all_tables: Vec<&TableRef> = hir.all_tables().collect();

        let mut conjuncts = Vec::new();
        collect_top_level_conjuncts(where_expr, &mut conjuncts);
        let deref_ranges = collect_dereference_ranges(&where_node);

        for (table, expected_slots) in eligible {
            let Some(ResolvedTable::Register { dimensions, .. }) = table.metadata.as_ref() else {
                continue;
            };
            let matched_dim = conjuncts.iter().find_map(|pred| {
                if matches!(pred, ExprHir::IsNull { .. }) {
                    return None;
                }
                let mut refs = Vec::new();
                let mut subqueries = Vec::new();
                crate::hir::walk_level_expr(pred, &mut refs, &mut subqueries, false);
                if refs.is_empty()
                    || !subqueries.is_empty()
                    || deref_ranges.iter().any(|r| r.intersect(pred.range()).is_some())
                {
                    return None;
                }

                let mut dim_name: Option<String> = None;
                for parts in refs {
                    match parts {
                        [field] => {
                            let dim = dimensions.iter().find(|d| d.matches_name(field.as_str()))?;
                            let in_other = all_tables.iter().any(|other| {
                                !std::ptr::eq(*other, table)
                                    && other
                                        .metadata
                                        .as_ref()
                                        .is_some_and(|m| m.find_field(field.as_str()).is_some())
                            });
                            if in_other {
                                return None;
                            }
                            dim_name.get_or_insert_with(|| dim.name.clone());
                        }
                        [alias, field] => {
                            if !eq_ignore_case(alias.as_str(), table.binding_name()) {
                                return None;
                            }
                            let dim = dimensions.iter().find(|d| d.matches_name(field.as_str()))?;
                            dim_name.get_or_insert_with(|| dim.name.clone());
                        }
                        _ => return None,
                    }
                }
                dim_name
            });

            if let Some(dim) = matched_dim {
                self.diagnostics.push(SdblDiagnostic::VirtualTableCallWithoutParameters {
                    table_name: table.full_name.clone(),
                    expected_params: expected_slots.to_vec(),
                    filter_in_where: Some(dim),
                    range: table.range,
                });
            }
        }
    }
}

fn collect_top_level_conjuncts<'a>(expr: &'a ExprHir, out: &mut Vec<&'a ExprHir>) {
    match expr {
        ExprHir::BinaryOp { lhs, op: BinaryOp::And, rhs, .. } => {
            collect_top_level_conjuncts(lhs, out);
            collect_top_level_conjuncts(rhs, out);
        }
        ExprHir::BinaryOp { op: BinaryOp::Or, .. } | ExprHir::UnaryOp { .. } => {}
        other => out.push(other),
    }
}

/// Collects ranges of parenthesized or function-call member dereferences
/// (`(expr).Member`, `ВЫРАЗИТЬ(...).Member`) in `where_node` once per query.
fn collect_dereference_ranges(where_node: &syntax::SyntaxNode) -> Vec<TextRange> {
    where_node
        .descendants()
        .filter(|node| match node.kind() {
            SyntaxKind::SDBL_PAREN_EXPR => {
                node.children_with_tokens().any(|c| c.kind() == SyntaxKind::DOT)
            }
            SyntaxKind::SDBL_FUNCTION_CALL => node
                .children_with_tokens()
                .skip_while(|c| c.kind() != SyntaxKind::R_PAREN)
                .any(|c| c.kind() == SyntaxKind::DOT),
            _ => false,
        })
        .map(|node| node.text_range())
        .collect()
}
