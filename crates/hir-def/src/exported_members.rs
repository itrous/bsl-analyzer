//! Fast per-file extraction of exported procedures, functions, and top-level
//! module variables without building a Rowan CST.
//!
//! `module_members` and `warm_module_members` walk every `.bsl` file in the
//! workspace to populate workspace symbol lookup. Parsing 30k full syntax trees
//! just to read exported headers costs tens of seconds on large configurations.
//! This scanner runs a byte pre-filter for `экспорт`/`export` followed by a
//! zero-allocation `lexer::lex_spans` top-level pass, and falls back to
//! `db.item_tree_ref(file_id)` whenever a file hits malformed syntax, torn
//! preprocessor directives, or other edge cases — keeping results identical to
//! `ItemTree` on every input while skipping CST construction on valid modules.

use std::ops::Range;
use std::sync::Arc;

use base_db::FileIdInput;
use lexer::TokenKind;
use smol_str::SmolStr;
use stdx::case::CaseExt;
use text_size::{TextRange, TextSize};

use crate::{item_tree::ModItem, workspace::ExportedMember, DefDatabase, Name};

/// Exported methods and top-level module variables of a single `.bsl` file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileExportedMembers {
    pub methods: Vec<ExportedMember>,
    pub variables: Vec<ExportedMember>,
}

pub(crate) fn file_exported_members_heap(v: &Arc<FileExportedMembers>) -> usize {
    use crate::heap_estimate::{name_bytes, smol_str_bytes, vec_bytes};

    let s = &**v;
    let mut bytes = std::mem::size_of::<FileExportedMembers>()
        + vec_bytes::<ExportedMember>(s.methods.len())
        + vec_bytes::<ExportedMember>(s.variables.len());
    for member in s.methods.iter().chain(s.variables.iter()) {
        bytes += name_bytes(&member.name) + smol_str_bytes(member.name_lower.len());
    }
    bytes
}

#[salsa::tracked(
    eviction(policy = sieve, capacity = 65536),
    heap_size = file_exported_members_heap,
    returns(ref)
)]
pub fn file_exported_members_query<'db>(
    db: &'db dyn DefDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<FileExportedMembers> {
    let _span = tracing::info_span!("file_exported_members", ?file_id_input).entered();
    let file_id = file_id_input.file_id(db);
    let text = db.file_text_ref(file_id);
    if let Some(fast) = scan_exported_members(text) {
        return Arc::new(fast);
    }
    Arc::new(from_item_tree(db.item_tree_ref(file_id)))
}

fn from_item_tree(item_tree: &crate::ItemTree) -> FileExportedMembers {
    let mut methods = Vec::new();
    let mut variables = Vec::new();
    for item in item_tree.top_level_items() {
        match item {
            ModItem::Procedure(_) | ModItem::Function(_) => {
                let method = item_tree.method_item(item).expect("a method item");
                if method.is_export() {
                    let name = method.name().clone();
                    let name_lower = SmolStr::new(name.as_str().fold_lower());
                    methods.push(ExportedMember {
                        name,
                        name_lower,
                        name_range: method.name_range(),
                        source_range: method.source_range(),
                    });
                }
            }
            ModItem::Variable(var_idx) => {
                let var = item_tree.variable(*var_idx);
                if var.is_export {
                    let name = var.name.clone();
                    let name_lower = SmolStr::new(name.as_str().fold_lower());
                    variables.push(ExportedMember {
                        name,
                        name_lower,
                        name_range: var.name_range,
                        source_range: var.source_range,
                    });
                }
            }
        }
    }
    FileExportedMembers { methods, variables }
}

/// Fast sound byte pre-filter: returns `false` only when `bytes` cannot contain
/// any `TokenKind::KwExport` (`экспорт` or `export`, case-insensitive).
///
/// The lexer's `(?i)экспорт` pattern also matches historic Cyrillic Extended-C
/// simple-fold equivalents (`U+1C82..=U+1C85`, all starting with UTF-8 bytes
/// `0xE1 0xB2`), so any occurrence of that 2-byte prefix conservatively passes
/// the filter and lets `logos` decide.
fn contains_export_keyword_bytes(bytes: &[u8]) -> bool {
    const RU_LEN: usize = 14; // 7 Cyrillic letters * 2 UTF-8 bytes
    const EN_LEN: usize = 6;
    if bytes.len() < EN_LEN {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if (b == b'e' || b == b'E')
            && i + EN_LEN <= bytes.len()
            && bytes[i..i + EN_LEN].eq_ignore_ascii_case(b"export")
        {
            return true;
        }
        // Cyrillic Э (`D0 AD`) or э (`D1 8D`).
        if ((b == 0xD0 && bytes.get(i + 1) == Some(&0xAD))
            || (b == 0xD1 && bytes.get(i + 1) == Some(&0x8D)))
            && i + RU_LEN <= bytes.len()
            && matches_cyrillic_export_tail(&bytes[i + 2..i + RU_LEN])
        {
            return true;
        }
        // Cyrillic Extended-C (`U+1C80..=U+1C8F`, UTF-8 `E1 B2 80..8F`) contains
        // Unicode simple-fold equivalents of `о`/`с`/`т` accepted by `(?i)экспорт`.
        if b == 0xE1 && bytes.get(i + 1) == Some(&0xB2) {
            return true;
        }
        i += 1;
    }
    false
}

#[inline]
fn matches_cyrillic_export_tail(tail: &[u8]) -> bool {
    // к/К, с/С, п/П, о/О, р/Р, т/Т in UTF-8.
    const PAIRS: [([u8; 2], [u8; 2]); 6] = [
        ([0xD0, 0x9A], [0xD0, 0xBA]), // К / к
        ([0xD0, 0xA1], [0xD1, 0x81]), // С / с
        ([0xD0, 0x9F], [0xD0, 0xBF]), // П / п
        ([0xD0, 0x9E], [0xD0, 0xBE]), // О / о
        ([0xD0, 0xA0], [0xD1, 0x80]), // Р / р
        ([0xD0, 0xA2], [0xD1, 0x82]), // Т / т
    ];
    for (idx, (upper, lower)) in PAIRS.iter().enumerate() {
        let pair = [tail[idx * 2], tail[idx * 2 + 1]];
        if pair != *upper && pair != *lower {
            return false;
        }
    }
    true
}

#[inline]
fn is_compiler_directive(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::AnnAtClient
            | TokenKind::AnnAtServer
            | TokenKind::AnnAtServerNoContext
            | TokenKind::AnnAtClientAtServer
            | TokenKind::AnnAtClientAtServerNoContext
    )
}

#[inline]
fn is_annotation(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::AnnBefore
            | TokenKind::AnnAfter
            | TokenKind::AnnAround
            | TokenKind::AnnChangeAndValidate
            | TokenKind::AnnOnMethodExtensionErrorProhibitModifyModule
            | TokenKind::AnnOnMethodExtensionErrorProhibitApplyExtension
            | TokenKind::AnnOnMethodExtensionErrorDontWarn
            | TokenKind::AnnCustom
    )
}

#[inline]
fn is_preprocessor(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::PreIf
            | TokenKind::PreElsIf
            | TokenKind::PreElse
            | TokenKind::PreEndIf
            | TokenKind::PreRegion
            | TokenKind::PreEndRegion
            | TokenKind::PreInsert
            | TokenKind::PreEndInsert
            | TokenKind::PreDelete
            | TokenKind::PreEndDelete
    )
}

#[inline]
fn to_text_range(range: Range<usize>) -> TextRange {
    TextRange::new(TextSize::from(range.start as u32), TextSize::from(range.end as u32))
}

struct TokenStream<'a> {
    iter: std::iter::Peekable<lexer::SpanLexer<'a>>,
}

impl<'a> TokenStream<'a> {
    fn new(text: &'a str) -> Self {
        Self { iter: lexer::lex_spans(text).peekable() }
    }

    fn next_raw(&mut self) -> Option<(TokenKind, Range<usize>)> {
        self.iter.next()
    }

    fn skip_trivia(&mut self) {
        while let Some(&(kind, _)) = self.iter.peek() {
            if kind.is_trivia() {
                self.iter.next();
            } else {
                break;
            }
        }
    }

    fn peek_sig(&mut self) -> Option<(TokenKind, Range<usize>)> {
        self.skip_trivia();
        self.iter.peek().cloned()
    }

    fn next_sig(&mut self) -> Option<(TokenKind, Range<usize>)> {
        self.skip_trivia();
        self.iter.next()
    }
}

/// Lexer-only scanner for exported methods and top-level variables.
///
/// Returns `None` on any syntax error, torn preprocessor directive, keyword used
/// as an identifier, or ambiguous construct so the caller falls back to the full
/// parser (`ItemTree`).
pub(crate) fn scan_exported_members(text: &str) -> Option<FileExportedMembers> {
    if !contains_export_keyword_bytes(text.as_bytes()) {
        return Some(FileExportedMembers::default());
    }
    // `TextSize` is 32-bit; fall back if a pathological file exceeds `u32::MAX`.
    if u32::try_from(text.len()).is_err() {
        return None;
    }

    let mut stream = TokenStream::new(text);
    let mut methods = Vec::new();
    let mut variables = Vec::new();
    let mut pending_decl_start: Option<usize> = None;
    let mut after_preproc = false;

    while let Some((kind, span)) = stream.next_sig() {
        if kind == TokenKind::Error {
            return None;
        }

        if is_compiler_directive(kind) {
            pending_decl_start.get_or_insert(span.start);
            after_preproc = false;
            continue;
        }

        if is_annotation(kind) {
            pending_decl_start.get_or_insert(span.start);
            if matches!(stream.peek_sig(), Some((TokenKind::LParen, _))) {
                let (_, _) = stream.next_sig()?;
                if !consume_annotation_parens(&mut stream) {
                    return None;
                }
            }
            after_preproc = false;
            continue;
        }

        if is_preprocessor(kind) {
            // Only `#Область` / `#КонецОбласти` outside an annotated declaration are
            // transparent folding markers.
            // shortcut: top-level #If delegates to ItemTree rather than duplicating
            // parser::torn_if, upgrade only if top-level #If files dominate cold warm-up.
            if pending_decl_start.is_some() {
                return None;
            }
            match kind {
                TokenKind::PreRegion => {
                    if !consume_pre_region_header(&mut stream) {
                        return None;
                    }
                }
                TokenKind::PreEndRegion => {}
                _ => return None,
            }
            after_preproc = true;
            continue;
        }

        match kind {
            TokenKind::KwAsync => {
                let decl_start = pending_decl_start.take().unwrap_or(span.start);
                let (next_kind, _) = stream.next_sig()?;
                if !matches!(next_kind, TokenKind::KwProcedure | TokenKind::KwFunction) {
                    return None;
                }
                let closer = if next_kind == TokenKind::KwFunction {
                    TokenKind::KwEndFunction
                } else {
                    TokenKind::KwEndProcedure
                };
                if let Some(member) = scan_method(text, &mut stream, decl_start, closer)? {
                    methods.push(member);
                }
                after_preproc = false;
            }
            TokenKind::KwProcedure | TokenKind::KwFunction => {
                let decl_start = pending_decl_start.take().unwrap_or(span.start);
                let closer = if kind == TokenKind::KwFunction {
                    TokenKind::KwEndFunction
                } else {
                    TokenKind::KwEndProcedure
                };
                if let Some(member) = scan_method(text, &mut stream, decl_start, closer)? {
                    methods.push(member);
                }
                after_preproc = false;
            }
            TokenKind::KwVar => {
                let decl_start = pending_decl_start.take().unwrap_or(span.start);
                scan_var_decl(text, &mut stream, decl_start, &mut variables)?;
                after_preproc = false;
            }
            TokenKind::KwEndProcedure | TokenKind::KwEndFunction => {
                // Unmatched closing keyword at top level: fall back to parser recovery.
                return None;
            }
            TokenKind::Comma if after_preproc => {
                // Comma immediately after a preprocessor directive can be a torn `Перем` list.
                return None;
            }
            _ => {
                // Module-level executable code comes after declarations in valid BSL.
                // If any declaration keyword, method terminator, conditional/opaque
                // preprocessor, or lexer error appears anywhere in the tail, fall back
                // to `ItemTree` so broken code follows parser recovery exactly.
                if pending_decl_start.is_some() {
                    return None;
                }
                while let Some((tail_kind, _)) = stream.next_sig() {
                    if matches!(
                        tail_kind,
                        TokenKind::KwProcedure
                            | TokenKind::KwFunction
                            | TokenKind::KwEndProcedure
                            | TokenKind::KwEndFunction
                            | TokenKind::KwVar
                            | TokenKind::KwAsync
                            | TokenKind::PreIf
                            | TokenKind::PreElsIf
                            | TokenKind::PreElse
                            | TokenKind::PreEndIf
                            | TokenKind::PreInsert
                            | TokenKind::PreEndInsert
                            | TokenKind::PreDelete
                            | TokenKind::PreEndDelete
                            | TokenKind::Error
                    ) {
                        return None;
                    }
                }
                break;
            }
        }
    }

    if pending_decl_start.is_some() {
        return None;
    }

    Some(FileExportedMembers { methods, variables })
}

/// Strictly validates BSL annotation parameters (`Ident [= Lit] | Lit`,
/// comma-separated) matching `parser::grammar::items::annotation_params`, so
/// malformed forms like `&Перед("А" "Б")` delegate to `ItemTree` instead of
/// attaching a rejected annotation to the following declaration's `source_range`.
fn consume_annotation_parens(stream: &mut TokenStream<'_>) -> bool {
    if matches!(stream.peek_sig(), Some((TokenKind::RParen, _))) {
        let _ = stream.next_sig();
        return true;
    }

    loop {
        match stream.peek_sig() {
            Some((TokenKind::Ident, _)) => {
                let _ = stream.next_sig();
                if matches!(stream.peek_sig(), Some((TokenKind::Eq, _))) {
                    let _ = stream.next_sig();
                    if !consume_literal_value(stream) {
                        return false;
                    }
                }
            }
            _ => {
                if !consume_literal_value(stream) {
                    return false;
                }
            }
        }
        match stream.next_sig() {
            Some((TokenKind::Comma, _)) => continue,
            Some((TokenKind::RParen, _)) => return true,
            _ => return false,
        }
    }
}

/// Consumes the optional region name and trailing trivia on a `#Область` line.
/// Returns `false` if unexpected non-trivia tokens follow the name on the same
/// line (e.g. `#Область А Процедура Ф()`), delegating to the full parser.
fn consume_pre_region_header(stream: &mut TokenStream<'_>) -> bool {
    let mut seen_name = false;
    while let Some((kind, _)) = stream.next_raw() {
        match kind {
            TokenKind::Newline => return true,
            TokenKind::Whitespace | TokenKind::Comment | TokenKind::Bom => {}
            TokenKind::Ident if !seen_name => seen_name = true,
            _ => return false,
        }
    }
    true
}

/// Scans from just after `Процедура`/`Функция` through its matching
/// `КонецПроцедуры`/`КонецФункции`.
///
/// Returns `Ok(Some(member))` for an exported method, `Ok(None)` for a private
/// method, and `None` (outer `Option`) to bail out to the full parser.
fn scan_method(
    text: &str,
    stream: &mut TokenStream<'_>,
    decl_start: usize,
    closer: TokenKind,
) -> Option<Option<ExportedMember>> {
    let (name_kind, name_span) = stream.next_sig()?;
    if name_kind != TokenKind::Ident {
        return None;
    }
    let (lparen_kind, _) = stream.next_sig()?;
    if lparen_kind != TokenKind::LParen {
        return None;
    }

    // Strictly validate BSL parameter-list syntax (`[Знач] Имя [= Литерал]`,
    // comma-separated) so malformed headers like `Процедура Ф(А Б) Экспорт`
    // fall back to the full parser's recovery instead of trusting paren balance.
    if !consume_param_list(stream) {
        return None;
    }

    let is_export = if matches!(stream.peek_sig(), Some((TokenKind::KwExport, _))) {
        let _ = stream.next_sig();
        true
    } else {
        false
    };

    // Skip method body until matching closer, tracking `#Если` nesting so a torn
    // preprocessor crossing the method boundary triggers fallback.
    let mut pre_if_depth = 0usize;
    let mut prev_body_sig: Option<TokenKind> = None;
    let decl_end = loop {
        let (kind, span) = stream.next_sig()?;
        if kind == TokenKind::Error {
            return None;
        }
        // Field accesses (`Объект.КонецПроцедуры`) and goto labels (`~КонецПроцедуры:`)
        // can reuse method boundary keywords as names; delegate to `ItemTree`.
        if matches!(prev_body_sig, Some(TokenKind::Dot | TokenKind::Tilde))
            && matches!(
                kind,
                TokenKind::KwProcedure
                    | TokenKind::KwFunction
                    | TokenKind::KwEndProcedure
                    | TokenKind::KwEndFunction
            )
        {
            return None;
        }
        match kind {
            // Extension `#Удаление`/`#Вставка` inside a method body can swallow the
            // method terminator when unclosed; delegate to the full parser.
            TokenKind::PreInsert
            | TokenKind::PreEndInsert
            | TokenKind::PreDelete
            | TokenKind::PreEndDelete => return None,
            TokenKind::PreIf => pre_if_depth += 1,
            TokenKind::PreEndIf => {
                if pre_if_depth == 0 {
                    return None;
                }
                pre_if_depth -= 1;
            }
            k if k == closer => {
                if pre_if_depth != 0 {
                    return None;
                }
                break span.end;
            }
            TokenKind::KwProcedure
            | TokenKind::KwFunction
            | TokenKind::KwEndProcedure
            | TokenKind::KwEndFunction => return None,
            _ => {}
        }
        prev_body_sig = Some(kind);
    };

    if !is_export {
        return Some(None);
    }

    let name_str = &text[name_span.clone()];
    let name = Name::new(name_str);
    let name_lower = SmolStr::new(name_str.fold_lower());
    Some(Some(ExportedMember {
        name,
        name_lower,
        name_range: to_text_range(name_span),
        source_range: to_text_range(decl_start..decl_end),
    }))
}

/// Consumes the parameter list body after `(` through its closing `)`.
/// Returns `false` on any syntax error or non-literal default expression.
fn consume_param_list(stream: &mut TokenStream<'_>) -> bool {
    if matches!(stream.peek_sig(), Some((TokenKind::RParen, _))) {
        let _ = stream.next_sig();
        return true;
    }

    loop {
        if matches!(stream.peek_sig(), Some((TokenKind::KwVal, _))) {
            let _ = stream.next_sig();
        }
        let Some((TokenKind::Ident, _)) = stream.next_sig() else {
            return false;
        };
        if matches!(stream.peek_sig(), Some((TokenKind::Eq, _))) {
            let _ = stream.next_sig();
            if !consume_literal_value(stream) {
                return false;
            }
        }
        match stream.next_sig() {
            Some((TokenKind::Comma, _)) => continue,
            Some((TokenKind::RParen, _)) => return true,
            _ => return false,
        }
    }
}

fn consume_literal_value(stream: &mut TokenStream<'_>) -> bool {
    match stream.next_sig() {
        Some((TokenKind::Plus | TokenKind::Minus, _)) => {
            matches!(stream.next_sig(), Some((TokenKind::Decimal | TokenKind::Float, _)))
        }
        Some((
            TokenKind::Decimal
            | TokenKind::Float
            | TokenKind::String
            | TokenKind::Date
            | TokenKind::KwTrue
            | TokenKind::KwFalse
            | TokenKind::KwUndefined
            | TokenKind::KwNull,
            _,
        )) => true,
        _ => false,
    }
}

/// Scans from just after `Перем`/`Var` through the optional `;`, appending any
/// exported variables with exact declaration ranges.
fn scan_var_decl(
    text: &str,
    stream: &mut TokenStream<'_>,
    decl_start: usize,
    out: &mut Vec<ExportedMember>,
) -> Option<()> {
    let mut vars: smallvec::SmallVec<[(Range<usize>, bool); 4]> = smallvec::SmallVec::new();
    let mut decl_end: usize;

    loop {
        let (name_kind, name_span) = stream.next_sig()?;
        if name_kind != TokenKind::Ident {
            return None;
        }
        decl_end = name_span.end;

        let is_export = if let Some((TokenKind::KwExport, exp_span)) = stream.peek_sig() {
            let _ = stream.next_sig();
            decl_end = exp_span.end;
            true
        } else {
            false
        };
        vars.push((name_span, is_export));

        match stream.peek_sig() {
            Some((TokenKind::Comma, _)) => {
                let _ = stream.next_sig();
            }
            Some((TokenKind::Semicolon, semi_span)) => {
                let _ = stream.next_sig();
                decl_end = semi_span.end;
                break;
            }
            Some((TokenKind::Error, _)) => {
                return None;
            }
            _ => break,
        }
    }

    let source_range = to_text_range(decl_start..decl_end);
    for (name_span, is_export) in vars {
        if is_export {
            let name_str = &text[name_span.clone()];
            out.push(ExportedMember {
                name: Name::new(name_str),
                name_lower: SmolStr::new(name_str.fold_lower()),
                name_range: to_text_range(name_span),
                source_range,
            });
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use syntax::ast::{self, AstNode};

    fn via_item_tree(text: &str) -> FileExportedMembers {
        let parse = parser::parse(text);
        let file = ast::SourceFile::cast(parse.syntax_node()).expect("source file");
        let mut tree = crate::ItemTree::default();
        crate::item_tree::lower::lower_module_items_into(&file, &mut tree);
        from_item_tree(&tree)
    }

    #[test]
    fn fast_path_matches_item_tree_on_valid_modules() {
        let cases = [
            // Empty and no-export modules short-circuit before lexing.
            "",
            "Перем Локальная;\nПроцедура Скрытая()\nКонецПроцедуры\n",
            // Mixed RU/EN, async, annotations, multiline defaults, multi-var exports.
            "// Документация\n\
             &НаСервере\n\
             Перем Внешняя1 Экспорт, Скрытая, Внешняя2 Экспорт;\n\
             Перем БезТочкиСЗапятой Экспорт\n\n\
             #Область ПрограммныйИнтерфейс\n\
             // Комментарий с КонецПроцедуры и \"Функция Ф() Экспорт\"\n\
             &НаСервереБезКонтекста\n\
             &Перед(\"Оригинал\")\n\
             Асинх Функция Первая(\n\
                 Знач Парам1 = \"КонецФункции\",\n\
                 Парам2 = Неопределено\n\
             ) Экспорт\n\
                 #Если Сервер Тогда\n\
                     Текст = \"Процедура ВнутриСтроки() Экспорт КонецПроцедуры\";\n\
                 #КонецЕсли\n\
                 Возврат Парам1;\n\
             КонецФункции\n\n\
             Procedure SecondExport(Val X) Export\n\
                 // Procedure InsideComment() Export\n\
             EndProcedure\n\
             #КонецОбласти\n\n\
             Процедура Приватная()\n\
             КонецПроцедуры\n\n\
             // Код модуля\n\
             Внешняя1 = 1;\n",
            // Uppercase / mixed case Cyrillic and ASCII export keywords.
            "Функция Верхний() ЭКСПОРТ\nКонецФункции\nFunction MixedCase() ExPoRt\nEndFunction\n",
            // Historic Cyrillic simple-fold letter in `Экспорт` (U+1C83 for `с`).
            "Перем Цена Эк\u{1C83}порт;\n",
        ];

        for (idx, code) in cases.iter().enumerate() {
            let fast = scan_exported_members(code)
                .unwrap_or_else(|| panic!("case {idx} should succeed without parser fallback"));
            let expected = via_item_tree(code);
            assert_eq!(fast, expected, "case {idx} diverged from ItemTree");
        }
    }

    #[test]
    fn ambiguous_or_malformed_constructs_fall_back_to_item_tree() {
        let fallback_cases = [
            // Torn `#Если` around annotations.
            "#Если Сервер Тогда\n&НаСервере\n#Иначе\n&НаКлиенте\n#КонецЕсли\n\
             Процедура Разорванная() Экспорт\nКонецПроцедуры\n",
            // Region between annotation and declaration.
            "&НаКлиенте\n#Область Р\nПерем Х Экспорт;\n#КонецОбласти\n",
            // Torn `#Если` crossing method end.
            "Процедура РазорванныйКонец() Экспорт\n\
             #Если Сервер Тогда\n\
             КонецПроцедуры\n\
             #Иначе\n\
             КонецПроцедуры\n\
             #КонецЕсли\n",
            // Unclosed procedure.
            "Процедура Незакрытая() Экспорт\n    А = 1;\n",
            // Reserved keyword as method name.
            "Процедура Если() Экспорт\nКонецПроцедуры\n",
            // Field access with reserved keyword inside body.
            "Процедура СПолем() Экспорт\n    Х = А.КонецПроцедуры;\nКонецПроцедуры\n",
            // Field access with reserved keyword at top level.
            "Процедура Обычная() Экспорт\nКонецПроцедуры\nА.Перем = 1;\n",
            // Declaration on the same line as `#Область` header.
            "#Область Интерфейс Процедура НаТойЖеСтроке() Экспорт\nКонецПроцедуры\n",
            // Opaque `#Удаление` and `#Вставка` blocks (parser keeps them as raw tokens).
            "#Удаление\nПроцедура Убрана() Экспорт\nКонецПроцедуры\n#КонецУдаления\n",
            "#Вставка\nПроцедура Вставлена() Экспорт\nКонецПроцедуры\n#КонецВставки\n",
            // Missing comma in parameter list (parser stops param_list before `Экспорт`).
            "Процедура Расчёт(Первый Второй) Экспорт\nКонецПроцедуры\n",
            // Torn `#Если` containing an incomplete statement alongside a method.
            "#Если Клиент Тогда\nПроцедура А() Экспорт\nКонецПроцедуры\nЕсли Х Тогда\n#Иначе\nКонецЕсли;\n#КонецЕсли\n",
            // Top-level `#Если` whose inner method makes the outer group torn.
            "#Если Не Сервер Тогда\nПроцедура Лишняя() Экспорт\n#Если Клиент Тогда\nСообщить(\n#Иначе\nПредупреждение(\n#КонецЕсли\n1);\nКонецПроцедуры\n#КонецЕсли\n",
            // Unclosed `#Удаление` inside a method body swallowing `КонецПроцедуры`.
            "Процедура Локальная()\n#Удаление\nХ = 1;\nКонецПроцедуры\nПроцедура После() Экспорт\nКонецПроцедуры\n",
            // Incomplete top-level expression followed by a declaration keyword.
            "Х =\nПроцедура Ложная() Экспорт\nКонецПроцедуры\n",
            // Malformed annotation parameter list (parser rejects annotation wrapper).
            "&Перед(\"А\" \"Б\")\nПроцедура Тест() Экспорт\nКонецПроцедуры\n",
            // Goto/label whose name coincides with the enclosing method's closer.
            "Процедура П() Экспорт\nПерейти ~КонецПроцедуры;\n~КонецПроцедуры:\nВозврат;\nКонецПроцедуры\n",
        ];

        for (idx, code) in fallback_cases.iter().enumerate() {
            assert!(
                scan_exported_members(code).is_none(),
                "fallback case {idx} should return None and delegate to ItemTree"
            );
        }
        // Verify that the parser's own `ItemTree` behavior matches expectations on
        // opaque/malformed inputs that the fast scanner deliberately delegates.
        assert!(via_item_tree(
            "#Удаление\nПроцедура Убрана() Экспорт\nКонецПроцедуры\n#КонецУдаления\n"
        )
        .methods
        .is_empty());
        assert!(via_item_tree("Процедура Расчёт(Первый Второй) Экспорт\nКонецПроцедуры\n")
            .methods
            .is_empty());
        assert!(via_item_tree("Х =\nПроцедура Ложная() Экспорт\nКонецПроцедуры\n")
            .methods
            .is_empty());
        let bad_ann = "&Перед(\"А\" \"Б\")\nПроцедура Тест() Экспорт\nКонецПроцедуры\n";
        assert_eq!(
            usize::from(via_item_tree(bad_ann).methods[0].source_range.start()),
            bad_ann.find("Процедура").unwrap()
        );
        let label_closer = "Процедура П() Экспорт\nПерейти ~КонецПроцедуры;\n~КонецПроцедуры:\nВозврат;\nКонецПроцедуры";
        assert_eq!(
            usize::from(via_item_tree(label_closer).methods[0].source_range.end()),
            label_closer.len()
        );
    }

    #[test]
    fn byte_prefilter_detects_bilingual_export_case_insensitively() {
        assert!(!contains_export_keyword_bytes(b""));
        assert!(!contains_export_keyword_bytes("Процедура Тест() КонецПроцедуры".as_bytes()));
        assert!(contains_export_keyword_bytes("Экспорт".as_bytes()));
        assert!(contains_export_keyword_bytes("экспорт".as_bytes()));
        assert!(contains_export_keyword_bytes("ЭКСПОРТ".as_bytes()));
        assert!(contains_export_keyword_bytes("ЭксПорТ".as_bytes()));
        assert!(contains_export_keyword_bytes("Export".as_bytes()));
        assert!(contains_export_keyword_bytes("eXpOrT".as_bytes()));
    }
}
