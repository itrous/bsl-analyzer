use crate::hir::ExprHir;
use crate::hir::{SdblHir, SelectHir};
use crate::types::SdblType;

use crate::lower::context::LoweringContext;

fn is_column_ref_pattern(expr: &ExprHir) -> bool {
    match expr {
        ExprHir::ColumnRef { .. } => true,
        ExprHir::UnaryOp { expr: inner, .. } => is_column_ref_pattern(inner),
        _ => false,
    }
}

/// The pattern has to be a string literal or a parameter; anything the query computes is not
/// portable. A missing pattern is a syntax error, not a computed one.
///
/// Parenthesized dereferences (`(&Ref).Field`) drop the member path during lowering, so they are
/// rejected on the syntax node. Date literals (`'20240101'`) lower into `LiteralValue::String`, so
/// string literals are verified against the syntax tokens as well.
fn is_portable_like_pattern(pattern_node: Option<&syntax::SyntaxNode>, pattern: &ExprHir) -> bool {
    if matches!(pattern, ExprHir::Missing { .. }) {
        return true;
    }
    let Some(node) = pattern_node else {
        return false;
    };
    let kind_allowed = match pattern {
        ExprHir::Literal {
            value: crate::hir::LiteralValue::String(_),
            ty: SdblType::String { .. },
            ..
        } => is_string_literal_syntax(node),
        ExprHir::Parameter { .. } => true,
        _ => false,
    };
    kind_allowed && !contains_paren_deref(node)
}

fn contains_paren_deref(node: &syntax::SyntaxNode) -> bool {
    node.descendants().any(|n| {
        n.kind() == syntax::SyntaxKind::SDBL_PAREN_EXPR
            && syntax::ast_utils::direct_name_tokens(&n).next().is_some()
    })
}

fn is_string_literal_syntax(node: &syntax::SyntaxNode) -> bool {
    let mut current = node.clone();
    while !matches!(
        current.kind(),
        syntax::SyntaxKind::SDBL_LITERAL | syntax::SyntaxKind::SDBL_MULTI_STRING
    ) {
        let Some(child) = current.children().next() else {
            return false;
        };
        current = child;
    }
    match current.kind() {
        syntax::SyntaxKind::SDBL_MULTI_STRING => true,
        syntax::SyntaxKind::SDBL_LITERAL => current
            .children_with_tokens()
            .filter_map(|el| el.into_token())
            .any(|t| t.kind() == syntax::SyntaxKind::STRING),
        _ => false,
    }
}

impl LoweringContext<'_> {
    pub(super) fn lower_in_subquery(&mut self, node: &syntax::SyntaxNode) -> SdblHir {
        use syntax::ast::AstNode;

        let subquery_node = if node.kind() == syntax::SyntaxKind::SDBL_SUBQUERY {
            Some(node.clone())
        } else {
            node.descendants().find(|n| n.kind() == syntax::SyntaxKind::SDBL_SUBQUERY)
        };

        if let Some(sq_node) = subquery_node {
            if let Some(subquery) = syntax::ast::SdblSubquery::cast(sq_node) {
                let queries: Vec<_> = subquery.queries().collect();
                let has_union_siblings = queries.len() > 1;

                if let Some(main_query) = subquery.main_query() {
                    let saved_diagnostics = std::mem::take(&mut self.diagnostics);
                    self.scope.push_frame();
                    let mut main_hir =
                        self.lower_query(&main_query, has_union_siblings, true, None, &[]);
                    self.scope.pop_frame();

                    let union_outputs = has_union_siblings.then(|| {
                        super::super::output_columns::output_columns_indexed(
                            &main_hir,
                            &main_query,
                            false,
                        )
                        .0
                    });
                    let mut union_entries: Vec<(bool, text_size::TextRange, SdblHir)> = Vec::new();
                    for union_clause in subquery.union_clauses() {
                        if let Some(union_query) = union_clause.query() {
                            self.scope.push_frame();
                            let prior: Vec<&SdblHir> =
                                if super::super::has_trailing_output_clause(&union_query) {
                                    std::iter::once(&main_hir)
                                        .chain(union_entries.iter().map(|(_, _, hir)| hir))
                                        .collect()
                                } else {
                                    Vec::new()
                                };
                            let union_hir = self.lower_query(
                                &union_query,
                                true,
                                false,
                                union_outputs.as_deref(),
                                &prior,
                            );
                            self.scope.pop_frame();
                            union_entries.push((
                                union_clause.has_all(),
                                union_clause.syntax().text_range(),
                                union_hir,
                            ));
                        }
                    }
                    self.diagnostics = saved_diagnostics;

                    let mismatches = {
                        let members: Vec<&SdblHir> = std::iter::once(&main_hir)
                            .chain(union_entries.iter().map(|(_, _, hir)| hir))
                            .collect();
                        self.union_field_count_mismatches(&members)
                    };
                    for (index, diagnostic) in mismatches {
                        match index.checked_sub(1) {
                            Some(union_index) => {
                                union_entries[union_index].2.diagnostics.push(diagnostic)
                            }
                            None => main_hir.diagnostics.push(diagnostic),
                        }
                    }
                    for (all, range, union_hir) in union_entries {
                        main_hir.unions.push(crate::hir::UnionHir {
                            all,
                            query: Box::new(union_hir),
                            range,
                        });
                    }

                    return main_hir;
                }
            }
        }

        SdblHir {
            select: SelectHir { fields: Vec::new(), distinct: false, top: None },
            into_table: None,
            into_append: false,
            from: Vec::new(),
            joins: Vec::new(),
            has_unlowered_joins: false,
            where_clause: None,
            group_by: None,
            having: None,
            order_by: None,
            unions: Vec::new(),
            diagnostics: Vec::new(),
            range: node.text_range(),
        }
    }

    pub(super) fn lower_is_null_expr(&mut self, node: &syntax::SyntaxNode) -> ExprHir {
        let expr = node
            .children()
            .next()
            .map(|n| self.lower_expr(&n))
            .unwrap_or_else(|| ExprHir::Missing { range: node.text_range() });

        let negated = has_direct_token(node, syntax::SyntaxKind::KW_NOT);

        self.record_own_keyword(
            node,
            "IS",
            "ЕСТЬ",
            crate::source_map::TokenCategory::SpecialKeyword,
        );

        if negated {
            self.record_direct_token(
                node,
                syntax::SyntaxKind::KW_NOT,
                crate::source_map::TokenCategory::Operator,
            );
        }

        self.record_own_keyword(
            node,
            "NULL",
            "NULL",
            crate::source_map::TokenCategory::SpecialKeyword,
        );

        ExprHir::IsNull {
            expr: Box::new(expr),
            negated,
            ty: SdblType::Boolean,
            range: node.text_range(),
        }
    }

    pub(super) fn lower_in_expr(&mut self, node: &syntax::SyntaxNode) -> ExprHir {
        use crate::hir::InValues;

        let expr = node
            .children()
            .next()
            .map(|n| self.lower_expr(&n))
            .unwrap_or_else(|| ExprHir::Missing { range: node.text_range() });

        let negated = has_direct_token(node, syntax::SyntaxKind::KW_NOT);

        if negated {
            self.record_direct_token(
                node,
                syntax::SyntaxKind::KW_NOT,
                crate::source_map::TokenCategory::Operator,
            );
        }

        self.record_direct_token(
            node,
            syntax::SyntaxKind::KW_IN,
            crate::source_map::TokenCategory::SpecialKeyword,
        );

        let mut children = node.children().skip(1);
        let values = if let Some(child) = children.next() {
            if matches!(
                child.kind(),
                syntax::SyntaxKind::SDBL_SUBQUERY_EXPR
                    | syntax::SyntaxKind::SDBL_SELECT_QUERY
                    | syntax::SyntaxKind::SDBL_SUBQUERY
            ) {
                let subquery_hir = self.lower_in_subquery(&child);
                InValues::Subquery(Box::new(subquery_hir))
            } else {
                let mut values = vec![self.lower_expr(&child)];
                for expr_node in children {
                    if matches!(
                        expr_node.kind(),
                        syntax::SyntaxKind::SDBL_COLUMN_REF
                            | syntax::SyntaxKind::SDBL_LITERAL
                            | syntax::SyntaxKind::SDBL_MULTI_STRING
                            | syntax::SyntaxKind::SDBL_FUNCTION_CALL
                            | syntax::SyntaxKind::SDBL_PAREN_EXPR
                            | syntax::SyntaxKind::SDBL_LOGICAL_OR_EXPR
                            | syntax::SyntaxKind::SDBL_LOGICAL_AND_EXPR
                            | syntax::SyntaxKind::SDBL_COMPARISON_EXPR
                            | syntax::SyntaxKind::SDBL_ADDITIVE_EXPR
                            | syntax::SyntaxKind::SDBL_MULTIPLICATIVE_EXPR
                            | syntax::SyntaxKind::SDBL_UNARY_EXPR
                            | syntax::SyntaxKind::SDBL_PARAMETER
                    ) {
                        values.push(self.lower_expr(&expr_node));
                    }
                }
                InValues::List(values)
            }
        } else {
            InValues::List(Vec::new())
        };

        ExprHir::In {
            expr: Box::new(expr),
            negated,
            values,
            ty: SdblType::Boolean,
            range: node.text_range(),
        }
    }

    pub(super) fn lower_in_hierarchy_expr(&mut self, node: &syntax::SyntaxNode) -> ExprHir {
        use crate::hir::InValues;

        let mut children = node.children();
        let expr = children
            .next()
            .map(|n| self.lower_expr(&n))
            .unwrap_or_else(|| ExprHir::Missing { range: node.text_range() });

        let negated = has_direct_token(node, syntax::SyntaxKind::KW_NOT);
        if negated {
            self.record_direct_token(
                node,
                syntax::SyntaxKind::KW_NOT,
                crate::source_map::TokenCategory::Operator,
            );
        }

        self.record_direct_token(
            node,
            syntax::SyntaxKind::KW_IN,
            crate::source_map::TokenCategory::SpecialKeyword,
        );

        self.record_own_keyword(
            node,
            "HIERARCHY",
            "ИЕРАРХИИ",
            crate::source_map::TokenCategory::SpecialKeyword,
        );

        // An error node stands for an item the parser already reported missing.
        let mut roots = children.filter(|n| n.kind() != syntax::SyntaxKind::ERROR);
        let Some(root_node) = roots.next() else {
            return ExprHir::BinaryOp {
                lhs: Box::new(expr),
                op: crate::hir::BinaryOp::Eq,
                rhs: Box::new(ExprHir::Missing { range: node.text_range() }),
                ty: SdblType::Boolean,
                range: node.text_range(),
            };
        };

        // A hierarchy root given as a subquery must be lowered through the
        // subquery path so its tables and fields resolve and nested diagnostics
        // surface; the resolution walks only descend into `In`/`Subquery`.
        if matches!(
            root_node.kind(),
            syntax::SyntaxKind::SDBL_SUBQUERY_EXPR
                | syntax::SyntaxKind::SDBL_SELECT_QUERY
                | syntax::SyntaxKind::SDBL_SUBQUERY
        ) {
            let subquery_hir = self.lower_in_subquery(&root_node);
            return ExprHir::In {
                expr: Box::new(expr),
                negated,
                values: InValues::Subquery(Box::new(subquery_hir)),
                ty: SdblType::Boolean,
                range: node.text_range(),
            };
        }

        let root_expr = self.lower_expr(&root_node);
        let more_roots: Vec<ExprHir> = roots.map(|n| self.lower_expr(&n)).collect();
        if !more_roots.is_empty() {
            // Several roots: membership in any of their hierarchies, as `В` is in any value.
            let mut roots = vec![root_expr];
            roots.extend(more_roots);
            return ExprHir::In {
                expr: Box::new(expr),
                negated,
                values: InValues::List(roots),
                ty: SdblType::Boolean,
                range: node.text_range(),
            };
        }
        let membership = ExprHir::BinaryOp {
            lhs: Box::new(expr),
            op: crate::hir::BinaryOp::Eq,
            rhs: Box::new(root_expr),
            ty: SdblType::Boolean,
            range: node.text_range(),
        };
        if negated {
            ExprHir::UnaryOp {
                op: crate::hir::UnaryOp::Not,
                expr: Box::new(membership),
                ty: SdblType::Boolean,
                range: node.text_range(),
            }
        } else {
            membership
        }
    }

    pub(super) fn lower_between_expr(&mut self, node: &syntax::SyntaxNode) -> ExprHir {
        let mut children = node.children();
        let expr = children
            .next()
            .map(|n| self.lower_expr(&n))
            .unwrap_or_else(|| ExprHir::Missing { range: node.text_range() });

        let negated = has_direct_token(node, syntax::SyntaxKind::KW_NOT);

        if negated {
            self.record_direct_token(
                node,
                syntax::SyntaxKind::KW_NOT,
                crate::source_map::TokenCategory::Operator,
            );
        }

        self.record_direct_token(
            node,
            syntax::SyntaxKind::KW_AND,
            crate::source_map::TokenCategory::Operator,
        );

        self.record_own_keyword(
            node,
            "BETWEEN",
            "МЕЖДУ",
            crate::source_map::TokenCategory::SpecialKeyword,
        );

        let low = children
            .next()
            .map(|n| self.lower_expr(&n))
            .unwrap_or_else(|| ExprHir::Missing { range: node.text_range() });

        let high = children
            .next()
            .map(|n| self.lower_expr(&n))
            .unwrap_or_else(|| ExprHir::Missing { range: node.text_range() });

        ExprHir::Between {
            expr: Box::new(expr),
            negated,
            low: Box::new(low),
            high: Box::new(high),
            ty: SdblType::Boolean,
            range: node.text_range(),
        }
    }

    pub(super) fn lower_like_expr(&mut self, node: &syntax::SyntaxNode) -> ExprHir {
        let mut children_iter = node.children();
        let first_child = children_iter.next();
        let expr = first_child
            .as_ref()
            .map(|n| self.lower_expr(n))
            .unwrap_or_else(|| ExprHir::Missing { range: node.text_range() });

        let negated = has_direct_token(node, syntax::SyntaxKind::KW_NOT);

        if negated {
            self.record_direct_token(
                node,
                syntax::SyntaxKind::KW_NOT,
                crate::source_map::TokenCategory::Operator,
            );
        }

        self.record_own_keyword(
            node,
            "LIKE",
            "ПОДОБНО",
            crate::source_map::TokenCategory::SpecialKeyword,
        );

        let pattern_child = children_iter.next();
        let pattern = pattern_child
            .as_ref()
            .map(|n| self.lower_expr(n))
            .unwrap_or_else(|| ExprHir::Missing { range: node.text_range() });

        let escape_child = children_iter.next();
        let escape = escape_child.as_ref().map(|n| Box::new(self.lower_expr(n)));

        if escape.is_some() {
            self.record_own_keyword(
                node,
                "ESCAPE",
                "СПЕЦСИМВОЛ",
                crate::source_map::TokenCategory::SpecialKeyword,
            );
        }

        let tight_range = syntax::ast_utils::tight_text_range(node);

        let kind = if is_column_ref_pattern(&pattern) {
            crate::diagnostics::LikeUsageKind::Incorrect
        } else if is_portable_like_pattern(pattern_child.as_ref(), &pattern) {
            crate::diagnostics::LikeUsageKind::Allowed
        } else {
            crate::diagnostics::LikeUsageKind::Computed
        };
        self.diagnostics
            .push(crate::diagnostics::SdblDiagnostic::LikeUsage { range: tight_range, kind });

        ExprHir::Like {
            expr: Box::new(expr),
            negated,
            pattern: Box::new(pattern),
            escape,
            ty: SdblType::Boolean,
            range: node.text_range(),
        }
    }

    pub(super) fn lower_refs_expr(&mut self, node: &syntax::SyntaxNode) -> ExprHir {
        let mut children = node.children();
        let expr = children
            .next()
            .map(|n| self.lower_expr(&n))
            .unwrap_or_else(|| ExprHir::Missing { range: node.text_range() });

        self.record_own_keyword(
            node,
            "REFS",
            "ССЫЛКА",
            crate::source_map::TokenCategory::SpecialKeyword,
        );

        let mut target_tokens = syntax::ast_utils::direct_name_tokens(node)
            .skip_while(|token| {
                !stdx::case::eq_ignore_case(token.text(), "REFS")
                    && !stdx::case::eq_ignore_case(token.text(), "ССЫЛКА")
            })
            .skip(1);
        let mut target = None;
        if let (Some(kind_token), Some(object_token), None) =
            (target_tokens.next(), target_tokens.next(), target_tokens.next())
        {
            if let Ok(mdo_type) = kind_token.text().parse::<bsl_metadata::MdoType>() {
                self.record_expression_metadata_object_ref(
                    mdo_type,
                    object_token.text(),
                    object_token.text_range(),
                );
                self.record_token(&kind_token, crate::source_map::TokenCategory::MdoType);
                self.record_token(&object_token, crate::source_map::TokenCategory::TableName);
                target = Some(crate::types::MdoRef::new(mdo_type, object_token.text()));
            }
        }

        ExprHir::Refs {
            expr: Box::new(expr),
            target,
            ty: SdblType::Boolean,
            range: node.text_range(),
        }
    }

    /// Like `record_keyword_by_text`, over the node's own tokens only: `NULL` or a column
    /// spelled like a keyword inside the left operand must not be taken for the predicate's.
    fn record_own_keyword(
        &mut self,
        node: &syntax::SyntaxNode,
        en_text: &str,
        ru_text: &str,
        category: crate::source_map::TokenCategory,
    ) {
        let token =
            node.children_with_tokens().filter_map(|element| element.into_token()).find(|token| {
                token.kind() == syntax::SyntaxKind::IDENT
                    && (stdx::case::eq_ignore_case(token.text(), en_text)
                        || stdx::case::eq_ignore_case(token.text(), ru_text))
            });
        if let Some(token) = token {
            self.record_token(&token, category);
        }
    }

    /// The first token of `kind` directly under the node: its left operand may be a
    /// predicate of its own, and that one's tokens come earlier in the text.
    fn record_direct_token(
        &mut self,
        node: &syntax::SyntaxNode,
        kind: syntax::SyntaxKind,
        category: crate::source_map::TokenCategory,
    ) {
        if let Some(token) = node
            .children_with_tokens()
            .filter_map(|element| element.into_token())
            .find(|token| token.kind() == kind)
        {
            self.record_token(&token, category);
        }
    }
}

/// A predicate owns only the tokens directly under its node; a `НЕ` deeper down belongs
/// to a nested predicate or subquery.
pub(in crate::lower) fn has_direct_token(
    node: &syntax::SyntaxNode,
    kind: syntax::SyntaxKind,
) -> bool {
    node.children_with_tokens()
        .filter_map(|element| element.into_token())
        .any(|token| token.kind() == kind)
}
