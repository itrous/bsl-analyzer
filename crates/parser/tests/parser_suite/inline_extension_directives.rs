use expect_test::expect_file;
use syntax::{SyntaxKind, TextRange};

const ISSUE_SOURCE: &str = include_str!("../fixtures/issue150_ext_directives.bsl");

fn canonical_issue_source() -> &'static str {
    r#"Функция ЕстьТакойМетод() Экспорт
	Возврат Истина;
КонецФункции

// Случай 1: директива внутри многострочной строковой константы (текст запроса).
Функция ТекстЗапроса() Экспорт
	Текст = "
	|ВЫБРАТЬ
	|	Т.Ссылка КАК Ссылка,
	|	Т.Договор КАК Договор,
	|	Т.Дата КАК Дата
	|ИЗ
	|	Справочник.Товары КАК Т";
	Возврат Текст;
КонецФункции

// Случай 2: директива внутри многострочного условия.
Функция Проверка(Данные) Экспорт
	Если Не ЗначениеЗаполнено(Данные.Процент)
		И Не Данные.Флаг
		И Данные.Сумма > 0 Тогда
		Возврат Ложь;
	КонецЕсли;
	Возврат Истина;
КонецФункции

// Случай 3: #Удаление внутри списка аргументов вызова.
Функция Собрать(Данные) Экспорт
	Возврат Новый Структура(
		"Ссылка, Дата",
		Данные.НоваяСсылка,
		Данные.Дата);
КонецФункции
"#
}

fn assert_clean_lossless(source: &str) -> syntax::Parse<syntax::SyntaxNode> {
    let parsed = parser::parse(source);
    assert!(!parsed.has_errors(), "unexpected errors: {:?}", parsed.errors());
    assert_eq!(parsed.syntax_node().text().to_string(), source);
    assert!(
        parsed.syntax_node().descendants().all(|node| node.kind() != SyntaxKind::ERROR),
        "clean parse must not hide recovery ERROR nodes"
    );
    parsed
}

#[test]
fn issue_example_is_lossless_and_has_one_complete_literal() {
    let parsed = assert_clean_lossless(ISSUE_SOURCE);
    assert_clean_lossless(canonical_issue_source());
    let root = parsed.syntax_node();

    let query_literals: Vec<_> = root
        .descendants()
        .filter(|node| {
            node.kind() == SyntaxKind::LITERAL && node.text().to_string().contains("Т.Договор")
        })
        .collect();
    assert_eq!(query_literals.len(), 1, "the query must remain one LITERAL");
    let literal = &query_literals[0];
    assert_eq!(
        literal
            .descendants_with_tokens()
            .filter_map(|element| element.into_token())
            .filter(|token| token.kind() == SyntaxKind::STRING_TAIL)
            .count(),
        1,
        "the active closing line must supply the only STRING_TAIL"
    );

    expect_file!["../fixtures/issue150_ext_directives.cst"].assert_eq(&format!("{root:#?}"));
}

#[test]
fn deletion_can_replace_an_operand_and_its_string_tail() {
    let operand = r#"Функция Тест()
    Возврат 1 +
    #Удаление
        2 +
    #КонецУдаления
        3;
КонецФункции"#;
    let parsed = assert_clean_lossless(operand);
    assert_eq!(
        parsed
            .syntax_node()
            .descendants()
            .filter(|node| node.kind() == SyntaxKind::PRE_DELETE_DIR)
            .count(),
        1
    );

    let tail = r#"Функция Тест()
    Текст = "ВЫБРАТЬ
    #Удаление
    |УдаленноеПоле";
    #КонецУдаления
    #Вставка
    |АктивноеПоле";
    #КонецВставки
    Возврат Текст;
КонецФункции"#;
    let parsed = assert_clean_lossless(tail);
    let literal = parsed
        .syntax_node()
        .descendants()
        .find(|node| node.kind() == SyntaxKind::LITERAL)
        .expect("literal");
    let direct_tail_texts: Vec<_> = literal
        .children_with_tokens()
        .filter_map(|element| element.into_token())
        .filter(|token| token.kind() == SyntaxKind::STRING_TAIL)
        .map(|token| token.text().to_string())
        .collect();
    assert_eq!(direct_tail_texts, ["|АктивноеПоле\""]);
    assert!(literal.text().to_string().contains("|УдаленноеПоле\";"));
}

#[test]
fn existing_english_markers_are_case_insensitive_but_marker_text_in_data_is_not_a_directive() {
    let source = r#"Функция Test(Data)
    Text = "SELECT
    |#Insert is data,
    #iNsErT
    |Data.Value AS Value
    #eNdInSeRt
    |FROM Data";
    // #Delete is a comment
    Return New Structure(
        "Value",
        #dElEtE
        Data.OldValue,
        #eNdDeLeTe
        Data.Value);
КонецФункции"#;
    let parsed = assert_clean_lossless(source);
    let tokens: Vec<_> = parsed
        .syntax_node()
        .descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .map(|token| token.kind())
        .collect();
    assert_eq!(tokens.iter().filter(|&&kind| kind == SyntaxKind::PRE_INSERT).count(), 1);
    assert_eq!(tokens.iter().filter(|&&kind| kind == SyntaxKind::PRE_DELETE).count(), 1);
    assert!(tokens.contains(&SyntaxKind::COMMENT));
}

#[test]
fn statement_boundary_directives_keep_their_opaque_nodes() {
    let source = r#"Процедура Тест()
    #Удаление
    А = 1;
    #КонецУдаления
    #Вставка
    Б = 2
    #КонецВставки
    В = 3;
КонецПроцедуры"#;
    let parsed = assert_clean_lossless(source);
    let kinds: Vec<_> = parsed.syntax_node().descendants().map(|node| node.kind()).collect();
    assert!(kinds.contains(&SyntaxKind::PRE_DELETE_DIR));
    assert!(kinds.contains(&SyntaxKind::PRE_INSERT_DIR));
}

#[test]
fn real_syntax_errors_and_malformed_markers_remain_visible() {
    let missing_then = r#"Функция Тест()
    Если Истина
        #Вставка
        И Ложь
        #КонецВставки
        Возврат 1;
    КонецЕсли;
КонецФункции"#;
    assert!(parser::parse(missing_then).has_errors(), "missing Тогда must still be rejected");

    for source in [
        "Функция Тест()\nВозврат 1 #КонецВставки;\nКонецФункции",
        "Функция Тест()\nВозврат 1 + #Удаление 2;\nКонецФункции",
        "Функция Тест()\nВозврат 1 + #Вставка 2;\nКонецФункции",
    ] {
        assert!(parser::parse(source).has_errors(), "malformed marker must be reported: {source}");
    }

    let bad_operator = "Функция Тест()\nВозврат 1\n#Вставка\n+ * 2\n#КонецВставки;\nКонецФункции";
    let parsed = parser::parse(bad_operator);
    let star = bad_operator.find('*').expect("star") as u32;
    assert!(
        parsed.errors().iter().any(|error| {
            let range = error.range();
            range.contains(star.into()) || range == TextRange::empty(star.into())
        }),
        "the genuine error must stay at the original '*' offset: {:?}",
        parsed.errors()
    );
}

fn has_node(parsed: &syntax::Parse<syntax::SyntaxNode>, kind: SyntaxKind) -> bool {
    parsed.syntax_node().descendants().any(|node| node.kind() == kind)
}

#[test]
fn a_replaced_header_shares_the_body_and_the_closer_of_the_base() {
    for (header, closer, kind) in [
        ("Если А Тогда", "КонецЕсли", SyntaxKind::IF_STMT),
        ("Пока А Цикл", "КонецЦикла", SyntaxKind::WHILE_STMT),
        ("Для Каждого Х Из А Цикл", "КонецЦикла", SyntaxKind::FOR_EACH_STMT),
    ] {
        let source = format!(
            "Процедура Тест()\n#Удаление\n{header}\n#КонецУдаления\n#Вставка\n{header}\n\
             #КонецВставки\n    Б = Истина;\n{closer};\n    В = 1;\nКонецПроцедуры"
        );
        let parsed = assert_clean_lossless(&source);
        assert!(!has_node(&parsed, SyntaxKind::PRE_INSERT_DIR), "{source}");
        let construct = parsed
            .syntax_node()
            .descendants()
            .find(|node| node.kind() == kind)
            .unwrap_or_else(|| panic!("no {kind:?} in {source}"));
        let text = construct.text().to_string();
        assert!(text.contains("Б = Истина;") && !text.contains("В = 1;"), "{text}");
    }
}

#[test]
fn a_replaced_header_is_read_inside_another_construct_and_a_conditional() {
    for source in [
        "Процедура Тест()\nЕсли Г Тогда\n#Удаление\nЕсли А Тогда\n#КонецУдаления\n#Вставка\n\
         Если Б Тогда\n#КонецВставки\nВ = 1;\nИначе\nВ = 2;\nКонецЕсли;\nКонецЕсли;\nКонецПроцедуры",
        "Процедура Тест()\n#Если Сервер Тогда\n#Вставка\nД = 1;\nЕсли Б Тогда\n#КонецВставки\n\
         В = 1;\nКонецЕсли;\n#КонецЕсли\nКонецПроцедуры",
    ] {
        let parsed = assert_clean_lossless(source);
        assert!(!has_node(&parsed, SyntaxKind::PRE_INSERT_DIR), "{source}");
    }
}

/// The first insertion opens the construct and the second closes it: neither needs the other
/// text to be read, and both stay opaque.
#[test]
fn a_construct_two_insertions_put_around_the_base_text_stays_opaque() {
    let source = "Процедура Тест()\n#Вставка\nЕсли Б Тогда\n#КонецВставки\nВ = 1;\n#Вставка\n\
                  КонецЕсли;\n#КонецВставки\nКонецПроцедуры";
    let parsed = assert_clean_lossless(source);
    assert!(has_node(&parsed, SyntaxKind::PRE_INSERT_DIR));
    assert!(!has_node(&parsed, SyntaxKind::IF_STMT));
}

#[test]
fn a_replaced_header_without_a_closer_is_reported() {
    let source = "Процедура Тест()\n#Удаление\nЕсли А Тогда\n#КонецУдаления\n#Вставка\n\
                  Если Б Тогда\n#КонецВставки\nВ = 1;\n#Удаление\nКонецЕсли;\n#КонецУдаления\n\
                  КонецПроцедуры";
    assert!(parser::parse(source).has_errors());
}

#[test]
fn coupled_insertions_and_inserted_closers_parse_cleanly() {
    for source in [
        // Insertion 1 opens a loop closed by insertion 2, which also closes the base If and opens
        // a new If closed by the base: both insertions must be parsed as code together.
        "Процедура П()\nЕсли А Тогда\n#Вставка\nПока Б Цикл\n#КонецВставки\nХ = 1;\n#Вставка\n\
         КонецЦикла;\nКонецЕсли;\nЕсли В Тогда\n#КонецВставки\nХ = 2;\nКонецЕсли;\nКонецПроцедуры",
        // Insertion 1 opens an inner If closed by the base; insertion 2 closes the outer base If.
        "Процедура Тест()\nЕсли Х Тогда\n#Вставка\nЕсли Б Тогда\n#КонецВставки\nВ = 1;\n\
         КонецЕсли;\n#Вставка\nКонецЕсли;\n#КонецВставки\nКонецПроцедуры",
        // Bare Return/Raise right before `#КонецВставки` followed by an enclosing closer.
        "Процедура П()\nЕсли А Тогда\nХ = 1;\n#Вставка\nКонецЕсли;\nЕсли Б Тогда\nВозврат\n\
         #КонецВставки\nКонецЕсли;\nКонецПроцедуры",
        "Процедура П()\nЕсли А Тогда\nХ = 1;\n#Вставка\nКонецЕсли;\nЕсли Б Тогда\n\
         ВызватьИсключение\n#КонецВставки\nКонецЕсли;\nКонецПроцедуры",
        // Adjacent string literal segments split across `#КонецВставки`.
        "Процедура П()\nЕсли А Тогда\nХ = 1;\n#Удаление\nТекст = \"старое\"\n#КонецУдаления\n\
         #Вставка\nКонецЕсли;\nЕсли Б Тогда\nТекст = \"новое\"\n#КонецВставки\n\"хвост\";\n\
         КонецЕсли;\nКонецПроцедуры",
        // Unrelated torn `#Если` in the same method must not disable an inserted loop header.
        "Процедура П()\n#Если Сервер Тогда\nЕсли А Тогда\n#Иначе\nЕсли Б Тогда\n#КонецЕсли\n\
         Х = 1;\nКонецЕсли;\n#Удаление\nПока А Цикл\n#КонецУдаления\n#Вставка\nПока Б Цикл\n\
         #КонецВставки\nХ = 2;\nКонецЦикла;\nКонецПроцедуры",
        // Torn `#Если` whose branches each insert a header for a shared base closer.
        "Процедура Тест()\n#Если Сервер Тогда\n#Вставка\nЕсли Б Тогда\n#КонецВставки\n#Иначе\n\
         #Вставка\nЕсли В Тогда\n#КонецВставки\n#КонецЕсли\nВ = 1;\nКонецЕсли;\nКонецПроцедуры",
        // Module-level code outside any procedure/function.
        "#Удаление\nЕсли А Тогда\n#КонецУдаления\n#Вставка\nЕсли Б Тогда\n#КонецВставки\n\
         В = 1;\nКонецЕсли;",
        // Balanced `#Если` inside an inserted header does not disable header detection.
        "Процедура П()\n#Вставка\n#Если Сервер Тогда\nХ = 1;\n#КонецЕсли\nЕсли В Тогда\n\
         #КонецВставки\nХ = 2;\nКонецЕсли;\nКонецПроцедуры",
        "Процедура П()\n#Удаление\nЕсли А Тогда\n#КонецУдаления\n#Вставка\nЕсли Б Тогда\n\
         #Если Сервер Тогда\nХ = 1;\n#КонецЕсли\n#КонецВставки\nХ = 2;\nКонецЕсли;\nКонецПроцедуры",
        // Continuation keyword (`Исключение`) in its own insertion is coupled to the Try block.
        "Процедура П()\nЕсли А Тогда\nХ = 0;\n#Вставка\nКонецЕсли;\nПопытка\n#КонецВставки\n\
         Х = 1;\n#Вставка\nИсключение\n#КонецВставки\nХ = 2;\n#Вставка\nКонецПопытки;\n\
         Если Б Тогда\n#КонецВставки\nХ = 3;\nКонецЕсли;\nКонецПроцедуры",
        // Bare Return followed by `#КонецВставки` and `#КонецЕсли` before enclosing closer.
        "Процедура П()\nЕсли А Тогда\nХ = 1;\n#Если Сервер Тогда\n#Вставка\nКонецЕсли;\n\
         Если Б Тогда\nВозврат\n#КонецВставки\n#КонецЕсли\nКонецЕсли;\nКонецПроцедуры",
    ] {
        let parsed = assert_clean_lossless(source);
        assert!(!has_node(&parsed, SyntaxKind::PRE_INSERT_DIR), "{source}");
    }
}

#[test]
fn string_literal_does_not_open_an_unanchored_opaque_insertion_pair() {
    let source = "Процедура П()\nТекст = \"начало\"\n#Удаление\n\"старое\";\n#КонецУдаления\n\
                  #Вставка\n\"новое\";\nЕсли Б Тогда\n#КонецВставки\nХ = 1;\n#Вставка\n\
                  КонецЕсли;\n#КонецВставки\nКонецПроцедуры";
    let parsed = assert_clean_lossless(source);
    assert!(has_node(&parsed, SyntaxKind::PRE_INSERT_DIR));
}

#[test]
fn extract_torn_literal_joins_adjacent_segments_across_insert_end() {
    let source = "Процедура П()\nЕсли А Тогда\nХ = 1;\n#Вставка\nКонецЕсли;\nЕсли Б Тогда\n\
                  Текст = \"новое\"\n#КонецВставки\n\"хвост\";\nКонецЕсли;\nКонецПроцедуры";
    let parsed = assert_clean_lossless(source);
    let literal = parsed
        .syntax_node()
        .descendants()
        .find(|node| {
            node.kind() == SyntaxKind::LITERAL && node.text().to_string().contains("новое")
        })
        .expect("split string literal");
    let (text, _) = syntax::sdbl_query::extract_torn_literal(&literal).expect("torn literal text");
    assert_eq!(text, "новоехвост");
}

#[test]
fn string_tail_inside_base_anchored_insertion_joins_cleanly() {
    let source = "Процедура П()\nЕсли А Тогда\nТекст = \"начало\"\n#Удаление\n\"старое\";\n\
                  #КонецУдаления\n#Вставка\n\"новое\";\nИначе\nТекст = \"резерв\";\n\
                  #КонецВставки\nКонецЕсли;\nКонецПроцедуры";
    let parsed = assert_clean_lossless(source);
    assert!(!has_node(&parsed, SyntaxKind::PRE_INSERT_DIR));
}

#[test]
fn unclosed_delete_after_bare_raise_still_reports_error() {
    let source = "ВызватьИсключение\n#Удаление\n\"Ошибка\";\nСообщить(\"следующий\");";
    assert!(parser::parse(source).has_errors());
}

#[test]
fn raise_call_args_after_closing_or_deleted_directives_parse_cleanly() {
    for source in [
        "Процедура П()\nВызватьИсключение #Удаление Старое #КонецУдаления (а, б);\nКонецПроцедуры",
        "Процедура П(А, Б)\nЕсли А Тогда\nХ = 1;\n#Вставка\n#Если Сервер Тогда\nИначе\n\
         ВызватьИсключение\n#Иначе\nИначеЕсли Б Тогда\nВызватьИсключение\n#КонецЕсли\n\
         (\"Ошибка\", КатегорияОшибки.ОшибкаСети);\n#КонецВставки\nКонецЕсли;\nКонецПроцедуры",
        "Процедура П(Данные)\nВызватьИсключение\n#Удаление\nСтрока\n#КонецУдаления\n(Данные)\n\
         #Если Не Сервер Тогда\n.Описание\n#КонецЕсли\n;\nКонецПроцедуры",
    ] {
        let parsed = assert_clean_lossless(source);
        assert!(!has_node(&parsed, SyntaxKind::EMPTY_STMT), "{source}");
    }
}
