//! Syntax-level queries for BSL snippets and standalone SDBL query text.
//!
//! Keeps direct `lexer`/`parser` usage inside the `ide` layer so entrypoint
//! crates (such as `mcp-server`) do not reach across the layer boundary.

use syntax::{SyntaxElement, SyntaxKind, SyntaxNode, TextSize};

fn inside_method(node: &SyntaxNode) -> bool {
    node.ancestors()
        .skip(1)
        .any(|a| matches!(a.kind(), SyntaxKind::PROCEDURE_DEF | SyntaxKind::FUNCTION_DEF))
}

/// Whether `code` contains module-level declarations or compilation directives
/// (`Процедура`/`Функция`, annotations, `&` compiler directives).
///
/// Preprocessor directives (`#Область`, `#Если`, `#Вставка`, `#Удаление`) are valid
/// inside method bodies as well as at module scope, so they do not trigger this check.
pub fn has_module_syntax(code: &str) -> bool {
    let root = parser::parse(code).syntax_node();
    root.descendants().any(|node| {
        matches!(
            node.kind(),
            SyntaxKind::PROCEDURE_DEF
                | SyntaxKind::FUNCTION_DEF
                | SyntaxKind::ANNOTATION
                | SyntaxKind::COMPILER_DIRECTIVE
        )
    })
}

/// Byte offsets of every syntax error reported by the BSL parser for `code`.
pub fn parse_error_starts(code: &str) -> Vec<TextSize> {
    parser::parse(code).errors().iter().map(|error| error.range().start()).collect()
}

/// Where a snippet belongs in `host`: right after the host's last top-level
/// method so earlier methods keep their offsets and trailing module code stays
/// last. A host without methods takes it after its top-level module variables,
/// or at offset `0`.
pub fn insertion_offset(host: &str) -> usize {
    let root = parser::parse(host).syntax_node();
    let last_method = root
        .descendants()
        .filter(|n| matches!(n.kind(), SyntaxKind::PROCEDURE_DEF | SyntaxKind::FUNCTION_DEF))
        .filter(|n| !inside_method(n))
        .map(|n| n.text_range().end())
        .max();
    let last_variable = || {
        root.descendants()
            .filter(|n| n.kind() == SyntaxKind::VAR_DEF && !inside_method(n))
            .map(|n| n.text_range().end())
            .max()
    };
    last_method.or_else(last_variable).map(usize::from).unwrap_or(0)
}

/// Whether `code` declares module-level variables (`Перем`), excluding local
/// declarations inside procedures or functions.
pub fn declares_variables(code: &str) -> bool {
    parser::parse(code)
        .syntax_node()
        .descendants()
        .any(|n| n.kind() == SyntaxKind::VAR_DEF && !inside_method(&n))
}

/// A bare `Возврат;` holds only tokens; `Возврат <выражение>;` holds the expression node.
pub(crate) fn node_returns_value(node: &SyntaxNode) -> bool {
    node.descendants()
        .filter(|n| n.kind() == SyntaxKind::RETURN_STMT)
        .any(|ret| ret.children().next().is_some())
}

/// Whether `code` contains a `Возврат`/`Return` statement with a value expression.
pub fn returns_value(code: &str) -> bool {
    node_returns_value(&parser::parse(code).syntax_node())
}

/// Whether the first non-trivia member of an SDBL query starts with `ВЫБРАТЬ`/`SELECT`.
///
/// The node kind alone is not enough: a member opened by a clause keyword (`ГДЕ 1`)
/// still produces an error-marked `SDBL_SELECT_QUERY`, so the leading token must
/// spell `ВЫБРАТЬ` or `SELECT`.
pub fn first_sdbl_member_is_select(query: &str) -> bool {
    let parsed = parser::parse_sdbl(query);
    let root = parsed.syntax_node();
    let Some(SyntaxElement::Node(member)) =
        root.children_with_tokens().find(|element| !element.kind().is_trivia())
    else {
        return false;
    };
    if member.kind() != SyntaxKind::SDBL_SELECT_QUERY {
        return false;
    }
    member
        .descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .find(|token| !token.kind().is_trivia())
        .is_some_and(|token| {
            stdx::case::eq_ignore_case(token.text(), "ВЫБРАТЬ")
                || stdx::case::eq_ignore_case(token.text(), "SELECT")
        })
}

/// Whether `name` is a valid BSL/SDBL query parameter identifier.
pub fn is_valid_sdbl_param_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || lexer::is_identifier_letter(first))
        && chars.all(|c| c == '_' || c.is_ascii_digit() || lexer::is_identifier_letter(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippet_helpers_detect_module_syntax_vars_and_return_values() {
        assert!(!has_module_syntax("Текст = \"Процедура &НаСервере\"; // Функция"));
        assert!(!has_module_syntax("#Область Тест\nА = 1;\n#КонецОбласти"));
        assert!(has_module_syntax("Процедура Тест()\nКонецПроцедуры"));
        assert!(has_module_syntax("&НаСервере"));
        assert!(declares_variables("Перем А;"));
        assert!(declares_variables("#Если Сервер Тогда\nПерем А;\n#КонецЕсли"));
        assert!(!declares_variables("А = 1;"));
        assert!(!declares_variables("Процедура П()\nПерем Локальная;\nКонецПроцедуры"));
        assert!(!declares_variables(
            "Функция Ф()\n#Если Сервер Тогда\nПерем Локальная;\n#КонецЕсли\nВозврат 1;\nКонецФункции"
        ));
        assert!(returns_value("Возврат 1;"));
        assert!(!returns_value("Возврат;"));
    }

    #[test]
    fn sdbl_helpers_validate_select_and_param_names() {
        assert!(first_sdbl_member_is_select("ВЫБРАТЬ 1"));
        assert!(first_sdbl_member_is_select("select 1"));
        assert!(!first_sdbl_member_is_select("ГДЕ 1"));
        assert!(is_valid_sdbl_param_name("ДатаНачала"));
        assert!(is_valid_sdbl_param_name("_param1"));
        assert!(!is_valid_sdbl_param_name("1param"));
        assert!(!is_valid_sdbl_param_name(""));
    }
}
