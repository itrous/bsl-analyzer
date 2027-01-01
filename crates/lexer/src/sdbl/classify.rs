use super::{tokenize_sdbl, SdblTokenKind};

impl SdblTokenKind {
    /// Whether this token is an SDBL clause keyword, operator, or reserved keyword that cannot
    /// stand as an implicit field alias (aligned with `parser::grammar::sdbl::select` and
    /// `expressions`). Function, virtual-table, and primitive-type names such as `Сумма`,
    /// `Остатки`, or `Дата` are legal implicit aliases and return `false`.
    pub fn is_non_alias_keyword(self) -> bool {
        use SdblTokenKind as K;
        matches!(
            self,
            K::KwSelect
                | K::KwFrom
                | K::KwInto
                | K::KwWhere
                | K::KwGroup
                | K::KwOrder
                | K::KwHaving
                | K::KwTotals
                | K::KwUnion
                | K::KwDistinct
                | K::KwTop
                | K::KwJoin
                | K::KwInner
                | K::KwLeft
                | K::KwRight
                | K::KwFull
                | K::KwOuter
                | K::KwOnOrBy
                | K::KwAs
                | K::KwIn
                | K::KwBetween
                | K::KwLike
                | K::KwEscape
                | K::KwIs
                | K::KwCase
                | K::KwWhen
                | K::KwThen
                | K::KwElse
                | K::KwEnd
                | K::OpAnd
                | K::OpOr
                | K::OpNot
                | K::LitTrue
                | K::LitFalse
                | K::LitNull
                | K::LitUndefined
                | K::KwAutoOrder
                | K::KwAsc
                | K::KwDesc
                | K::KwAllowed
                | K::KwFor
                | K::KwIndex
                | K::KwOnly
                | K::KwOverall
                | K::KwPeriods
                | K::KwRefs
                | K::KwCast
        )
    }
}

/// Whether `word` lexes as a single SDBL keyword/operator that cannot be an implicit alias.
pub fn is_sdbl_non_alias_keyword(word: &str) -> bool {
    use SdblTokenKind as K;

    let mut sig = tokenize_sdbl(word)
        .into_iter()
        .filter(|tok| !matches!(tok.kind, K::Whitespace | K::Newline));
    matches!((sig.next(), sig.next()), (Some(tok), None) if tok.kind.is_non_alias_keyword())
}
