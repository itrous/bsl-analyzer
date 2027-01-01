//! A literal that is a piece of a query text, not the text itself.
//!
//! The platform executes the text a module assembles: a constant concatenation is one query,
//! a literal concatenated with a run-time value or completed further down is a piece of one,
//! a template is a query only after its placeholders are substituted. A parse error of such a
//! literal alone says nothing about the query; a complete static text with a real error is
//! still reported, in the literal that holds the error.

use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::{RootDatabase, RootDatabaseImpl};
use ide_diagnostics::{Diagnostic, DiagnosticCode, DiagnosticsConfig};
use text_size::TextSize;
use vfs::{FileId, FileSet, VfsPath};

fn query_errors(source: &str) -> Vec<Diagnostic> {
    diagnostics_of(source, DiagnosticCode::QueryParseError)
}

fn diagnostics_of(source: &str, code: DiagnosticCode) -> Vec<Diagnostic> {
    let mut db = RootDatabaseImpl::new();
    let file_id = FileId(0);
    let mut files = FileSet::default();
    files.insert(file_id, VfsPath::new("/test/Module.bsl".to_string()));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(files));
    db.set_file_source_root(file_id, SourceRootId(0));
    db.set_file_text(file_id, source);
    ide_diagnostics::file_diagnostics(&db, file_id, &DiagnosticsConfig::all_enabled())
        .into_iter()
        .filter(|diagnostic| diagnostic.code == code)
        .collect()
}

fn method(body: &str) -> String {
    format!("Функция Тест(Имя, Флаг, Условие) Экспорт\n{body}\nКонецФункции\n")
}

fn assert_reported(body: &str) {
    let source = method(body);
    assert!(!query_errors(&source).is_empty(), "expected QueryParseError in\n{source}");
}

#[test]
fn completion_in_another_method_does_not_hide_an_error() {
    let source = "Функция A()\nТекст = \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т ГДЕ\";\nВозврат Новый Запрос(Текст);\nКонецФункции\nФункция B(Условие)\nТекст = Текст + Условие;\nКонецФункции";
    assert!(!query_errors(source).is_empty());
}

#[test]
fn completion_of_a_different_value_does_not_hide_an_error() {
    assert_reported(
        "Текст = Текст + Условие;\nТекст = \"ВЫБРАТЬ 1 КАК\";\nВозврат Новый Запрос(Текст);",
    );
    assert_reported("Текст = \"ВЫБРАТЬ 1 КАК\";\nЗапрос = Новый Запрос(Текст);\nТекст = Текст + Условие;\nВозврат Запрос;");
    assert_reported(
        "Текст = \"ВЫБРАТЬ 1 КАК\";\nТекст = \"другое значение\";\nТекст = Текст + Условие;",
    );
    assert_reported("Текст = \"ВЫБРАТЬ 1 КАК\";\nКопия = Текст;\nТекст = Текст + Условие;\nВозврат Новый Запрос(Копия);");
    assert_reported("Текст = \"ВЫБРАТЬ 1 КАК\";\nВозврат Текст;\nТекст = Текст + Условие;");
    assert_reported("Запрос = Новый Запрос(\"ВЫБРАТЬ 1 КАК\");\nЗапрос.Выполнить();\nЗапрос.Text = Запрос.Текст + Условие;");
    assert_reported("Запрос = Новый Запрос(\"ВЫБРАТЬ 1 КАК\");\nЗапрос = Новый Запрос;\nЗапрос.Text = Запрос.Текст + Условие;");
    assert_reported("Запросы = Новый Массив;\nЗапросы.Добавить(Новый Запрос);\nЗапросы.Получить(0).Текст = \"ВЫБРАТЬ 1 КАК\";\nЗапросы.Получить(0).Выполнить();\nЗапросы.Получить(0).Текст = Запросы.Получить(0).Текст + \" Один\";");
}

#[test]
fn passing_a_query_object_consumes_its_current_text() {
    assert_reported("Запрос = Новый Запрос(\"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т ГДЕ\");\nВыполнитьЗапрос(Запрос);\nЗапрос.Текст = Запрос.Текст + \" Т.Код = 1\";");
    assert_reported("Запрос = Новый Запрос(\"ВЫБРАТЬ 1 КАК\");\nВозврат Запрос;\nЗапрос.Текст = Запрос.Текст + Условие;");
    assert_reported("Запрос = Новый Запрос(\"ВЫБРАТЬ 1 КАК\");\nКопия = Запрос;\nЗапрос.Текст = Запрос.Текст + Условие;\nКопия.Выполнить();");
    assert_reported(
        "Текст = \"ВЫБРАТЬ 1 КАК\";\nВыполнитьЗапрос(Текст + \" \" );\nТекст = Текст + Условие;",
    );
}

#[test]
fn constant_concatenation_can_be_completed_later() {
    assert_silent("Текст = \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т\" + \" ГДЕ\";\nТекст = Текст + Условие;\nВозврат Новый Запрос(Текст);");
    assert_silent(
        "Запрос = Новый Запрос(\"ВЫБРАТЬ 1 \" + \" КАК\");\nЗапрос.Текст = Запрос.Текст + Условие;",
    );
    assert_silent("Возврат СтрЗаменить(\"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т ГДЕ\" + \" //УСЛОВИЕ\", \"//УСЛОВИЕ\", Условие);");
}

#[test]
fn a_partial_text_is_not_validated_as_an_executable_query() {
    assert_silent("Возврат \"ВЫБРАТЬ ИЗ Справочник.Валюты КАК Т \" + Условие;");
    assert_silent("Возврат СтрЗаменить(\"ВЫБРАТЬ ИЗ Справочник.Валюты КАК Т\", \"&Х\", \"1\");");
    assert_silent("Текст = \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т ГДЕ\";\nЕсли Флаг Тогда\nТекст = Текст + \" Т.Код = 1\";\nКонецЕсли;\nВозврат Новый Запрос(Текст);");
}

#[test]
fn a_sibling_branch_cannot_complete_the_literal() {
    assert_reported("Текст = \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т\";\nЕсли Флаг Тогда\nТекст = \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т ГДЕ\";\nИначе\nТекст = Текст + \" Т.Код = 1\";\nКонецЕсли;\nВозврат Новый Запрос(Текст);");
    assert_reported("Если Флаг Тогда\nТекст = \"ВЫБРАТЬ 1 КАК\";\nИначеЕсли Условие Тогда\nТекст = Текст + Имя;\nКонецЕсли;\nВозврат Новый Запрос(Текст);");
    assert_reported("Если Флаг Тогда\nТекст = \"ВЫБРАТЬ 1 КАК Один\";\nИначеЕсли Условие Тогда\nТекст = \"ВЫБРАТЬ 1 КАК\";\nИначе\nТекст = Текст + Имя;\nКонецЕсли;\nВозврат Новый Запрос(Текст);");
    assert_silent("Если Флаг Тогда\nТекст = \"ВЫБРАТЬ 1 КАК\";\nТекст = Текст + Имя;\nИначе\nТекст = \"ВЫБРАТЬ 2\";\nКонецЕсли;\nВозврат Новый Запрос(Текст);");
    assert_silent("Если Флаг Тогда\nТекст = \"ВЫБРАТЬ 1 КАК\";\nИначе\nТекст = \"ВЫБРАТЬ 2 КАК\";\nКонецЕсли;\nТекст = Текст + Имя;\nВозврат Новый Запрос(Текст);");
    assert_silent("Для Номер = 1 По 2 Цикл\nЕсли Номер = 1 Тогда\nТекст = \"ВЫБРАТЬ 1 КАК\";\nИначе\nТекст = \"ВЫБРАТЬ 2 КАК\";\nКонецЕсли;\nТекст = Текст + \" Один\";\nЗапрос = Новый Запрос(Текст);\nКонецЦикла;");
    assert_silent("Для Номер = 1 По 2 Цикл\nЕсли Флаг Тогда\nТекст = \"ВЫБРАТЬ 1 КАК\";\nИначе\nТекст = \"\";\nКонецЕсли;\nКонецЦикла;\nТекст = Текст + Имя;\nВозврат Новый Запрос(Текст);");
}

#[test]
fn unrelated_concatenation_does_not_complete_the_query() {
    assert_reported("Текст = \"ВЫБРАТЬ 1 КАК\";\nОтладочнаяСтрока = Текст + \" хвост\";\nВозврат Новый Запрос(Текст);");
}

#[test]
fn character_prefix_is_constant_and_keeps_error_locations() {
    for prefix in ["Символы.ПС", "Символы.ВК", "Символы.Таб", "Chars.LF", "Chars.CR", "Chars.Tab"]
    {
        assert_silent(&format!(
            "Возврат Новый Запрос({prefix} + \"ВЫБРАТЬ 1 КАК Один,\" + \" 2 КАК Два\");"
        ));
        let source = method(&format!("Возврат Новый Запрос({prefix} + \"ВЫБРАТЬ 1 КАК Один,\");"));
        let errors = query_errors(&source);
        assert!(!errors.is_empty(), "expected QueryParseError in\n{source}");
        let start = TextSize::try_from(source.find("\"ВЫБРАТЬ").unwrap()).unwrap();
        let end = TextSize::try_from(source.find("\");").unwrap()).unwrap();
        assert!(errors
            .iter()
            .all(|error| error.range.start() >= start && error.range.end() <= end));
    }
}

fn assert_silent(body: &str) {
    let source = method(body);
    let errors = query_errors(&source);
    assert!(errors.is_empty(), "no QueryParseError expected in\n{source}\ngot {errors:#?}");
}

#[test]
fn a_constant_concatenation_is_checked_as_one_query() {
    assert_silent(
        "\tЗапрос = Новый Запрос(\"ВЫБРАТЬ 1 КАК Один,\" + \" 2 КАК Два\");\n\tВозврат Запрос;",
    );
    // A branch of `?()` holding the whole concatenation is still one constant text.
    assert_silent(
        "\tВозврат ?(Флаг, \"ВЫБРАТЬ 1 КАК Один,\" + \" 2 КАК Два\", \"ВЫБРАТЬ 3 КАК Три\");",
    );
}

#[test]
fn a_concatenation_through_line_feed_constants_is_one_query() {
    assert_silent(
        "\tТекст = \"ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ\" + Символы.ПС\n\
         \t\t+ \"Справочник.Валюты КАК Т\" + Chars.LF + \"ГДЕ Т.Код = &Код\";\n\
         \tВозврат Новый Запрос(Текст);",
    );
}

/// The joined text is checked, so an error in a later literal is reported — inside that literal.
#[test]
fn an_error_in_the_second_literal_is_reported_in_the_second_literal() {
    let source =
        method("\tЗапрос = Новый Запрос(\"ВЫБРАТЬ 1 КАК Один,\" + \" 2 КАК\");\n\tВозврат Запрос;");
    let errors = query_errors(&source);
    let second = source.find("\" 2 КАК\"").expect("second literal");
    let closing_quote = TextSize::try_from(second + "\" 2 КАК".len()).unwrap();
    assert_eq!(errors.len(), 1, "one error of the joined text expected, got {errors:#?}");
    assert_eq!(errors[0].range.start(), closing_quote, "{errors:#?}");
}

#[test]
fn a_literal_concatenated_with_a_run_time_value_is_a_piece() {
    assert_silent(
        "\tЗапрос = Новый Запрос(\"ВЫБРАТЬ Т.Ссылка ИЗ \" + Имя + \" КАК Т\");\n\tВозврат Запрос;",
    );
    assert_silent(
        "\tТекст = \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т ГДЕ \"\n\
         \t\t+ ?(Флаг, \"Т.Код = 1\", \"Т.Код = 2\");\n\tВозврат Текст;",
    );
}

/// An optional join of the data composition is assembled from pieces like the rest of the
/// query, and a text that is never completed says no more about its braces than one that is.
#[test]
fn a_piece_of_an_optional_join_is_not_reported() {
    for piece in [
        "{ЛЕВОЕ СОЕДИНЕНИЕ ",
        "{ЛЕВОЕ СОЕДИНЕНИЕ РегистрСведений.",
        "{ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Валюты КАК Вал",
        "{ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Валюты КАК Вал ПО",
        "{ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Валюты КАК Вал ПО Вал.Ссылка = ",
        "{ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Валюты КАК Вал ПО Вал.Ссылка = Т.Ссылка",
        "{ЛЕВОЕ СОЕДИНЕНИЕ РегистрСведений.Курсы КАК К ПО К.Объект ССЫЛКА Документ.",
        "{ЛЕВОЕ СОЕДИНЕНИЕ (ВЫБРАТЬ Вал.Ссылка ИЗ ",
    ] {
        let text = format!("\"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т {piece}\"");
        assert_silent(&format!("\tВозврат Новый Запрос({text} + Имя + \"}}\");"));
        assert_silent(&format!("\tВозврат Новый Запрос({text});"));
    }
}

#[test]
fn a_query_after_a_separator_in_a_piece_is_checked_where_it_stands() {
    for piece in [
        "; ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т",
        "\n\t|;\n\t|////////\n\t|// второй; запрос\n\t|;\n\t|ВЫБРАТЬ\n\t|\tТ.Ссылка\n\t|ИЗ Справочник.Валюты КАК Т",
        " КАК Х ГДЕ Х.Имя = \"\"а;\"\"; ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т",
    ] {
        let source =
            method(&format!("\tВозврат Новый Запрос(\"ВЫБРАТЬ 1 КАК Один;\" + Имя + \"{piece}\");"));
        let field = source.find("Т.Ссылка").unwrap();
        let without_alias = diagnostics_of(&source, DiagnosticCode::AssignAliasFieldsInQuery);
        assert_eq!(
            without_alias.iter().map(|d| (d.range.start().into(), d.range.len().into())).collect::<Vec<_>>(),
            [(field, "Т.Ссылка".len())],
            "{source}"
        );
        assert_eq!(query_errors(&source).len(), 0, "a piece has no errors of its own\n{source}");
    }

    // Plain user-facing messages starting with `;` after a dynamic value are not SDBL queries.
    for prose in [
        r#"	Сообщить(Имя + "; выбрать файл из каталога");"#,
        r#"	Сообщить(Имя + "; выбрать файл из каталога.");"#,
        r#"	Сообщить(Имя + "; выбрать файл.txt, чтобы продолжить");"#,
        r#"	Сообщить(Имя + "; select item from catalog.");"#,
        r#"	Сообщить(Имя + "; select item from catalog. Retry later");"#,
        r#"	Сообщить(Имя + "; выбрать другой из списка");"#,
        r#"	Сообщить(Имя + "; уничтожить их?");"#,
        r#"	Сообщить("Не удалось пользователю " + Имя + " выбрать файл " + "из каталога");"#,
        r#"	Сообщить("Не удалось пользователю " + Имя + " выбрать файл " + "из каталога как шаблон");"#,
        r#"	Сообщить(Имя + " выбрать файл " + "из каталога");"#,
        r#"	Сообщить(Имя + " выбрать файл " + "из каталога как шаблон");"#,
        r#"	Сообщить(Имя + " не найден; выбрать файл из каталога как шаблон");"#,
        r#"	Сообщить(Имя + " не найден; выбрать sample.csv из каталога как шаблон");"#,
        r#"	Сообщить(Имя + " не найден" + "; выбрать файл из каталога как шаблон");"#,
        r#"	Сообщить(Имя + "; выбрать файл из каталога как шаблон");"#,
        r#"	Сообщить(Имя + "; выбрать сумму > 0 из списка");"#,
        r#"	Сообщить(Имя + "; выбрать значение из списка, выбрать период из календаря");"#,
        r#"	Сообщить(?(Флаг, "Выбрать файл", "Выбрать папку") + "; выбрать режим из списка");"#,
        r#"	Возврат Новый Запрос(?(Флаг, "ВЫБРАТЬ 1 КАК Один // ", "ВЫБРАТЬ 2 КАК Два // ") + "; ВЫБРАТЬ Номер ИЗ ВТ КАК Т");"#,
    ] {
        let source = method(prose);
        assert!(
            diagnostics_of(&source, DiagnosticCode::AssignAliasFieldsInQuery).is_empty(),
            "{source}"
        );
    }

    // A field standing at the very end of an incomplete piece may get its `КАК` alias from the
    // following dynamic operand; an alias already written without `КАК` stays reported.
    let trailing_field = method(
        "\tВозврат Новый Запрос(\"ВЫБРАТЬ 1 КАК Один\" + Условие + \"; ВЫБРАТЬ 1 КАК Номер, Т.Ссылка\" + ?(Флаг, \" КАК Валюта\", \" КАК Ссылка\") + \" ИЗ Справочник.Валюты КАК Т\");",
    );
    assert!(
        diagnostics_of(&trailing_field, DiagnosticCode::AssignAliasFieldsInQuery).is_empty(),
        "{trailing_field}"
    );
    let implicit_alias_at_end = method(
        "\tВозврат Новый Запрос(\"ВЫБРАТЬ 1 КАК Номер, Т.Ссылка Валюта \" + ?(Флаг, \"ИЗ Справочник.Валюты КАК Т\", \"ИЗ Справочник.Товары КАК Т\"));",
    );
    assert_eq!(
        diagnostics_of(&implicit_alias_at_end, DiagnosticCode::AssignAliasFieldsInQuery).len(),
        1,
        "{implicit_alias_at_end}"
    );
    // A `КАК` keyword split across adjacent literals (`КА` + `К`) must not be misread as an
    // implicit alias at the open right seam, whereas a real implicit alias (`Валюта` + suffix)
    // stays reported.
    let split_kak = method(
        "\tВозврат Новый Запрос(\"ВЫБРАТЬ 1 КАК Один\" + Дополнение() + \"; ВЫБРАТЬ 1 КАК Номер, Т.Ссылка КА\" + \"К Ссылка ИЗ Справочник.Валюты КАК Т\");",
    );
    assert!(
        diagnostics_of(&split_kak, DiagnosticCode::AssignAliasFieldsInQuery).is_empty(),
        "{split_kak}"
    );
    let split_kak_before_dynamic = method(
        "\tВозврат Новый Запрос(\"ВЫБРАТЬ 1 КАК Один\" + Условие + \"; ВЫБРАТЬ 1 КАК Номер, Т.Ссылка КА\" + \"К\" + Имя);",
    );
    assert!(
        diagnostics_of(&split_kak_before_dynamic, DiagnosticCode::AssignAliasFieldsInQuery)
            .is_empty(),
        "{split_kak_before_dynamic}"
    );
    let split_refs = method(
        "\tВозврат Новый Запрос(\"ВЫБРАТЬ 1 КАК Один\" + Условие + \"; ВЫБРАТЬ 1 КАК Номер, Т.Ссылка ССЫЛ\" + \"КА Справочник.Валюты КАК ЭтоВалюта ИЗ Справочник.Валюты КАК Т\");",
    );
    assert!(
        diagnostics_of(&split_refs, DiagnosticCode::AssignAliasFieldsInQuery).is_empty(),
        "{split_refs}"
    );
    let split_like = method(
        "\tВозврат Новый Запрос(\"ВЫБРАТЬ 1 КАК Один\" + Условие + \"; ВЫБРАТЬ 1 КАК Номер, Т.Код ПОДОБ\" + \"НО &Маска КАК Совпало ИЗ Справочник.Валюты КАК Т\");",
    );
    assert!(
        diagnostics_of(&split_like, DiagnosticCode::AssignAliasFieldsInQuery).is_empty(),
        "{split_like}"
    );
    let split_like_multi = method(
        "\tВозврат Новый Запрос(\"ВЫБРАТЬ 1 КАК Один\" + Условие + \"; ВЫБРАТЬ 1 КАК Номер, Т.Код ПОДОБ\" + \"Н\" + \"О &Маска КАК Совпало ИЗ Справочник.Валюты КАК Т\");",
    );
    assert!(
        diagnostics_of(&split_like_multi, DiagnosticCode::AssignAliasFieldsInQuery).is_empty(),
        "{split_like_multi}"
    );
    let split_like_longer_alias = method(
        "\tВозврат Новый Запрос(\"ВЫБРАТЬ 1 КАК Номер, Т.Код ПОДОБ\" + \"НО\" + \"Е ИЗ Справочник.Валюты КАК Т \" + Условие);",
    );
    assert_eq!(
        diagnostics_of(&split_like_longer_alias, DiagnosticCode::AssignAliasFieldsInQuery).len(),
        1,
        "{split_like_longer_alias}"
    );
    let split_vocab_alias_sum = method(
        "\tВозврат Новый Запрос(\"ВЫБРАТЬ 1 КАК Номер, Т.Код Сум\" + \"ма ИЗ Справочник.Валюты КАК Т \" + Условие);",
    );
    assert_eq!(
        diagnostics_of(&split_vocab_alias_sum, DiagnosticCode::AssignAliasFieldsInQuery).len(),
        1,
        "{split_vocab_alias_sum}"
    );
    let split_escape = method(
        "\tВозврат Новый Запрос(\"ВЫБРАТЬ 1 КАК Один\" + Условие + \"; ВЫБРАТЬ 1 КАК Номер, Т.Код ПОДОБНО &Маска СПЕЦСИМ\" + \"ВОЛ \"\"!\"\" КАК Совпало ИЗ Справочник.Валюты КАК Т\");",
    );
    assert!(
        diagnostics_of(&split_escape, DiagnosticCode::AssignAliasFieldsInQuery).is_empty(),
        "{split_escape}"
    );
    let split_implicit_alias = method(
        "\tВозврат Новый Запрос(\"ВЫБРАТЬ 1 КАК Номер, Т.Ссылка Валюта\" + ?(Флаг, \"Учета ИЗ Справочник.Валюты КАК Т\", \"Документа ИЗ Справочник.Валюты КАК Т\"));",
    );
    assert_eq!(
        diagnostics_of(&split_implicit_alias, DiagnosticCode::AssignAliasFieldsInQuery).len(),
        1,
        "{split_implicit_alias}"
    );
    let split_total_alias_ternary = method(
        "\tВозврат Новый Запрос(\"ВЫБРАТЬ 1 КАК Номер, Т.Код Итог\" + ?(Флаг, \"ПоГруппе ИЗ Справочник.Валюты КАК Т\", \"ПоВалюте ИЗ Справочник.Валюты КАК Т\"));",
    );
    assert_eq!(
        diagnostics_of(&split_total_alias_ternary, DiagnosticCode::AssignAliasFieldsInQuery).len(),
        1,
        "{split_total_alias_ternary}"
    );
    let split_total_alias_const =
        method("\tВозврат Новый Запрос(\"ВЫБРАТЬ 1 КАК Номер, Т.Сумма Итог\" + \"ы \" + Имя);");
    assert_eq!(
        diagnostics_of(&split_total_alias_const, DiagnosticCode::AssignAliasFieldsInQuery).len(),
        1,
        "{split_total_alias_const}"
    );
    // Initial ternary branches and temp-table queries after a dynamic prefix stay checked.
    let initial_ternary_select = method(
        "\tВозврат Новый Запрос(?(Флаг, \"ВЫБРАТЬ Т.Ссылка, Т.Код КАК Код \", \"ВЫБРАТЬ 1 КАК Номер \") + \"ИЗ Справочник.Валюты КАК Т\");",
    );
    assert_eq!(
        diagnostics_of(&initial_ternary_select, DiagnosticCode::AssignAliasFieldsInQuery).len(),
        1,
        "{initial_ternary_select}"
    );
    let initial_ternary_from = method(
        "\tВозврат Новый Запрос(?(Флаг, \"ВЫБРАТЬ Т.Ссылка ИЗ \", \"ВЫБРАТЬ Т.Код КАК Код ИЗ \") + \"Справочник.Валюты КАК Т\");",
    );
    assert_eq!(
        diagnostics_of(&initial_ternary_from, DiagnosticCode::AssignAliasFieldsInQuery).len(),
        1,
        "{initial_ternary_from}"
    );
    let temp_table_after_ternary = method(
        "\tВозврат Новый Запрос(?(Флаг, \"ВЫБРАТЬ 1 КАК Номер ПОМЕСТИТЬ ВТ;\", \"ВЫБРАТЬ 2 КАК Номер ПОМЕСТИТЬ ВТ;\") + \"ВЫБРАТЬ Номер ИЗ ВТ КАК Т\");",
    );
    assert_eq!(
        diagnostics_of(&temp_table_after_ternary, DiagnosticCode::AssignAliasFieldsInQuery).len(),
        1,
        "{temp_table_after_ternary}"
    );
    let temp_table_semicolon_after_ternary = method(
        "\tВозврат Новый Запрос(?(Флаг, \"ВЫБРАТЬ 1 КАК Номер ПОМЕСТИТЬ ВТ\", \"ВЫБРАТЬ 2 КАК Номер ПОМЕСТИТЬ ВТ\") + \"; ВЫБРАТЬ Номер ИЗ ВТ КАК Т\");",
    );
    assert_eq!(
        diagnostics_of(
            &temp_table_semicolon_after_ternary,
            DiagnosticCode::AssignAliasFieldsInQuery
        )
        .len(),
        1,
        "{temp_table_semicolon_after_ternary}"
    );
    let dynamic_unqualified_select =
        method("\tВозврат Новый Запрос(Имя + \"ВЫБРАТЬ Подстрка(Код, 1) КАК Код ИЗ \" + Имя);");
    assert_eq!(
        diagnostics_of(&dynamic_unqualified_select, DiagnosticCode::UnknownQueryFunction).len(),
        1,
        "{dynamic_unqualified_select}"
    );
    let ternary_unqualified_select = method(
        "\tВозврат Новый Запрос(?(Флаг, \"ВЫБРАТЬ Подстрка(1) КАК Код ИЗ \", \"ВЫБРАТЬ Код КАК Код ИЗ \") + Имя);",
    );
    assert_eq!(
        diagnostics_of(&ternary_unqualified_select, DiagnosticCode::UnknownQueryFunction).len(),
        1,
        "{ternary_unqualified_select}"
    );
    let temp_table_after_semicolon = method(
        "\tВозврат Новый Запрос(Имя + \"; ВЫБРАТЬ 1 Один, 2 КАК Два ИЗ ВременнаяТаблица\");",
    );
    assert_eq!(
        diagnostics_of(&temp_table_after_semicolon, DiagnosticCode::AssignAliasFieldsInQuery).len(),
        1,
        "{temp_table_after_semicolon}"
    );
    let catalog_table_after_semicolon =
        method("\tВозврат Новый Запрос(Имя + \"; ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т\");");
    assert_eq!(
        diagnostics_of(&catalog_table_after_semicolon, DiagnosticCode::AssignAliasFieldsInQuery)
            .len(),
        1,
        "{catalog_table_after_semicolon}"
    );
    // An implicit alias split across adjacent string literals in a constant concatenation
    // receives `КАК ` right before the first piece of the alias (never between `+` and the
    // second literal).
    let split_alias =
        method("\tВозврат Новый Запрос(\"ВЫБРАТЬ Т.Код Co\" + \"de ИЗ Справочник.Товары КАК Т\");");
    let split_diags = diagnostics_of(&split_alias, DiagnosticCode::AssignAliasFieldsInQuery);
    assert_eq!(split_diags.len(), 1, "{split_alias}");
    let edit = &split_diags[0].fixes[0].edits[0];
    let mut fixed = split_alias.clone();
    fixed.replace_range(
        usize::from(edit.range.start())..usize::from(edit.range.end()),
        &edit.new_text,
    );
    assert!(
        fixed.contains("\"ВЫБРАТЬ Т.Код КАК Co\" + \"de ИЗ Справочник.Товары КАК Т\""),
        "{fixed}"
    );
}

#[test]
fn a_text_completed_by_a_later_concatenation_is_a_piece() {
    assert_silent(
        "\tТекст = \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т ГДЕ\";\n\
         \tЕсли Флаг Тогда\n\t\tТекст = Текст + \" Т.Код = 1\";\n\tИначе\n\
         \t\tТекст = Текст + \" Т.Код = 2\";\n\tКонецЕсли;\n\tВозврат Новый Запрос(Текст);",
    );
    assert_silent(
        "\tЗапрос = Новый Запрос;\n\tЗапрос.Текст = \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т ГДЕ\";\n\
         \tЗапрос.Текст = Запрос.Текст + Условие;\n\tВозврат Запрос;",
    );
    assert_silent(
        "\tЗапрос = Новый Запрос(\"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т ГДЕ\");\n\
         \tЗапрос.Текст = Запрос.Текст + Условие;\n\tВозврат Запрос;",
    );
}

/// A condition may break off before its mandatory word only where the module goes on with it.
#[test]
fn an_unfinished_condition_is_reported_only_in_a_complete_text() {
    for condition in [
        "Т.Код ЕСТЬ",
        "Т.Код МЕЖДУ 1",
        "Т.Код НЕ",
        "ВЫБОР КОГДА Т.Код = 1 КОНЕЦ",
        "ВЫРАЗИТЬ(Т.Код)",
    ] {
        let text = format!("\"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т ГДЕ {condition}\"");
        assert_reported(&format!("\tВозврат Новый Запрос({text});"));
        assert_silent(&format!("\tВозврат Новый Запрос({text} + Условие);"));
        assert_silent(&format!(
            "\tТекст = {text};\n\tТекст = Текст + Условие;\n\tВозврат Новый Запрос(Текст);"
        ));
    }
    // Missing `ТОГДА` right before a parsed parameter `&Сумма` is still reported, not mistaken
    // for an unsubstituted template marker.
    assert_reported(
        "\tВозврат Новый Запрос(\"ВЫБРАТЬ ВЫБОР КОГДА Т.Код = 1 &Сумма ИНАЧЕ 0 КОНЕЦ КАК П ИЗ Справочник.Валюты КАК Т\");",
    );
}

/// A string value put between quotes of the query is written as one literal ending inside the
/// string and another beginning there.
#[test]
fn an_unclosed_string_is_reported_only_in_a_complete_text() {
    let text = "\"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т ГДЕ Т.Код = \"\"";
    let source = method(&format!("\tВозврат Новый Запрос({text}абв\");"));
    let errors = query_errors(&source);
    let opening = TextSize::try_from(source.find("\"\"абв").unwrap()).unwrap();
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert_eq!(errors[0].range.start(), opening, "{errors:#?}");

    assert_silent(&format!("\tВозврат Новый Запрос({text}абв\"\"\");"));
    assert_silent(&format!("\tВозврат Новый Запрос({text}\" + Имя + \"\"\"\");"));
    assert_silent(&format!("\tВозврат Новый Запрос({text}а\" + \"бв\"\"\");"));
    assert_silent(&format!(
        "\tТекст = {text}\";\n\tТекст = Текст + Имя + \"\"\"\";\n\tВозврат Новый Запрос(Текст);"
    ));
    // The value is added into another text, or after the query object was used.
    for rest in [
        "Запрос = Новый Запрос(Начало + Имя + \"\"\"\");",
        "Запрос = Новый Запрос;\n\tЗапрос.Текст = Начало + Имя + \"\"\"\";",
        "Сообщить(Имя);\n\tЕсли Флаг Тогда\n\t\tЗапрос = Новый Запрос(Начало + Имя + \"\"\"\");\n\tКонецЕсли;",
        "Если Флаг Тогда\n\t\tНачало = \"\";\n\tКонецЕсли;\n\tЗапрос = Новый Запрос(Начало + Имя + \"\"\"\");",
        "Если Флаг Тогда\n\t\tНачало = \"ВЫБРАТЬ 1\";\n\tИначе\n\t\tНачало = Начало + Имя + \"\"\"\";\n\tКонецЕсли;",
        "Попытка\n\t\tНачало = \"ВЫБРАТЬ 1\";\n\tИсключение\n\t\tНачало = Начало + Имя + \"\"\"\";\n\tКонецПопытки;",
        "Для Каждого Значение Из Имя Цикл\n\t\tЗапрос = Новый Запрос(Начало + Значение + \"\"\"\");\n\tКонецЦикла;",
        "Запрос = Новый Запрос(СтрШаблон(\"%1%2\"\"\", Начало, Имя));",
    ] {
        assert_silent(&format!("\tНачало = {text}\";\n\t{rest}"));
    }
    assert_silent(&format!(
        "\tЗапрос = Новый Запрос;\n\tЗапрос.Текст = {text}\";\n\t\
         Запрос.УстановитьПараметр(\"Дата\", Дата);\n\t\
         Запрос.Текст = Запрос.Текст + Имя + \"\"\"\";"
    ));
    assert_silent(&format!(
        "\tЧасти.Начало = {text}\";\n\tЗапрос = Новый Запрос(Части.Начало + Имя + \"\"\"\");"
    ));
    assert_silent(&format!(
        "\tНачало = {text}аб\";\n\tЧасть = Начало + \"в\";\n\tВозврат Новый Запрос(Часть + \"\"\"\");"
    ));
    assert_silent(&format!(
        "\tНачало = {text}абв\";\n\tРезультат = СтрЗаменить(Начало, \"а\", \"б\") + \"\"\"\";"
    ));
    assert_silent(&format!(
        "\tДля Номер = 1 По 2 Цикл\n\t\tЕсли Номер = 1 Тогда\n\t\t\tНачало = {text}абв\";\n\t\tИначе\n\t\t\tВозврат Новый Запрос(Начало + \"\"\"\");\n\t\tКонецЕсли;\n\tКонецЦикла;"
    ));
    assert_silent(&format!(
        "\tНачало = {text}аб\";\n\tВозврат Новый Запрос(?(Флаг, Начало, \"ВЫБРАТЬ \"\"в\") + \"\"\"\");"
    ));
    // No value is appended after this text.
    for rest in [
        "Запрос = Новый Запрос(Начало);",
        "Запрос = Новый Запрос(Начало);\n\tСообщить(Имя + Флаг);",
        "Сообщить(\"Запрос: \" + Начало);",
    ] {
        assert_reported(&format!("\tНачало = {text}абв\";\n\t{rest}"));
    }
    assert_reported(
        "\tЗапрос = Новый Запрос(\"ВЫБРАТЬ Т.Код ИЗ Справочник.Валюты КАК Т ГДЕ (Т.Код = \"\"абв)\");\n\t\
         Запрос.Выполнить();\n\tСообщить(\"Текст: \" + Запрос.Текст);",
    );
    // A sibling branch of an enclosing `Если` cannot continue the literal.
    assert_reported(&format!(
        "\tЕсли Флаг Тогда\n\t\tНачало = {text}абв\";\n\tИначе\n\t\tНачало = Начало + Имя + \"\"\"\";\n\tКонецЕсли;"
    ));
    assert_reported(&format!(
        "\tЕсли Флаг Тогда\n\t\tНачало = {text}абв\";\n\tИначеЕсли Условие Тогда\n\t\tНачало = Начало + Имя + \"\"\"\";\n\tКонецЕсли;"
    ));
    // The other errors of the text keep the rule they had.
    assert_reported("\tТекст = \"ВЫБРАТЬ 1 КАК, 2 КАК ИЗ Справочник.Валюты КАК Т ГДЕ Т.Код = \"\"\";\n\tЗапрос = Новый Запрос(Текст + Имя + \"\"\"\");");
    assert_silent(&format!(
        "\tВозврат Новый Запрос(СтрЗаменить({text}%1\", \"%1\", Имя + \"\"\"\"));"
    ));
    // A fragment whose unclosed string is completed later stays marked `incomplete`.
    {
        let mut db = RootDatabaseImpl::new();
        let file_id = FileId(0);
        let mut files = FileSet::default();
        files.insert(file_id, VfsPath::new("/test/Module.bsl".to_string()));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(files));
        db.set_file_source_root(file_id, SourceRootId(0));
        db.set_file_text(
            file_id,
            &method("\tТекст = \"ВЫБРАТЬ Т.Код ИЗ Справочник.Валюты КАК Т ГДЕ (Т.Код = \"\"\";\n\tТекст = Текст + Имя + \"\"\")\";\n\tЗапрос = Новый Запрос(Текст);"),
        );
        let queries = db.all_sdbl_in_file(file_id);
        assert_eq!(queries.len(), 1);
        assert!(queries[0].1.incomplete, "completed fragment must stay incomplete");
    }
}

#[test]
fn a_template_is_a_query_only_after_substitution() {
    assert_silent(
        "\tТекст = \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т ГДЕ //УСЛОВИЕ\";\n\
         \tТекст = СтрЗаменить(Текст, \"//УСЛОВИЕ\", Условие);\n\tВозврат Новый Запрос(Текст);",
    );
    assert_silent("\tВозврат Новый Запрос(СтрШаблон(\"ВЫБРАТЬ Т.Ссылка ИЗ %1 КАК Т\", Имя));");
    // The substitution happens elsewhere; the placeholders alone say it is a template.
    assert_silent("\tВозврат \"ВЫБРАТЬ Т.Ссылка ИЗ #Таблица КАК Т\";");
    assert_silent(
        "\tВозврат \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т ГДЕ Т.Код В (%Коды%)\";",
    );
    assert_silent("\tВозврат \"ВЫБРАТЬ Т.Ссылка ИЗ [Таблица] КАК Т\";");
}

#[test]
fn a_wql_text_is_not_a_query_of_the_platform() {
    assert_silent("\tВозврат \"SELECT Name FROM Win32_Process WHERE Name = 'x'\";");
}

/// Controls, one detail away from the silent cases above.
#[test]
fn a_complete_static_text_with_an_error_is_reported() {
    let errors = query_errors(&method(
        "\tЗапрос = Новый Запрос(\"ВЫБРАТЬ 1 КАК Один,\");\n\tВозврат Запрос;",
    ));
    assert_eq!(errors.len(), 1, "{errors:#?}");

    // Stored in a variable that nothing completes: the text the query gets is the literal.
    let errors = query_errors(&method(
        "\tТекст = \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т ГДЕ\";\n\
         \tВозврат Новый Запрос(Текст);",
    ));
    assert_eq!(errors.len(), 1, "{errors:#?}");

    // A placeholder inside a string of the query is the string's text.
    let errors = query_errors(&method(
        "\tВозврат \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т ГДЕ Т.Код ПОДОБНО \"\"#1%\"\" И\";",
    ));
    assert_eq!(errors.len(), 1, "{errors:#?}");
}
