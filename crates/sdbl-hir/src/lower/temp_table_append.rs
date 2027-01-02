use syntax::ast::AstNode;
use syntax::SyntaxKind;
use text_size::TextRange;

use super::context::LoweringContext;
use super::expr::parse_compatibility_version;
use super::output_columns::output_columns;
use super::union::expand_member_field_types;
use crate::diagnostics::{SdblDiagnostic, TempTableAppendProblem};
use crate::hir::SdblQuery;

/// Minimum 1C:Enterprise platform release supporting `ДОБАВИТЬ <ВТ>` / `ADD <TT>`.
const TEMP_TABLE_ADD_MIN_VERSION: (u32, u32, u32) = (8, 3, 25);
const TEMP_TABLE_ADD_SINCE_LABEL: &str = "8.3.25";

impl LoweringContext<'_> {
    /// Checks statement-level `ДОБАВИТЬ <ВТ>` / `ADD <TT>` (both single-query and `UNION`)
    /// against compatibility mode and, when the target temporary table was created earlier in
    /// the same batch with a complete column schema, verifies column completeness and column
    /// type compatibility across all aligned branches.
    pub(super) fn check_statement_temp_table_append(
        &mut self,
        member_asts: &[syntax::ast::SdblQuery],
        members: &mut [SdblQuery],
    ) {
        if self.graph_only {
            return;
        }
        let Some(append_idx) =
            members.iter().position(|q| q.hir.into_table.is_some() && q.hir.into_append)
        else {
            return;
        };
        let Some(table_name) = members[append_idx].hir.into_table.clone() else {
            return;
        };

        if let Some(mode) = self.resolver.and_then(|r| r.compatibility_mode()) {
            if let Some(version) = parse_compatibility_version(&mode) {
                if version < TEMP_TABLE_ADD_MIN_VERSION {
                    let range = member_asts
                        .get(append_idx)
                        .and_then(|ast| into_keyword_range(ast.syntax()))
                        .unwrap_or(members[append_idx].range);
                    members[append_idx].hir.diagnostics.push(
                        SdblDiagnostic::TempTableAppendMismatch {
                            table_name: table_name.to_string(),
                            problem: TempTableAppendProblem::UnavailableInCompatibilityMode {
                                available_since: TEMP_TABLE_ADD_SINCE_LABEL,
                            },
                            range,
                        },
                    );
                }
            }
        }

        if !self.syntax_clean {
            return;
        }
        let Some(first_ast) = member_asts.first() else {
            return;
        };
        let (incoming_cols, incoming_complete) = output_columns(&members[0].hir, first_ast, false);
        if !incoming_complete || incoming_cols.len() != members[0].hir.select.fields.len() {
            return;
        }
        let Some(target) = self.scope.find_temp_table(table_name.as_str()).cloned() else {
            return;
        };
        if !target.schema_complete {
            return;
        }

        let table_range = member_asts
            .get(append_idx)
            .and_then(|ast| into_table_name_range(ast.syntax()))
            .unwrap_or(members[append_idx].range);
        let mut matched_targets = vec![false; target.fields.len()];
        // Maps each positional output column of the first member to its matched target column.
        let mut col_targets: Vec<Option<usize>> = Vec::with_capacity(incoming_cols.len());

        let mut first_diagnostics = Vec::new();
        for (col, field) in incoming_cols.iter().zip(members[0].hir.select.fields.iter()) {
            // Prefer an exact primary-name match over a bilingual secondary-name match so an
            // incoming column like `Ссылка1`/`Ref` binds to target `Ссылка1` rather than colliding
            // with an earlier target `Ссылка`/`Ref` or `КАК Ref`.
            let matched = target
                .fields
                .iter()
                .enumerate()
                .find(|(_, tf)| tf.matches_name(&col.name))
                .or_else(|| {
                    let en = col.name_en.as_deref()?;
                    target.fields.iter().enumerate().find(|(_, tf)| tf.matches_name(en))
                });
            if let Some((idx, target_field)) = matched {
                if matched_targets[idx] {
                    col_targets.push(None);
                    first_diagnostics.push(SdblDiagnostic::TempTableAppendMismatch {
                        table_name: target.name.clone(),
                        problem: TempTableAppendProblem::DuplicateField {
                            field_name: target_field.name.clone(),
                        },
                        range: field.diagnostic_range,
                    });
                    continue;
                }
                matched_targets[idx] = true;
                col_targets.push(Some(idx));
                if !target_field.ty.is_unknown_or_error()
                    && !col.ty.is_unknown_or_error()
                    && !is_assignable_to(&col.ty, &target_field.ty)
                {
                    first_diagnostics.push(SdblDiagnostic::TempTableAppendMismatch {
                        table_name: target.name.clone(),
                        problem: TempTableAppendProblem::TypeMismatch {
                            field_name: target_field.name.clone(),
                            expected: target_field.ty.clone(),
                            actual: col.ty.clone(),
                        },
                        range: field.expr.range(),
                    });
                }
            } else {
                col_targets.push(None);
                first_diagnostics.push(SdblDiagnostic::TempTableAppendMismatch {
                    table_name: target.name.clone(),
                    problem: TempTableAppendProblem::UnknownField { field_name: col.name.clone() },
                    range: field.diagnostic_range,
                });
            }
        }

        for (idx, target_field) in target.fields.iter().enumerate() {
            if !matched_targets[idx] {
                first_diagnostics.push(SdblDiagnostic::TempTableAppendMismatch {
                    table_name: target.name.clone(),
                    problem: TempTableAppendProblem::MissingField {
                        field_name: target_field.name.clone(),
                    },
                    range: table_range,
                });
            }
        }
        members[0].hir.diagnostics.extend(first_diagnostics);

        // Check subsequent UNION branches against the matched target column types when the
        // branch's columns align positionally with the first member.
        let expected_width = col_targets.len();
        for member in members.iter_mut().skip(1) {
            let Some(expanded_types) = expand_member_field_types(&member.hir) else {
                continue;
            };
            if expanded_types.len() != expected_width {
                continue;
            }
            let has_asterisk = member.hir.select.fields.iter().any(|f| f.is_asterisk);
            for (col_idx, (target_idx, actual_ty)) in
                col_targets.iter().zip(expanded_types.iter()).enumerate()
            {
                let Some(target_idx) = target_idx else {
                    continue;
                };
                let target_field = &target.fields[*target_idx];
                if !target_field.ty.is_unknown_or_error()
                    && !actual_ty.is_unknown_or_error()
                    && !is_assignable_to(actual_ty, &target_field.ty)
                {
                    let range = if !has_asterisk {
                        member
                            .hir
                            .select
                            .fields
                            .get(col_idx)
                            .map(|f| f.expr.range())
                            .unwrap_or(member.range)
                    } else {
                        member.range
                    };
                    member.hir.diagnostics.push(SdblDiagnostic::TempTableAppendMismatch {
                        table_name: target.name.clone(),
                        problem: TempTableAppendProblem::TypeMismatch {
                            field_name: target_field.name.clone(),
                            expected: target_field.ty.clone(),
                            actual: actual_ty.clone(),
                        },
                        range,
                    });
                }
            }
        }
    }
}

/// Unlike comparison compatibility (which accepts a composite when ANY member matches and
/// treats any two refs of the same metadata kind as comparable), appending a value into a
/// temporary table column requires EVERY concrete member type of a composite expression to
/// fit the target column type, including exact metadata object identity for typed references.
fn is_assignable_to(actual: &crate::types::SdblType, target: &crate::types::SdblType) -> bool {
    use crate::types::SdblType;

    match (actual.unwrap_aggregate(), target.unwrap_aggregate()) {
        (SdblType::Unknown | SdblType::Error | SdblType::Null, _)
        | (_, SdblType::Unknown | SdblType::Error) => true,
        (SdblType::Composite { types }, _) => types.iter().all(|t| is_assignable_to(t, target)),
        (SdblType::DefinedType { underlying_type: Some(inner), .. }, _) => {
            is_assignable_to(inner, target)
        }
        (_, SdblType::Composite { types }) => {
            let mut non_null =
                types.iter().filter(|t| !matches!(t.unwrap_aggregate(), SdblType::Null)).peekable();
            if non_null.peek().is_none() {
                true
            } else {
                non_null.any(|t| is_assignable_to(actual, t))
            }
        }
        (_, SdblType::DefinedType { underlying_type: Some(inner), .. }) => {
            is_assignable_to(actual, inner)
        }
        (_, SdblType::Null) => true,
        (SdblType::Ref(a), SdblType::Ref(b)) => {
            a.mdo_type == b.mdo_type && stdx::case::eq_ignore_case(&a.name, &b.name)
        }
        _ => target.is_compatible_with(actual),
    }
}

fn into_keyword_range(query_node: &syntax::SyntaxNode) -> Option<TextRange> {
    let into_clause = query_node.children().find(|n| n.kind() == SyntaxKind::SDBL_INTO_CLAUSE)?;
    into_clause
        .children_with_tokens()
        .filter_map(|el| el.into_token())
        .find(|t| t.kind() == SyntaxKind::IDENT)
        .map(|t| t.text_range())
        .or_else(|| Some(into_clause.text_range()))
}

fn into_table_name_range(query_node: &syntax::SyntaxNode) -> Option<TextRange> {
    let into_clause = query_node.children().find(|n| n.kind() == SyntaxKind::SDBL_INTO_CLAUSE)?;
    into_clause
        .children()
        .find(|n| n.kind() == SyntaxKind::SDBL_TEMP_TABLE_NAME)
        .map(|n| n.text_range())
        .or_else(|| Some(into_clause.text_range()))
}
