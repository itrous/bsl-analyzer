mod chained_in;
mod clauses;
mod context;
mod declared_sources;
mod diagnostics;
#[cfg(test)]
mod document_journal_tests;
mod expr;
mod from_clause;
mod join_clause;
mod missing_row;
mod output_columns;
mod query_checks;
#[cfg(test)]
mod query_source_checks_tests;
#[cfg(test)]
mod register_table_tests;
mod register_tables;
mod select_fields;
mod semantic_checks;
mod temp_table_append;
#[cfg(test)]
mod tests;
mod union;
mod virtual_table_where;

use syntax::ast::{AstNode, SdblQueryPackage, SdblSelectQuery};
use syntax::Parse;

use crate::hir::SdblHir;
use crate::source_map::SdblSourceMap;
use output_columns::output_columns_indexed;

pub use chained_in::chained_in_predicate_ranges;
pub use context::LoweringContext;
pub use query_checks::{for_update_clause_range, for_update_keyword_range};

use bsl_metadata::{Configuration, QueryMetadataResolver};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdblLowerResult {
    pub hir: SdblHir,

    pub source_map: SdblSourceMap,
}

/// Lower SDBL against a whole `Configuration`. Used by the cold call sites
/// (graph build, streaming, tests) that carry a merged config. The hot, Salsa-
/// cached path goes through [`lower_sdbl_to_hir_with_resolver`] with a db-backed
/// per-MDO resolver so it depends only on the metadata objects it touches.
pub fn lower_sdbl_to_hir(
    sdbl_ast: &Parse<syntax::SyntaxNode>,
    metadata: Option<std::sync::Arc<Configuration>>,
) -> crate::hir::SdblPackage {
    lower_sdbl_to_hir_with_resolver(
        sdbl_ast,
        metadata.as_deref().map(|config| config as &dyn QueryMetadataResolver),
    )
}

pub fn lower_sdbl_to_hir_with_resolver(
    sdbl_ast: &Parse<syntax::SyntaxNode>,
    resolver: Option<&dyn QueryMetadataResolver>,
) -> crate::hir::SdblPackage {
    lower_sdbl_to_hir_impl(sdbl_ast, resolver, false)
}

/// Lower SDBL for graph edge extraction: produces the exact same `SdblHir`
/// tables, attributes, dereference chains, and referenced objects as
/// [`lower_sdbl_to_hir_with_resolver`], while skipping IDE-only semantic tokens,
/// metadata-column source maps, and diagnostic passes.
pub fn lower_sdbl_to_hir_for_graph(
    sdbl_ast: &Parse<syntax::SyntaxNode>,
    resolver: Option<&dyn QueryMetadataResolver>,
) -> crate::hir::SdblPackage {
    lower_sdbl_to_hir_impl(sdbl_ast, resolver, true)
}

fn lower_sdbl_to_hir_impl(
    sdbl_ast: &Parse<syntax::SyntaxNode>,
    resolver: Option<&dyn QueryMetadataResolver>,
    graph_only: bool,
) -> crate::hir::SdblPackage {
    let _span = tracing::debug_span!("lower_sdbl_to_hir").entered();

    let root = sdbl_ast.syntax_node();

    let Some(package) = SdblQueryPackage::cast(root) else {
        tracing::debug!("Failed to cast root as SdblQueryPackage");
        return crate::hir::SdblPackage::empty();
    };

    let mut ctx = if graph_only {
        LoweringContext::new_for_graph(resolver)
    } else {
        LoweringContext::new(resolver)
    };
    let parse_errors = if graph_only {
        chained_in::ParseErrorIndex::from_ranges(std::iter::empty())
    } else {
        chained_in::ParseErrorIndex::from_ranges(
            syntax::sdbl_query::collect_query_parse_errors(sdbl_ast)
                .into_iter()
                .map(|(range, _)| range),
        )
    };
    ctx.syntax_clean = parse_errors.is_empty();

    let mut sdbl_queries = Vec::new();
    let mut parameter_sources = Vec::new();
    let mut select_index = 0;
    let mut has_query_item = false;

    for query_item in package.syntax().children() {
        match query_item.kind() {
            syntax::SyntaxKind::SDBL_SELECT_QUERY => {
                has_query_item = true;
            }
            syntax::SyntaxKind::SDBL_DROP_QUERY => {
                has_query_item = true;
                ctx.lower_drop_query(&query_item);
                continue;
            }
            _ => continue,
        }

        let Some(select_query) = SdblSelectQuery::cast(query_item) else {
            continue;
        };

        let Some(subquery) = select_query.subquery() else {
            tracing::debug!(select_index, "No subquery in SdblSelectQuery");
            select_index += 1;
            continue;
        };

        let has_union_siblings = subquery.union_clauses().next().is_some();
        let first_member = sdbl_queries.len();
        let mut member_asts = Vec::new();

        let mut first_part_outputs: Option<(Vec<(usize, crate::hir::FieldDef)>, bool)> = None;
        if let Some(main_query) = subquery.main_query() {
            ctx.scope.push_frame();

            let mut query_hir = ctx.lower_query(&main_query, has_union_siblings, true, None, &[]);
            let (main_outputs_indexed, names_known) =
                output_columns_indexed(&query_hir, &main_query, !has_union_siblings);
            let main_outputs: Vec<crate::hir::FieldDef> =
                main_outputs_indexed.iter().map(|(_, f)| f.clone()).collect();
            ctx.lower_totals_by_clause(select_query.syntax(), &main_outputs);
            // Диагностики, возникшие при лоуверинге ИТОГИ, иначе достанутся
            // следующему запросу пакета или потеряются на последнем.
            query_hir.diagnostics.extend(std::mem::take(&mut ctx.diagnostics));
            let range = select_query.syntax().text_range();

            tracing::debug!(
                select_index,
                query_index = 0,
                from_tables = query_hir.from.len(),
                join_tables = query_hir.joins.len(),
                range = ?range,
                "lowered main query"
            );

            ctx.scope.pop_frame();

            if let Some(ref temp_name) = query_hir.into_table {
                if !query_hir.into_append {
                    let temp_complete = ctx.resolver.is_some() && names_known;

                    tracing::debug!(
                        temp_table = %temp_name,
                        fields_count = main_outputs.len(),
                        temp_complete,
                        schema_complete = names_known,
                        "registering temporary table in scope for subsequent queries"
                    );

                    ctx.scope.add_temp_table_with_completeness(
                        temp_name.to_string(),
                        main_outputs,
                        temp_complete,
                        names_known,
                    );
                }
            }
            if has_union_siblings {
                first_part_outputs = Some((main_outputs_indexed, names_known));
            }

            member_asts.push(main_query);
            sdbl_queries.push(crate::hir::SdblQuery { hir: query_hir, range });
        }

        for (union_index, union_clause) in subquery.union_clauses().enumerate() {
            ctx.record_keyword_by_text(
                union_clause.syntax(),
                "UNION",
                "ОБЪЕДИНИТЬ",
                crate::source_map::TokenCategory::Modifier,
            );

            if union_clause.has_all() {
                ctx.record_keyword_by_text(
                    union_clause.syntax(),
                    "ALL",
                    "ВСЕ",
                    crate::source_map::TokenCategory::Modifier,
                );
            } else {
                let union_range = union_clause
                    .syntax()
                    .children_with_tokens()
                    .filter_map(|it| it.into_token())
                    .find(|t| {
                        if t.kind() == syntax::SyntaxKind::IDENT {
                            let text = t.text();
                            text.eq_ignore_ascii_case("UNION")
                                || text.eq_ignore_ascii_case("ОБЪЕДИНИТЬ")
                        } else {
                            false
                        }
                    })
                    .map(|t| t.text_range())
                    .unwrap_or_else(|| union_clause.syntax().text_range());

                ctx.diagnostics.push(crate::diagnostics::SdblDiagnostic::UnionWithoutAll {
                    range: union_range,
                });
            }

            if let Some(union_query) = union_clause.query() {
                ctx.scope.push_frame();

                let prior: Vec<&crate::hir::SdblHir> = if has_trailing_output_clause(&union_query) {
                    sdbl_queries[first_member..].iter().map(|q| &q.hir).collect()
                } else {
                    Vec::new()
                };
                let query_hir = ctx.lower_query(
                    &union_query,
                    true,
                    false,
                    first_part_outputs.as_ref().map(|(fields, _)| fields.as_slice()),
                    &prior,
                );
                let range = union_query.syntax().text_range();

                tracing::debug!(
                    select_index,
                    union_index,
                    from_tables = query_hir.from.len(),
                    join_tables = query_hir.joins.len(),
                    range = ?range,
                    "lowered UNION query"
                );

                ctx.scope.pop_frame();

                member_asts.push(union_query);
                sdbl_queries.push(crate::hir::SdblQuery { hir: query_hir, range });
            }
        }

        let mismatches = {
            let members: Vec<&crate::hir::SdblHir> =
                sdbl_queries[first_member..].iter().map(|query| &query.hir).collect();
            ctx.union_field_count_mismatches(&members)
        };
        for (index, diagnostic) in mismatches {
            sdbl_queries[first_member + index].hir.diagnostics.push(diagnostic);
        }

        // For a UNION query creating a temporary table, keep the first branch's platform column
        // names and merge column types across union branches so subsequent queries see the
        // union's composite types.
        if sdbl_queries.len() > first_member + 1 {
            if let Some(into_member) = sdbl_queries[first_member..]
                .iter()
                .find(|q| q.hir.into_table.is_some() && !q.hir.into_append)
            {
                if let Some(ref temp_name) = into_member.hir.into_table {
                    let member_refs: Vec<&crate::hir::SdblHir> =
                        sdbl_queries[first_member..].iter().map(|q| &q.hir).collect();
                    let (mut merged_indexed, schema_complete) =
                        first_part_outputs.take().unwrap_or_default();
                    union::apply_union_field_types(&member_refs, &mut merged_indexed);
                    let merged_fields: Vec<crate::hir::FieldDef> =
                        merged_indexed.into_iter().map(|(_, f)| f).collect();
                    let field_model_complete = ctx.resolver.is_some() && schema_complete;
                    ctx.scope.add_temp_table_with_completeness(
                        temp_name.to_string(),
                        merged_fields,
                        field_model_complete,
                        schema_complete,
                    );
                }
            }
        }

        if !ctx.graph_only {
            ctx.check_statement_temp_table_append(&member_asts, &mut sdbl_queries[first_member..]);
            check_statement_into_rules(&member_asts, &mut sdbl_queries[first_member..]);
            if let Some(first) = sdbl_queries.get_mut(first_member) {
                first
                    .hir
                    .diagnostics
                    .extend(ctx.for_update_under_managed_locks_in_node(select_query.syntax()));
                for range in chained_in::chained_in_predicate_ranges_in_node(
                    select_query.syntax(),
                    &parse_errors,
                ) {
                    first
                        .hir
                        .diagnostics
                        .push(crate::diagnostics::SdblDiagnostic::ChainedInPredicate { range });
                }
            }
        }

        collect_parameter_sources(
            &select_query,
            &sdbl_queries[first_member..],
            &mut parameter_sources,
        );

        select_index += 1;
    }

    if !has_query_item {
        tracing::debug!("No queries in package");
        return crate::hir::SdblPackage::empty();
    }

    if !ctx.graph_only {
        ctx.source_map.finalize();
    }

    crate::hir::SdblPackage { queries: sdbl_queries, parameter_sources, source_map: ctx.source_map }
}

/// Resolves a source binding name against `tables` with the same precedence as
/// `Scope::add_table`: an explicit alias shadows an unaliased table's short name.
/// Returns `None` if no source matches or multiple sources collide at the winning precedence.
pub(super) fn resolve_unique_source_in<'a>(
    tables: &[&'a crate::hir::TableRef],
    name: &str,
) -> Option<&'a crate::hir::TableRef> {
    use stdx::case::CaseExt;

    let wanted = name.fold_lower();
    let mut explicit = tables
        .iter()
        .copied()
        .filter(|t| t.alias.as_deref().is_some_and(|a| a.fold_lower() == wanted));
    if let Some(first) = explicit.next() {
        return explicit.next().is_none().then_some(first);
    }
    let mut implicit = tables
        .iter()
        .copied()
        .filter(|t| t.alias.is_none() && t.binding_name().fold_lower() == wanted);
    let first = implicit.next()?;
    implicit.next().is_none().then_some(first)
}

/// Resolves a source binding name against `hir`'s `FROM` and `JOIN` tables with the same
/// precedence as `Scope::add_table`: an explicit alias shadows an unaliased table's short name.
/// Returns `None` if no source matches or multiple sources collide at the winning precedence.
pub(super) fn resolve_unique_source<'a>(
    hir: &'a SdblHir,
    name: &str,
) -> Option<&'a crate::hir::TableRef> {
    let tables: Vec<&crate::hir::TableRef> = hir.all_tables().collect();
    resolve_unique_source_in(&tables, name)
}

/// Whether `expr` is `Источник.Поле` where the field is declared by the source: an attribute of
/// a metadata table, or a column of an earlier temporary table that was itself copied so.
pub(super) fn copies_declared_attribute_in(
    tables: &[&crate::hir::TableRef],
    expr: &crate::hir::ExprHir,
) -> bool {
    use crate::hir::{ExprHir, ResolvedTable};

    let ExprHir::ColumnRef { parts, .. } = expr else { return false };
    let [source, column] = parts.as_slice() else { return false };
    let Some(table) = resolve_unique_source_in(tables, source.as_str()) else {
        return false;
    };
    let Some(resolved) = table.metadata.as_ref() else { return false };
    let Some(field) = resolved.find_field(column.as_str()) else { return false };
    if field.provisional {
        return false;
    }
    match resolved {
        ResolvedTable::Metadata { .. } | ResolvedTable::Register { .. } => true,
        ResolvedTable::TempTable { .. } => table.subquery.is_empty() && field.declared_type,
    }
}

/// Statement-level checks for `ПОМЕСТИТЬ` (`INTO`):
/// - `СГРУППИРОВАТЬ`, `ИМЕЮЩИЕ`, and `ДЛЯ ИЗМЕНЕНИЯ` are rejected by the platform when the query
///   puts an external parameter source (`ИЗ &Параметр`) into a temporary table.
/// - A temporary table created without `ИНДЕКСИРОВАТЬ ПО` is recorded for the opt-in index rule.
fn check_statement_into_rules(
    member_asts: &[syntax::ast::SdblQuery],
    members: &mut [crate::hir::SdblQuery],
) {
    use crate::diagnostics::{ForbiddenParameterSourceClause, SdblDiagnostic};
    use syntax::SyntaxKind;

    let Some(into_member_idx) = members.iter().position(|q| q.hir.into_table.is_some()) else {
        return;
    };

    let statement_params: Vec<crate::hir::ParameterSource> = members
        .iter()
        .flat_map(|q| q.hir.all_tables().filter_map(|t| t.parameter.clone()))
        .collect();

    if !statement_params.is_empty() {
        let source_ranges: std::sync::Arc<[text_size::TextRange]> =
            statement_params.iter().map(|p| p.range).collect();
        let fallback_param = &statement_params[0];
        for (ast, member) in member_asts.iter().zip(members.iter_mut()) {
            let member_param = member.hir.all_tables().find_map(|t| t.parameter.clone());
            let param = member_param.as_ref().unwrap_or(fallback_param);

            for child in ast.syntax().children() {
                match child.kind() {
                    SyntaxKind::SDBL_GROUP_CLAUSE => {
                        member.hir.diagnostics.push(
                            SdblDiagnostic::ParameterSourceForbiddenClause {
                                parameter_name: param.name.to_string(),
                                clause: ForbiddenParameterSourceClause::GroupBy,
                                source_ranges: std::sync::Arc::clone(&source_ranges),
                                range: clause_keyword_range(&child, 2),
                            },
                        );
                    }
                    SyntaxKind::SDBL_HAVING_CLAUSE => {
                        member.hir.diagnostics.push(
                            SdblDiagnostic::ParameterSourceForbiddenClause {
                                parameter_name: param.name.to_string(),
                                clause: ForbiddenParameterSourceClause::Having,
                                source_ranges: std::sync::Arc::clone(&source_ranges),
                                range: clause_keyword_range(&child, 1),
                            },
                        );
                    }
                    SyntaxKind::SDBL_FOR_UPDATE => {
                        member.hir.diagnostics.push(
                            SdblDiagnostic::ParameterSourceForbiddenClause {
                                parameter_name: param.name.to_string(),
                                clause: ForbiddenParameterSourceClause::ForUpdate,
                                source_ranges: std::sync::Arc::clone(&source_ranges),
                                range: clause_keyword_range(&child, 2),
                            },
                        );
                    }
                    _ => {}
                }
            }
        }
    }

    let has_index_by = member_asts
        .iter()
        .any(|ast| ast.syntax().children().any(|n| n.kind() == SyntaxKind::SDBL_INDEX_BY));
    if !has_index_by && !members[into_member_idx].hir.into_append {
        let has_unbounded = member_asts.iter().zip(members.iter()).any(|(ast, member)| {
            member.hir.select.top.is_none()
                && !ast.syntax().children().any(|n| {
                    n.kind() == SyntaxKind::SDBL_LIMITATIONS
                        && n.children().any(|c| c.kind() == SyntaxKind::SDBL_TOP_CLAUSE)
                })
        });
        let top = if has_unbounded {
            None
        } else {
            // Every branch carries a `TOP` clause. Literal bounds sum to the known floor;
            // dynamic `TOP &Param` branches contribute 0 so the table stays silent unless the
            // known branches alone already reach `maxTop` (or `maxTop == 0`).
            Some(members.iter().filter_map(|m| m.hir.select.top).fold(0u32, u32::saturating_add))
        };
        let table_name = members[into_member_idx]
            .hir
            .into_table
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        let range = member_asts
            .get(into_member_idx)
            .and_then(|ast| {
                let into =
                    ast.syntax().children().find(|n| n.kind() == SyntaxKind::SDBL_INTO_CLAUSE)?;
                into.children()
                    .find(|n| n.kind() == SyntaxKind::SDBL_TEMP_TABLE_NAME)
                    .map(|n| n.text_range())
                    .or_else(|| Some(into.text_range()))
            })
            .unwrap_or(members[into_member_idx].range);
        members[into_member_idx].hir.diagnostics.push(SdblDiagnostic::TempTableWithoutIndex {
            table_name,
            top,
            range,
        });
    }
}

fn clause_keyword_range(node: &syntax::SyntaxNode, words: usize) -> text_size::TextRange {
    let mut tokens = syntax::ast_utils::significant_tokens(node).take(words);
    let Some(first) = tokens.next() else {
        return node.text_range();
    };
    let last = tokens.last().unwrap_or(first.clone());
    text_size::TextRange::new(first.text_range().start(), last.text_range().end())
}

/// Records the parameter sources of one batch statement. `INTO` and `TOTALS` belong to the
/// statement, not to the member naming the source: `INTO` in any `UNION` member puts the whole
/// statement into a temporary table. Nested queries are not walked.
fn collect_parameter_sources(
    select_query: &SdblSelectQuery,
    members: &[crate::hir::SdblQuery],
    out: &mut Vec<crate::hir::ParameterSourceUse>,
) {
    let statement_has_into = members.iter().any(|q| q.hir.into_table.is_some());
    let statement_totals = select_query
        .syntax()
        .children()
        .find(|n| n.kind() == syntax::SyntaxKind::SDBL_TOTALS_BY)
        .and_then(|totals| syntax::ast_utils::significant_tokens(&totals).next())
        .map(|keyword| keyword.text_range());

    for member in members {
        for table in member.hir.all_tables() {
            if let Some(source) = &table.parameter {
                out.push(crate::hir::ParameterSourceUse {
                    source: source.clone(),
                    statement_has_into,
                    statement_totals,
                });
            }
        }
    }
}

pub(super) fn has_trailing_output_clause(query: &syntax::ast::SdblQuery) -> bool {
    query.order_by_clause().is_some()
        || query.syntax().children().any(|n| n.kind() == syntax::SyntaxKind::SDBL_INDEX_BY)
}

impl LoweringContext<'_> {
    pub(crate) fn lower_query(
        &mut self,
        query: &syntax::ast::SdblQuery,
        has_union_siblings: bool,
        check_field_aliases: bool,
        union_outputs: Option<&[(usize, crate::hir::FieldDef)]>,
        prior_union_members: &[&SdblHir],
    ) -> SdblHir {
        let saved_empty_cond_vts = std::mem::take(&mut self.empty_condition_vt_ranges);
        self.record_keyword_by_text(
            query.syntax(),
            "SELECT",
            "ВЫБРАТЬ",
            crate::source_map::TokenCategory::ClauseKeyword,
        );

        let (aliases, source_count) = declared_sources::declared_sources(query.from_clause());
        self.scope.set_declared_sources(aliases, source_count);
        let from = self.lower_from_clause(query.from_clause());

        for table in &from {
            if let Some(alias) = self.scope.add_table(table.clone()) {
                self.diagnostics.push(crate::diagnostics::SdblDiagnostic::DuplicateAlias {
                    alias,
                    range: table.range,
                });
            }
        }

        let has_unlowered_joins = query.from_clause().is_some_and(|from_clause| {
            from_clause.data_sources().skip(1).any(|ds| ds.join_clauses().next().is_some())
        });
        let joins = self.lower_joins(query);

        let (distinct, top, top_range) = self.extract_limitations(query.syntax());

        let select = self.lower_field_list(query.field_list(), distinct, top);

        let where_clause = query.where_clause().map(|w| self.lower_where_clause(&w));
        let having = query.having_clause().map(|h| self.lower_having_clause(&h));

        let group_by = query.group_by_clause().map(|g| self.lower_group_by(&g));

        let has_index_by =
            query.syntax().children().any(|n| n.kind() == syntax::SyntaxKind::SDBL_INDEX_BY);
        let order_by_ast = query.order_by_clause();

        let (into_table, into_append) = match self.lower_into_clause(query.syntax()) {
            Some((name, is_append)) => (Some(name), is_append),
            None => (None, false),
        };

        if let (Some(top_value), Some(range)) = (top, top_range) {
            let has_order_by = order_by_ast.is_some();
            let has_where = where_clause.is_some();

            if has_union_siblings || !has_order_by {
                self.diagnostics.push(
                    crate::diagnostics::SdblDiagnostic::SelectTopWithoutOrderBy {
                        top_value,
                        in_union: has_union_siblings,
                        has_where,
                        range,
                    },
                );
            }
        }

        let range = query.syntax().text_range();

        let mut hir = SdblHir {
            select,
            into_table,
            into_append,
            from,
            joins,
            has_unlowered_joins,
            where_clause,
            group_by,
            having,
            order_by: None,
            unions: vec![],
            diagnostics: std::mem::take(&mut self.diagnostics),
            range,
        };

        if order_by_ast.is_some() || has_index_by {
            // The parser attaches a union's trailing `ORDER BY` / `INDEX BY` to the last branch,
            // while the platform names the union's result columns from the first branch and merges
            // each column's type across every branch.
            let is_union_tail = union_outputs.is_some();
            let trailing_outputs: Vec<crate::hir::FieldDef> = match union_outputs {
                Some(first_outputs) => {
                    let mut merged = first_outputs.to_vec();
                    let mut members: Vec<&SdblHir> =
                        Vec::with_capacity(prior_union_members.len() + 1);
                    members.extend_from_slice(prior_union_members);
                    members.push(&hir);
                    union::apply_union_field_types(&members, &mut merged);
                    merged.into_iter().map(|(_, f)| f).collect()
                }
                None => output_columns::output_columns(&hir, query, !has_union_siblings).0,
            };

            if let Some(o) = order_by_ast {
                // A union's trailing `ORDER BY` speaks only of the union's output columns (never
                // the last branch's local sources), so its outputs frame is opaque.
                self.push_select_outputs_frame(
                    trailing_outputs.clone(),
                    is_union_tail,
                    o.syntax().text_range(),
                );
                hir.order_by = Some(self.lower_order_by(&o));
                self.scope.pop_frame();
            }

            if has_index_by {
                if is_union_tail {
                    self.push_select_outputs_frame(
                        trailing_outputs.clone(),
                        true,
                        query.syntax().text_range(),
                    );
                    self.lower_index_by_clause(query.syntax(), &trailing_outputs);
                    self.scope.pop_frame();
                } else {
                    self.lower_index_by_clause(query.syntax(), &trailing_outputs);
                }
            }

            hir.diagnostics.extend(std::mem::take(&mut self.diagnostics));
        }

        let empty_cond_vts =
            std::mem::replace(&mut self.empty_condition_vt_ranges, saved_empty_cond_vts);

        if !self.graph_only {
            self.check_joins_for_unprotected_fields(&hir, query);
            self.check_schedule_data_for_unprotected_fields(&hir);
            self.check_virtual_table_dimension_filters_in_where(&hir, query, &empty_cond_vts);

            if check_field_aliases {
                self.check_alias_without_as_keyword(&hir);
            }

            self.check_nested_fields_by_dot(&hir);

            self.check_register_recorder_fields(&hir);

            self.check_ref_overuse(&hir);

            self.check_order_by_document_date(&hir);

            self.check_unlimited_string_usage(&hir);

            self.check_register_totals_from_main_table(&hir);

            self.check_complex_subqueries_in_vt_params(&hir);

            self.check_query_semantics(&hir, query);

            hir.diagnostics.extend(std::mem::take(&mut self.diagnostics));
        }

        hir
    }

    pub(super) fn lower_into_clause(
        &mut self,
        query_node: &syntax::SyntaxNode,
    ) -> Option<(crate::hir::Name, bool)> {
        use syntax::SyntaxKind;

        let into_clause =
            query_node.children().find(|n| n.kind() == SyntaxKind::SDBL_INTO_CLAUSE)?;

        let is_append = into_clause
            .children_with_tokens()
            .filter_map(|el| el.into_token())
            .find(|t| t.kind() == SyntaxKind::IDENT)
            .is_some_and(|t| {
                stdx::case::eq_ignore_case(t.text(), "ADD")
                    || stdx::case::eq_ignore_case(t.text(), "ДОБАВИТЬ")
            });

        if is_append {
            self.record_keyword_by_text(
                &into_clause,
                "ADD",
                "ДОБАВИТЬ",
                crate::source_map::TokenCategory::ClauseKeyword,
            );
        } else {
            self.record_keyword_by_text(
                &into_clause,
                "INTO",
                "ПОМЕСТИТЬ",
                crate::source_map::TokenCategory::ClauseKeyword,
            );
        }

        let temp_table_node =
            into_clause.children().find(|n| n.kind() == SyntaxKind::SDBL_TEMP_TABLE_NAME)?;

        let table_name = temp_table_node.children_with_tokens().find_map(|element| {
            element
                .as_token()
                .filter(|t| t.kind() == SyntaxKind::IDENT)
                .map(|t| t.text().to_string())
        })?;

        tracing::debug!(table_name = %table_name, is_append, "Extracted INTO/ADD clause temporary table name");

        Some((crate::hir::Name::from(table_name), is_append))
    }
}
