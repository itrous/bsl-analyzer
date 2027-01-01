//! What FROM and JOIN of a query declare, read before any of its sources is lowered.

use rustc_hash::FxHashSet;
use stdx::case::CaseExt;
use syntax::ast::AstNode;

/// The explicit aliases a query gives its sources in FROM and JOIN, folded to lower case, and the
/// number of those sources. Nested queries declare their own and are not entered.
///
/// A join written in a `{…}` block that the parser keeps verbatim brings in a source nobody reads,
/// so it is counted and stays unregistered.
pub(super) fn declared_sources(
    from_clause: Option<syntax::ast::SdblFromClause>,
) -> (FxHashSet<String>, usize) {
    fn collect(
        ds: &syntax::ast::SdblDataSource,
        aliases: &mut FxHashSet<String>,
        count: &mut usize,
    ) {
        if let Some(name) = ds.alias().and_then(|alias| alias.name()) {
            aliases.insert(name.fold_lower());
        }
        *count += 1 + verbatim_joins(ds.syntax());
        for join in ds.join_clauses() {
            if let Some(joined) = join.data_source() {
                collect(&joined, aliases, count);
            }
        }
    }

    let mut aliases = FxHashSet::default();
    let mut count = 0;
    for ds in from_clause.iter().flat_map(|from| from.data_sources()) {
        collect(&ds, &mut aliases, &mut count);
    }
    (aliases, count)
}

/// The `{…}` blocks of a source that write a join and are kept verbatim, at any depth.
fn verbatim_joins(node: &syntax::SyntaxNode) -> usize {
    let blocks =
        node.children().filter(|child| child.kind() == syntax::SyntaxKind::SDBL_QUERY_EXTENSION);
    blocks
        .map(|block| {
            if block.children().next().is_some() {
                return verbatim_joins(&block);
            }
            let first_word = block
                .children_with_tokens()
                .filter_map(|element| element.into_token())
                .find(|token| {
                    !token.kind().is_trivia() && token.kind() != syntax::SyntaxKind::L_BRACE
                });
            let writes_join = first_word.is_some_and(|token| {
                [
                    "ЛЕВОЕ",
                    "ПРАВОЕ",
                    "ПОЛНОЕ",
                    "ВНУТРЕННЕЕ",
                    "СОЕДИНЕНИЕ",
                    "LEFT",
                    "RIGHT",
                    "FULL",
                    "INNER",
                    "JOIN",
                ]
                .iter()
                .any(|keyword| stdx::case::eq_ignore_case(token.text(), keyword))
            });
            usize::from(writes_join)
        })
        .sum()
}
