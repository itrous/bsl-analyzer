use crate::{BodyContext, Diagnostic, DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};
use lexer::sdbl::{tokenize_sdbl, SdblToken, SdblTokenKind};
use syntax::sdbl_query::LiteralTextMap;
use syntax::{SyntaxKind, SyntaxNode, TextRange, TextSize};

/// Takes the configuration rather than a [`DiagnosticsContext`]: every SDBL rule needs the
/// project's severities, tags and parameters, and none of them needs the file. That is what
/// lets the same 18 rules serve a query embedded in a module and a bare query text.
pub type SdblDispatchFn = fn(
    config: &DiagnosticsConfig,
    diag: &sdbl_hir::SdblDiagnostic,
    mapper: &SdblPositionMapper,
    query_text: &str,
    diagnostics: &mut Vec<Diagnostic>,
);

/// Whether a query text is attested as 1C's own query language, and not a foreign
/// dialect that merely opens with `SELECT` — WQL (`SELECT Caption FROM Win32_Process`),
/// T-SQL, an ADO command. Both attestations come from vocabulary only SDBL owns: a
/// keyword spelled in Cyrillic, which no foreign dialect has, and the prefix of a
/// metadata table (`Catalog.`), which only an SDBL data source names. The prefix is read
/// from the lexer's own table roots, so a metadata kind without query tables (`Report.`,
/// `Role.`) is a foreign qualifier, and a root word away from that position does not
/// attest either: `Task` or `Document` is an ordinary column name in T-SQL and WQL. A
/// foreign schema spelled like a root (`FROM Task.Users`) still attests — it reads
/// exactly as `FROM Catalog.Library` does.
///
/// Only code attests; string literals, comments and quoted identifiers hold data. The
/// SDBL lexer marks its own `"…"` and `//…`, but leaves the foreign forms — `'…'`,
/// `--…`, `/*…*/`, `[…]`, `` `…` `` — as plain tokens, so the scan skips them as `ForeignRegion`s.
///
/// A text that attests to neither is not thereby ruled out, only unproven, which is why
/// the answer costs a quick fix its place in a `fixAll` batch rather than costing the
/// finding itself.
pub fn sdbl_dialect_attested(query_text: &str) -> bool {
    let tokens = tokenize_sdbl(query_text);
    let mut region: Option<ForeignRegion> = None;
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        let next = tokens.get(index + 1);
        index += 1;
        if let Some(open) = region {
            if open.closes_at(token, next) {
                region = None;
                index += open.closer_len() - 1;
            }
            continue;
        }
        if let Some(opened) = ForeignRegion::opens_at(token, next) {
            region = Some(opened);
            index += opened.opener_len() - 1;
            continue;
        }
        if is_trivia(token.kind) || token.kind == SdblTokenKind::String {
            continue;
        }
        let is_prefix = tokens[index..]
            .iter()
            .find(|following| !is_trivia(following.kind))
            .is_some_and(|following| following.kind == SdblTokenKind::Dot);
        if is_prefix && is_query_table_root(token.kind) {
            return true;
        }
        if token.kind != SdblTokenKind::Ident
            && token.text.chars().any(|ch| matches!(ch, 'А'..='я' | 'Ё' | 'ё'))
        {
            return true;
        }
    }
    false
}

fn has_cyrillic(text: &str) -> bool {
    text.chars().any(|ch| matches!(ch, 'А'..='я' | 'Ё' | 'ё'))
}

fn is_query_table_root_word(word: &str) -> bool {
    let tokens = tokenize_sdbl(word);
    tokens.len() == 1 && is_query_table_root(tokens[0].kind)
}

fn is_non_ident_sdbl_word(word: &str) -> bool {
    let tokens = tokenize_sdbl(word);
    tokens.len() == 1 && tokens[0].kind != SdblTokenKind::Ident
}

fn foreign_region_ranges(query_text: &str) -> Vec<TextRange> {
    let tokens = tokenize_sdbl(query_text);
    let mut ranges = Vec::new();
    let mut region: Option<(ForeignRegion, usize)> = None;
    let mut offset = 0usize;
    let mut index = 0usize;
    while let Some(token) = tokens.get(index) {
        let next = tokens.get(index + 1);
        let tok_start = offset;
        let tok_len = token.text.len();
        if let Some((open, start)) = region {
            if open.closes_at(token, next) {
                let mut end = tok_start + tok_len;
                let step = open.closer_len();
                for extra in 1..step {
                    if let Some(t) = tokens.get(index + extra) {
                        end += t.text.len();
                    }
                }
                ranges
                    .push(TextRange::new(TextSize::from(start as u32), TextSize::from(end as u32)));
                region = None;
                offset = end;
                index += step;
                continue;
            }
            offset += tok_len;
            index += 1;
            continue;
        }
        if let Some(opened) = ForeignRegion::opens_at(token, next) {
            let step = opened.opener_len();
            let mut end = tok_start + tok_len;
            for extra in 1..step {
                if let Some(t) = tokens.get(index + extra) {
                    end += t.text.len();
                }
            }
            region = Some((opened, tok_start));
            offset = end;
            index += step;
            continue;
        }
        offset += tok_len;
        index += 1;
    }
    if let Some((_, start)) = region {
        ranges.push(TextRange::new(TextSize::from(start as u32), TextSize::from(offset as u32)));
    }
    ranges
}

fn token_in_foreign_region(tok: &syntax::SyntaxToken, foreign: &[TextRange]) -> bool {
    if foreign.is_empty() {
        return false;
    }
    let range = tok.text_range();
    let idx = foreign.partition_point(|r| r.end() <= range.start());
    foreign.get(idx).is_some_and(|r| r.start() < range.end())
}

fn starts_with_mdo_dot(node: &SyntaxNode, foreign: &[TextRange]) -> bool {
    let mut non_trivia = node
        .descendants_with_tokens()
        .filter_map(|el| el.into_token())
        .filter(|tok| !tok.kind().is_trivia() && !token_in_foreign_region(tok, foreign));
    let Some(first) = non_trivia.next() else { return false };
    let Some(second) = non_trivia.next() else { return false };
    second.kind() == SyntaxKind::DOT && is_query_table_root_word(first.text())
}

/// Whether a parsed SDBL syntax tree contains a genuine 1C query-language construct outside
/// foreign-SQL regions (`'...'`, `--...`, `/*...*/`, `[...]`, `` `...` ``): a Cyrillic
/// keyword/builtin/type outside column/alias positions, or a metadata table root in a
/// table/type/value/`FOR UPDATE`/`REFS` position.
///
/// Every positive witness checked here is a non-foreign token that `sdbl_dialect_attested` also
/// accepts, so two unrelated spans (e.g. a `Task.` column alias plus a `--` comment containing
/// Cyrillic `и`) can never combine to produce a false attestation.
pub(crate) fn sdbl_ast_attested(root: &SyntaxNode, query_text: &str) -> bool {
    let foreign = foreign_region_ranges(query_text);
    let is_code_tok = |tok: &syntax::SyntaxToken| {
        !tok.kind().is_trivia() && !token_in_foreign_region(tok, &foreign)
    };
    let is_cyrillic_sdbl_kw =
        |tok: &syntax::SyntaxToken| has_cyrillic(tok.text()) && is_non_ident_sdbl_word(tok.text());

    for node in root.descendants() {
        match node.kind() {
            SyntaxKind::SDBL_TABLE_REF => {
                if starts_with_mdo_dot(&node, &foreign) {
                    return true;
                }
            }
            SyntaxKind::SDBL_TYPE => {
                if starts_with_mdo_dot(&node, &foreign)
                    || node
                        .children_with_tokens()
                        .filter_map(|el| el.into_token())
                        .any(|tok| is_code_tok(&tok) && is_cyrillic_sdbl_kw(&tok))
                {
                    return true;
                }
            }
            SyntaxKind::SDBL_FOR_UPDATE => {
                let tokens: Vec<_> = node
                    .children_with_tokens()
                    .filter_map(|el| el.into_token())
                    .filter(is_code_tok)
                    .collect();
                if tokens.iter().take(2).any(is_cyrillic_sdbl_kw)
                    || tokens.windows(2).any(|pair| {
                        pair[1].kind() == SyntaxKind::DOT
                            && is_query_table_root_word(pair[0].text())
                    })
                {
                    return true;
                }
            }
            SyntaxKind::SDBL_REFS_EXPR => {
                // Valid SDBL `ССЫЛКА` / `REFS` always names a metadata table `<Mdo>.<Name>`,
                // whereas foreign SQL `SELECT Id Ссылка, Name` recovers an implicit alias into a
                // bare `SDBL_REFS_EXPR` without a table root.
                let tokens: Vec<_> = node
                    .children_with_tokens()
                    .filter_map(|el| el.into_token())
                    .filter(is_code_tok)
                    .collect();
                if tokens.windows(2).any(|pair| {
                    pair[1].kind() == SyntaxKind::DOT && is_query_table_root_word(pair[0].text())
                }) {
                    return true;
                }
            }
            SyntaxKind::SDBL_FUNCTION_CALL => {
                let first_tok =
                    node.children_with_tokens().filter_map(|el| el.into_token()).find(is_code_tok);
                if let Some(tok) = first_tok {
                    if is_cyrillic_sdbl_kw(&tok) {
                        return true;
                    }
                    if (tok.text().eq_ignore_ascii_case("VALUE")
                        || tok.text().eq_ignore_ascii_case("TYPE"))
                        && node
                            .children()
                            .next()
                            .is_some_and(|arg| starts_with_mdo_dot(&arg, &foreign))
                    {
                        return true;
                    }
                }
            }
            SyntaxKind::SDBL_ALIAS => {
                let mut non_trivia = node
                    .children_with_tokens()
                    .filter_map(|el| el.into_token())
                    .filter(is_code_tok);
                if let (Some(first), Some(_)) = (non_trivia.next(), non_trivia.next()) {
                    if stdx::case::eq_ignore_case(first.text(), "как") {
                        return true;
                    }
                }
            }
            SyntaxKind::SDBL_TOP_CLAUSE => {
                // `SELECT Первые, Name FROM ...` parses `Первые` into `SDBL_TOP_CLAUSE` with a
                // missing `DECIMAL` / `ERROR` recovery; only a real `ПЕРВЫЕ <N>` attests SDBL.
                let has_decimal = node
                    .children_with_tokens()
                    .filter_map(|el| el.into_token())
                    .any(|tok| is_code_tok(&tok) && tok.kind() == SyntaxKind::DECIMAL);
                let has_error = node.children().any(|child| {
                    matches!(child.kind(), SyntaxKind::ERROR | SyntaxKind::SDBL_ERROR)
                });
                if has_decimal
                    && !has_error
                    && node
                        .children_with_tokens()
                        .filter_map(|el| el.into_token())
                        .any(|tok| is_code_tok(&tok) && is_cyrillic_sdbl_kw(&tok))
                {
                    return true;
                }
            }
            SyntaxKind::SDBL_LIMITATIONS => {
                // `SELECT Различные, Name FROM ...` or `SELECT Разрешенные, Name FROM ...`
                // consumes the first column name as a limitation before `,`, leaving `ERROR` or
                // `COMMA` at the start of `SDBL_FIELD_LIST`; require a real leading field.
                let valid_following_fields = node.parent().is_some_and(|parent| {
                    parent.children().find(|c| c.kind() == SyntaxKind::SDBL_FIELD_LIST).is_some_and(
                        |fields| {
                            fields
                                .children_with_tokens()
                                .find(|el| !el.kind().is_trivia())
                                .is_some_and(|first| {
                                    matches!(
                                        first.kind(),
                                        SyntaxKind::SDBL_SELECTED_FIELD
                                            | SyntaxKind::SDBL_ASTERISK_FIELD
                                    )
                                })
                        },
                    )
                });
                if valid_following_fields
                    && node
                        .children_with_tokens()
                        .filter_map(|el| el.into_token())
                        .any(|tok| is_code_tok(&tok) && is_cyrillic_sdbl_kw(&tok))
                {
                    return true;
                }
            }
            SyntaxKind::SDBL_CASE_EXPR => {
                if node.children().any(|child| child.kind() == SyntaxKind::SDBL_WHEN_CLAUSE)
                    && node
                        .children_with_tokens()
                        .filter_map(|el| el.into_token())
                        .any(|tok| is_code_tok(&tok) && is_cyrillic_sdbl_kw(&tok))
                {
                    return true;
                }
            }
            SyntaxKind::SDBL_COLUMN_REF
            | SyntaxKind::SDBL_ASTERISK_FIELD
            | SyntaxKind::SDBL_PARAMETER
            | SyntaxKind::SDBL_PAREN_EXPR
            | SyntaxKind::SDBL_INLINE_TABLE_FIELDS
            | SyntaxKind::SDBL_TEMP_TABLE_NAME
            | SyntaxKind::SDBL_LITERAL
            | SyntaxKind::SDBL_MULTI_STRING
            | SyntaxKind::SDBL_MISSING_ARG
            | SyntaxKind::SDBL_ERROR
            | SyntaxKind::ERROR => {}
            _ => {
                if node
                    .children_with_tokens()
                    .filter_map(|el| el.into_token())
                    .any(|tok| is_code_tok(&tok) && is_cyrillic_sdbl_kw(&tok))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// A stretch of foreign syntax whose words are data: SDBL has no such form, so its lexer
/// emits the delimiters as operators or `Error` tokens and the content as plain tokens.
#[derive(Clone, Copy)]
enum ForeignRegion {
    Quoted(&'static str),
    LineComment,
    BlockComment,
}

impl ForeignRegion {
    fn opens_at(token: &SdblToken, next: Option<&SdblToken>) -> Option<Self> {
        let next_kind = next.map(|next| next.kind);
        match (token.kind, token.text.as_str(), next_kind) {
            (SdblTokenKind::Error, "'", _) => Some(Self::Quoted("'")),
            (SdblTokenKind::Error, "[", _) => Some(Self::Quoted("]")),
            (SdblTokenKind::Error, "`", _) => Some(Self::Quoted("`")),
            (SdblTokenKind::Minus, _, Some(SdblTokenKind::Minus)) => Some(Self::LineComment),
            (SdblTokenKind::Slash, _, Some(SdblTokenKind::Star)) => Some(Self::BlockComment),
            _ => None,
        }
    }

    fn closes_at(self, token: &SdblToken, next: Option<&SdblToken>) -> bool {
        match self {
            Self::Quoted(closer) => token.kind == SdblTokenKind::Error && token.text == closer,
            Self::LineComment => token.kind == SdblTokenKind::Newline,
            Self::BlockComment => {
                token.kind == SdblTokenKind::Star
                    && next.is_some_and(|next| next.kind == SdblTokenKind::Slash)
            }
        }
    }

    fn opener_len(self) -> usize {
        match self {
            Self::Quoted(_) => 1,
            Self::LineComment | Self::BlockComment => 2,
        }
    }

    fn closer_len(self) -> usize {
        match self {
            Self::Quoted(_) | Self::LineComment => 1,
            Self::BlockComment => 2,
        }
    }
}

fn is_trivia(kind: SdblTokenKind) -> bool {
    matches!(kind, SdblTokenKind::Whitespace | SdblTokenKind::Newline | SdblTokenKind::Comment)
}

fn is_query_table_root(kind: SdblTokenKind) -> bool {
    use SdblTokenKind as S;
    matches!(
        kind,
        S::MdoCatalog
            | S::MdoDocument
            | S::MdoEnum
            | S::MdoChartOfCharacteristicTypes
            | S::MdoChartOfAccounts
            | S::MdoChartOfCalculationTypes
            | S::MdoInformationRegister
            | S::MdoAccumulationRegister
            | S::MdoAccountingRegister
            | S::MdoCalculationRegister
            | S::MdoBusinessProcess
            | S::MdoTask
            | S::MdoExternalDataSource
            | S::MdoConstant
            | S::MdoConstants
            | S::MdoSequence
            | S::MdoDocumentJournal
            | S::MdoExchangePlan
            | S::MdoFilterCriterion
    )
}

pub fn dispatch_simple(
    config: &DiagnosticsConfig,
    code: DiagnosticCode,
    message: &str,
    range: TextRange,
    mapper: &SdblPositionMapper,
    query_text: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    diagnostics.push(Diagnostic {
        code,
        message: message.to_string(),
        severity: config.severity(code),
        range: mapper.map_range(range, query_text),
        tags: config.tags(code),
        fixes: vec![],
    });
}

/// Join query packages to source positions by identity: a query without an AST has no package.
pub(crate) fn sdbl_query_entries<'a>(
    packages: &'a [(hir::SdblExprId, std::sync::Arc<sdbl_hir::SdblPackage>)],
    queries: &'a [(hir::SdblExprId, syntax::SdblQueryInfo)],
) -> impl Iterator<Item = (hir::SdblExprId, &'a sdbl_hir::SdblPackage, &'a syntax::SdblQueryInfo)> {
    let queries_by_id: rustc_hash::FxHashMap<_, _> =
        queries.iter().map(|(id, query)| (*id, query)).collect();
    packages.iter().filter_map(move |(id, package)| {
        queries_by_id.get(id).map(|query| (*id, package.as_ref(), *query))
    })
}

/// Whether the finding is decided by names that the text spells, so it stops being a fact once
/// the module rewrites the text: a field, a table, a value, a column count, a function.
/// Style and formatting findings read the text as written and stay.
pub(crate) fn verdict_depends_on_names(diag: &sdbl_hir::SdblDiagnostic) -> bool {
    use sdbl_hir::SdblDiagnostic as D;
    matches!(
        diag,
        D::QueryToMissingMetadata { .. }
            | D::UnknownField { .. }
            | D::UnknownSource { .. }
            | D::UnknownPredefinedValue { .. }
            | D::UnknownFunction { .. }
            | D::UnionFieldCountMismatch { .. }
            | D::AmbiguousColumnRef { .. }
            | D::AmbiguousQualifiedHead { .. }
            | D::DuplicateAlias { .. }
            | D::UnavailableAlias { .. }
            | D::UnlimitedStringUsage { .. }
            | D::TypeMismatch { .. }
            | D::InvalidArgumentCount { .. }
            | D::InvalidVirtualTableParameters { .. }
            | D::VirtualTableCallWithoutParameters { .. }
            | D::CalculationRegisterVirtualTableWithoutRecorder { .. }
            | D::QueryNestedFieldsByDot { .. }
            | D::RegisterRecorderFieldInQuery { .. }
            | D::QueryOrderByDocumentDate { .. }
            | D::QueryConditionWithoutIndex { .. }
            | D::ParameterSourceForbiddenClause { .. }
            | D::RegisterTotalsFromMainTable { .. }
            | D::TempTableWithoutIndex { .. }
            | D::ComplexSubqueryInVirtualTableParameters { .. }
    )
}

/// Whether `diag` cannot be trusted because `query_info` is a dynamic concatenation fragment:
/// - `UnionFieldCountMismatch` needs the complete select lists of every union part;
/// - `ForUpdateUnderManagedLocks`: the rest of the text may still rewrite or drop the clause;
/// - `UnknownSource` needs every source, and the missing piece may join one more;
/// - `QueryToMissingMetadata` and `UnknownPredefinedValue` whose span reaches the very end of the
///   fragment may be a name cut mid-identifier by `+ Suffix`, whereas a complete name earlier in
///   the fragment stays reported.
pub(crate) fn suppressed_by_incomplete_fragment(
    diag: &sdbl_hir::SdblDiagnostic,
    query_info: &syntax::SdblQueryInfo,
) -> bool {
    if !query_info.incomplete {
        return false;
    }
    match diag {
        sdbl_hir::SdblDiagnostic::UnionFieldCountMismatch { .. }
        | sdbl_hir::SdblDiagnostic::ForUpdateUnderManagedLocks { .. }
        | sdbl_hir::SdblDiagnostic::TempTableWithoutIndex { .. }
        | sdbl_hir::SdblDiagnostic::RegisterTotalsFromMainTable { .. }
        | sdbl_hir::SdblDiagnostic::UnknownSource { .. } => true,
        sdbl_hir::SdblDiagnostic::QueryToMissingMetadata { range, .. }
        | sdbl_hir::SdblDiagnostic::UnknownField { range, .. }
        | sdbl_hir::SdblDiagnostic::UnknownPredefinedValue { range, .. } => {
            usize::from(range.end()) >= query_info.query_text.len()
        }
        sdbl_hir::SdblDiagnostic::AliasWithoutAsKeyword { field_name, range, .. } => {
            match field_name {
                None => {
                    // A field without an alias standing at the very end of an incomplete fragment
                    // may receive its `КАК` alias (or expression tail) from the following
                    // concatenated operand.
                    lexer::sdbl::skip_sdbl_trivia(
                        query_info.query_text.get(usize::from(range.end())..).unwrap_or(""),
                    )
                    .is_empty()
                }
                Some(alias) => {
                    // Only suppress at an open right seam when the apparent implicit alias could
                    // be a prefix of `КАК` or `AS` split across `+` (e.g. `Т.Ссылка КА` + `К`).
                    query_info.right_boundary_open
                        && usize::from(range.end()) >= query_info.query_text.len()
                        && is_as_keyword_prefix(alias)
                }
            }
        }
        _ => false,
    }
}

fn is_as_keyword_prefix(alias: &str) -> bool {
    matches!(stdx::case::fold_lower_per_char(alias).as_str(), "к" | "ка" | "a")
}

/// Per-file lazy cache shared across SDBL packages of one module: memoizes
/// `query_literal_flow_facts` once per enclosing body (`None` means the CFG solver stopped early
/// due to budget/convergence limits).
#[derive(Default)]
pub(crate) struct SdblFileCache {
    flow_facts: rustc_hash::FxHashMap<
        hir::DefWithBodyId,
        Option<std::sync::Arc<rustc_hash::FxHashMap<hir::ExprId, hir::QueryLiteralFlowFacts>>>,
    >,
}

impl SdblFileCache {
    /// Returns `Some(facts)` when the owner's CFG flow analysis converged, or `None` when the
    /// solver hit its work/iteration budget and could not prove whether the template escaped.
    fn flow_fact(
        &mut self,
        ctx: &DiagnosticsContext,
        sdbl_id: hir::SdblExprId,
    ) -> Option<hir::QueryLiteralFlowFacts> {
        let per_owner = self
            .flow_facts
            .entry(sdbl_id.owner)
            .or_insert_with(|| ctx.query_literal_flow_facts(sdbl_id.owner));
        per_owner.as_ref().map(|map| map.get(&sdbl_id.expr_id).cloned().unwrap_or_default())
    }
}

/// Per-query lazy cache shared across diagnostics of one SDBL package so dialect attestation
/// and CFG flow facts run at most once per query literal.
#[derive(Default)]
pub(crate) struct SdblQueryCache {
    dialect_attested: Option<bool>,
    flow_fact: Option<Option<hir::QueryLiteralFlowFacts>>,
    union_placeholders: rustc_hash::FxHashMap<(usize, usize), bool>,
}

impl SdblQueryCache {
    pub(crate) fn is_rewritten(
        &mut self,
        ctx: &DiagnosticsContext,
        sdbl_id: hir::SdblExprId,
        file_cache: &mut SdblFileCache,
    ) -> bool {
        self.flow_fact(ctx, sdbl_id, file_cache).is_some_and(|flow| flow.rewritten_anywhere)
    }

    fn has_union_placeholder(
        &mut self,
        ctx: &DiagnosticsContext,
        sdbl_id: hir::SdblExprId,
        parameters: &[sdbl_hir::Name],
    ) -> bool {
        let key = (parameters.as_ptr() as usize, parameters.len());
        *self.union_placeholders.entry(key).or_insert_with(|| {
            crate::handlers::union_field_count_mismatch::has_a_placeholder(
                &ctx.module_bodies(),
                sdbl_id,
                parameters,
            )
        })
    }

    fn flow_fact(
        &mut self,
        ctx: &DiagnosticsContext,
        sdbl_id: hir::SdblExprId,
        file_cache: &mut SdblFileCache,
    ) -> Option<&hir::QueryLiteralFlowFacts> {
        self.flow_fact.get_or_insert_with(|| file_cache.flow_fact(ctx, sdbl_id)).as_ref()
    }

    fn is_dialect_attested(&mut self, query_info: &syntax::SdblQueryInfo) -> bool {
        *self.dialect_attested.get_or_insert_with(|| {
            sdbl_dialect_attested(&query_info.query_text)
                && query_info
                    .syntax_node()
                    .is_some_and(|ast| sdbl_ast_attested(&ast, &query_info.query_text))
        })
    }
}

/// Rule-specific suppression backed by `hir::QueryLiteralFlowFacts` and template checks:
/// - `IncorrectUseLikeInQuery` (`Computed`), `ChainedInPredicateInQuery` and
///   `QueryForUpdateUnderManagedLocks`: require the embedded
///   literal to be attested as SDBL and neither incomplete nor rewritten on the diagnostic span
///   before execution/escape;
/// - `QueryToMissingMetadata`: suppresses when a whole segment of the table path is substituted
///   by `СтрЗаменить`/`СтрШаблон` with no unmodified copy escaping;
/// - `UnknownFieldInQuery` (`UnknownSource`): suppresses when the literal is modified before
///   reaching a query, return value, or call with no unmodified copy executing or escaping;
/// - `UnionFieldCountMismatch`: suppresses when an unaliased parameter has a placeholder
///   replacement pattern in the same method.
pub(crate) fn suppressed_for_rule(
    code: DiagnosticCode,
    diag: &sdbl_hir::SdblDiagnostic,
    sdbl_id: hir::SdblExprId,
    query_info: &syntax::SdblQueryInfo,
    ctx: &DiagnosticsContext,
    cache: &mut SdblQueryCache,
    file_cache: &mut SdblFileCache,
) -> bool {
    match (code, diag) {
        (
            DiagnosticCode::QueryParameterSourceForbiddenClause,
            sdbl_hir::SdblDiagnostic::ParameterSourceForbiddenClause {
                source_ranges, range, ..
            },
        ) => crate::handlers::query_to_missing_metadata::is_substituted_in_template(
            &ctx.parse().syntax_node(),
            query_info.bsl_literal_range,
            |search, replacement| {
                crate::handlers::query_parameter_source_forbidden_clause::substitution_targets_source_or_clause(
                    &query_info.query_text,
                    source_ranges,
                    *range,
                    search,
                    replacement,
                )
            },
        ),
        (
            DiagnosticCode::IncorrectUseLikeInQuery,
            sdbl_hir::SdblDiagnostic::LikeUsage { range, kind: sdbl_hir::LikeUsageKind::Computed },
        )
        | (
            DiagnosticCode::ChainedInPredicateInQuery,
            sdbl_hir::SdblDiagnostic::ChainedInPredicate { range },
        )
        | (
            DiagnosticCode::QueryForUpdateUnderManagedLocks,
            sdbl_hir::SdblDiagnostic::ForUpdateUnderManagedLocks { range },
        ) => {
            if query_info.incomplete {
                return true;
            }
            let Some(flow) = cache.flow_fact(ctx, sdbl_id, file_cache) else {
                return true;
            };
            let attested_query_object =
                flow.is_range_attested(u32::from(range.start()), u32::from(range.end()));
            let rewritten =
                flow.is_range_rewritten(u32::from(range.start()), u32::from(range.end()));
            let attested = cache.is_dialect_attested(query_info) || attested_query_object;
            !attested || rewritten
        }
        (
            DiagnosticCode::QueryToMissingMetadata,
            sdbl_hir::SdblDiagnostic::QueryToMissingMetadata { range, .. },
        ) => cache.flow_fact(ctx, sdbl_id, file_cache).is_some_and(|flow| {
            flow.is_range_rewritten(u32::from(range.start()), u32::from(range.end()))
        }),
        (DiagnosticCode::UnknownFieldInQuery, sdbl_hir::SdblDiagnostic::UnknownSource { .. }) => {
            cache.flow_fact(ctx, sdbl_id, file_cache).is_some_and(|flow| flow.modified_before_use)
        }
        (
            DiagnosticCode::UnionFieldCountMismatch,
            sdbl_hir::SdblDiagnostic::UnionFieldCountMismatch { parameters, .. },
        ) => !parameters.is_empty() && cache.has_union_placeholder(ctx, sdbl_id, parameters),
        _ => false,
    }
}

/// Returns `true` when any candidate flow-gated SDBL diagnostic (`Computed` `LIKE`,
/// `ChainedInPredicateInQuery` or `QueryForUpdateUnderManagedLocks`, whose mapped BSL range
/// matches `include_range`, when provided)
/// had its `query_literal_flow_facts` analysis stop (`None`) due to the solver's budget/iteration
/// limit.
pub(crate) fn query_text_flow_incomplete(
    ctx: &DiagnosticsContext,
    mut include_range: Option<&mut dyn FnMut(syntax::TextRange) -> bool>,
) -> bool {
    if !ctx.config.any_enabled(&crate::result::QUERY_TEXT_FLOW_CONSUMERS) {
        return false;
    }
    let check_like = !ctx.is_disabled_with_metadata(DiagnosticCode::IncorrectUseLikeInQuery);
    let check_chained_in =
        !ctx.is_disabled_with_metadata(DiagnosticCode::ChainedInPredicateInQuery);
    let check_for_update =
        !ctx.is_disabled_with_metadata(DiagnosticCode::QueryForUpdateUnderManagedLocks);
    let sdbl_hirs = ctx.sdbl_hir_in_file();
    let sdbl_queries = ctx.all_sdbl_in_file();
    let mut bsl_source: Option<std::sync::Arc<String>> = None;
    let mut line_starts: Option<Vec<usize>> = None;
    let mut file_cache = SdblFileCache::default();
    for (sdbl_id, sdbl_package, query_info) in sdbl_query_entries(&sdbl_hirs, &sdbl_queries) {
        if query_info.incomplete {
            continue;
        }
        let gated_ranges: Vec<syntax::TextRange> = sdbl_package
            .all_diagnostics()
            .filter_map(|diag| match diag {
                sdbl_hir::SdblDiagnostic::LikeUsage {
                    range,
                    kind: sdbl_hir::LikeUsageKind::Computed,
                } if check_like => Some(*range),
                sdbl_hir::SdblDiagnostic::ChainedInPredicate { range } if check_chained_in => {
                    Some(*range)
                }
                sdbl_hir::SdblDiagnostic::ForUpdateUnderManagedLocks { range }
                    if check_for_update =>
                {
                    Some(*range)
                }
                _ => None,
            })
            .collect();
        if gated_ranges.is_empty() {
            continue;
        }
        let has_included_gated = match include_range.as_deref_mut() {
            None => true,
            Some(filter) => {
                let src = bsl_source.get_or_insert_with(|| ctx.file_text());
                let starts = line_starts.get_or_insert_with(|| build_line_index_shared(src));
                let mapper = SdblPositionMapper::from_query_info(query_info, src, starts);
                gated_ranges
                    .into_iter()
                    .any(|range| filter(mapper.map_range(range, &query_info.query_text)))
            }
        };
        if has_included_gated && file_cache.flow_fact(ctx, sdbl_id).is_none() {
            return true;
        }
    }
    false
}

pub fn collect_sdbl_via_dispatch(
    ctx: &DiagnosticsContext,
    code: DiagnosticCode,
    dispatch_fn: SdblDispatchFn,
) -> Vec<Diagnostic> {
    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let sdbl_hirs = ctx.sdbl_hir_in_file();
    let bsl_source = ctx.file_text();
    let sdbl_queries = ctx.all_sdbl_in_file();
    let line_starts = build_line_index_shared(&bsl_source);

    let mut diagnostics = Vec::new();
    let mut file_cache = SdblFileCache::default();

    for (sdbl_id, sdbl_package, query_info) in sdbl_query_entries(&sdbl_hirs, &sdbl_queries) {
        let mapper = SdblPositionMapper::from_query_info(query_info, &bsl_source, &line_starts);
        let mut cache = SdblQueryCache::default();

        for hir_diag in sdbl_package.all_diagnostics() {
            if suppressed_by_incomplete_fragment(hir_diag, query_info) {
                continue;
            }
            if verdict_depends_on_names(hir_diag)
                && cache.is_rewritten(ctx, sdbl_id, &mut file_cache)
            {
                continue;
            }
            if suppressed_for_rule(
                code,
                hir_diag,
                sdbl_id,
                query_info,
                ctx,
                &mut cache,
                &mut file_cache,
            ) {
                continue;
            }
            dispatch_fn(ctx.config, hir_diag, &mapper, &query_info.query_text, &mut diagnostics);
        }
    }

    diagnostics
}

/// Where a query's own coordinates have to land.
///
/// Two modes, because there are two kinds of query and only one of them sits inside
/// something else. `Standalone` is not `Embedded` with zeroed offsets: the embedded
/// projection adds one for the opening quote and re-anchors every continuation line on its
/// `|`, so feeding it the query text as its own source would still shift every range.
#[derive(Debug, Clone)]
pub enum SdblPositionMapper<'a> {
    /// The query is a BSL string literal in a module; ranges project into the module's text.
    Embedded(EmbeddedMapper<'a>),
    /// The query IS the document; its ranges are already the answer.
    Standalone,
}

#[derive(Debug, Clone)]
pub struct EmbeddedMapper<'a> {
    bsl_source: &'a str,

    bsl_literal_line: u32,
    bsl_literal_col: u32,

    line_starts: std::borrow::Cow<'a, [usize]>,

    quote_corrections: Vec<(usize, usize)>,

    /// Where the literal starts and how its query lies in it, for a literal
    /// torn by extension markers. Line arithmetic cannot place such a query:
    /// its lines are not the literal's lines of the same number.
    torn_literal: Option<(TextSize, LiteralTextMap)>,
}

impl<'a> SdblPositionMapper<'a> {
    pub fn new_from_range(
        bsl_literal_range: TextRange,
        bsl_source: &'a str,
        quote_corrections: Vec<(usize, usize)>,
    ) -> Self {
        let (bsl_literal_line, bsl_literal_col) =
            byte_offset_to_line_col(bsl_source, u32::from(bsl_literal_range.start()));

        let line_starts = std::borrow::Cow::Owned(build_line_index(bsl_source));

        Self::Embedded(EmbeddedMapper {
            bsl_source,
            bsl_literal_line,
            bsl_literal_col,
            line_starts,
            quote_corrections,
            torn_literal: None,
        })
    }

    pub fn new_from_range_with_line_index(
        bsl_literal_range: TextRange,
        bsl_source: &'a str,
        line_starts: &'a [usize],
        quote_corrections: Vec<(usize, usize)>,
    ) -> Self {
        let (bsl_literal_line, bsl_literal_col) = byte_offset_to_line_col_fast(
            bsl_source,
            line_starts,
            u32::from(bsl_literal_range.start()),
        );

        let line_starts = std::borrow::Cow::Borrowed(line_starts);

        Self::Embedded(EmbeddedMapper {
            bsl_source,
            bsl_literal_line,
            bsl_literal_col,
            line_starts,
            quote_corrections,
            torn_literal: None,
        })
    }

    pub fn from_query_info(
        query_info: &syntax::SdblQueryInfo,
        bsl_source: &'a str,
        line_starts: &'a [usize],
    ) -> Self {
        Self::new_from_range_with_line_index(
            query_info.bsl_literal_range,
            bsl_source,
            line_starts,
            query_info.quote_corrections.clone(),
        )
        .with_literal_map(query_info.bsl_literal_range.start(), query_info.literal_map.as_ref())
    }

    /// The same as [`Self::from_query_info`] for a caller without a line index
    /// of the file.
    pub fn from_query_info_without_line_index(
        query_info: &syntax::SdblQueryInfo,
        bsl_source: &'a str,
    ) -> Self {
        Self::new_from_range(
            query_info.bsl_literal_range,
            bsl_source,
            query_info.quote_corrections.clone(),
        )
        .with_literal_map(query_info.bsl_literal_range.start(), query_info.literal_map.as_ref())
    }

    pub fn from_body_query(
        literal_range: TextRange,
        query: &syntax::SdblQuery,
        body_source: &'a str,
        line_starts: &'a [usize],
    ) -> Self {
        Self::new_from_range_with_line_index(
            literal_range,
            body_source,
            line_starts,
            query.quote_corrections.clone(),
        )
        .with_literal_map(literal_range.start(), query.literal_map.as_ref())
    }

    fn with_literal_map(mut self, start: TextSize, literal_map: Option<&LiteralTextMap>) -> Self {
        if let (Self::Embedded(this), Some(map)) = (&mut self, literal_map) {
            this.torn_literal = Some((start, map.clone()));
        }
        self
    }

    pub fn map_range(&self, sdbl_range: TextRange, sdbl_text: &str) -> TextRange {
        let Self::Embedded(this) = self else { return sdbl_range };

        if let Some((literal_start, map)) = &this.torn_literal {
            return map.map_range_to_literal(sdbl_range) + *literal_start;
        }

        let sdbl_line_starts = build_line_index(sdbl_text);

        let (sdbl_start_line, sdbl_start_col) = byte_offset_to_line_col_fast(
            sdbl_text,
            &sdbl_line_starts,
            u32::from(sdbl_range.start()),
        );
        let (sdbl_end_line, sdbl_end_col) =
            byte_offset_to_line_col_fast(sdbl_text, &sdbl_line_starts, u32::from(sdbl_range.end()));

        let sdbl_start = u32::from(sdbl_range.start()) as usize;
        let sdbl_end = u32::from(sdbl_range.end()) as usize;

        let start_correction: usize = this
            .quote_corrections
            .iter()
            .filter(|(pos, _)| {
                let (line, _col) =
                    byte_offset_to_line_col_fast(sdbl_text, &sdbl_line_starts, *pos as u32);
                line == sdbl_start_line && *pos < sdbl_start
            })
            .map(|(_, chars)| chars)
            .sum();

        let end_correction: usize = this
            .quote_corrections
            .iter()
            .filter(|(pos, _)| {
                let (line, _col) =
                    byte_offset_to_line_col_fast(sdbl_text, &sdbl_line_starts, *pos as u32);
                line == sdbl_end_line && *pos < sdbl_end
            })
            .map(|(_, chars)| chars)
            .sum();

        let bsl_literal_line = this.bsl_literal_line;
        let bsl_literal_col = this.bsl_literal_col;

        let bsl_start_line = bsl_literal_line + sdbl_start_line;
        let bsl_start_col = if sdbl_start_line == 0 {
            bsl_literal_col + sdbl_start_col + 1 + (start_correction as u32)
        } else {
            let bsl_line_text =
                get_line_text(this.bsl_source, &this.line_starts, bsl_start_line as usize);
            if let Some(pipe_pos) = bsl_line_text.find('|') {
                (pipe_pos as u32) + 1 + sdbl_start_col + (start_correction as u32)
            } else {
                sdbl_start_col + (start_correction as u32)
            }
        };

        let bsl_end_line = bsl_literal_line + sdbl_end_line;
        let bsl_end_col = if sdbl_end_line == 0 {
            bsl_literal_col + sdbl_end_col + 1 + (end_correction as u32)
        } else {
            let bsl_line_text =
                get_line_text(this.bsl_source, &this.line_starts, bsl_end_line as usize);
            if let Some(pipe_pos) = bsl_line_text.find('|') {
                (pipe_pos as u32) + 1 + sdbl_end_col + (end_correction as u32)
            } else {
                sdbl_end_col + (end_correction as u32)
            }
        };

        let bsl_start_offset = line_col_to_byte_offset_fast(
            this.bsl_source,
            &this.line_starts,
            bsl_start_line,
            bsl_start_col,
        );
        let bsl_end_offset = line_col_to_byte_offset_fast(
            this.bsl_source,
            &this.line_starts,
            bsl_end_line,
            bsl_end_col,
        );

        TextRange::new(bsl_start_offset.into(), bsl_end_offset.into())
    }
}

pub fn byte_offset_to_line_col(text: &str, offset: u32) -> (u32, u32) {
    let mut line = 0;
    let mut col = 0;

    for (idx, ch) in text.char_indices() {
        if idx as u32 >= offset {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 0;
        } else {
            col += 1;
        }
    }

    (line, col)
}

fn byte_offset_to_line_col_fast(text: &str, line_starts: &[usize], offset: u32) -> (u32, u32) {
    let offset = offset as usize;

    let offset = offset.min(text.len());

    let line = match line_starts.binary_search(&offset) {
        Ok(exact) => exact,
        Err(insert_pos) => insert_pos.saturating_sub(1),
    };

    let line_start = line_starts[line];
    let col = if offset > line_start {
        let mut char_count = 0;
        for (byte_idx, _) in text[line_start..].char_indices() {
            if line_start + byte_idx >= offset {
                break;
            }
            char_count += 1;
        }
        char_count
    } else {
        0
    };

    (line as u32, col as u32)
}

pub fn build_line_index_shared(text: &str) -> Vec<usize> {
    build_line_index(text)
}

fn build_line_index(text: &str) -> Vec<usize> {
    let mut line_starts = vec![0];

    for (idx, ch) in text.char_indices() {
        if ch == '\n' {
            line_starts.push(idx + 1);
        }
    }

    line_starts
}

fn get_line_text<'a>(text: &'a str, line_starts: &[usize], line: usize) -> &'a str {
    if line >= line_starts.len() {
        return "";
    }

    let start = line_starts[line];
    let end = line_starts.get(line + 1).copied().unwrap_or(text.len());

    let line_text = &text[start..end];
    line_text.strip_suffix('\n').unwrap_or(line_text)
}

fn line_col_to_byte_offset_fast(
    text: &str,
    line_starts: &[usize],
    target_line: u32,
    target_col: u32,
) -> u32 {
    let line = target_line as usize;
    if line >= line_starts.len() {
        return line_starts.last().copied().unwrap_or(0) as u32;
    }

    let line_start = line_starts[line];

    if target_col == 0 {
        return line_start as u32;
    }

    let next_line_start = line_starts.get(line + 1).copied().unwrap_or(text.len());
    let line_text = &text[line_start..next_line_start];

    for (char_count, (byte_idx, _ch)) in line_text.char_indices().enumerate() {
        if char_count as u32 == target_col {
            return (line_start + byte_idx) as u32;
        }
    }

    next_line_start as u32
}

pub fn extract_string_content(node: &SyntaxNode) -> Option<String> {
    syntax::sdbl_query::extract_string_literal(node)
}

/// Visits every query literal executed as the whole text of a `Запрос` in this body.
pub(crate) fn for_each_body_executed_query(
    ctx: &BodyContext,
    mut f: impl FnMut(&hir::ExecutedQueryText, &sdbl_hir::SdblPackage, &SdblPositionMapper<'_>, &str),
) {
    let body = ctx.body();
    if body.sdbl_exprs().next().is_none() {
        return;
    }
    let Some(sdbl_hirs) = ctx.method_sdbl_hir().filter(|h| !h.is_empty()) else { return };
    let Some(texts) = ctx.executed_query_texts().filter(|t| !t.is_empty()) else { return };
    let body_source = ctx.root().text().to_string();
    let line_starts = build_line_index_shared(&body_source);
    for (expr_id, package) in sdbl_hirs.iter() {
        let Some(text) = texts.iter().find(|t| t.literal == *expr_id) else { continue };
        let Some((_, range, query)) = body.sdbl_exprs().find(|(id, _, _)| id == expr_id) else {
            continue;
        };
        let mapper =
            SdblPositionMapper::from_body_query(range.in_root(), query, &body_source, &line_starts);
        f(text, package, &mapper, &query.query_text);
    }
}

#[cfg(test)]
mod dialect_tests {
    use super::{sdbl_dialect_attested, sdbl_query_entries};

    #[test]
    fn query_packages_keep_their_positions_when_a_query_has_no_ast() {
        let parse = parser::parse_sdbl_with_shared_cache("ВЫБРАТЬ 1");
        let package = std::sync::Arc::new(sdbl_hir::lower_sdbl_to_hir_with_resolver(&parse, None));
        let id =
            |value: u32| hir::SdblExprId::from_module_code(hir::ExprId::from_raw(value.into()));
        let info = |start: u32, text: &str, ast| {
            syntax::SdblQueryInfo::new(
                syntax::TextRange::new(start.into(), (start + 10).into()),
                text.to_owned(),
                ast,
                vec![],
                vec![],
            )
        };
        let queries = vec![
            (id(0), info(0u32, "unusable", None)),
            (id(1), info(20u32, "first", Some(parse.clone()))),
            (id(2), info(100u32, "second", Some(parse))),
        ];
        let packages = vec![(id(2), package.clone()), (id(1), package)];
        let positions: Vec<_> = sdbl_query_entries(&packages, &queries)
            .map(|(_, _, query)| {
                (query.query_text.as_str(), u32::from(query.bsl_literal_range.start()))
            })
            .collect();
        assert_eq!(positions, [("second", 100), ("first", 20)]);
    }

    #[test]
    fn a_cyrillic_keyword_attests() {
        assert!(sdbl_dialect_attested("ВЫБРАТЬ Оклад ИЗ Кадры"));
    }

    #[test]
    fn a_metadata_prefix_attests() {
        assert!(sdbl_dialect_attested("SELECT Shelf FROM Catalog.Library"));
    }

    #[test]
    fn a_wql_text_attests_to_nothing() {
        assert!(!sdbl_dialect_attested("SELECT Caption, ProcessId FROM Win32_Process"));
    }

    // Cyrillic inside a string literal is data, not language.
    #[test]
    fn cyrillic_in_a_literal_does_not_attest() {
        assert!(!sdbl_dialect_attested(
            "SELECT Caption FROM Win32_Process WHERE Caption = \"Блокнот\""
        ));
    }

    // A metadata-type word attests only as a prefix: `Report` and `Role` are ordinary
    // table and column names in T-SQL and WQL.
    #[test]
    fn a_metadata_type_word_outside_prefix_position_does_not_attest() {
        assert!(!sdbl_dialect_attested("SELECT Report, Body FROM Reports"));
        assert!(!sdbl_dialect_attested("SELECT Caption, Role FROM Win32_Process"));
        assert!(!sdbl_dialect_attested("SELECT Caption FROM enum"));
    }

    // Reports, roles and common modules are metadata kinds without query tables: a
    // `Report.` qualifier can only be a foreign table name.
    #[test]
    fn a_metadata_kind_without_query_tables_does_not_attest() {
        assert!(!sdbl_dialect_attested("SELECT Report.Name FROM Report"));
        assert!(!sdbl_dialect_attested("SELECT Role.Name FROM Role"));
        assert!(!sdbl_dialect_attested("SELECT Name FROM CommonModule.Items"));
    }

    #[test]
    fn a_query_table_root_attests_in_either_language() {
        assert!(sdbl_dialect_attested("SELECT Amount FROM AccumulationRegister.Stock"));
        assert!(sdbl_dialect_attested("SELECT Amount FROM Document.Invoice"));
    }

    #[test]
    fn a_metadata_prefix_attests_across_whitespace() {
        assert!(sdbl_dialect_attested("SELECT Shelf FROM Catalog\n\t.Library"));
    }

    // WQL and T-SQL quote strings with apostrophes; what sits between them is data.
    #[test]
    fn a_single_quoted_literal_does_not_attest() {
        assert!(!sdbl_dialect_attested(
            "SELECT Caption FROM Win32_Process WHERE Caption = 'Task.Run'"
        ));
        assert!(!sdbl_dialect_attested("SELECT Caption FROM Win32_Process WHERE Name = 'Строка'"));
        assert!(!sdbl_dialect_attested("SELECT Caption FROM Win32_Process WHERE Caption = 'из'"));
    }

    // The SDBL lexer knows only `//` comments; foreign comments and quoted identifiers
    // would otherwise reach the check as code.
    #[test]
    fn a_foreign_comment_or_quoted_identifier_does_not_attest() {
        assert!(!sdbl_dialect_attested("SELECT Caption FROM Win32_Process -- выгрузка из базы"));
        assert!(!sdbl_dialect_attested("SELECT Caption /* выбрать из Catalog.Library */ FROM T"));
        assert!(!sdbl_dialect_attested("SELECT [Имя из базы] FROM Users"));
        assert!(!sdbl_dialect_attested("SELECT `Имя из базы` FROM Users"));
    }

    #[test]
    fn code_after_a_foreign_comment_still_attests() {
        assert!(sdbl_dialect_attested("-- don't\nSELECT Shelf FROM Catalog.Library"));
        assert!(sdbl_dialect_attested("SELECT /* note */ Shelf ИЗ Кадры"));
        assert!(sdbl_dialect_attested("SELECT [Shelf] FROM Catalog.Library"));
        assert!(sdbl_dialect_attested("SELECT Сумма - -1 КАК Остаток"));
    }

    #[test]
    fn ast_attestation_rejects_foreign_sql_aliases_and_cyrillic_columns() {
        let ast_attested = |sql: &str| {
            let parse = parser::parse_sdbl_with_shared_cache(sql);
            sdbl_dialect_attested(sql) && super::sdbl_ast_attested(&parse.syntax_node(), sql)
        };
        assert!(!ast_attested(
            "SELECT Task.Name FROM Tasks AS Task WHERE Task.Name LIKE UPPER(Task.Pattern)"
        ));
        assert!(!ast_attested(
            "SELECT Задача.Name FROM Tasks AS Задача WHERE Задача.Name LIKE UPPER(Задача.Pattern)"
        ));
        assert!(!ast_attested(
            "SELECT Задача.* FROM Tasks AS Задача WHERE Задача.Name LIKE UPPER(Задача.Pattern)"
        ));
        assert!(!ast_attested(
            "SELECT Name FROM Employees WHERE Истина = 1 AND Name LIKE UPPER(Pattern)"
        ));
        assert!(!ast_attested("SELECT A, Task.Name FROM Tasks AS Task"));
        assert!(!ast_attested(
            "SELECT E.Дата FROM Employees AS E WHERE E.Name LIKE UPPER(E.Pattern)"
        ));
        assert!(!ast_attested(
            "SELECT Начало, Конец, Общие, Иерархия, Все, Первые, Выбор FROM Events"
        ));
        assert!(!ast_attested(
            "SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern) AND Есть = 1"
        ));
        assert!(!ast_attested(
            "SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern) ORDER BY Общие"
        ));
        assert!(!ast_attested("SELECT E.Id AS Конец, E.Id AS Дата FROM Employees AS E"));
        assert!(!ast_attested(
            "SELECT Id Ссылка, Name FROM Employees WHERE Name LIKE UPPER(Pattern)"
        ));
        for sql in [
            "SELECT Первые, Name FROM Employees WHERE Name LIKE UPPER(Pattern)",
            "SELECT Различные, Name FROM Employees WHERE Name LIKE UPPER(Pattern)",
            "SELECT Разрешенные, Name FROM Employees WHERE Name LIKE UPPER(Pattern)",
        ] {
            assert!(!ast_attested(sql), "must not attest `{sql}`");
        }
        assert!(ast_attested(
            "SELECT ПЕРВЫЕ 10 Name FROM Employees WHERE Name LIKE UPPER(Pattern)"
        ));
        assert!(ast_attested(
            "SELECT РАЗЛИЧНЫЕ Name FROM Employees WHERE Name LIKE UPPER(Pattern)"
        ));
        assert!(ast_attested(
            "SELECT РАЗРЕШЕННЫЕ Name FROM Employees WHERE Name LIKE UPPER(Pattern)"
        ));
        assert!(ast_attested("SELECT A FROM T WHERE A ССЫЛКА Справочник.Книги"));
        assert!(ast_attested(
            "SELECT A FROM T WHERE A ССЫЛКА Catalog.Books AND Name LIKE UPPER(Pattern)"
        ));
        assert!(!ast_attested(
            "SELECT Task.Name FROM Tasks AS Task WHERE Task.Name LIKE UPPER(Task.Pattern) -- код и имя"
        ));
        assert!(!ast_attested(
            "SELECT Task.Name FROM Tasks AS Task WHERE (Task.Flags & Флаг) = 1 AND Task.Name LIKE UPPER(Task.Pattern)"
        ));
        assert!(ast_attested("SELECT A FROM T WHERE A REFS Catalog.Library"));
        assert!(ast_attested("SELECT A.X FROM Temp AS A, Catalog.Library AS B"));
        assert!(ast_attested("SELECT CAST(&Ref AS Catalog.Partners).Name FROM Temp"));
        assert!(ast_attested("SELECT VALUE(Enum.Status.Open) AS Status"));
        assert!(ast_attested("SELECT TYPE(Catalog.Goods) FROM T"));
        assert!(ast_attested("SELECT A FROM T FOR UPDATE Catalog.Goods"));
        assert!(ast_attested("SELECT СУММА(E.Amount) FROM Employees AS E"));
        assert!(ast_attested("SELECT ТИП(Справочник.Книги) FROM T"));
        assert!(ast_attested("SELECT Shelf ShelfCode FROM Library ORDER BY Shelf ИЕРАРХИЯ"));
        assert!(ast_attested(
            "SELECT Shelf ShelfCode FROM Library WHERE CAST(Shelf AS СТРОКА(10)) LIKE UPPER(&Mask)"
        ));
        assert!(ast_attested("SELECT CAST(Shelf AS ДАТА) FROM Library"));
    }

    #[test]
    fn a_date_literal_does_not_hide_what_follows() {
        assert!(sdbl_dialect_attested("SELECT Shelf FROM Catalog.Library WHERE Date > '20200101'"));
        assert!(sdbl_dialect_attested("SELECT Shelf WHERE Date > '20200101' ИЛИ Shelf = 1"));
    }
}
