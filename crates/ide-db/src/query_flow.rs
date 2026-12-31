//! Query-literal span extraction for flow-sensitive SDBL diagnostics.

pub(crate) fn sdbl_tracked_spans(query: &syntax::SdblQuery) -> Vec<hir::TrackedQuerySpan> {
    let Some(ast) = &query.query_ast else {
        return Vec::new();
    };
    let mut spans = Vec::new();
    for node in ast.syntax_node().descendants() {
        match node.kind() {
            syntax::SyntaxKind::SDBL_LIKE_EXPR => {
                let diag = syntax::ast_utils::tight_text_range(&node);
                let like_kw = node
                    .children_with_tokens()
                    .filter_map(|el| el.into_token())
                    .find(|tok| {
                        !tok.kind().is_trivia()
                            && (tok.text().eq_ignore_ascii_case("LIKE")
                                || stdx::case::eq_ignore_case(tok.text(), "подобно"))
                    })
                    .map(|tok| tok.text_range())
                    .unwrap_or(diag);
                let mut children = node.children();
                let _lhs = children.next();
                let pattern = children
                    .next()
                    .map(|pat| syntax::ast_utils::tight_text_range(&pat))
                    .unwrap_or(like_kw);
                spans.push(hir::TrackedQuerySpan {
                    key_range: (u32::from(diag.start()), u32::from(diag.end())),
                    match_range: (u32::from(like_kw.start()), u32::from(pattern.end())),
                    match_kind: hir::SpanMatchKind::Overlap,
                });
            }
            syntax::SyntaxKind::SDBL_TABLE_REF => {
                let mut name_tokens = node
                    .children_with_tokens()
                    .filter_map(|el| el.into_token())
                    .filter(|tok| tok.kind().is_name_token());
                let (Some(first), Some(last)) = (name_tokens.next(), name_tokens.last()) else {
                    continue;
                };
                let key = node.text_range();
                spans.push(hir::TrackedQuerySpan {
                    key_range: (u32::from(key.start()), u32::from(key.end())),
                    match_range: (
                        u32::from(first.text_range().start()),
                        u32::from(last.text_range().end()),
                    ),
                    match_kind: hir::SpanMatchKind::WholeSegment,
                });
            }
            // `QueryForUpdateUnderManagedLocks` is keyed by the two keywords; a replacement
            // anywhere in the clause, its targets included, rewrites it. When no target is named
            // explicitly, rewriting any source table of the enclosing statement also invalidates
            // the lock classification (e.g. substituting an `ExternalDataSource`).
            syntax::SyntaxKind::SDBL_FOR_UPDATE => {
                let Some(key) = sdbl_hir::for_update_keyword_range(&node) else { continue };
                let key_range = (u32::from(key.start()), u32::from(key.end()));
                let clause = sdbl_hir::for_update_clause_range(&node);
                spans.push(hir::TrackedQuerySpan {
                    key_range,
                    match_range: (u32::from(clause.start()), u32::from(clause.end())),
                    match_kind: hir::SpanMatchKind::Overlap,
                });
                let has_explicit_target =
                    syntax::ast_utils::significant_tokens(&node).nth(2).is_some();
                if !has_explicit_target {
                    if let Some(scope) =
                        node.ancestors().find(|a| a.kind() == syntax::SyntaxKind::SDBL_SUBQUERY)
                    {
                        for table_ref in scope
                            .descendants()
                            .filter(|n| n.kind() == syntax::SyntaxKind::SDBL_TABLE_REF)
                        {
                            let mut name_tokens = table_ref
                                .children_with_tokens()
                                .filter_map(|el| el.into_token())
                                .filter(|tok| tok.kind().is_name_token());
                            let (match_range, match_kind) = if let Some(first) = name_tokens.next()
                            {
                                let last = name_tokens.last().unwrap_or_else(|| first.clone());
                                (
                                    (
                                        u32::from(first.text_range().start()),
                                        u32::from(last.text_range().end()),
                                    ),
                                    hir::SpanMatchKind::WholeSegment,
                                )
                            } else {
                                let tight = syntax::ast_utils::tight_text_range(&table_ref);
                                (
                                    (u32::from(tight.start()), u32::from(tight.end())),
                                    hir::SpanMatchKind::Overlap,
                                )
                            };
                            spans.push(hir::TrackedQuerySpan {
                                key_range,
                                match_range,
                                match_kind,
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }
    for range in sdbl_hir::chained_in_predicate_ranges(ast) {
        let span = (u32::from(range.start()), u32::from(range.end()));
        spans.push(hir::TrackedQuerySpan {
            key_range: span,
            match_range: span,
            match_kind: hir::SpanMatchKind::Overlap,
        });
    }
    spans
}
