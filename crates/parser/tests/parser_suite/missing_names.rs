//! Names and parentheses a finished declaration, loop or jump cannot do without.

use parser::parse;
use parser_error::ParseError;

const PROCEDURE_NAME: &str = "ожидалось имя процедуры";
const FUNCTION_NAME: &str = "ожидалось имя функции";
const PARAMETERS: &str = "ожидался список параметров в скобках";
const LOOP_VARIABLE: &str = "ожидалось имя переменной цикла";
const TILDE: &str = "ожидался знак '~' перед именем метки";
const LABEL: &str = "ожидалось имя метки";

/// The messages of `text` with the text each of them stands in front of.
fn reports(text: &str) -> Vec<(&'static str, &str)> {
    parse(text)
        .errors()
        .iter()
        .map(|error| {
            let ParseError::Custom { message, .. } = error.structured() else {
                panic!("`{text}`: {error:?}");
            };
            let start = usize::from(error.range().start());
            (*message, text[start..].split_whitespace().next().unwrap_or(""))
        })
        .collect()
}

fn in_procedure(statements: &str) -> String {
    format!("Процедура П()\n\t{statements}\nКонецПроцедуры\n")
}

#[test]
fn a_method_without_a_name_is_reported() {
    for (text, expected) in [
        ("Процедура ()\nКонецПроцедуры", (PROCEDURE_NAME, "()")),
        ("Процедура КонецПроцедуры", (PROCEDURE_NAME, "КонецПроцедуры")),
        ("Процедура ;\nКонецПроцедуры", (PROCEDURE_NAME, ";")),
        ("&НаКлиенте\nАсинх Процедура () Экспорт\nКонецПроцедуры", (PROCEDURE_NAME, "()")),
        ("Функция (А, Б)\n\tВозврат А;\nКонецФункции", (FUNCTION_NAME, "(А,")),
        ("Function ()\nEndFunction", (FUNCTION_NAME, "()")),
        ("Процедура\n#Если Сервер Тогда\n#КонецЕсли\nКонецПроцедуры", (PROCEDURE_NAME, "#Если")),
        ("Процедура\n#Если Сервер Тогда\n;\n#КонецЕсли\nКонецПроцедуры", (PROCEDURE_NAME, "#Если")),
        (
            "Процедура\n#Удаление\nИмя1()\n#КонецУдаления\n;\nКонецПроцедуры",
            (PROCEDURE_NAME, "#Удаление"),
        ),
    ] {
        assert_eq!(reports(text), [expected], "`{text}`");
    }
}

#[test]
fn a_method_without_a_parameter_list_is_reported() {
    for (text, expected) in [
        ("Процедура Имя\nКонецПроцедуры", (PARAMETERS, "КонецПроцедуры")),
        ("Процедура Имя Экспорт\n\tА = 1;\nКонецПроцедуры", (PARAMETERS, "Экспорт")),
        ("Функция Имя // комментарий\n\tВозврат 1;\nКонецФункции", (PARAMETERS, "Возврат")),
        ("Procedure Name\nEndProcedure", (PARAMETERS, "EndProcedure")),
    ] {
        assert_eq!(reports(text), [expected], "`{text}`");
    }
}

#[test]
fn a_loop_without_a_variable_is_reported() {
    for (statements, expected) in [
        ("Для Каждого Из Б Цикл\n\tКонецЦикла;", (LOOP_VARIABLE, "Из")),
        ("Для = 1 По 5 Цикл\n\tКонецЦикла;", (LOOP_VARIABLE, "=")),
        ("For Each In B Do\n\tEndDo;", (LOOP_VARIABLE, "In")),
        ("For = 1 To 5 Do\n\tEndDo;", (LOOP_VARIABLE, "=")),
    ] {
        assert_eq!(reports(&in_procedure(statements)), [expected], "`{statements}`");
    }
}

#[test]
fn a_finished_jump_without_its_label_is_reported() {
    for (statements, expected) in [
        ("Перейти М;", (TILDE, "М;")),
        ("Если А Тогда Перейти М КонецЕсли;", (TILDE, "М")),
        ("Goto M;", (TILDE, "M;")),
        ("Перейти ~;", (LABEL, ";")),
        ("Перейти;", (LABEL, ";")),
    ] {
        assert_eq!(reports(&in_procedure(statements)), [expected], "`{statements}`");
    }
}

/// Directives between the header and the body belong to the body, and it is no
/// reason to keep silent about the header.
#[test]
fn a_body_that_starts_with_a_directive_does_not_hide_the_hole() {
    for (directive, body) in [
        ("#Если", "#Если Сервер Тогда\n\tА = 1;\n#КонецЕсли"),
        ("#Если", "#Если Сервер Тогда\n\tА = 1;\n#Иначе\n\tБ = 1;\n#КонецЕсли"),
        ("#Если", "#Если Сервер Тогда\n#Область Х\n\tА = 1;\n#КонецОбласти\n#КонецЕсли"),
        ("#Вставка", "#Вставка\n\tА = 1;\n#КонецВставки"),
        ("#Удаление", "#Удаление\n\tА = 1;\n#КонецУдаления"),
        ("#Область", "#Область Х\n\tА = 1;\n#КонецОбласти"),
    ] {
        let text = format!("Процедура Имя\n{body}\nКонецПроцедуры");
        assert_eq!(reports(&text), [(PARAMETERS, directive)], "`{text}`");
    }
}

/// The part that seems missing stands in a branch or behind the directives.
#[test]
fn a_header_torn_by_directives_is_not_reported() {
    for text in [
        "#Если Сервер Тогда\nФункция\n#Иначе\nАсинх Функция\n#КонецЕсли\nИмя()\n\tВозврат 1;\nКонецФункции",
        "Процедура\n#Удаление\nИмя1()\n#КонецУдаления\n#Вставка\nИмя2()\n#КонецВставки\nКонецПроцедуры",
        "Процедура\n#Если Сервер Тогда\nИмя1()\n#Иначе\nИмя2()\n#КонецЕсли\nКонецПроцедуры",
        "Процедура Имя\n#Удаление\n(А)\n#КонецУдаления\n#Вставка\n(Б)\n#КонецВставки\n\tА = 1;\nКонецПроцедуры",
        "#Если Сервер Тогда\nПроцедура Имя1\n#Иначе\nПроцедура Имя2\n#КонецЕсли\n(А)\nКонецПроцедуры",
        "Процедура Имя\n#Если Сервер Тогда\n(А)\n#Иначе\n(Б)\n#КонецЕсли\n\tА = 1;\nКонецПроцедуры",
        "Процедура\n#Область Заголовок\nОбработать()\n#КонецОбласти\nКонецПроцедуры",
        "Процедура Имя\n#Область Заголовок\n(А)\n#КонецОбласти\nКонецПроцедуры",
        "Процедура\n#Если Не ВебКлиент Тогда\nОбычная()\n#ИначеЕсли Не ТонкийКлиент Тогда\nДляВеб()\n#КонецЕсли\nКонецПроцедуры",
        "Процедура Имя\n#Если Не ВебКлиент Тогда\n(А)\n#ИначеЕсли Не ТонкийКлиент Тогда\n(Б)\n#КонецЕсли\nКонецПроцедуры",
        "Процедура\n#Если Сервер Тогда\n#Вставка\n#Вставка\n#Иначе\n#Вставка\n#КонецЕсли\n#КонецВставки\n#КонецВставки\n;\nКонецПроцедуры",
    ] {
        let parse = parse(text);
        let missing = [PROCEDURE_NAME, FUNCTION_NAME, PARAMETERS];
        assert!(
            parse.errors().iter().all(|error| !matches!(error.structured(),
                ParseError::Custom { message, .. } if missing.contains(message))),
            "`{text}`: {:?}",
            parse.errors()
        );
    }
}

/// The report costs nothing around it: what follows in the construct, in the
/// one that holds it and in the next method is read as if the hole were filled.
#[test]
fn a_hole_costs_only_its_own_report() {
    let text = "Процедура Первая Экспорт\n\
                \tЕсли А Тогда\n\
                \t\tДля Каждого Из Б Цикл\n\
                \t\t\tПерейти М;\n\
                \t\tКонецЦикла;\n\
                \tКонецЕсли;\n\
                КонецПроцедуры\n\
                Функция ()\n\
                \tВозврат 1;\n\
                КонецФункции\n\
                Процедура Последняя()\n\
                КонецПроцедуры\n";
    let messages: Vec<_> = reports(text).into_iter().map(|(message, _)| message).collect();
    assert_eq!(messages, [PARAMETERS, LOOP_VARIABLE, TILDE, FUNCTION_NAME]);

    let tree = parse(text).syntax_node();
    let kinds: Vec<_> = tree.children().map(|node| node.kind()).collect();
    use syntax::SyntaxKind::{FUNCTION_DEF, PROCEDURE_DEF};
    assert_eq!(kinds, [PROCEDURE_DEF, FUNCTION_DEF, PROCEDURE_DEF]);
}

#[test]
fn many_holes_in_a_row_get_one_report_each() {
    let count = 20_000;
    let jumps = "Перейти М;\n".repeat(count);
    assert_eq!(reports(&in_procedure(&jumps)).len(), count);
    let methods = "Процедура ()\nКонецПроцедуры\n".repeat(count);
    assert_eq!(reports(&methods).len(), count);
    let broken_gotos = format!("Procedure P()\n{}EndProcedure", "Goto M(1 2\n".repeat(count));
    assert!(parse(&broken_gotos).has_errors());
}

#[test]
fn many_sibling_preproc_ifs_do_not_hide_missing_parameters() {
    let body = "#Если Сервер Тогда\nА();\n#КонецЕсли\n".repeat(129);
    let text = format!("Процедура П\n{body}КонецПроцедуры");
    assert_eq!(reports(&text), [(PARAMETERS, "#Если")]);
}

/// The line at the end of the input is still being typed: only the word that
/// closes the method is missing there.
#[test]
fn an_unfinished_line_at_the_end_is_not_reported() {
    for text in [
        "Процедура",
        "Процедура Имя",
        "Асинх Функция Имя",
        "Процедура П()\n\tПерейти",
        "Процедура П()\n\tПерейти ~",
        "Процедура П()\n\tПерейти М",
    ] {
        let parse = parse(text);
        let missing: Vec<_> = parse.errors().iter().map(|error| error.structured()).collect();
        assert!(matches!(missing[..], [ParseError::Expected { .. }]), "`{text}`: {missing:?}");
    }
}

#[test]
fn a_filled_or_deliberately_free_position_is_not_reported() {
    for text in [
        "Процедура Имя()\nКонецПроцедуры",
        "Процедура Имя // комментарий\n\t(А, Знач Б = 1) Экспорт\nКонецПроцедуры",
        // A keyword in place of the name belongs to a diagnostic of its own.
        "Процедура Если()\nКонецПроцедуры",
        // The name of a parameter and the type after `Новый` stay free.
        "Процедура Имя(Знач)\n\tА = Новый;\nКонецПроцедуры",
        "Процедура П()\n\tПерейти ~М;\n\t~М:\n\tА = 1;\nКонецПроцедуры",
        "Процедура П()\n\tПерейти ~КонецЦикла;\n\t~КонецЦикла:\nКонецПроцедуры",
        // A jump not ended yet does not claim the word of the line below.
        "Процедура П()\n\tПока Истина Цикл\n\t\tПерейти ~\n\tКонецЦикла;\nКонецПроцедуры",
        "Процедура П()\n\tДля Каждого А Из Б Цикл\n\tКонецЦикла;\n\tДля Н = 1 По 5 Цикл\n\tКонецЦикла;\nКонецПроцедуры",
    ] {
        assert_eq!(reports(text), [], "`{text}`");
    }
}

/// A header-level missing-part error must not suppress an error on the body's
/// first invalid statement.
#[test]
fn a_header_error_does_not_hide_an_invalid_first_statement() {
    let text = "Процедура П\n\t1 + 2;\nКонецПроцедуры";
    assert_eq!(reports(text), [(PARAMETERS, "1"), ("ожидался вызов или присваивание", "1")]);
}

/// Without a label the name of the next line is read as one. What is left of its
/// statement is broken as it was, and nothing is added about a tilde it never needed.
#[test]
fn the_next_statement_is_not_a_label_without_a_tilde() {
    for statement in ["А = 1;", "А.Б();", "А[0] = 1;", "Печать(А);", "Найти();"] {
        let text = in_procedure(&format!("Перейти\n\t{statement}"));
        assert!(parse(&text).has_errors(), "`{text}`");
        assert!(
            parse(&text).errors().iter().all(|error| !matches!(error.structured(),
                ParseError::Custom { message, .. } if *message == TILDE)),
            "`{text}`"
        );
    }
    assert_eq!(
        reports(&in_procedure("Перейти\n\tПечать(А);")),
        [("ожидался вызов или присваивание", "(А);")]
    );
    // The rest of a chained call reads as a valid statement, so without the tilde nothing would be said.
    for call in ["Найти(А).Удалить();", "Найти(Объект.Raise).Удалить();"]
    {
        let text = in_procedure(&format!("Перейти\n\t{call}"));
        assert!(
            parse(&text).errors().iter().any(|error| matches!(error.structured(),
                ParseError::Custom { message, .. } if *message == TILDE)),
            "`{text}`"
        );
    }
}
