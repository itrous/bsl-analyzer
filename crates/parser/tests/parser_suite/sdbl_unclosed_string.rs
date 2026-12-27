//! A string of a query text that is opened and never closed.
//!
//! Such a string takes the text to its end, so whatever should have closed the
//! constructs around it is inside the string. One quote is missing, and one
//! error says so, at the quote that opens the string.

use parser::parse_sdbl;
use syntax::SyntaxKind;

const SOURCE: &str = "ИЗ Справочник.Валюты КАК Т";

/// The text of each error with where in `query` it stands.
fn errors(query: &str) -> Vec<(String, usize)> {
    parse_sdbl(query)
        .errors()
        .iter()
        .map(|error| (error.message().to_string(), usize::from(error.range().start())))
        .collect()
}

fn assert_one_error_at(query: &str, opening: usize) {
    let errors = errors(query);
    assert_eq!(errors, [("Не закрыт строковый литерал".to_string(), opening)], "`{query}`");
}

#[test]
fn an_unclosed_string_is_reported_at_its_opening_quote() {
    for string in ["\"абв", "\"", "\"абв\"\"", "\"\"\"", "\"абв\n\t|где", "\"абв УПОРЯДОЧИТЬ ПО А"]
    {
        let query = format!("ВЫБРАТЬ Т.Код КАК А {SOURCE} ГДЕ Т.Код = {string}");
        assert_one_error_at(&query, query.find('"').unwrap());
    }
}

#[test]
fn an_error_of_the_string_covers_the_closers_it_took() {
    for query in [
        format!("ВЫБРАТЬ \"абв КАК А {SOURCE}"),
        format!("ВЫБРАТЬ Т.Код {SOURCE} ГДЕ (Т.Код = \"абв)"),
        format!("ВЫБРАТЬ Т.Код {SOURCE} ГДЕ Т.Код В (1, \"абв)"),
        format!("ВЫБРАТЬ Т.Код {SOURCE} ГДЕ Т.Код МЕЖДУ \"абв И 2"),
        format!("ВЫБРАТЬ Т.Код {SOURCE} ГДЕ Т.Код ПОДОБНО \"абв СПЕЦСИМВОЛ 1"),
        format!("ВЫБРАТЬ ПОДСТРОКА(\"абв, 1, 2) КАК А {SOURCE}"),
        format!("ВЫБРАТЬ ВЫРАЗИТЬ(\"абв КАК СТРОКА(10)) КАК А {SOURCE}"),
        format!("ВЫБРАТЬ ВЫБОР КОГДА Т.Код = \"абв ТОГДА 1 КОНЕЦ КАК А {SOURCE}"),
        format!("ВЫБРАТЬ ВЫБОР КОГДА Т.Код = 1 ТОГДА \"абв КОНЕЦ КАК А {SOURCE}"),
        format!("ВЫБРАТЬ В.А ИЗ (ВЫБРАТЬ \"абв КАК А {SOURCE}) КАК В; ВЫБРАТЬ 1"),
        "ВЫБРАТЬ Т.Код ИЗ РегистрСведений.Курсы.СрезПоследних(, Код = \"абв) КАК Т".to_string(),
    ] {
        assert_one_error_at(&query, query.find('"').unwrap());
    }
}

/// Only what is missing at the end belongs to the string: a fault before it is
/// a fault of its own.
#[test]
fn an_error_before_the_string_is_still_reported() {
    let query = format!("ВЫБРАТЬ (Т.Код + ) КАК А {SOURCE} ГДЕ (Т.Код = \"абв)");
    let errors = errors(&query);
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert_eq!(errors[0].1, query.find(')').unwrap(), "{errors:?}");
    assert_eq!(
        errors[1],
        ("Не закрыт строковый литерал".to_string(), query.find('"').unwrap()),
        "{errors:?}"
    );
}

/// A block in braces is first tried as a join. The string ends that attempt, and the attempt
/// leaves nothing behind: the block is taken as it stands, and the closing paren it swallowed
/// is reported as before.
#[test]
fn a_string_met_in_an_attempt_does_not_silence_the_rest() {
    let query =
        "ВЫБРАТЬ В.А ИЗ (ВЫБРАТЬ Т.А ИЗ С КАК Т {ЛЕВОЕ СОЕДИНЕНИЕ Б КАК Б ПО Б.К = \"абв}) КАК В";
    let errors = errors(query);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].1, query.len(), "{errors:?}");
}

#[test]
fn an_unclosed_string_keeps_its_node() {
    let query = format!("ВЫБРАТЬ Т.Код {SOURCE} ГДЕ Т.Код = \"абв");
    let tree = parse_sdbl(&query).syntax_node();
    let string = tree
        .descendants()
        .find(|node| node.kind() == SyntaxKind::SDBL_MULTI_STRING)
        .expect("the string keeps its node");
    assert_eq!(string.text().to_string(), "\"абв");
    assert_eq!(tree.text().to_string(), query);
}

#[test]
fn a_closed_string_is_not_reported() {
    for string in
        ["\"\"", "\"абв\"", "\"\"\"\"", "\"а\"\"б\"", "\"\"\"абв\"\"\"", "\"абв\n\t|где\""]
    {
        for query in [
            format!("ВЫБРАТЬ Т.Код КАК А {SOURCE} ГДЕ Т.Код = {string}"),
            format!("ВЫБРАТЬ {string} КАК А, {string} КАК Б {SOURCE} ГДЕ Т.Код В ({string}, {string}) И ИСТИНА"),
        ] {
            assert_eq!(errors(&query), [], "`{query}`");
        }
    }
    assert_eq!(errors("ВЫБРАТЬ 1 КАК А // \"не строка, а комментарий"), []);
}

/// If error recovery consumed the opening quote of a closed string, the remaining
/// closing quote is not a new unclosed string and must not silence later errors;
/// if the string itself was unclosed, its remaining body still reports it.
#[test]
fn a_leftover_closing_quote_does_not_open_an_unclosed_string() {
    let query = "SELECT TOP \"\" AS F; SELECT (1";
    let errs = errors(query);
    assert!(
        !errs.iter().any(|(msg, _)| msg == "Не закрыт строковый литерал"),
        "unexpected unclosed-string error: {errs:?}"
    );
    assert!(
        errs.iter().any(|(_, at)| *at == query.len()),
        "expected missing ')' at end of second query: {errs:?}"
    );

    let unclosed = errors("SELECT TOP \"abc");
    assert!(
        unclosed.iter().any(|(msg, _)| msg == "Не закрыт строковый литерал"),
        "expected unclosed-string error after TOP recovery: {unclosed:?}"
    );
}
