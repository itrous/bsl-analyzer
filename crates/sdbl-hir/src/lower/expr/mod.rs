mod case_expr;
mod inline_table;
mod ops;
mod predicates;
mod query_functions;

pub(super) use predicates::has_direct_token;
pub(in crate::lower) use query_functions::parse_compatibility_version;

use crate::diagnostics::SdblDiagnostic;
use crate::hir::ExprHir;
use crate::hir::Name;
use crate::types::SdblType;
use stdx::case::CaseExt;
use text_size::TextRange;

use super::context::LoweringContext;

impl LoweringContext<'_> {
    pub(in crate::lower) fn lower_expr(&mut self, node: &syntax::SyntaxNode) -> ExprHir {
        use syntax::SyntaxKind;

        tracing::debug!(
            node_text = %node.text(),
            node_kind = ?node.kind(),
            "DIAGNOSTIC LOWERING: lower_expr called"
        );

        match node.kind() {
            SyntaxKind::SDBL_COLUMN_REF => self.lower_column_ref(node),
            SyntaxKind::SDBL_LITERAL => self.lower_literal(node),
            SyntaxKind::SDBL_MULTI_STRING => self.lower_multi_string(node),
            SyntaxKind::SDBL_FUNCTION_CALL => self.lower_function_call(node),
            SyntaxKind::SDBL_PAREN_EXPR => {
                let Some(inner) = node.children().next() else {
                    return ExprHir::Missing { range: node.text_range() };
                };
                let inner = self.lower_expr(&inner);
                let members: Vec<(TextRange, String)> = syntax::ast_utils::direct_name_tokens(node)
                    .map(|token| (token.text_range(), token.text().to_string()))
                    .collect();
                if members.is_empty() {
                    return inner;
                }
                // Only a cast proves the one object its value refers to: a column or `ВЫБОР` may
                // carry the type of a single branch, and `inner.ty` on a cast chain can collapse
                // a composite attribute to its first branch.
                let target = match &inner {
                    ExprHir::FunctionCall {
                        function: crate::hir::FunctionKind::Cast,
                        cast_target: Some(base),
                        member_access,
                        ty,
                        ..
                    } if !ty.is_unknown_or_error() => {
                        self.scope.proven_cast_member_target(base, member_access)
                    }
                    _ => None,
                };
                self.record_value_members(target.as_ref(), &members);
                // `(...).Поле` dereferences the value; the type of the member is not
                // followed, so it stays unknown rather than the type of the parentheses.
                inner.with_type(SdblType::Unknown)
            }
            SyntaxKind::SDBL_TUPLE_EXPR => self.lower_tuple_expr(node),
            // A nested query standing as a value, such as an item of an `В` or
            // `В ИЕРАРХИИ` list: lowered as a query so its tables and fields resolve.
            SyntaxKind::SDBL_SUBQUERY_EXPR => ExprHir::Subquery {
                query: Box::new(self.lower_in_subquery(node)),
                ty: SdblType::Unknown,
                range: node.text_range(),
            },
            SyntaxKind::SDBL_LOGICAL_OR_EXPR
            | SyntaxKind::SDBL_LOGICAL_AND_EXPR
            | SyntaxKind::SDBL_COMPARISON_EXPR
            | SyntaxKind::SDBL_ADDITIVE_EXPR
            | SyntaxKind::SDBL_MULTIPLICATIVE_EXPR => self.lower_binary_expr(node),
            SyntaxKind::SDBL_NOT_EXPR | SyntaxKind::SDBL_UNARY_EXPR => self.lower_unary_expr(node),
            SyntaxKind::SDBL_IS_NULL_EXPR => self.lower_is_null_expr(node),
            SyntaxKind::SDBL_IN_EXPR => self.lower_in_expr(node),
            SyntaxKind::SDBL_IN_HIERARCHY_EXPR => self.lower_in_hierarchy_expr(node),
            SyntaxKind::SDBL_BETWEEN_EXPR => self.lower_between_expr(node),
            SyntaxKind::SDBL_LIKE_EXPR => self.lower_like_expr(node),
            SyntaxKind::SDBL_REFS_EXPR => self.lower_refs_expr(node),
            SyntaxKind::SDBL_CASE_EXPR => self.lower_case_expr(node),
            SyntaxKind::SDBL_PARAMETER => self.lower_parameter(node),
            SyntaxKind::SDBL_MISSING_ARG => ExprHir::Missing { range: node.text_range() },
            _ => ExprHir::Missing { range: node.text_range() },
        }
    }

    fn lower_column_ref(&mut self, node: &syntax::SyntaxNode) -> ExprHir {
        // Составное имя собирается из токенов, а не из текста узла: хвостовая
        // тривия закрывается внутрь узла, и текст унёс бы комментарий в имя
        // поля, а точку из комментария — в разделитель частей.
        let name_tokens: Vec<(TextRange, String)> = syntax::ast_utils::direct_name_tokens(node)
            .map(|token| (token.text_range(), token.text().to_string()))
            .collect();

        let parts: Vec<Name> =
            name_tokens.iter().map(|(_, text)| Name::from(text.as_str())).collect();

        tracing::debug!(parts_count = parts.len(), "lower_column_ref called");

        if parts.is_empty() {
            return ExprHir::Missing { range: node.text_range() };
        }

        let ident_ranges: Vec<TextRange> = name_tokens.iter().map(|(range, _)| *range).collect();

        let (table_alias_str, column_name_str) = if parts.len() >= 2 {
            (Some(parts[0].as_str()), parts[1].as_str())
        } else {
            (None, parts[0].as_str())
        };

        // Behind a derived-table boundary the alias resolves to nothing, so neither a type nor a
        // field or collision diagnostic can come from the hidden source.
        if let Some(head) = table_alias_str {
            if self.scope.is_inaccessible_alias(head) && !self.scope.inline_table_has_column(head) {
                self.diagnostics.push(SdblDiagnostic::UnavailableAlias {
                    alias: head.to_string(),
                    range: ident_ranges[0],
                });
            }
        }

        // Inside an inline tabular-section projection `З.Состав.(...)`, the tabular section's
        // own columns take precedence over outer query aliases that happen to share the same name.
        let inline_ref_chain =
            parts.len() >= 2 && self.scope.inline_table_has_column(parts[0].as_str());

        let mut ty = if inline_ref_chain {
            self.scope.resolve_inline_table_chain(&parts)
        } else {
            self.scope.resolve_column_type(table_alias_str, column_name_str)
        };
        let first_hop_ty = ty.clone();

        // `Алиас.Поле.ПодПоле…`: navigate through reference-typed fields so the
        // projected column carries the final attribute type, not the reference
        // type stopped at the first hop. When nested resolution fails or hits the
        // depth limit (`SdblType::Error`), degrade to `Unknown` so the first-hop
        // ambiguity path below never reports a false `AmbiguousColumnRef`.
        if !inline_ref_chain && parts.len() >= 3 {
            let nested = match table_alias_str {
                Some(alias) => {
                    let chain: Vec<String> = parts[1..].iter().map(|n| n.to_string()).collect();
                    self.scope.resolve_nested_field_type(alias, &chain)
                }
                None => SdblType::Unknown,
            };
            ty = if matches!(nested, SdblType::Error) { SdblType::Unknown } else { nested };
        }

        tracing::debug!(
            resolved_type = ?ty,
            "resolved column type from scope"
        );

        let ref_range = name_span(&ident_ranges, node.text_range());

        if !self.graph_only {
            let (metadata_references, metadata_issues) =
                self.scope.metadata_column_references(&name_tokens);
            self.source_map.record_metadata_columns(metadata_references, metadata_issues);

            // Decided before the column is typed, and independently of whether it resolves: the
            // platform rejects the reference on the NAME alone, so a valid field behind a colliding
            // qualifier is still an error.
            if !inline_ref_chain {
                if let Some(head) = table_alias_str {
                    let offered_by = self.scope.qualified_head_collision(head);
                    if !offered_by.is_empty() {
                        self.diagnostics.push(SdblDiagnostic::AmbiguousQualifiedHead {
                            head: head.to_string(),
                            offered_by,
                            range: ref_range,
                        });
                    }
                }
            }

            if ty == SdblType::Unknown {
                if !inline_ref_chain {
                    if let Some(alias) = table_alias_str {
                        if self.scope.find_field_def(Some(alias), column_name_str).is_none() {
                            if let Some(table) = self.scope.find_table(alias) {
                                // First-hop only: a nested `Т.Поле.ПодПоле` validates just
                                // `Поле`. Emission is gated on `field_model_complete` so
                                // we never flag a missing field on a table whose field
                                // set may be incomplete (extensions, virtual tables, …).
                                if table.metadata.as_ref().is_some_and(|m| m.field_model_complete())
                                {
                                    // A nested query has no declaration to look the columns up in.
                                    let available_fields =
                                        super::context::nested_available_fields_cached(
                                            &mut self.nested_available_fields,
                                            table,
                                        );
                                    self.diagnostics.push(SdblDiagnostic::UnknownField {
                                        available_fields,
                                        table_name: table.full_name.clone(),
                                        field_name: column_name_str.to_string(),
                                        range: ident_ranges
                                            .get(1)
                                            .copied()
                                            .unwrap_or_else(|| node.text_range()),
                                    });
                                }
                            } else if self.syntax_clean
                                && !(parts.len() >= 3 && crate::is_mdo_type(alias))
                                && !is_in_index_by(node)
                                && self.scope.is_unknown_head(alias)
                            {
                                self.diagnostics.push(SdblDiagnostic::UnknownSource {
                                    name: alias.to_string(),
                                    range: ident_ranges[0],
                                });
                            }
                        }
                    }
                }
            } else if ty == SdblType::Error {
                let possible_tables = self.scope.find_tables_with_column(column_name_str);
                self.diagnostics.push(SdblDiagnostic::AmbiguousColumnRef {
                    column_name: column_name_str.to_string(),
                    possible_tables,
                    range: ref_range,
                });
            }

            // Hops past the first. The first hop's own existence is decided above; this runs only
            // when it resolved to a type, so one reference never yields two `UnknownField`s.
            if !inline_ref_chain && parts.len() >= 3 {
                if let Some(alias) = table_alias_str {
                    // Provenance: the first hop's type must come from a declared attribute of a
                    // metadata table, or from a temporary-table column copied from one by a plain
                    // column reference (`FieldDef::declared_type`). A nested query or the
                    // select-list outputs, and a temporary-table column typed by any other
                    // expression, carry types inferred from expressions (`ВЫРАЗИТЬ(... КАК Т).Поле` is typed as
                    // `Т`, not as `Поле`), and walking from such a type lands on the wrong object.
                    let declared_first_hop = self
                        .scope
                        .find_table(alias)
                        .and_then(|table| table.metadata.as_ref())
                        .is_some_and(|m| match m {
                            crate::hir::ResolvedTable::Metadata { .. }
                            | crate::hir::ResolvedTable::Register { .. } => {
                                !m.column_is_provisional(column_name_str)
                            }
                            crate::hir::ResolvedTable::TempTable { fields, .. } => fields
                                .iter()
                                .find(|f| f.matches_name(column_name_str))
                                .is_some_and(|f| f.declared_type && !f.provisional),
                        });
                    if declared_first_hop {
                        if let Some(diagnostic) =
                            self.check_nested_hops(&first_hop_ty, &parts, &ident_ranges)
                        {
                            self.diagnostics.push(diagnostic);
                        }
                    }
                }
            }

            for (idx, (range, token_text)) in name_tokens.iter().enumerate() {
                if idx == 0 && parts.len() >= 2 && !inline_ref_chain {
                    self.source_map.add_token(
                        crate::source_map::TokenInfo::new(
                            *range,
                            syntax::SyntaxKind::IDENT,
                            token_text.as_str(),
                        ),
                        crate::source_map::TokenCategory::TableAlias,
                    );
                } else {
                    let (field_exists, can_validate_field) = if inline_ref_chain {
                        (true, false)
                    } else {
                        (
                            self.scope.find_field_def(table_alias_str, column_name_str).is_some(),
                            self.resolver.is_some()
                                && self.scope.source_has_metadata(table_alias_str),
                        )
                    };
                    let category = if (ty != SdblType::Unknown && ty != SdblType::Error)
                        || field_exists
                        || !can_validate_field
                    {
                        crate::source_map::TokenCategory::FieldName
                    } else {
                        crate::source_map::TokenCategory::UnresolvedFieldName
                    };
                    self.source_map.add_token(
                        crate::source_map::TokenInfo::new(
                            *range,
                            syntax::SyntaxKind::IDENT,
                            token_text.as_str(),
                        ),
                        category,
                    );
                }
            }
        }

        let column_expr = ExprHir::ColumnRef { parts, ty, range: ref_range };
        if let Some(inline_node) = node
            .children()
            .find(|child| child.kind() == syntax::SyntaxKind::SDBL_INLINE_TABLE_FIELDS)
        {
            return self.lower_inline_table_fields(&inline_node, column_expr, node.text_range());
        }
        column_expr
    }

    /// Reports the first hop past the first that is provably absent from the object the previous
    /// hop points at, or `None` whenever absence cannot be proven.
    ///
    /// The field set is built the way a FROM-clause table of that object is built, NOT with
    /// `Scope::resolve_ref_fields`: that one has no notion of completeness, so it would flag
    /// valid code on objects with open common attributes or missing metadata.
    fn check_nested_hops(
        &self,
        first_hop_ty: &SdblType,
        parts: &[Name],
        ident_ranges: &[TextRange],
    ) -> Option<SdblDiagnostic> {
        // Same cap as `Scope::resolve_nested_field_type`.
        const MAX_DEPTH: usize = 10;
        if parts.len() - 1 > MAX_DEPTH || ident_ranges.len() != parts.len() {
            return None;
        }

        let mut current = first_hop_ty.clone();
        for index in 2..parts.len() {
            let mut fields = Vec::new();
            let (complete, table_name) = match &current {
                // `cfg:Characteristic.X` (a value typed by the chart's `ТипЗначения`, an open
                // type) is lowered into the same `Ref` as a genuine reference to the chart, so
                // the field model behind it is not provably complete.
                SdblType::Ref(mdo_ref)
                    if mdo_ref.mdo_type == bsl_metadata::MdoType::ChartOfCharacteristicTypes =>
                {
                    return None;
                }
                SdblType::Ref(mdo_ref) => {
                    let table_name =
                        format!("{}.{}", mdo_ref.mdo_type.russian_name(), mdo_ref.name);
                    let complete = self.add_metadata_fields(
                        mdo_ref.mdo_type,
                        &mdo_ref.name,
                        &table_name,
                        &mut fields,
                    );
                    (complete, table_name)
                }
                SdblType::TabularSectionRef { parent_mdo_type, parent_mdo_name, ts_name } => {
                    let table_name = format!(
                        "{}.{}.{}",
                        parent_mdo_type.russian_name(),
                        parent_mdo_name,
                        ts_name
                    );
                    let complete = self
                        .add_tabular_section_fields(
                            *parent_mdo_type,
                            parent_mdo_name,
                            ts_name,
                            &table_name,
                            &mut fields,
                        )
                        .is_some();
                    (complete, table_name)
                }
                _ => return None,
            };
            if !complete {
                return None;
            }

            let name = parts[index].as_str();
            let Some(field) = fields.iter().find(|f| f.matches_name(name)) else {
                return Some(SdblDiagnostic::UnknownField {
                    table_name,
                    field_name: name.to_string(),
                    available_fields: std::sync::Arc::from([]),
                    range: ident_ranges[index],
                });
            };
            if field.provisional {
                return None;
            }
            current = field.ty.clone();
        }
        None
    }

    fn lower_literal(&mut self, node: &syntax::SyntaxNode) -> ExprHir {
        use crate::hir::LiteralValue;

        for token in node.children_with_tokens().filter_map(|element| element.into_token()) {
            if token.kind() == syntax::SyntaxKind::STAR {
                self.record_token(&token, crate::source_map::TokenCategory::Operator);
            }
        }

        let text: String = syntax::ast_utils::significant_tokens(node)
            .map(|token| token.text().to_string())
            .collect();

        // A literal kept as one lexeme still carries its own line breaks.
        for token in node.children_with_tokens().filter_map(|element| element.into_token()) {
            if token.kind() == syntax::SyntaxKind::STRING && token.text().contains(['\n', '\r']) {
                self.diagnostics
                    .push(SdblDiagnostic::MultilineString { range: token.text_range() });
            }
        }

        let (value, ty) = if text.starts_with('"') {
            (LiteralValue::String(text.trim_matches('"').to_string()), SdblType::string())
        } else if text.starts_with('\'') {
            (LiteralValue::String(text.trim_matches('\'').to_string()), SdblType::DateTime)
        } else if stdx::case::eq_ignore_case(&text, "true")
            || stdx::case::eq_ignore_case(&text, "истина")
        {
            (LiteralValue::Boolean(true), SdblType::Boolean)
        } else if stdx::case::eq_ignore_case(&text, "false")
            || stdx::case::eq_ignore_case(&text, "ложь")
        {
            (LiteralValue::Boolean(false), SdblType::Boolean)
        } else if text.eq_ignore_ascii_case("null") {
            (LiteralValue::Null, SdblType::Null)
        } else if stdx::case::eq_ignore_case(&text, "undefined")
            || stdx::case::eq_ignore_case(&text, "неопределено")
        {
            (LiteralValue::Undefined, SdblType::Unknown)
        } else if let Ok(n) = text.parse::<i64>() {
            (LiteralValue::Integer(n), SdblType::number())
        } else if text.contains('.') {
            (LiteralValue::Float(text), SdblType::number())
        } else {
            (LiteralValue::String(text), SdblType::Unknown)
        };

        ExprHir::Literal { value, ty, range: node.text_range() }
    }

    fn lower_multi_string(&mut self, node: &syntax::SyntaxNode) -> ExprHir {
        use crate::hir::LiteralValue;

        // Keep every non-empty multi-string as a candidate; the IDE layer checks the full
        // query text to decide whether the literal actually continues onto another line.
        let has_content = node
            .children_with_tokens()
            .filter_map(|element| element.into_token())
            .any(|token| token.kind() == syntax::SyntaxKind::STRING && token.text() != "\"");
        if has_content {
            self.diagnostics.push(SdblDiagnostic::MultilineString { range: node.text_range() });
        }

        let text: String = syntax::ast_utils::significant_tokens(node)
            .map(|token| token.text().to_string())
            .collect();

        ExprHir::Literal {
            value: LiteralValue::String(text),
            ty: SdblType::string(),
            range: node.text_range(),
        }
    }

    fn lower_function_call(&mut self, node: &syntax::SyntaxNode) -> ExprHir {
        use crate::hir::FunctionKind;

        let func_name_token = node
            .children_with_tokens()
            .filter_map(|c| c.into_token())
            .find(|t| t.kind() == syntax::SyntaxKind::IDENT);

        let func_name = func_name_token.as_ref().map(|t| t.text().to_string()).unwrap_or_default();

        let func_name_lower: String = func_name.chars().map(stdx::case::fold_case).collect();

        let function = match func_name_lower.as_str() {
            "сумма" | "sum" => {
                if let Some(token) = func_name_token.as_ref() {
                    self.record_token(token, crate::source_map::TokenCategory::AggregateFunction);
                }
                FunctionKind::Sum
            }
            "среднее" | "avg" => {
                if let Some(token) = func_name_token.as_ref() {
                    self.record_token(token, crate::source_map::TokenCategory::AggregateFunction);
                }
                FunctionKind::Avg
            }
            "минимум" | "min" => {
                if let Some(token) = func_name_token.as_ref() {
                    self.record_token(token, crate::source_map::TokenCategory::AggregateFunction);
                }
                FunctionKind::Min
            }
            "максимум" | "max" => {
                if let Some(token) = func_name_token.as_ref() {
                    self.record_token(token, crate::source_map::TokenCategory::AggregateFunction);
                }
                FunctionKind::Max
            }
            "количество" | "count" => {
                if let Some(token) = func_name_token.as_ref() {
                    self.record_token(token, crate::source_map::TokenCategory::AggregateFunction);
                }
                FunctionKind::Count
            }
            "подстрока"
            | "substring"
            | "врег"
            | "upper"
            | "нрег"
            | "lower"
            | "год"
            | "year"
            | "месяц"
            | "month"
            | "день"
            | "day"
            | "естьnull"
            | "isnull"
            | "выразить"
            | "cast"
            | "представление"
            | "presentation"
            | "тип"
            | "type"
            | "значение"
            | "value" => {
                if let Some(token) = func_name_token.as_ref() {
                    self.record_token(token, crate::source_map::TokenCategory::BuiltinFunction);
                }
                match func_name_lower.as_str() {
                    "подстрока" | "substring" => FunctionKind::Substring,
                    "врег" | "upper" => FunctionKind::Upper,
                    "нрег" | "lower" => FunctionKind::Lower,
                    "год" | "year" => FunctionKind::Year,
                    "месяц" | "month" => FunctionKind::Month,
                    "день" | "day" => FunctionKind::Day,
                    "естьnull" | "isnull" => FunctionKind::Isnull,
                    "выразить" | "cast" => FunctionKind::Cast,
                    "представление" | "presentation" => FunctionKind::Presentation,
                    "тип" | "type" => FunctionKind::Type,
                    "значение" | "value" => FunctionKind::Value,
                    _ => unreachable!(),
                }
            }
            _ => {
                if let Some(token) = func_name_token.as_ref() {
                    if !lexer::sdbl::is_sdbl_vocabulary_word(&func_name)
                        && !is_index_by_sets(node, &func_name)
                    {
                        self.diagnostics.push(SdblDiagnostic::UnknownFunction {
                            function_name: func_name.clone(),
                            available_since: None,
                            range: token.text_range(),
                        });
                    }
                }
                FunctionKind::Unknown(func_name.clone())
            }
        };

        if let Some(token) = func_name_token.as_ref() {
            self.check_function_compatibility(&func_name, token);
        }

        let args: Vec<ExprHir> = if matches!(function, FunctionKind::Value) {
            self.lower_value_function_args(node)
        } else if matches!(function, FunctionKind::Type) {
            self.lower_type_function_args(node)
        } else {
            node.children()
                .filter(|c| {
                    matches!(
                        c.kind(),
                        syntax::SyntaxKind::SDBL_COLUMN_REF
                            | syntax::SyntaxKind::SDBL_LITERAL
                            | syntax::SyntaxKind::SDBL_MULTI_STRING
                            | syntax::SyntaxKind::SDBL_FUNCTION_CALL
                            | syntax::SyntaxKind::SDBL_PAREN_EXPR
                            | syntax::SyntaxKind::SDBL_TUPLE_EXPR
                            | syntax::SyntaxKind::SDBL_LOGICAL_OR_EXPR
                            | syntax::SyntaxKind::SDBL_LOGICAL_AND_EXPR
                            | syntax::SyntaxKind::SDBL_COMPARISON_EXPR
                            | syntax::SyntaxKind::SDBL_ADDITIVE_EXPR
                            | syntax::SyntaxKind::SDBL_MULTIPLICATIVE_EXPR
                            | syntax::SyntaxKind::SDBL_UNARY_EXPR
                            | syntax::SyntaxKind::SDBL_PARAMETER
                    )
                })
                .map(|arg| self.lower_expr(&arg))
                .collect()
        };

        let member_tokens: Vec<(TextRange, String)> = {
            let tokens: Vec<_> =
                node.children_with_tokens().filter_map(|c| c.into_token()).collect();

            let rparen_pos = tokens.iter().position(|t| t.kind() == syntax::SyntaxKind::R_PAREN);

            if let Some(pos) = rparen_pos {
                tokens[pos + 1..]
                    .iter()
                    .filter(|t| t.kind().is_name_token())
                    .map(|t| (t.text_range(), t.text().to_string()))
                    .collect()
            } else {
                Vec::new()
            }
        };
        let member_access: Vec<Name> =
            member_tokens.iter().map(|(_, text)| Name::from(text.as_str())).collect();

        let is_cast = matches!(function, FunctionKind::Cast);
        let target_type = if is_cast { self.resolve_cast_target(node) } else { SdblType::Unknown };

        // `cast_target` names the cast's own target whatever follows the closing paren,
        // so it is taken from the target and not from the expression's type below.
        let cast_target = match &target_type {
            SdblType::Ref(target) if is_cast => Some(target.clone()),
            _ => None,
        };
        self.record_value_members(cast_target.as_ref(), &member_tokens);

        let ty = if !is_cast {
            self.infer_function_return_type(&function, &args)
        } else if member_access.is_empty() {
            target_type
        } else {
            // A field read after the cast has the field's type; one that cannot be
            // established must not pass for the target type.
            match &cast_target {
                Some(target) => {
                    let chain: Vec<String> =
                        member_access.iter().map(|name| name.as_str().to_string()).collect();
                    self.scope.resolve_field_chain_of_ref(target, &chain)
                }
                None => SdblType::Unknown,
            }
        };

        ExprHir::FunctionCall {
            function,
            args,
            member_access,
            cast_target,
            ty,
            range: node.text_range(),
        }
    }

    fn resolve_cast_target(&mut self, node: &syntax::SyntaxNode) -> SdblType {
        let Some(type_node) = node.children().find(|c| c.kind() == syntax::SyntaxKind::SDBL_TYPE)
        else {
            return SdblType::Unknown;
        };

        let mut name_tokens: Vec<syntax::SyntaxToken> = Vec::new();
        let mut decimals: Vec<u32> = Vec::new();
        let mut in_parens = false;

        for child in type_node.children_with_tokens() {
            let Some(token) = child.into_token() else { continue };
            match token.kind() {
                kind if kind.is_name_token() && !in_parens => {
                    name_tokens.push(token);
                }
                syntax::SyntaxKind::L_PAREN => in_parens = true,
                syntax::SyntaxKind::R_PAREN => in_parens = false,
                syntax::SyntaxKind::DECIMAL if in_parens => {
                    if let Ok(n) = token.text().parse::<u32>() {
                        decimals.push(n);
                    }
                }
                _ => {}
            }
        }

        if name_tokens.is_empty() {
            return SdblType::Unknown;
        }

        if name_tokens.len() == 1 {
            return classify_primitive_cast_target(name_tokens[0].text(), &decimals);
        }

        if name_tokens.len() == 2 {
            if let Ok(mdo_type) = name_tokens[0].text().parse::<bsl_metadata::MdoType>() {
                let object_token = &name_tokens[1];
                self.record_expression_metadata_object_ref(
                    mdo_type,
                    object_token.text(),
                    object_token.text_range(),
                );
                self.record_token(&name_tokens[0], crate::source_map::TokenCategory::MdoType);
                self.record_token(object_token, crate::source_map::TokenCategory::TableName);
                return SdblType::reference(mdo_type, object_token.text());
            }
        }

        SdblType::Unknown
    }

    /// Records the names read after the value of a call or of parentheses. `target` is the object
    /// the value is cast to; without one the first name is an issue, not a silent omission.
    fn record_value_members(
        &mut self,
        target: Option<&crate::types::MdoRef>,
        members: &[(TextRange, String)],
    ) {
        if self.graph_only {
            return;
        }
        let (references, issues) = self.scope.metadata_cast_member_references(target, members);
        self.source_map.record_metadata_columns(references, issues);
    }

    /// Records the enumeration value `ЗНАЧЕНИЕ` names, or an issue when it is not established.
    fn record_enum_value(&mut self, enum_name: &str, value_name: &str, range: TextRange) {
        use crate::metadata_reference::{
            MetadataReference, MetadataReferenceIssue, MetadataReferenceIssueKind,
        };

        if self.graph_only {
            return;
        }
        let owner_kind = bsl_metadata::MdoType::Enum;
        let declared = self
            .resolver
            .and_then(|r| r.resolve_metadata_object(owner_kind, enum_name))
            .and_then(|object| object.find_enum_value(value_name).map(|value| value.name.clone()));
        let Some(name) = declared else {
            let reason = MetadataReferenceIssueKind::Unresolved;
            self.source_map.record_metadata_columns(
                Vec::new(),
                vec![MetadataReferenceIssue { range, reason }],
            );
            return;
        };
        self.source_map.record_metadata_reference(MetadataReference {
            range,
            owner_kind,
            owner_name: enum_name.to_string(),
            members: vec![bsl_metadata::declaration_identity::DeclarationSegment {
                kind: "EnumValue".into(),
                name,
            }],
            is_expression_object_ref: false,
        });
    }

    fn lower_parameter(&mut self, node: &syntax::SyntaxNode) -> ExprHir {
        // Лексер SDBL склеивает `&` с именем в один токен, поэтому имя не
        // является токеном-именем и берётся из текста токена без ведущего
        // `&`. Из текста УЗЛА его брать нельзя: узел несёт за собой тривию.
        let name = syntax::ast_utils::significant_tokens(node)
            .map(|token| token.text().trim_start_matches('&').to_string())
            .find(|text| !text.is_empty())
            .unwrap_or_default();

        ExprHir::Parameter {
            name: Name::from(name.as_str()),
            ty: SdblType::Unknown,
            range: node.text_range(),
        }
    }

    fn lower_value_function_args(&mut self, node: &syntax::SyntaxNode) -> Vec<ExprHir> {
        let Some(col_ref) =
            node.descendants().find(|n| n.kind() == syntax::SyntaxKind::SDBL_COLUMN_REF)
        else {
            return node
                .children()
                .filter(|c| {
                    matches!(
                        c.kind(),
                        syntax::SyntaxKind::SDBL_COLUMN_REF
                            | syntax::SyntaxKind::SDBL_LITERAL
                            | syntax::SyntaxKind::SDBL_MISSING_ARG
                    )
                })
                .map(|arg| self.lower_expr(&arg))
                .collect();
        };

        let ident_ranges: Vec<(TextRange, String)> =
            syntax::ast_utils::direct_name_tokens(&col_ref)
                .map(|token| (token.text_range(), token.text().to_string()))
                .collect();

        let parts: Vec<Name> =
            ident_ranges.iter().map(|(_, text)| Name::from(text.as_str())).collect();

        let mdo_type_parsed =
            ident_ranges.first().and_then(|(_, text)| text.parse::<bsl_metadata::MdoType>().ok());

        if let Some(mdo_type) = mdo_type_parsed {
            if let Some((range, text)) = ident_ranges.first() {
                self.source_map.add_token(
                    crate::source_map::TokenInfo::new(*range, syntax::SyntaxKind::IDENT, text),
                    crate::source_map::TokenCategory::MdoType,
                );
            }

            let is_plain_value_path =
                ident_ranges.len() == 3 && plain_value_column_ref(node).as_ref() == Some(&col_ref);

            if let Some((range, text)) = ident_ranges.get(1) {
                self.source_map.add_token(
                    crate::source_map::TokenInfo::new(*range, syntax::SyntaxKind::IDENT, text),
                    crate::source_map::TokenCategory::TableName,
                );
                if is_plain_value_path {
                    self.record_expression_metadata_object_ref(mdo_type, text, *range);
                }
            }

            if let Some((range, text)) = ident_ranges.get(2) {
                let object_name = ident_ranges.get(1).map(|(_, name)| name.as_str()).unwrap_or("");
                let value_name = text.as_str();

                let is_empty_ref = {
                    let lower = value_name.fold_lower();
                    lower == "пустаяссылка" || lower == "emptyref"
                };

                let is_valid = if is_empty_ref {
                    true
                } else if mdo_type == bsl_metadata::MdoType::Enum {
                    self.resolver
                        .and_then(|r| r.resolve_metadata_object(mdo_type, object_name))
                        .map(|obj| obj.find_enum_value(value_name).is_some())
                        .unwrap_or(true)
                } else if matches!(
                    mdo_type,
                    bsl_metadata::MdoType::Catalog
                        | bsl_metadata::MdoType::Document
                        | bsl_metadata::MdoType::ChartOfCharacteristicTypes
                        | bsl_metadata::MdoType::ChartOfCalculationTypes
                        | bsl_metadata::MdoType::ChartOfAccounts
                ) {
                    self.resolver
                        .and_then(|r| r.resolve_metadata_object(mdo_type, object_name))
                        .map(|obj| {
                            !obj.predefined_set_known()
                                || obj.find_predefined_item(value_name).is_some()
                        })
                        .unwrap_or(true)
                } else {
                    true
                };

                if is_plain_value_path && mdo_type == bsl_metadata::MdoType::Enum && !is_empty_ref {
                    self.record_enum_value(object_name, value_name, *range);
                }

                // An enumeration that lists no values at all is not proof that it has none, so only a
                // non-empty list can show a value to be absent; a catalog or chart is proven by
                // `predefined_set_known`, which the verdict above already required. An argument that
                // goes on after the name (`Основной%1`) spells only a part of the value.
                let proven_absent = !is_valid
                    && !self.graph_only
                    && is_plain_value_path
                    && self
                        .resolver
                        .and_then(|r| r.resolve_metadata_object(mdo_type, object_name))
                        .is_some_and(|obj| {
                            obj.object_belonging() != bsl_metadata::ObjectBelonging::Adopted
                                && (mdo_type != bsl_metadata::MdoType::Enum
                                    || !obj.enum_values.is_empty())
                        });
                if proven_absent {
                    let head = ident_ranges.first().map(|(_, head)| head.as_str()).unwrap_or("");
                    self.diagnostics.push(SdblDiagnostic::UnknownPredefinedValue {
                        object_name: format!("{head}.{object_name}"),
                        value_name: value_name.to_string(),
                        is_enum: mdo_type == bsl_metadata::MdoType::Enum,
                        range: *range,
                    });
                }

                let category = if is_valid {
                    crate::source_map::TokenCategory::FieldName
                } else {
                    crate::source_map::TokenCategory::UnresolvedFieldName
                };

                self.source_map.add_token(
                    crate::source_map::TokenInfo::new(*range, syntax::SyntaxKind::IDENT, text),
                    category,
                );
            }
        } else {
            for (range, text) in &ident_ranges {
                self.source_map.add_token(
                    crate::source_map::TokenInfo::new(*range, syntax::SyntaxKind::IDENT, text),
                    crate::source_map::TokenCategory::UnresolvedFieldName,
                );
            }
        }

        let ranges: Vec<TextRange> = ident_ranges.iter().map(|(range, _)| *range).collect();

        vec![ExprHir::ColumnRef {
            parts,
            ty: SdblType::AnyRef,
            range: name_span(&ranges, col_ref.text_range()),
        }]
    }
}

/// Whether `column` stands in `ИНДЕКСИРОВАТЬ ПО`. The clause belongs to the last part of a union, but
/// the platform resolves its names against the sources of the first one.
fn is_in_index_by(column: &syntax::SyntaxNode) -> bool {
    column.ancestors().any(|ancestor| ancestor.kind() == syntax::SyntaxKind::SDBL_INDEX_BY)
}

/// `ИНДЕКСИРОВАТЬ ПО НАБОРАМ (...)` is clause syntax that the grammar reads as a call, so what
/// tells it from a call of a function with that name is the place: in the clause itself, not in
/// the arguments of another call.
fn is_index_by_sets(call: &syntax::SyntaxNode, name: &str) -> bool {
    use syntax::SyntaxKind;

    (stdx::case::eq_case_folded(name, "наборам") || stdx::case::eq_case_folded(name, "sets"))
        && call
            .ancestors()
            .skip(1)
            .find(|ancestor| {
                matches!(
                    ancestor.kind(),
                    SyntaxKind::SDBL_FUNCTION_CALL | SyntaxKind::SDBL_INDEX_BY
                )
            })
            .is_some_and(|ancestor| ancestor.kind() == SyntaxKind::SDBL_INDEX_BY)
}

pub(super) fn classify_primitive_cast_target(name: &str, decimals: &[u32]) -> SdblType {
    let folded: String = name.chars().map(stdx::case::fold_case).collect();
    match folded.as_str() {
        "число" | "number" => SdblType::Number {
            precision: decimals.first().and_then(|n| u8::try_from(*n).ok()),
            scale: decimals.get(1).and_then(|n| u8::try_from(*n).ok()),
        },
        "строка" | "string" => {
            SdblType::String { length: Some(decimals.first().copied().unwrap_or(0)) }
        }
        "дата" | "date" => SdblType::Date,
        "булево" | "boolean" => SdblType::Boolean,
        _ => SdblType::Unknown,
    }
}

/// Returns the argument `SDBL_COLUMN_REF` of `VALUE(...)`/`ЗНАЧЕНИЕ(...)` only when the
/// entire argument (modulo enclosing parentheses) is that plain dotted path.
pub(super) fn plain_value_column_ref(call: &syntax::SyntaxNode) -> Option<syntax::SyntaxNode> {
    use syntax::SyntaxKind;

    let mut inside_parens = false;
    for child in call.children_with_tokens() {
        let Some(token) = child.into_token() else { continue };
        match token.kind() {
            SyntaxKind::L_PAREN if !inside_parens => inside_parens = true,
            SyntaxKind::R_PAREN if inside_parens => break,
            kind if inside_parens && !kind.is_trivia() => return None,
            _ => {}
        }
    }

    let mut children = call.children();
    let arg = children.next()?;
    if children.next().is_some() {
        return None;
    }

    let unwrapped = crate::lower::from_clause::unwrap_operand(&arg);
    (unwrapped.kind() == SyntaxKind::SDBL_COLUMN_REF && unwrapped.children().next().is_none())
        .then_some(unwrapped)
}

/// Диапазон составного имени — от первого имени до последнего.
///
/// Собственный диапазон узла для этого не годится: хвостовая тривия
/// закрывается внутрь узла, и диапазон растянулся бы на пробелы и
/// комментарий за именем.
fn name_span(ranges: &[TextRange], fallback: TextRange) -> TextRange {
    match (ranges.first(), ranges.last()) {
        (Some(first), Some(last)) => TextRange::new(first.start(), last.end()),
        _ => fallback,
    }
}
