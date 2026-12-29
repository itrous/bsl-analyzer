use crate::DiagnosticCode;

/// How many reads the rule reports in a form module with the attributes `АдресСхемы` and
/// `Настройки` and the module variable `Кэш`.
fn reported(params: &str, body: &str) -> usize {
    let source =
        format!("Перем Кэш;\n&НаСервере\nФункция Прочитать({params})\n{body}\nКонецФункции\n");
    reported_in(&source)
}

fn reported_in(source: &str) -> usize {
    let form = r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.10"><Attributes><Attribute name="АдресСхемы" id="1"/><Attribute name="Настройки" id="2"/></Attributes></Form>"#;
    crate::test_utils::check_form_with_form_xml(source, form)
        .iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::MissingTempStorageDeletion)
        .count()
}

#[test]
fn an_address_kept_in_the_state_of_the_form_is_not_reported() {
    for body in [
        "Схема = ПолучитьИзВременногоХранилища(АдресСхемы);",
        "Схема = ПолучитьИзВременногоХранилища(Настройки.АдресСхемы);",
        "Схема = ПолучитьИзВременногоХранилища(ЭтотОбъект.АдресСхемы);",
        "Схема = ПолучитьИзВременногоХранилища(Кэш);",
        "АдресСхемы = Новый Структура;\nСхема = ПолучитьИзВременногоХранилища(АдресСхемы);",
        "Адрес = АдресСхемы;\nСхема = ПолучитьИзВременногоХранилища(Адрес);",
        "Схема = ПолучитьИзВременногоХранилища(АдресСхемы);\nАдресСхемы = ПоместитьВоВременноеХранилище(Схема, АдресСхемы);",
    ] {
        assert_eq!(reported("", body), 0, "{body}");
    }
    for body in [
        "Схема = ПолучитьИзВременногоХранилища(Адрес);\nАдресСхемы = Адрес;",
        "АдресСхемы = Адрес;\nСхема = ПолучитьИзВременногоХранилища(Адрес);",
        "Схема = ПолучитьИзВременногоХранилища(Адрес);\nВозврат Адрес;",
    ] {
        assert_eq!(reported("Адрес", body), 0, "{body}");
    }
}

#[test]
fn an_address_nobody_keeps_is_reported() {
    for body in [
        "Схема = ПолучитьИзВременногоХранилища(Адрес);",
        "Схема = ПолучитьИзВременногоХранилища(Адрес.Хранение);",
        "Копия = Адрес;\nСхема = ПолучитьИзВременногоХранилища(Копия);",
        // A parameter hides the module variable of the same name.
        "Схема = ПолучитьИзВременногоХранилища(Кэш);",
    ] {
        assert_eq!(reported("Адрес, Кэш", body), 1, "{body}");
    }
}

#[test]
fn a_method_without_the_form_sees_no_attributes() {
    let source = "&НаСервереБезКонтекста\nПроцедура Прочитать()\nАдресСхемы = \"\";\nСхема = ПолучитьИзВременногоХранилища(АдресСхемы);\nКонецПроцедуры\n";
    assert_eq!(reported_in(source), 1);
}

#[test]
fn a_replaced_address_of_the_state_has_to_be_deleted() {
    let read = "Схема = ПолучитьИзВременногоХранилища(АдресСхемы);";
    let put = "АдресСхемы = ПоместитьВоВременноеХранилище(Схема, Новый УникальныйИдентификатор);";
    assert_eq!(reported("", &format!("{read}\n{put}")), 1);

    for delete in [
        "УдалитьИзВременногоХранилища(Прежний);",
        "Если ЭтоАдресВременногоХранилища(Прежний) Тогда\nУдалитьИзВременногоХранилища(Прежний);\nКонецЕсли;",
    ] {
        let body = format!("Прежний = АдресСхемы;\n{read}\n{put}\n{delete}");
        assert_eq!(reported("", &body), 0, "{body}");
    }
    let late = format!(
        "Прежний = АдресСхемы;\n{put}\n{read}\n{put}\nУдалитьИзВременногоХранилища(Прежний);"
    );
    assert_eq!(reported("", &late), 1, "the copy names an earlier address");
}

#[test]
fn a_deletion_under_a_check_of_the_same_address_is_enough() {
    let read = "Данные = ПолучитьИзВременногоХранилища(Адрес);";
    for (check, count) in [
        ("ЭтоАдресВременногоХранилища(Адрес)", 0),
        ("ЗначениеЗаполнено(Адрес)", 0),
        ("ЗначениеЗаполнено(Данные)", 1),
        ("Данные = Неопределено", 1),
    ] {
        let body =
            format!("{read}\nЕсли {check} Тогда\nУдалитьИзВременногоХранилища(Адрес);\nКонецЕсли;");
        assert_eq!(reported("Адрес", &body), count, "{body}");
    }
    let body = format!(
        "{read}\nЕсли ЗначениеЗаполнено(Адрес) Тогда\nЕсли Данные = 1 Тогда\nВозврат 0;\nКонецЕсли;\nУдалитьИзВременногоХранилища(Адрес);\nКонецЕсли;"
    );
    assert_eq!(reported("Адрес", &body), 1, "the early return skips the deletion");
}

#[test]
fn the_data_of_a_details_description_belongs_to_the_description() {
    let body = "Расшифровка = Новый ОписаниеОбработкиРасшифровкиКомпоновкиДанных(Адрес, Код, Настройки);\nДанные = ПолучитьИзВременногоХранилища(Расшифровка.Данные);";
    assert_eq!(reported("Адрес, Код", body), 0);

    for (ty, count) in
        [("ОписаниеОбработкиРасшифровкиКомпоновкиДанных", 0), ("Структура", 1), ("Произвольный", 1)]
    {
        let source = format!(
            "// Читает данные расшифровки.\n//\n// Параметры:\n//  Расшифровка - {ty} - описание расшифровки\n//\n&НаСервере\nПроцедура Прочитать(Расшифровка)\nДанные = ПолучитьИзВременногоХранилища(Расшифровка.Данные);\nКонецПроцедуры\n"
        );
        assert_eq!(reported_in(&source), count, "{ty}");
    }
}

#[test]
fn a_copy_or_a_store_made_on_one_path_leaves_the_other_open() {
    let read = "Данные = ПолучитьИзВременногоХранилища(Адрес);";
    for (body, count) in [
        ("{read}\nЕсли Флаг Тогда\nАдресСхемы = Адрес;\nКонецЕсли;", 1),
        ("{read}\nЕсли Флаг Тогда\nАдресСхемы = Адрес;\nИначе\nУдалитьИзВременногоХранилища(Адрес);\nКонецЕсли;", 0),
        ("Если Флаг Тогда\nКопия = Адрес;\nКонецЕсли;\n{read}\nУдалитьИзВременногоХранилища(Копия);", 1),
        ("Копия = Адрес;\n{read}\nУдалитьИзВременногоХранилища(Копия);", 0),
        ("{read}\nКопия = Адрес;\nАдрес = Другой;\nУдалитьИзВременногоХранилища(Копия);", 0),
    ] {
        let body = body.replace("{read}", read);
        assert_eq!(reported("Адрес, Флаг, Другой", &body), count, "{body}");
    }
}

#[test]
fn an_address_lost_before_its_release_is_reported() {
    let read = "Данные = ПолучитьИзВременногоХранилища(Адрес);";
    for rest in [
        "Адрес = Другой;\nВозврат Адрес;",
        "Адрес = Другой;\nУдалитьИзВременногоХранилища(Адрес);",
        "Адрес = Другой;\nЕсли ЭтоАдресВременногоХранилища(Адрес) Тогда\nУдалитьИзВременногоХранилища(Адрес);\nКонецЕсли;",
        "Если ЭтоАдресВременногоХранилища(Адрес) Тогда\nАдрес = Другой;\nУдалитьИзВременногоХранилища(Адрес);\nКонецЕсли;",
    ] {
        let body = format!("{read}\n{rest}");
        assert_eq!(reported("Адрес, Другой", &body), 1, "{body}");
    }
}

#[test]
fn a_replacement_inside_a_loop_loses_the_earlier_address() {
    let read = "Схема = ПолучитьИзВременногоХранилища(АдресСхемы);";
    let replaced = format!(
        "Пока Флаг Цикл\n{read}\nАдресСхемы = ПоместитьВоВременноеХранилище(Схема, Новый УникальныйИдентификатор);\nКонецЦикла;"
    );
    assert_eq!(reported("Флаг", &replaced), 1, "{replaced}");
    let kept = format!("Пока Флаг Цикл\n{read}\nКонецЦикла;");
    assert_eq!(reported("Флаг", &kept), 0, "{kept}");
    let released = "Для Каждого Адрес Из Адреса Цикл\nДанные = ПолучитьИзВременногоХранилища(Адрес);\nУдалитьИзВременногоХранилища(Адрес);\nКонецЦикла;";
    assert_eq!(reported("Адреса", released), 0, "{released}");
}

#[test]
fn an_early_exit_for_an_empty_address_needs_no_release() {
    for check in [
        "НЕ ЗначениеЗаполнено(Адрес)",
        "НЕ (ЭтоАдресВременногоХранилища(Адрес) И ЗначениеЗаполнено(Адрес))",
    ] {
        let body = format!(
            "Данные = ПолучитьИзВременногоХранилища(Адрес);\nЕсли {check} Тогда\nВозврат 0;\nКонецЕсли;\nУдалитьИзВременногоХранилища(Адрес);"
        );
        let count = usize::from(check.contains(" И "));
        assert_eq!(reported("Адрес", &body), count, "{body}");
    }
}

#[test]
fn a_method_of_the_module_is_not_the_platform_function() {
    let own = "\nПроцедура УдалитьИзВременногоХранилища(Адрес)\nКонецПроцедуры\n";
    let source = format!(
        "&НаСервере\nПроцедура Прочитать(Адрес)\nДанные = ПолучитьИзВременногоХранилища(Адрес);\nУдалитьИзВременногоХранилища(Адрес);\nКонецПроцедуры\n{own}"
    );
    assert_eq!(reported_in(&source), 1);
}

#[test]
fn a_field_is_one_place_under_every_name_of_its_object() {
    let body = "Копия = Настройки;\nСхема = ПолучитьИзВременногоХранилища(Копия.АдресСхемы);";
    assert_eq!(reported("", body), 0);
    let replaced = format!("{body}\nКопия.АдресСхемы = Другой;");
    assert_eq!(reported("Другой", &replaced), 1);
}

#[test]
fn a_documented_parameter_that_was_replaced_is_no_description() {
    let source = "// Читает данные расшифровки.\n//\n// Параметры:\n//  Расшифровка - ОписаниеОбработкиРасшифровкиКомпоновкиДанных - описание расшифровки\n//\n&НаСервере\nПроцедура Прочитать(Расшифровка)\nРасшифровка = Новый Структура(\"Данные\");\nДанные = ПолучитьИзВременногоХранилища(Расшифровка.Данные);\nКонецПроцедуры\n";
    assert_eq!(reported_in(source), 1);
}

#[test]
fn an_address_passed_to_the_form_is_kept_only_by_its_state() {
    for read in [
        "Схема = ПолучитьИзВременногоХранилища(Параметры.АдресСхемы);",
        "Схема = ПолучитьИзВременногоХранилища(ЭтотОбъект.Параметры.АдресСхемы);",
    ] {
        assert_eq!(reported("", read), 1, "{read}");
    }
    let stored = "АдресСхемы = Параметры.АдресСхемы;\nСхема = ПолучитьИзВременногоХранилища(Параметры.АдресСхемы);";
    assert_eq!(reported("", stored), 0);
}

#[test]
fn many_copied_arguments_and_copies_in_turn_do_not_grow_the_analysis() {
    let names: Vec<_> = (0..24).map(|number| format!("п{number}")).collect();
    let copies: String = names.iter().map(|name| format!("{name} = Источник.{name};\n")).collect();
    let body = format!(
        "{copies}Данные = ПолучитьИзВременногоХранилища(Адрес);\nЗаполнить({});",
        names.join(", ")
    );
    assert_eq!(reported("Адрес, Источник", &body), 1);

    let in_turn = "А = Б.П;\nБ = А.К;\n".repeat(40);
    let body = format!("{in_turn}Данные = ПолучитьИзВременногоХранилища(А.Адрес);");
    assert_eq!(reported("А, Б", &body), 1);
}
