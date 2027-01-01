//! Parsed `#Если …` preprocessor conditions and their evaluation against a
//! single execution environment.
//!
//! The platform's conditional-compilation symbols select execution
//! environments (`Сервер`, `ТонкийКлиент`, …), so an availability check can
//! narrow the body's environment set per branch instead of skipping whole
//! `#Если` blocks. Symbols that do not map onto [`EnvFlags`] environments
//! evaluate to "unknown": mobile-application runtimes are `false` for every
//! modelled environment (they are genuinely different runtimes), while
//! anything unrecognized keeps the tri-state `None` so consumers can stay
//! conservative.
//!
//! [`EnvFlags`]: crate::execution_env::EnvFlags

use crate::execution_env::EnvFlags;
use stdx::case::{eq_case_folded, fold_case};
use syntax::preproc_symbols::{self, PreprocSymbolId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreprocCondition {
    Symbol(PreprocSymbol),
    Not(Box<PreprocCondition>),
    And(Box<PreprocCondition>, Box<PreprocCondition>),
    Or(Box<PreprocCondition>, Box<PreprocCondition>),
    /// Unparseable condition — evaluates to unknown everywhere.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreprocSymbol {
    /// `Клиент` / `НаКлиенте` — any interactive client.
    Client,
    /// `Сервер` / `НаСервере`.
    Server,
    ThinClient,
    WebClient,
    MobileClient,
    ThickClientOrdinaryApplication,
    ThickClientManagedApplication,
    ExternalConnection,
    /// `МобильноеПриложениеКлиент` — separate runtime, none of the modelled
    /// environments, kept distinct from other mobile runtimes so boolean
    /// satisfiability does not conflate them.
    MobileAppClient,
    /// `МобильноеПриложениеСервер` — separate runtime.
    MobileAppServer,
    /// `МобильныйАвтономныйСервер` — separate runtime.
    MobileStandaloneServer,
    /// Anything else (OS symbols, future platform symbols) — orthogonal to
    /// or unknown for the environment model.
    Unrecognized,
}

impl PreprocSymbol {
    /// Семантический класс написания. Написания и их тождество приходят из
    /// реестра `syntax::preproc_symbols`; здесь остаётся только то, что
    /// реестру не принадлежит, — во что символ схлопывается для модели сред.
    fn from_ident(ident: &str) -> PreprocSymbol {
        use PreprocSymbol::*;
        let Some(id) = preproc_symbols::lookup(ident) else {
            return Unrecognized;
        };
        match id {
            PreprocSymbolId::Client | PreprocSymbolId::AtClient => Client,
            PreprocSymbolId::Server | PreprocSymbolId::AtServer => Server,
            PreprocSymbolId::ThinClient => ThinClient,
            PreprocSymbolId::WebClient => WebClient,
            PreprocSymbolId::MobileClient => MobileClient,
            PreprocSymbolId::ThickClientOrdinaryApplication => ThickClientOrdinaryApplication,
            PreprocSymbolId::ThickClientManagedApplication => ThickClientManagedApplication,
            PreprocSymbolId::ExternalConnection => ExternalConnection,
            PreprocSymbolId::MobileAppClient => MobileAppClient,
            PreprocSymbolId::MobileAppServer => MobileAppServer,
            PreprocSymbolId::MobileStandaloneServer => MobileStandaloneServer,
        }
    }

    /// Number of symbol classes that take a bit in [`Self::valuation_bit`].
    const MODELLED_COUNT: u32 = 11;

    /// Bit of this class in a valuation; `None` for a symbol nothing is known
    /// about.
    fn valuation_bit(self) -> Option<u32> {
        use PreprocSymbol::*;
        match self {
            Client => Some(0),
            Server => Some(1),
            ThinClient => Some(2),
            WebClient => Some(3),
            MobileClient => Some(4),
            ThickClientOrdinaryApplication => Some(5),
            ThickClientManagedApplication => Some(6),
            ExternalConnection => Some(7),
            MobileAppClient => Some(8),
            MobileAppServer => Some(9),
            MobileStandaloneServer => Some(10),
            Unrecognized => None,
        }
    }

    /// Whether the symbol holds in environment `env` (a single flag), with an
    /// undecided `Сервер` taken as `server`. `None` — cannot be decided from
    /// the environment alone.
    fn eval(self, env: EnvFlags, server: Option<bool>) -> Option<bool> {
        use PreprocSymbol::*;
        match self {
            Client => {
                Some(env.intersects(EnvFlags::MANAGED_CLIENTS | EnvFlags::THICK_CLIENT_ORDINARY))
            }
            // In the file-mode thick client and in the external connection the
            // platform compiles "server" code locally, so `Сервер` there
            // depends on the infobase mode — undecidable from the
            // environment alone.
            Server => match env {
                EnvFlags::SERVER => Some(true),
                EnvFlags::THICK_CLIENT_MANAGED
                | EnvFlags::THICK_CLIENT_ORDINARY
                | EnvFlags::EXTERNAL_CONNECTION => server,
                _ => Some(false),
            },
            ThinClient => Some(env == EnvFlags::THIN_CLIENT),
            WebClient => Some(env == EnvFlags::WEB_CLIENT),
            MobileClient => Some(env == EnvFlags::MOBILE_CLIENT),
            ThickClientOrdinaryApplication => Some(env == EnvFlags::THICK_CLIENT_ORDINARY),
            ThickClientManagedApplication => Some(env == EnvFlags::THICK_CLIENT_MANAGED),
            ExternalConnection => Some(env == EnvFlags::EXTERNAL_CONNECTION),
            MobileAppClient | MobileAppServer | MobileStandaloneServer => Some(false),
            Unrecognized => None,
        }
    }
}

/// Двуязычное ключевое слово инструкции. Регистр складывается по правилу
/// лексера: он уже принял этот текст по `(?i)`, и разбор обязан согласиться.
fn eq(ident: &str, ru: &str, en: &str) -> bool {
    eq_case_folded(ident, ru) || eq_case_folded(ident, en)
}

impl PreprocCondition {
    /// Parse the text between `#Если`/`#ИначеЕсли` and `Тогда`. Grammar:
    /// `или_выражение`, with `НЕ` binding tighter than `И`, and `И` tighter
    /// than `ИЛИ`; parentheses allowed. A malformed condition yields
    /// [`PreprocCondition::Unknown`].
    pub fn parse(text: &str) -> PreprocCondition {
        let tokens = tokenize(text);
        // Real conditions are a handful of tokens; a pathological chain would
        // otherwise build a tree whose recursive evaluation (and drop) can
        // overflow the stack.
        if tokens.len() > MAX_CONDITION_TOKENS {
            return PreprocCondition::Unknown;
        }
        let mut parser = Parser { tokens: &tokens, pos: 0 };
        match parser.parse_or() {
            Some(cond) if parser.pos == parser.tokens.len() => cond,
            _ => PreprocCondition::Unknown,
        }
    }

    /// Parse a whole `#Если …`/`#ИначеЕсли …` header line. The condition is
    /// whatever sits between the directive keyword and the trailing
    /// `Тогда`/`Then`; a header that does not match this shape (multi-line,
    /// error recovery, trailing tokens) yields [`PreprocCondition::Unknown`].
    /// Parsing the raw header — rather than the parser's `PRE_EXPR` node —
    /// keeps a partially-recovered condition from masquerading as a valid
    /// one.
    pub fn parse_directive_header(header: &str) -> PreprocCondition {
        let Some(condition_text) = extract_condition_text(header) else {
            return PreprocCondition::Unknown;
        };
        PreprocCondition::parse(condition_text)
    }

    /// Tri-state truth of the condition in environment `env` (single flag):
    /// `Some(true)` — the branch is compiled in `env`; `Some(false)` — it is
    /// not; `None` — undecidable (unrecognized symbol involved, or `Сервер`
    /// in an environment that compiles "server" code locally).
    ///
    /// The three-valued evaluation cannot see that `Сервер И Не Сервер` is
    /// false whatever `Сервер` holds, so an undecided `Сервер` is tried both
    /// ways: a verdict both agree on holds in either infobase mode.
    pub fn eval(&self, env: EnvFlags) -> Option<bool> {
        match self.eval_with(env, None) {
            Some(value) => Some(value),
            None => match (self.eval_with(env, Some(true)), self.eval_with(env, Some(false))) {
                (Some(when_server), Some(when_not)) if when_server == when_not => Some(when_server),
                _ => None,
            },
        }
    }

    fn eval_with_symbol(&self, eval_sym: &impl Fn(PreprocSymbol) -> Option<bool>) -> Option<bool> {
        match self {
            PreprocCondition::Symbol(sym) => eval_sym(*sym),
            PreprocCondition::Not(inner) => inner.eval_with_symbol(eval_sym).map(|v| !v),
            PreprocCondition::And(lhs, rhs) => {
                match (lhs.eval_with_symbol(eval_sym), rhs.eval_with_symbol(eval_sym)) {
                    (Some(false), _) | (_, Some(false)) => Some(false),
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                }
            }
            PreprocCondition::Or(lhs, rhs) => {
                match (lhs.eval_with_symbol(eval_sym), rhs.eval_with_symbol(eval_sym)) {
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                }
            }
            PreprocCondition::Unknown => None,
        }
    }

    /// Evaluate a single environment, fixing `Сервер` where its value depends
    /// on the infobase mode. Use the same mode for every directive in a body.
    pub fn eval_with(&self, env: EnvFlags, server: Option<bool>) -> Option<bool> {
        self.eval_with_symbol(&|sym| sym.eval(env, server))
    }

    /// Whether every symbol in this condition is modelled by desktop `(EnvFlags, server)` and
    /// mobile-app runtimes (no unrecognized or malformed sub-expressions).
    pub fn is_mode_modelled(&self) -> bool {
        match self {
            PreprocCondition::Symbol(sym) => !matches!(sym, PreprocSymbol::Unrecognized),
            PreprocCondition::Not(inner) => inner.is_mode_modelled(),
            PreprocCondition::And(lhs, rhs) | PreprocCondition::Or(lhs, rhs) => {
                lhs.is_mode_modelled() && rhs.is_mode_modelled()
            }
            PreprocCondition::Unknown => false,
        }
    }

    /// Whether this condition mentions any mobile-application runtime symbol outside `EnvFlags`.
    pub fn mentions_mobile_app(&self) -> bool {
        match self {
            PreprocCondition::Symbol(sym) => matches!(
                sym,
                PreprocSymbol::MobileAppClient
                    | PreprocSymbol::MobileAppServer
                    | PreprocSymbol::MobileStandaloneServer
            ),
            PreprocCondition::Not(inner) => inner.mentions_mobile_app(),
            PreprocCondition::And(lhs, rhs) | PreprocCondition::Or(lhs, rhs) => {
                lhs.mentions_mobile_app() || rhs.mentions_mobile_app()
            }
            PreprocCondition::Unknown => false,
        }
    }

    /// Evaluates this condition in one of the mobile-application runtimes outside `EnvFlags`
    /// (`MobileAppClient`, `MobileAppServer`, or `MobileStandaloneServer`).
    pub fn eval_mobile_app(&self, runtime: PreprocSymbol) -> Option<bool> {
        self.eval_with_symbol(&|sym| match sym {
            PreprocSymbol::Unrecognized => None,
            PreprocSymbol::Client => Some(runtime == PreprocSymbol::MobileAppClient),
            PreprocSymbol::Server => Some(matches!(
                runtime,
                PreprocSymbol::MobileAppServer | PreprocSymbol::MobileStandaloneServer
            )),
            PreprocSymbol::MobileAppClient
            | PreprocSymbol::MobileAppServer
            | PreprocSymbol::MobileStandaloneServer => Some(sym == runtime),
            _ => Some(false),
        })
    }

    /// Narrow `remaining_definite` and `remaining_possible` mobile runtimes for one
    /// `#Если`/`#ИначеЕсли` branch in a single pass, returning `(branch_definite, branch_possible)`.
    pub fn narrow_mobile_branch(
        &self,
        remaining_definite: &mut u8,
        remaining_possible: &mut u8,
    ) -> (u8, u8) {
        let mut def = 0u8;
        let mut poss = 0u8;
        for (bit, runtime) in crate::execution_env::MOBILE_RUNTIMES {
            if ((*remaining_definite | *remaining_possible) & bit) == 0 {
                continue;
            }
            match self.eval_mobile_app(runtime) {
                Some(true) => {
                    def |= *remaining_definite & bit;
                    *remaining_definite &= !bit;
                    poss |= *remaining_possible & bit;
                    *remaining_possible &= !bit;
                }
                Some(false) => {}
                None => {
                    *remaining_definite &= !bit;
                    poss |= *remaining_possible & bit;
                }
            }
        }
        (def, poss)
    }

    /// Narrow `remaining` mobile runtimes for a `#Если`/`#ИначеЕсли` branch,
    /// returning the mobile runtimes in which this branch may compile and
    /// removing definite matches from `remaining`.
    pub fn possible_branch_mobile(&self, remaining: &mut u8) -> u8 {
        let mut unused = 0u8;
        self.narrow_mobile_branch(&mut unused, remaining).1
    }

    /// The condition is false under every valuation of its symbols, whatever
    /// environment the code runs in: `Сервер И Не Сервер`. The platform drops
    /// such a branch before reading it. Symbols are taken as independent
    /// booleans, so this is strictly narrower than "no modelled environment
    /// compiles the branch" (`Сервер И ТонкийКлиент` is not one), and an
    /// unrecognized symbol or a malformed condition keeps the verdict
    /// undecided unless a recognized operand already forces `false`.
    pub fn is_contradiction(&self) -> bool {
        (0..1u16 << PreprocSymbol::MODELLED_COUNT).all(|valuation| {
            self.eval_with_symbol(&|sym| sym.valuation_bit().map(|bit| valuation & (1 << bit) != 0))
                == Some(false)
        })
    }

    /// The condition is true under every valuation of its symbols, whatever
    /// environment the code runs in: `Сервер Или Не Сервер`.
    pub fn is_tautology(&self) -> bool {
        (0..1u16 << PreprocSymbol::MODELLED_COUNT).all(|valuation| {
            self.eval_with_symbol(&|sym| sym.valuation_bit().map(|bit| valuation & (1 << bit) != 0))
                == Some(true)
        })
    }

    fn eval_in_mode(&self, env: EnvFlags, server: Option<bool>) -> Option<bool> {
        match server {
            None => self.eval(env),
            Some(_) => self.eval_with(env, server),
        }
    }

    /// Environment mask of one `#Если`/`#ИначеЕсли` branch in a chain.
    ///
    /// `remaining` holds the environments not yet claimed by earlier
    /// branches; the returned mask is the subset where this branch is
    /// definitely compiled. Environments the condition cannot decide
    /// (`None`) are removed from `remaining` without entering any branch —
    /// availability checks conservatively skip them everywhere in the
    /// chain, including `#Иначе` (which receives whatever is left in
    /// `remaining`).
    pub fn narrow_branch(&self, remaining: &mut EnvFlags) -> EnvFlags {
        self.narrow_in_mode(remaining, None)
    }

    /// Definite branch membership with the infobase mode fixed when known.
    pub fn narrow_in_mode(&self, remaining: &mut EnvFlags, server: Option<bool>) -> EnvFlags {
        let mut mask = EnvFlags::EMPTY;
        for env in remaining.iter() {
            match self.eval_in_mode(env, server) {
                Some(true) => {
                    mask = mask | env;
                    *remaining = remaining.without(env);
                }
                Some(false) => {}
                None => {
                    *remaining = remaining.without(env);
                }
            }
        }
        mask
    }

    /// Environments that may take this branch. Unknown conditions keep an
    /// environment both here and in `remaining`; a true condition takes it
    /// out of later branches, and a false condition leaves it only there.
    pub fn possible_branch(&self, remaining: &mut EnvFlags) -> EnvFlags {
        self.possible_in_mode(remaining, None)
    }

    /// Possible branch membership with the infobase mode fixed when known.
    pub fn possible_in_mode(&self, remaining: &mut EnvFlags, server: Option<bool>) -> EnvFlags {
        let mut mask = EnvFlags::EMPTY;
        for env in remaining.iter() {
            match self.eval_in_mode(env, server) {
                Some(true) => {
                    mask = mask | env;
                    *remaining = remaining.without(env);
                }
                Some(false) => {}
                None => mask = mask | env,
            }
        }
        mask
    }

    /// Like [`Self::possible_branch`], evaluated under a fixed infobase mode
    /// (`server = true` for file-mode server execution or `server = false`).
    pub fn possible_branch_in_mode(&self, remaining: &mut EnvFlags, server: bool) -> EnvFlags {
        let mut mask = EnvFlags::EMPTY;
        for env in remaining.iter() {
            match self.eval_with(env, Some(server)) {
                Some(true) => {
                    mask = mask | env;
                    *remaining = remaining.without(env);
                }
                Some(false) => {}
                None => mask = mask | env,
            }
        }
        mask
    }

    /// Rough heap bytes owned by this node's boxed children. The node
    /// itself is inline in its owner (a `PreprocIfStmt` field, a slice
    /// element, or a parent's `Box`) and is counted there.
    pub fn memory_usage(&self) -> usize {
        fn boxed(child: &PreprocCondition) -> usize {
            std::mem::size_of::<PreprocCondition>() + child.memory_usage()
        }
        match self {
            PreprocCondition::Not(inner) => boxed(inner),
            PreprocCondition::And(lhs, rhs) | PreprocCondition::Or(lhs, rhs) => {
                boxed(lhs) + boxed(rhs)
            }
            PreprocCondition::Symbol(_) | PreprocCondition::Unknown => 0,
        }
    }
}

const MAX_CONDITION_TOKENS: usize = 64;

/// Slice the condition out of a directive header: `#Если X Тогда` → `X`.
pub(crate) fn extract_condition_text(header: &str) -> Option<&str> {
    // Real configs routinely append a line comment after the directive
    // (`#Если … Тогда // +бит добавлено …`); drop it so the `Тогда`/`Then`
    // terminator lands on the actual directive text. Preprocessor
    // conditions never contain string literals, so the first `//` always
    // begins the comment.
    let header = match header.find("//") {
        Some(at) => &header[..at],
        None => header,
    };
    let rest = header.trim_start();
    let rest = rest.strip_prefix('#')?.trim_start();
    let keyword_len =
        ["ИначеЕсли", "ElsIf", "Если", "If"].iter().find_map(|kw| folded_prefix_len(rest, kw))?;
    let rest = rest[keyword_len..].trim();
    let then_at = ["Тогда", "Then"].iter().find_map(|kw| folded_suffix_start(rest, kw))?;
    Some(rest[..then_at].trim_end())
}

/// Длина в байтах начала `text`, складывающегося в `keyword`.
///
/// Считается по символам, а не по `keyword.len()`: под правилом лексера в
/// написание попадают буквы иной длины в UTF-8 (`ſ` вместо `s`, `ᲃ` вместо
/// `с`), и длина канонического слова к ним не применима.
fn folded_prefix_len(text: &str, keyword: &str) -> Option<usize> {
    let mut chars = text.char_indices();
    for expected in keyword.chars() {
        let (_, c) = chars.next()?;
        if fold_case(c) != fold_case(expected) {
            return None;
        }
    }
    Some(chars.next().map_or(text.len(), |(at, _)| at))
}

/// Смещение, с которого `text` заканчивается словом, складывающимся в
/// `keyword`. Считается по символам по той же причине, что и префикс.
fn folded_suffix_start(text: &str, keyword: &str) -> Option<usize> {
    let mut chars = text.char_indices().rev();
    let mut start = text.len();
    for expected in keyword.chars().rev() {
        let (at, c) = chars.next()?;
        if fold_case(c) != fold_case(expected) {
            return None;
        }
        start = at;
    }
    Some(start)
}

#[derive(Debug, PartialEq)]
enum Token<'a> {
    Ident(&'a str),
    Not,
    And,
    Or,
    LParen,
    RParen,
    Error,
}

fn tokenize(text: &str) -> Vec<Token<'_>> {
    let mut tokens = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some(&(start, c)) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else if c == '(' {
            chars.next();
            tokens.push(Token::LParen);
        } else if c == ')' {
            chars.next();
            tokens.push(Token::RParen);
        } else if c.is_alphabetic() || c == '_' {
            let mut end = start + c.len_utf8();
            chars.next();
            while let Some(&(idx, c)) = chars.peek() {
                if c.is_alphanumeric() || c == '_' {
                    end = idx + c.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            let word = &text[start..end];
            if eq(word, "НЕ", "Not") {
                tokens.push(Token::Not);
            } else if eq(word, "И", "And") {
                tokens.push(Token::And);
            } else if eq(word, "ИЛИ", "Or") {
                tokens.push(Token::Or);
            } else {
                tokens.push(Token::Ident(word));
            }
        } else {
            chars.next();
            tokens.push(Token::Error);
        }
    }
    tokens
}

struct Parser<'a, 't> {
    tokens: &'a [Token<'t>],
    pos: usize,
}

impl Parser<'_, '_> {
    fn parse_or(&mut self) -> Option<PreprocCondition> {
        let mut lhs = self.parse_and()?;
        while matches!(self.tokens.get(self.pos), Some(Token::Or)) {
            self.pos += 1;
            let rhs = self.parse_and()?;
            lhs = PreprocCondition::Or(Box::new(lhs), Box::new(rhs));
        }
        Some(lhs)
    }

    fn parse_and(&mut self) -> Option<PreprocCondition> {
        let mut lhs = self.parse_unary()?;
        while matches!(self.tokens.get(self.pos), Some(Token::And)) {
            self.pos += 1;
            let rhs = self.parse_unary()?;
            lhs = PreprocCondition::And(Box::new(lhs), Box::new(rhs));
        }
        Some(lhs)
    }

    fn parse_unary(&mut self) -> Option<PreprocCondition> {
        match self.tokens.get(self.pos)? {
            Token::Not => {
                self.pos += 1;
                Some(PreprocCondition::Not(Box::new(self.parse_unary()?)))
            }
            Token::LParen => {
                self.pos += 1;
                let inner = self.parse_or()?;
                if !matches!(self.tokens.get(self.pos), Some(Token::RParen)) {
                    return None;
                }
                self.pos += 1;
                Some(inner)
            }
            Token::Ident(word) => {
                let sym = PreprocSymbol::from_ident(word);
                self.pos += 1;
                Some(PreprocCondition::Symbol(sym))
            }
            Token::And | Token::Or | Token::RParen | Token::Error => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(cond: &str, env: EnvFlags) -> Option<bool> {
        PreprocCondition::parse(cond).eval(env)
    }

    #[test]
    fn single_symbols() {
        assert_eq!(t("Сервер", EnvFlags::SERVER), Some(true));
        assert_eq!(t("Сервер", EnvFlags::THIN_CLIENT), Some(false));
        assert_eq!(t("Server", EnvFlags::SERVER), Some(true));
        assert_eq!(t("ВебКлиент", EnvFlags::WEB_CLIENT), Some(true));
        assert_eq!(t("вебклиент", EnvFlags::WEB_CLIENT), Some(true));
        assert_eq!(t("Клиент", EnvFlags::THIN_CLIENT), Some(true));
        assert_eq!(t("Клиент", EnvFlags::THICK_CLIENT_ORDINARY), Some(true));
        assert_eq!(t("Клиент", EnvFlags::SERVER), Some(false));
        assert_eq!(t("НаСервере", EnvFlags::SERVER), Some(true));
        assert_eq!(t("ВнешнееСоединение", EnvFlags::EXTERNAL_CONNECTION), Some(true));
        assert_eq!(
            t("ТолстыйКлиентУправляемоеПриложение", EnvFlags::THICK_CLIENT_MANAGED),
            Some(true)
        );
    }

    #[test]
    fn operators_and_precedence() {
        assert_eq!(t("НЕ ВебКлиент", EnvFlags::THIN_CLIENT), Some(true));
        assert_eq!(t("НЕ ВебКлиент", EnvFlags::WEB_CLIENT), Some(false));
        // И binds tighter than ИЛИ: Сервер ИЛИ (ТонкийКлиент И НЕ ВебКлиент)
        let cond = "Сервер ИЛИ ТонкийКлиент И НЕ ВебКлиент";
        assert_eq!(t(cond, EnvFlags::SERVER), Some(true));
        assert_eq!(t(cond, EnvFlags::THIN_CLIENT), Some(true));
        assert_eq!(t(cond, EnvFlags::WEB_CLIENT), Some(false));
        // Parens override.
        let cond = "(Сервер ИЛИ ТонкийКлиент) И НЕ Сервер";
        assert_eq!(t(cond, EnvFlags::SERVER), Some(false));
        assert_eq!(t(cond, EnvFlags::THIN_CLIENT), Some(true));
        assert_eq!(t("Not WebClient Or Server", EnvFlags::SERVER), Some(true));
    }

    #[test]
    fn unrecognized_symbols_are_tri_state() {
        assert_eq!(t("Линукс", EnvFlags::THIN_CLIENT), None);
        // Absorbing operands still decide.
        assert_eq!(t("Линукс И НЕ ТонкийКлиент", EnvFlags::THIN_CLIENT), Some(false));
        assert_eq!(t("Линукс ИЛИ ТонкийКлиент", EnvFlags::THIN_CLIENT), Some(true));
        assert_eq!(t("Линукс И Сервер", EnvFlags::SERVER), None);
        assert_eq!(t("НЕ Линукс", EnvFlags::SERVER), None);
    }

    #[test]
    fn mobile_app_runtimes_are_false_for_modelled_envs() {
        assert_eq!(t("МобильноеПриложениеКлиент", EnvFlags::THIN_CLIENT), Some(false));
        assert_eq!(t("МобильноеПриложениеСервер", EnvFlags::SERVER), Some(false));
        assert_eq!(t("НЕ МобильноеПриложениеКлиент", EnvFlags::WEB_CLIENT), Some(true));
    }

    #[test]
    fn narrow_branch_chain_partitions_environments() {
        let clients = EnvFlags::THIN_CLIENT | EnvFlags::WEB_CLIENT | EnvFlags::THICK_CLIENT_MANAGED;
        let mut remaining = clients | EnvFlags::SERVER;

        let then_mask = PreprocCondition::parse("Сервер").narrow_branch(&mut remaining);
        assert_eq!(then_mask, EnvFlags::SERVER);
        // The thick client can compile "server" code in file mode, so it is
        // undecidable under `Сервер` and leaves the chain entirely.
        assert_eq!(remaining, EnvFlags::THIN_CLIENT | EnvFlags::WEB_CLIENT);
        let _ = clients;

        let elsif_mask = PreprocCondition::parse("ВебКлиент").narrow_branch(&mut remaining);
        assert_eq!(elsif_mask, EnvFlags::WEB_CLIENT);
        // #Иначе gets the rest.
        assert_eq!(remaining, EnvFlags::THIN_CLIENT);
    }

    #[test]
    fn narrow_branch_drops_undecidable_envs_from_whole_chain() {
        let mut remaining = EnvFlags::THIN_CLIENT | EnvFlags::SERVER;
        let mask = PreprocCondition::parse("Линукс").narrow_branch(&mut remaining);
        assert!(mask.is_empty(), "undecidable branch checks nothing");
        assert!(remaining.is_empty(), "undecidable envs leave the chain entirely");
    }

    #[test]
    fn possible_branches_filter_unknown_remainders() {
        let mut remaining = EnvFlags::SERVER | EnvFlags::WEB_CLIENT;
        assert_eq!(
            PreprocCondition::parse("Линукс").possible_branch(&mut remaining),
            EnvFlags::SERVER | EnvFlags::WEB_CLIENT
        );
        assert_eq!(remaining, EnvFlags::SERVER | EnvFlags::WEB_CLIENT);
        assert_eq!(
            PreprocCondition::parse("ТолстыйКлиентОбычноеПриложение")
                .possible_branch(&mut remaining),
            EnvFlags::EMPTY
        );
        assert_eq!(remaining, EnvFlags::SERVER | EnvFlags::WEB_CLIENT);
        assert_eq!(
            PreprocCondition::parse("Сервер").possible_branch(&mut remaining),
            EnvFlags::SERVER
        );
        assert_eq!(remaining, EnvFlags::WEB_CLIENT);
        assert_eq!(
            PreprocCondition::parse("Линукс").possible_branch(&mut remaining),
            EnvFlags::WEB_CLIENT
        );
    }

    /// `Сервер` is the one symbol undecided by the environment, so a condition
    /// that holds alike for both of its values is decided.
    #[test]
    fn a_condition_independent_of_an_undecided_server_is_decided() {
        let env = EnvFlags::THICK_CLIENT_MANAGED;
        assert_eq!(t("Сервер И Не Сервер", env), Some(false));
        assert_eq!(t("Сервер ИЛИ НЕ Сервер", env), Some(true));
        assert_eq!(t("(Сервер И Не Сервер) ИЛИ Линукс", env), None);
        assert_eq!(t("Сервер И Не Сервер И Линукс", env), Some(false));
        assert_eq!(t("Сервер И Линукс", env), None);
    }

    /// A contradiction is false under every valuation of its symbols, not merely in
    /// every modelled environment; each control differs from a contradiction in one
    /// detail.
    #[test]
    fn contradiction_is_a_property_of_the_condition() {
        let c = |text: &str| PreprocCondition::parse(text).is_contradiction();
        assert!(c("Сервер И Не Сервер"));
        assert!(c("Server And Not Server"));
        assert!(c("НЕ (Сервер ИЛИ НЕ Сервер)"));
        assert!(c("(Клиент ИЛИ ВебКлиент) И НЕ Клиент И НЕ ВебКлиент"));
        assert!(c("Линукс И Сервер И Не Сервер"));
        assert!(c("МобильноеПриложениеКлиент И Не МобильноеПриложениеКлиент"));

        assert!(!c("Сервер"));
        assert!(!c("Сервер И Не Клиент"));
        // No modelled environment is both, yet the symbols are independent booleans.
        assert!(!c("Сервер И ТонкийКлиент"));
        // Distinct mobile runtimes remain independent symbols in valuations.
        assert!(!c("МобильноеПриложениеКлиент И Не МобильноеПриложениеСервер"));
        assert!(!c("MobileAppClient And Not MobileStandaloneServer"));
        assert!(!c("Сервер ИЛИ НЕ Сервер"));
        assert!(!c("Линукс И Не Сервер"));
        assert!(!c("Линукс И Не Линукс"));
        assert!(!PreprocCondition::Unknown.is_contradiction());
        assert!(!c("Сервер И"));
    }

    #[test]
    fn server_is_undecidable_for_file_mode_capable_envs() {
        assert_eq!(t("Сервер", EnvFlags::THICK_CLIENT_MANAGED), None);
        assert_eq!(t("Сервер", EnvFlags::THICK_CLIENT_ORDINARY), None);
        assert_eq!(t("Сервер", EnvFlags::EXTERNAL_CONNECTION), None);
        assert_eq!(t("НЕ Сервер", EnvFlags::THICK_CLIENT_MANAGED), None);
    }

    /// Каждый символ реестра получает семантический класс, и ни одно
    /// написание источника не уходит в `Unrecognized`.
    ///
    /// Обход реестра, а не список руками: символ, добавленный завтра,
    /// обязан провалить эту проверку, если класс ему не назначен.
    #[test]
    fn every_registry_symbol_has_a_semantic_class() {
        for &id in PreprocSymbolId::ALL {
            for spelling in id.spellings() {
                let sym = PreprocSymbol::from_ident(spelling);
                assert_ne!(
                    sym,
                    PreprocSymbol::Unrecognized,
                    "{spelling:?}: написание реестра осталось нераспознанным"
                );
                assert_eq!(
                    PreprocSymbol::from_ident(&spelling.to_uppercase()),
                    sym,
                    "{spelling:?}: регистр изменил класс"
                );
            }
        }
        // ОС-символы источника не имеют и остаются нераспознанными — тот же
        // ответ, что у остальных потребителей реестра.
        for os in ["Linux", "Windows", "MacOS"] {
            assert_eq!(PreprocSymbol::from_ident(os), PreprocSymbol::Unrecognized);
        }
    }

    /// Заголовок инструкции разбирается по тому же правилу регистра, по
    /// которому лексер его принял.
    ///
    /// `ſ` длиннее `s` в UTF-8, а `ᲃ` длиннее `с`: разбор, режущий заголовок
    /// по длине канонического слова, здесь обязан провалиться. Рядом стоят
    /// обычные написания — без них проверка зелена и у разбора, который не
    /// понимает вообще ничего.
    #[test]
    fn the_header_folds_case_the_way_the_lexer_does() {
        let h = PreprocCondition::parse_directive_header;
        assert_eq!(h("#El\u{17F}if Server Then"), PreprocCondition::Symbol(PreprocSymbol::Server));
        assert_eq!(h("#Е\u{1C83}ли Сервер Тогда"), PreprocCondition::Symbol(PreprocSymbol::Server));
        assert_eq!(h("#ElsIf Server Then"), PreprocCondition::Symbol(PreprocSymbol::Server));
        assert_eq!(h("#Если Сервер Тогда"), PreprocCondition::Symbol(PreprocSymbol::Server));
        // Символ условия — по тому же правилу.
        assert_eq!(h("#If \u{17F}erver Then"), PreprocCondition::Symbol(PreprocSymbol::Server));
        // Турецкая точечная `ı` ключевым словом не становится, как и у лексера.
        assert_eq!(h("#\u{131}f Server Then"), PreprocCondition::Unknown);
    }

    #[test]
    fn directive_header_parsing() {
        let h = PreprocCondition::parse_directive_header;
        assert_eq!(h("#Если Сервер Тогда"), PreprocCondition::Symbol(PreprocSymbol::Server));
        assert_eq!(h("# Если НЕ ВебКлиент Тогда").eval(EnvFlags::THIN_CLIENT), Some(true));
        assert_eq!(h("#If Server Then"), PreprocCondition::Symbol(PreprocSymbol::Server));
        assert_eq!(
            h("#ИначеЕсли ТонкийКлиент Тогда"),
            PreprocCondition::Symbol(PreprocSymbol::ThinClient)
        );
        // Error-recovery leftovers must not sneak in as a valid prefix.
        assert_eq!(h("#Если ВебКлиент = 1 Тогда"), PreprocCondition::Unknown);
        assert_eq!(h("#Если ВебКлиент"), PreprocCondition::Unknown);
        assert_eq!(h("#КонецЕсли"), PreprocCondition::Unknown);
        assert_eq!(h(""), PreprocCondition::Unknown);
    }

    #[test]
    fn trailing_cyrillic_comment_does_not_panic() {
        let h = PreprocCondition::parse_directive_header;
        // Exact line from the reported БИТ config: the Cyrillic comment used
        // to slice the header at a non-char-boundary byte and panic.
        let real = "#Если Сервер Или ТолстыйКлиентОбычноеПриложение Или \
                    ВнешнееСоединение Или ТолстыйКлиентУправляемоеПриложение Тогда \
                    // +бит добавлено ТолстыйКлиентУправляемоеПриложение.";
        assert_eq!(h(real).eval(EnvFlags::SERVER), Some(true));
        // The comment must not leak into the extracted condition.
        assert_eq!(
            h("#Если Сервер Тогда // комментарий"),
            PreprocCondition::Symbol(PreprocSymbol::Server)
        );
        assert_eq!(
            h("#If Server Then // comment"),
            PreprocCondition::Symbol(PreprocSymbol::Server)
        );
        // A comment without a valid terminator still yields Unknown, not a panic.
        assert_eq!(h("#Если Сервер // забыли Тогда"), PreprocCondition::Unknown);
        // No comment at all, but a trailing multibyte char shorter than the
        // terminator lands the suffix offset off a char boundary — this is
        // what the `is_char_boundary` guard alone protects.
        assert_eq!(h("#Если Сервер Ж"), PreprocCondition::Unknown);
        // Comment glued to the terminator, and a commented `#ИначеЕсли`.
        assert_eq!(
            h("#Если Сервер Тогда//комментарий"),
            PreprocCondition::Symbol(PreprocSymbol::Server)
        );
        assert_eq!(
            h("#ИначеЕсли Сервер Тогда // +бит"),
            PreprocCondition::Symbol(PreprocSymbol::Server)
        );
    }

    #[test]
    fn pathological_chain_is_capped() {
        let huge = vec!["ТонкийКлиент"; 20_000].join(" ИЛИ ");
        // Must neither overflow the stack nor produce a verdict.
        assert_eq!(PreprocCondition::parse(&huge), PreprocCondition::Unknown);
    }

    #[test]
    fn malformed_conditions_parse_to_unknown() {
        assert_eq!(PreprocCondition::parse(""), PreprocCondition::Unknown);
        assert_eq!(PreprocCondition::parse("И Сервер"), PreprocCondition::Unknown);
        assert_eq!(PreprocCondition::parse("Сервер И"), PreprocCondition::Unknown);
        assert_eq!(PreprocCondition::parse("(Сервер"), PreprocCondition::Unknown);
        assert_eq!(PreprocCondition::parse("Сервер = 1"), PreprocCondition::Unknown);
        assert_eq!(PreprocCondition::parse("Сервер ТонкийКлиент"), PreprocCondition::Unknown);
    }
}
