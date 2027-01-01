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

    let shared_dag = "А = Б.М[Б.К].Узел;\nБ = А.М[А.К].Узел;\n".repeat(18);
    let body = format!("{shared_dag}Данные = ПолучитьИзВременногоХранилища(Адрес);");
    assert_eq!(reported("А, Б, Адрес", &body), 1);
}

#[test]
fn different_state_owners_on_each_branch_keep_the_address() {
    let both_kept = "Д = ПолучитьИзВременногоХранилища(Адрес);\nЕсли Флаг Тогда\nАдресСхемы = Адрес;\nИначе\nКэш = Адрес;\nКонецЕсли;";
    assert_eq!(reported("Адрес, Флаг", both_kept), 0);

    let one_overwritten = format!("{both_kept}\nАдресСхемы = Другой;");
    assert_eq!(reported("Адрес, Флаг, Другой", &one_overwritten), 1);

    // Writing through a branch-dependent container alias invalidates that branch's kept owner.
    let branch_alias_overwritten = "Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                    Если Флаг Тогда\nКопия = Кэш;\nКэш[0] = Адрес;\n\
                                    Иначе\nКопия = Резерв;\nАдресСхемы = Адрес;\nКонецЕсли;\n\
                                    Копия[0] = Другой;";
    assert_eq!(reported("Адрес, Флаг, Резерв, Другой", branch_alias_overwritten), 1);

    // Rebinding the local alias before writing leaves the kept container intact.
    let branch_alias_rebound = "Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                Если Флаг Тогда\nКопия = Кэш;\nКэш[0] = Адрес;\n\
                                Иначе\nКопия = Резерв;\nАдресСхемы = Адрес;\nКонецЕсли;\n\
                                Копия = Резерв;\nКопия[0] = Другой;";
    assert_eq!(reported("Адрес, Флаг, Резерв, Другой", branch_alias_rebound), 0);

    // Copying the branch alias to another local variable before writing also invalidates the slot.
    let branch_alias_chained = "Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                Если Флаг Тогда\nКопия = Кэш;\nКэш[0] = Адрес;\n\
                                Иначе\nКопия = Резерв;\nАдресСхемы = Адрес;\nКонецЕсли;\n\
                                Копия2 = Копия;\nКопия2[0] = Другой;";
    assert_eq!(reported("Адрес, Флаг, Резерв, Другой", branch_alias_chained), 1);

    // Mutating a nested container field through a branch alias invalidates the kept slot.
    let nested_branch_alias = "Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                               Если Флаг Тогда\nКопия = Кэш;\nКэш.Влож.Адрес = Адрес;\n\
                               Иначе\nКопия = Резерв;\nАдресСхемы = Адрес;\nКонецЕсли;\n\
                               Копия.Влож = Другой;";
    assert_eq!(reported("Адрес, Флаг, Резерв, Другой", nested_branch_alias), 1);

    // Copying a value from a local field into module state is independent of later local writes.
    let copied_from_local_field = "Д = ПолучитьИзВременногоХранилища(Лок.Адрес);\n\
                                   АдресСхемы = Лок.Адрес;\n\
                                   Лок.Адрес = Другой;";
    assert_eq!(reported("Лок, Другой", copied_from_local_field), 0);

    // Two independent module state variables keep the address even if one is overwritten.
    let two_state_vars = "Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                          АдресСхемы = Адрес;\n\
                          Кэш = Адрес;\n\
                          АдресСхемы = Другой;";
    assert_eq!(reported("Адрес, Другой", two_state_vars), 0);

    // Rebinding a local field that pointed to a kept container leaves the kept container intact.
    let local_field_rebound = "Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                               Лок.Поле = Кэш;\n\
                               Кэш[0] = Адрес;\n\
                               Лок.Поле = Другой;";
    assert_eq!(reported("Адрес, Лок, Другой", local_field_rebound), 0);

    // Rebinding a local copy of a nested state container does not mutate the container.
    let nested_copy_rebound = "Копия = Кэш.Влож;\n\
                               Д = ПолучитьИзВременногоХранилища(Кэш.Влож.Адрес);\n\
                               Копия = Другой;";
    assert_eq!(reported("Другой", nested_copy_rebound), 0);

    // Writing through a branch alias invalidates holders too, so returning the original path
    // cannot close the overwritten read.
    let branch_alias_kills_holder = "Д = ПолучитьИзВременногоХранилища(Кэш[0]);\n\
                                     Если Флаг Тогда\nКопия = Кэш;\n\
                                     Иначе\nКопия = Резерв;\nКонецЕсли;\n\
                                     Копия[0] = Другой;\n\
                                     Возврат Кэш[0];";
    assert_eq!(reported("Флаг, Резерв, Другой", branch_alias_kills_holder), 1);

    // Copying the key after a conditional container alias still invalidates on alias write.
    let key_copy_with_branch_alias = "Д = ПолучитьИзВременногоХранилища(Кэш[Номер]);\n\
                                      Если Флаг Тогда\nКопия = Кэш;\n\
                                      Иначе\nКопия = Резерв;\nКонецЕсли;\n\
                                      Старый = Номер;\n\
                                      Копия[Старый] = Другой;";
    assert_eq!(reported("Номер, Флаг, Резерв, Другой", key_copy_with_branch_alias), 1);

    // Replacing a nested container field on an aliased root keeps the root alias alive for deeper writes.
    let nested_reinitialized = "Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                Копия = Кэш;\n\
                                Кэш.Влож = Новый Структура(\"Адрес\", Адрес);\n\
                                Кэш.Влож.Адрес = Адрес;\n\
                                Копия.Влож.Адрес = Другой;";
    assert_eq!(reported("Адрес, Другой", nested_reinitialized), 1);

    // Many independent conditional local aliases do not blow up or drop the shared kept owner.
    let mut many_branch_aliases = String::from("Д = ПолучитьИзВременногоХранилища(Кэш[0]);\n");
    for i in 1..=5 {
        many_branch_aliases.push_str(&format!("Если Ф{i} Тогда\nКопия{i} = Кэш;\nКонецЕсли;\n"));
    }
    assert_eq!(reported("Ф1, Ф2, Ф3, Ф4, Ф5", &many_branch_aliases), 0);

    // An alias created only on a branch without the read does not invalidate the read's owner.
    let alias_on_other_branch = "Если Флаг Тогда\n\
                                 Копия = Новый Массив(1);\n\
                                 Д = ПолучитьИзВременногоХранилища(Кэш[0]);\n\
                                 Иначе\nКопия = Кэш;\nКонецЕсли;\n\
                                 Копия[0] = Другой;";
    assert_eq!(reported("Флаг, Другой", alias_on_other_branch), 0);

    // An alias valid only on a branch with a different kept owner does not invalidate the other
    // branch's owner.
    let alias_on_different_owner_branch = "Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                           Если Флаг Тогда\nКопия = Кэш;\nАдресСхемы = Адрес;\n\
                                           Иначе\nКопия = Новый Массив(1);\nКэш[0] = Адрес;\n\
                                           КонецЕсли;\n\
                                           Копия[0] = Другой;";
    assert_eq!(reported("Адрес, Флаг, Другой", alias_on_different_owner_branch), 0);

    // Weak overwrite via a conditional parent alias does not erase a surviving saved child alias.
    let weak_overwrite_keeps_child_alias = "Копия = Кэш.Влож;\n\
                                            Если Флаг Тогда\nРабочий = Кэш;\n\
                                            Иначе\nРабочий = Новый Структура(\"Влож\");\nКонецЕсли;\n\
                                            Рабочий.Влож = Новый Структура(\"Адрес\", Запасной);\n\
                                            Д = ПолучитьИзВременногоХранилища(Кэш.Влож.Адрес);\n\
                                            Копия.Адрес = Другой;";
    assert_eq!(reported("Флаг, Запасной, Другой", weak_overwrite_keeps_child_alias), 1);

    // Copying a key after a branch join preserves exact tracking inside each branch's kept set.
    let key_copy_after_branch_join = "Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                      Если Флаг Тогда\nКэш[Номер] = Адрес;\n\
                                      Иначе\nАдресСхемы = Адрес;\nКонецЕсли;\n\
                                      Старый = Номер;\n\
                                      Номер = Номер + 1;\n\
                                      Кэш[Старый] = Другой;";
    assert_eq!(reported("Адрес, Флаг, Номер, Другой", key_copy_after_branch_join), 1);

    // Temporarily losing one branch's kept owner preserves per-branch alias separation once a new
    // shared owner is assigned.
    let temp_lost_owner_keeps_branch_aliases = "Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                                Если Флаг Тогда\nКопия = Кэш;\nАдресСхемы = Адрес;\n\
                                                Иначе\nКопия = Новый Массив(1);\nНастройки = Адрес;\n\
                                                КонецЕсли;\n\
                                                Настройки = Неопределено;\n\
                                                Кэш[0] = Адрес;\n\
                                                Копия[0] = Другой;";
    assert_eq!(reported("Адрес, Флаг, Другой", temp_lost_owner_keeps_branch_aliases), 0);

    // Writing through a conditional alias cannot revive a holder path whose base may have changed.
    let weak_target_invalidates_compound_holder =
        "Если Флаг Тогда\nКурсор = Позиция;\nИначе\nКурсор = Запасная;\nКонецЕсли;\n\
         Д = ПолучитьИзВременногоХранилища(Ячейки[Позиция.Ряд][Колонка]);\n\
         Курсор.Ряд = Колонка;\n\
         УдалитьИзВременногоХранилища(Ячейки[Позиция.Ряд][Курсор.Ряд]);";
    assert_eq!(
        reported(
            "Флаг, Позиция, Запасная, Ячейки, Колонка",
            weak_target_invalidates_compound_holder
        ),
        1
    );

    // An alias created only on a branch without the read does not block holder copying for the read.
    let other_branch_alias_allows_holder_copy =
        "Если Флаг Тогда\nКурсор = Новый Структура(\"Ряд\");\n\
         Д = ПолучитьИзВременногоХранилища(Ячейки[Позиция.Ряд][Колонка]);\n\
         Иначе\nКурсор = Позиция;\nКонецЕсли;\n\
         Курсор.Ряд = Колонка;\n\
         УдалитьИзВременногоХранилища(Ячейки[Позиция.Ряд][Курсор.Ряд]);";
    assert_eq!(
        reported("Флаг, Позиция, Ячейки, Колонка", other_branch_alias_allows_holder_copy),
        0
    );

    // A weak target appearing both inside `source` and in an outer base invalidates the renamed holder.
    let weak_target_inside_and_outside_source =
        "Если Флаг Тогда\nКурсор = Позиция;\nИначе\nКурсор = Запасная;\nКонецЕсли;\n\
         Д = ПолучитьИзВременногоХранилища(Позиция.Узел.Адреса[Позиция.Узел.Следующий.Номер]);\n\
         Курсор.Узел = Позиция.Узел.Следующий;\n\
         УдалитьИзВременногоХранилища(Позиция.Узел.Адреса[Курсор.Узел.Номер]);";
    assert_eq!(reported("Флаг, Позиция, Запасная", weak_target_inside_and_outside_source), 1);

    // Mutually exclusive branch container aliases keep their distinct kept owners separated.
    let mutually_exclusive_container_aliases = "Кэш = Новый Массив(2);\n\
                                                Кэш[0] = Новый Массив(1);\n\
                                                Кэш[1] = Новый Массив(1);\n\
                                                Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                                Если Флаг Тогда\nРабочий = Кэш[0];\nКэш[1][0] = Адрес;\n\
                                                Иначе\nРабочий = Кэш[1];\nКэш[0][0] = Адрес;\nКонецЕсли;\n\
                                                Рабочий[0] = Адрес;\n\
                                                Рабочий[0] = Неопределено;";
    assert_eq!(reported("Адрес, Флаг", mutually_exclusive_container_aliases), 0);

    // A target alias whose own index is overwritten by the write does not become a kept owner.
    let self_indexed_target_branch = "Кэш = Новый Соответствие;\n\
                                      Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                      Если Флаг Тогда\nКэш[Ключ] = Ключ;\nСообщить(Кэш[Кэш[Ключ]]);\n\
                                      Иначе\nАдресСхемы = Адрес;\nКонецЕсли;\n\
                                      Кэш[Ключ] = Адрес;\n\
                                      Кэш[Ключ] = Неопределено;";
    assert_eq!(reported("Адрес, Ключ, Флаг", self_indexed_target_branch), 1);

    let self_indexed_target_straight = "Кэш = Новый Соответствие;\n\
                                        Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                        Кэш[Ключ] = Ключ;\n\
                                        Сообщить(Кэш[Кэш[Ключ]]);\n\
                                        Кэш[Ключ] = Адрес;\n\
                                        Кэш[Ключ] = Неопределено;";
    assert_eq!(reported("Адрес, Ключ", self_indexed_target_straight), 1);

    // A branch-only container alias still records its kept target after a join.
    let branch_local_container_store = "Кэш = Новый Массив(1);\n\
                                        Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                        Если Флаг Тогда\nРабочий = Кэш;\n\
                                        Иначе\nРабочий = Новый Массив(1);\nАдресСхемы = Адрес;\n\
                                        КонецЕсли;\n\
                                        Рабочий[0] = Адрес;";
    assert_eq!(reported("Адрес, Флаг", branch_local_container_store), 0);

    // Writing into a kept container with a self-referential index still keeps the address in the
    // container (as a wildcard element) until the container itself is replaced.
    let self_indexed_container_kept = "Кэш = Новый Соответствие;\n\
                                       Если Флаг Тогда\nКэш[Ключ] = Ключ;\n\
                                       Иначе\nКэш[Ключ] = Запасной;\nКонецЕсли;\n\
                                       Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                       Кэш[Кэш[Ключ]] = Адрес;";
    assert_eq!(reported("Адрес, Ключ, Запасной, Флаг", self_indexed_container_kept), 0);

    let self_indexed_container_replaced =
        format!("{self_indexed_container_kept}\nКэш = Новый Соответствие;");
    assert_eq!(reported("Адрес, Ключ, Запасной, Флаг", &self_indexed_container_replaced), 1);

    let self_indexed_container_cleared = format!(
        "{self_indexed_container_kept}\nКэш[Ключ] = Неопределено;\nКэш[Запасной] = Неопределено;"
    );
    assert_eq!(reported("Адрес, Ключ, Запасной, Флаг", &self_indexed_container_cleared), 1);

    // Compacting branches past MAX_KEPT_PATHS across a loop back-edge converges monotonically.
    let loop_after_many_aliases = "Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                   Если Вид1 = 1 Тогда\nХ = П1;\nИначеЕсли Вид1 = 2 Тогда\nХ = П2;\nИначе\nХ = П3;\nКонецЕсли;\n\
                                   Если Вид2 = 1 Тогда\nУ = П1;\nИначеЕсли Вид2 = 2 Тогда\nУ = П2;\nИначе\nУ = П3;\nКонецЕсли;\n\
                                   Счетчик = Старт;\n\
                                   Пока Счетчик < 10 Цикл\nСчетчик = Счетчик + 1;\nКонецЦикла;";
    assert_eq!(reported("Адрес, Вид1, Вид2, П1, П2, П3, Старт", loop_after_many_aliases), 1);

    // Loop-header widening does not prevent downstream acyclic branches from tracking distinct
    // kept owners separately.
    let distinct_owners_after_widened_loop = format!(
        "{loop_after_many_aliases}\nЕсли Флаг Тогда\nАдресСхемы = Адрес;\nИначе\nКэш = Адрес;\nКонецЕсли;"
    );
    assert_eq!(
        reported("Адрес, Вид1, Вид2, П1, П2, П3, Старт, Флаг", &distinct_owners_after_widened_loop),
        0
    );

    // Loop moving ownership across containers after an earlier overflow converges via widening.
    let mut moving_owner_loop = String::from(
        "Кэш = Новый Массив(1);\nНастройки = Новый Массив(1);\n\
         Тек = Кэш;\nСлед = Настройки;\nПотом = Кэш;\n\
         Д = ПолучитьИзВременногоХранилища(Адрес);\nКэш[0] = Адрес;\n",
    );
    for i in 1..=5 {
        moving_owner_loop.push_str(&format!("Если Ф{i} Тогда\nКопия{i} = Адрес;\nКонецЕсли;\n"));
    }
    moving_owner_loop.push_str(
        "Для Сч = 1 По 4 Цикл\nСтар = Тек;\nТек = След;\nСлед = Потом;\n\
         Потом = Новый Массив(1);\nТек[0] = Адрес;\nСтар[0] = Неопределено;\nКонецЦикла;",
    );
    assert_eq!(reported("Адрес, Ф1, Ф2, Ф3, Ф4, Ф5", &moving_owner_loop), 1);

    // Acyclic branches after a one-time overflow still stay separated when below the cap.
    let mut fresh_branches_after_overflow = String::from(
        "Кэш = Новый Массив(2);\nКэш[0] = Новый Массив(1);\nКэш[1] = Новый Массив(1);\n\
         Д = ПолучитьИзВременногоХранилища(Адрес);\n",
    );
    for i in 1..=5 {
        fresh_branches_after_overflow
            .push_str(&format!("Если Ф{i} Тогда\nКопия{i} = Адрес;\nКонецЕсли;\n"));
    }
    fresh_branches_after_overflow.push_str(
        "Если Флаг Тогда\nРабочий = Кэш[0];\nИначе\nРабочий = Кэш[1];\nКонецЕсли;\n\
         Рабочий[0] = Адрес;",
    );
    assert_eq!(reported("Адрес, Ф1, Ф2, Ф3, Ф4, Ф5, Флаг", &fresh_branches_after_overflow), 0);

    // Must-aliased names of a self-indexed target slot stay grouped so rebinding one container
    // reference preserves the other.
    let self_indexed_aliased_container = "Кэш = Новый Соответствие;\n\
                                          Настройки = Кэш;\n\
                                          Если Флаг Тогда\nКэш[Ключ] = Ключ;\n\
                                          Иначе\nКэш[Ключ] = Запасной;\nКонецЕсли;\n\
                                          Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                          Кэш[Кэш[Ключ]] = Адрес;\n\
                                          Настройки = Неопределено;";
    assert_eq!(reported("Адрес, Ключ, Запасной, Флаг", self_indexed_aliased_container), 0);

    // After loop widening, a may-only alias of the written container is not treated as a
    // standalone owner without the written container itself, while clearing the concrete slot
    // still exposes a leak.
    let widened_may_alias_flow = loop_after_many_aliases.replace(
        "Х = П1;",
        "Х = П1;\nНастройки = Кэш;\nКэш[Ключ] = Ключ;\nСообщить(Настройки[Ключ]);",
    );
    let self_indexed_may_alias_rebound = format!(
        "Кэш = Новый Соответствие;\nКэш[Ключ] = Запасной;\n{widened_may_alias_flow}\n\
         Кэш[Кэш[Ключ]] = Адрес;\nНастройки = Неопределено;\nАдрес = Другой;\n\
         Д2 = ПолучитьИзВременногоХранилища(Адрес);\nУдалитьИзВременногоХранилища(Адрес);"
    );
    assert_eq!(
        reported(
            "Адрес, Вид1, Вид2, П1, П2, П3, Старт, Ключ, Запасной, Другой",
            &self_indexed_may_alias_rebound
        ),
        0
    );
    let self_indexed_may_alias_slot_cleared = format!(
        "Кэш = Новый Соответствие;\nКэш[Ключ] = Запасной;\n{widened_may_alias_flow}\n\
         Кэш[Кэш[Ключ]] = Адрес;\nКэш[Ключ] = Неопределено;\nАдрес = Другой;\n\
         Д2 = ПолучитьИзВременногоХранилища(Адрес);\nУдалитьИзВременногоХранилища(Адрес);"
    );
    assert_eq!(
        reported(
            "Адрес, Вид1, Вид2, П1, П2, П3, Старт, Ключ, Запасной, Другой",
            &self_indexed_may_alias_slot_cleared
        ),
        1
    );

    // Copying a nested field through a may-aliased parent propagates its parent-induced may-alias
    // so clearing a slot through the copy catches the leak, while a copy taken before the field
    // was reinitialized does not alias the new field.
    assert_eq!(
        reported(
            "Адрес, Флаг, СамКлюч, Ключ, Запасной",
            "Кэш = Новый Структура(\"Влож\");\n\
             Настройки = Новый Структура(\"Влож\", Новый Соответствие);\n\
             Если Флаг Тогда\nНастройки = Кэш;\nКонецЕсли;\n\
             Кэш.Влож = Новый Соответствие;\n\
             Копия = Настройки.Влож;\n\
             Если СамКлюч Тогда\nКэш.Влож[Ключ] = Ключ;\nИначе\nКэш.Влож[Ключ] = Запасной;\nКонецЕсли;\n\
             Сообщить(Настройки.Влож[Ключ]);\n\
             Д = ПолучитьИзВременногоХранилища(Адрес);\n\
             Кэш.Влож[Кэш.Влож[Ключ]] = Адрес;\n\
             Копия[Ключ] = Неопределено;"
        ),
        1
    );
    assert_eq!(
        reported(
            "Адрес, Флаг, СамКлюч, Ключ, Запасной",
            "Кэш = Новый Структура(\"Влож\", Новый Соответствие);\n\
             Настройки = Новый Структура(\"Влож\", Новый Соответствие);\n\
             Если Флаг Тогда\nНастройки = Кэш;\nКонецЕсли;\n\
             Копия = Настройки.Влож;\n\
             Кэш.Влож = Новый Соответствие;\n\
             Если СамКлюч Тогда\nКэш.Влож[Ключ] = Ключ;\nИначе\nКэш.Влож[Ключ] = Запасной;\nКонецЕсли;\n\
             Сообщить(Настройки.Влож[Ключ]);\n\
             Д = ПолучитьИзВременногоХранилища(Адрес);\n\
             Кэш.Влож[Кэш.Влож[Ключ]] = Адрес;\n\
             Копия[Ключ] = Неопределено;"
        ),
        0
    );

    // Copying an indexed element after correlated branch assignments does not pair a container
    // from one branch with an index from the other, while still tracking the reachable branches.
    let correlated_branch_prefix = "Левый = Новый Массив(2);\n\
                                    Правый = Новый Массив(2);\n\
                                    ИндексА = 0;\n\
                                    ИндексБ = 1;\n\
                                    Если Флаг Тогда\nРабочий = Левый;\nНомер = ИндексБ;\n\
                                    Иначе\nРабочий = Правый;\nНомер = ИндексА;\nКонецЕсли;\n\
                                    Левый[ИндексА] = Новый Структура(\"Адрес\", Адрес);\n\
                                    Левый[ИндексБ] = Новый Структура(\"Адрес\", Адрес);\n\
                                    Правый[ИндексА] = Новый Структура(\"Адрес\");\n\
                                    Копия = Рабочий[Номер];";
    assert_eq!(
        reported(
            "Адрес, Флаг",
            &format!(
                "{correlated_branch_prefix}\n\
                 Д = ПолучитьИзВременногоХранилища(Левый[ИндексА].Адрес);\n\
                 Копия.Адрес = Неопределено;\n\
                 УдалитьИзВременногоХранилища(Левый[ИндексА].Адрес);"
            )
        ),
        0
    );
    assert_eq!(
        reported(
            "Адрес, Флаг",
            &format!(
                "{correlated_branch_prefix}\n\
                 Д = ПолучитьИзВременногоХранилища(Левый[ИндексБ].Адрес);\n\
                 Копия.Адрес = Неопределено;\n\
                 УдалитьИзВременногоХранилища(Левый[ИндексБ].Адрес);"
            )
        ),
        1
    );

    // Equal old values before a correlated split (or writing through a temporary variable) do not
    // link unreachable slots after overwrite.
    let prior_equal_prefix = correlated_branch_prefix.replace(
        "Если Флаг Тогда",
        "Левый[ИндексБ] = Новый Структура(\"Адрес\");\nЛевый[ИндексА] = Левый[ИндексБ];\nЕсли Флаг Тогда",
    );
    assert_eq!(
        reported(
            "Адрес, Флаг",
            &format!(
                "{prior_equal_prefix}\n\
                 Д = ПолучитьИзВременногоХранилища(Левый[ИндексА].Адрес);\n\
                 Копия.Адрес = Неопределено;\n\
                 УдалитьИзВременногоХранилища(Левый[ИндексА].Адрес);"
            )
        ),
        0
    );
    let via_temp_prefix = correlated_branch_prefix.replace(
        "Левый[ИндексА] = Новый Структура(\"Адрес\", Адрес);",
        "Врем = Новый Структура(\"Адрес\", Адрес);\nЛевый[ИндексА] = Врем;",
    );
    assert_eq!(
        reported(
            "Адрес, Флаг",
            &format!(
                "{via_temp_prefix}\n\
                 Д = ПолучитьИзВременногоХранилища(Левый[ИндексА].Адрес);\n\
                 Копия.Адрес = Неопределено;\n\
                 УдалитьИзВременногоХранилища(Левый[ИндексА].Адрес);"
            )
        ),
        0
    );

    // Replacing a parent array field after a correlated branch preserves the reachable slot alias.
    assert_eq!(
        reported(
            "Адрес, Флаг",
            "Левый = Новый Структура(\"Данные\");\n\
             Правый = Новый Структура(\"Данные\");\n\
             ИндексА = 0;\n\
             ИндексБ = 1;\n\
             Если Флаг Тогда\nРабочий = Левый;\nНомер = ИндексБ;\n\
             Иначе\nРабочий = Правый;\nНомер = ИндексА;\nКонецЕсли;\n\
             Левый.Данные = Новый Массив(2);\n\
             Правый.Данные = Новый Массив(2);\n\
             Левый.Данные[ИндексБ] = Новый Структура(\"Адрес\", Адрес);\n\
             Правый.Данные[ИндексА] = Новый Структура(\"Адрес\");\n\
             Копия = Рабочий.Данные[Номер];\n\
             Д = ПолучитьИзВременногоХранилища(Левый.Данные[ИндексБ].Адрес);\n\
             Копия.Адрес = Неопределено;\n\
             УдалитьИзВременногоХранилища(Левый.Данные[ИндексБ].Адрес);"
        ),
        1
    );

    // Unrelated conditional reads do not crowd out another read's distinct kept-owner branches.
    let independent_reads: String = (1..=4)
        .map(|i| {
            format!("Если Ф{i} Тогда\nД{i} = ПолучитьИзВременногоХранилища(Настройки.Адрес{i});\nКонецЕсли;\n")
        })
        .collect();
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                 Если Флаг Тогда\nАдресСхемы = Адрес;\nИначе\nКэш = Адрес;\nКонецЕсли;\n\
                 {independent_reads}"
            )
        ),
        0
    );
    assert_eq!(
        reported(
            "Номер, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Д = ПолучитьИзВременногоХранилища(Кэш[Номер]);\n\
                 Если Флаг Тогда\nНомер = Номер + 1;\nКонецЕсли;\n\
                 {independent_reads}Кэш[Номер] = Неопределено;"
            )
        ),
        1
    );

    // Compaction before a write preserves correlated slot identity so writing a reference into a
    // reachable slot propagates to its copy, while still rejecting unreachable cross-branch pairs.
    let alias_choices: String =
        (1..=4).map(|i| format!("Если Ф{i} Тогда\nВариант{i} = Адрес;\nКонецЕсли;\n")).collect();
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Левый = Новый Массив(2);\nПравый = Новый Массив(2);\n\
                 ИндексА = 0;\nИндексБ = 1;\n\
                 Если Флаг Тогда\nРабочий = Левый;\nНомер = ИндексБ;\n\
                 Иначе\nРабочий = Правый;\nНомер = ИндексА;\nКонецЕсли;\n\
                 {alias_choices}\
                 Кэш = Новый Структура(\"Адрес\", Адрес);\n\
                 Левый[ИндексБ] = Кэш;\n\
                 Правый[ИндексА] = Новый Структура(\"Адрес\");\n\
                 Копия = Рабочий[Номер];\n\
                 Д = ПолучитьИзВременногоХранилища(Кэш.Адрес);\n\
                 Копия.Адрес = Неопределено;"
            )
        ),
        1
    );

    // Proof of address for a key on a conditional read's path survives merging with the non-read
    // branch when Put(value, key) is later used to index the container.
    assert_eq!(
        reported(
            "Ключ",
            "Если ЭтоАдресВременногоХранилища(Ключ) Тогда\n\
             Д = ПолучитьИзВременногоХранилища(Кэш[Ключ]);\n\
             КонецЕсли;\n\
             Копия = ПоместитьВоВременноеХранилище(1, Ключ);\n\
             Кэш[Копия] = Неопределено;"
        ),
        1
    );

    // Repeated read of an address kept under different state owners per branch stays protected
    // even after unrelated local alias branches trigger environment compaction.
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!("{both_kept}\n{alias_choices}Е = ПолучитьИзВременногоХранилища(Адрес);")
        ),
        0
    );

    // Copying an index key before advancing it still invalidates the correlated slot after
    // unrelated branches trigger environment compaction.
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4, Резерв, ИндексА, ИндексБ",
            &format!(
                "Если Флаг Тогда\nРабочий = Кэш;\nНомер = ИндексБ;\n\
                 Иначе\nРабочий = Резерв;\nНомер = ИндексА;\nКонецЕсли;\n\
                 {alias_choices}\
                 Старый = Номер;\nНомер = Номер + 1;\n\
                 Д = ПолучитьИзВременногоХранилища(Кэш[ИндексБ]);\n\
                 Рабочий[Старый] = Неопределено;"
            )
        ),
        1
    );

    // Replacing a shared array field on one parent keeps correlated container+index choices
    // separated across unrelated local branches.
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Левый = Новый Структура(\"Данные\");\n\
                 Правый = Новый Структура(\"Данные\");\n\
                 ИндексА = 0;\nИндексБ = 1;\n\
                 Левый.Данные = Новый Массив(2);\n\
                 Левый.Данные[ИндексБ] = Новый Структура(\"Адрес\");\n\
                 Правый.Данные = Левый.Данные;\n\
                 Если Флаг Тогда\nРабочий = Правый;\nНомер = ИндексБ;\n\
                 Иначе\nРабочий = Левый;\nНомер = ИндексА;\nКонецЕсли;\n\
                 {alias_choices}\
                 Левый.Данные = Новый Массив(2);\n\
                 Левый.Данные[ИндексА] = Новый Структура(\"Адрес\");\n\
                 Кэш = Новый Структура(\"Адрес\", Адрес);\n\
                 Левый.Данные[ИндексБ] = Кэш;\n\
                 Копия = Рабочий.Данные[Номер];\n\
                 Д = ПолучитьИзВременногоХранилища(Кэш.Адрес);\n\
                 Копия.Адрес = Неопределено;"
            )
        ),
        0
    );

    // Deep shared index DAGs complete quickly even when container aliases are compacted.
    let slot = |name: String| (0..4).fold(name, |s, _| format!("{s}[{s}]"));
    let deep_copies: String =
        (0..8).map(|i| format!("П{i} = {};\n", slot(format!("П{}", i + 1)))).collect();
    assert_eq!(
        reported(
            "П0, Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Д = ПолучитьИзВременногоХранилища(Кэш[П0]);\n\
                 Если Флаг Тогда\nРабочий = Кэш;\nКонецЕсли;\n\
                 {alias_choices}П8 = Новый Соответствие;\n\
                 Рабочий[П0] = Неопределено;\n{deep_copies}"
            )
        ),
        1
    );

    // Compaction on an already-open read also keeps correlated container+index aliases separate
    // across unrelated local branches.
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Левый = Новый Массив(2);\nПравый = Новый Массив(2);\n\
                 ИндексА = 0;\nИндексБ = 1;\n\
                 Левый[ИндексА] = ПоместитьВоВременноеХранилище(1);\n\
                 Д = ПолучитьИзВременногоХранилища(Левый[ИндексА]);\n\
                 Если Флаг Тогда\nРабочий = Левый;\nНомер = ИндексБ;\n\
                 Иначе\nРабочий = Правый;\nНомер = ИндексА;\nКонецЕсли;\n\
                 {alias_choices}Рабочий[Номер] = Неопределено;\n\
                 УдалитьИзВременногоХранилища(Левый[ИндексА]);"
            )
        ),
        0
    );

    // A later Read on a conditional branch also proves its argument is a temp-storage address
    // for reads opened earlier on that same branch.
    assert_eq!(
        reported(
            "Флаг, Ключ",
            "Если Флаг Тогда\n\
             Д = ПолучитьИзВременногоХранилища(Кэш[Ключ]);\n\
             Е = ПолучитьИзВременногоХранилища(Ключ);\n\
             КонецЕсли;\n\
             Копия = ПоместитьВоВременноеХранилище(1, Ключ);\n\
             Кэш[Копия] = Неопределено;\n\
             УдалитьИзВременногоХранилища(Копия);"
        ),
        1
    );

    // Synthesized indexed places for unused local copies do not split environment compaction keys.
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4, Таблица",
            &format!(
                "{both_kept}\n{alias_choices}\
                 Е = ПолучитьИзВременногоХранилища(Адрес);\n\
                 Значение = Таблица[Адрес];"
            )
        ),
        0
    );

    // Intermediate copy chains flowing into container/index accesses stay in compaction keys.
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Левый = Новый Массив(2);\nПравый = Новый Массив(2);\n\
                 ИндексА = 0;\nИндексБ = 1;\n\
                 Левый[ИндексА] = ПоместитьВоВременноеХранилище(1);\n\
                 Если Флаг Тогда\nИсточник = Левый;\nКлюч = ИндексБ;\n\
                 Иначе\nИсточник = Правый;\nКлюч = ИндексА;\nКонецЕсли;\n\
                 {alias_choices}Рабочий = Источник;\nНомер = Ключ;\n\
                 Д = ПолучитьИзВременногоХранилища(Левый[ИндексА]);\n\
                 Рабочий[Номер] = Неопределено;\n\
                 УдалитьИзВременногоХранилища(Левый[ИндексА]);"
            )
        ),
        0
    );

    // Unused copies of an index into a kept collection do not create synthetic owner variants
    // that crowd out correlated container+index branches on an open read.
    assert_eq!(
        reported(
            "Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Кэш = Новый Массив(2);\nРезерв = Новый Массив(2);\n\
                 Адрес = 0;\nДругой = 1;\n\
                 Кэш[Адрес] = ПоместитьВоВременноеХранилище(1);\n\
                 Д = ПолучитьИзВременногоХранилища(Кэш[Адрес]);\n\
                 Если Флаг Тогда\nРабочий = Кэш;\nНомер = Другой;\n\
                 Иначе\nРабочий = Резерв;\nНомер = Адрес;\nКонецЕсли;\n\
                 {alias_choices}Рабочий[Номер] = Неопределено;\n\
                 УдалитьИзВременногоХранилища(Кэш[Адрес]);"
            )
        ),
        0
    );

    // Unobserved writes into fields of a fresh local structure do not split env compaction keys.
    let field_copies = alias_choices.replace("Вариант", "Пакет.Вариант");
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "{both_kept}\n\
                 Пакет = Новый Структура(\"Вариант1,Вариант2,Вариант3,Вариант4\");\n\
                 {field_copies}Е = ПолучитьИзВременногоХранилища(Адрес);"
            )
        ),
        0
    );

    // Synthesized local-object fields used as indices of kept owners stay in relevant compaction
    // keys after the temporary base variable is cleared.
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Кэш = Новый Массив(2);\n\
                 Левый = Новый Структура(\"Номер\", 0);\n\
                 Правый = Новый Структура(\"Номер\", 1);\n\
                 Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                 Если Флаг Тогда\nРабочий = Левый;\nИначе\nРабочий = Правый;\nКонецЕсли;\n\
                 Кэш[Рабочий.Номер] = Адрес;\n\
                 Рабочий = Неопределено;\n\
                 {alias_choices}"
            )
        ),
        0
    );

    // Storing a kept owner into a nested slot via a container copy and writing through the
    // original container still synthesizes and tracks the owner's field.
    assert_eq!(
        reported(
            "Адрес",
            "Кэш = Новый Структура(\"Адрес\");\n\
             Пакет = Новый Структура(\"Узел\");\n\
             Копия = Пакет;\n\
             Копия.Узел = Кэш;\n\
             Д = ПолучитьИзВременногоХранилища(Адрес);\n\
             Пакет.Узел.Адрес = Адрес;"
        ),
        0
    );

    // Unobserved writes into sibling fields of a local structure whose other field is read do
    // not split environment compaction keys.
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Пакет = Новый Структура(\"Основной,Вариант1,Вариант2,Вариант3,Вариант4\");\n\
                 Пакет.Основной = Адрес;\n\
                 {both_kept}\n\
                 {field_copies}\
                 Е = ПолучитьИзВременногоХранилища(Пакет.Основной);"
            )
        ),
        0
    );

    // Branch-dependent kept container stored through a container copy survives compaction past
    // unobserved sibling writes on the same container.
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Кэш = Новый Структура(\"Адрес\");\n\
                 Настройки = Новый Структура(\"Адрес\");\n\
                 Пакет = Новый Структура(\"Узел,Вариант1,Вариант2,Вариант3,Вариант4\");\n\
                 Копия = Пакет;\n\
                 Если Флаг Тогда\nКопия.Узел = Кэш;\nИначе\nКопия.Узел = Настройки;\nКонецЕсли;\n\
                 {field_copies}\
                 Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                 Пакет.Узел.Адрес = Адрес;"
            )
        ),
        0
    );

    // Pre-existing expressions naming an owner index field stay in relevant compaction keys.
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Кэш = Новый Массив(2);\n\
                 Левый = Новый Структура(\"Номер\", 0);\n\
                 Правый = Новый Структура(\"Номер\", 1);\n\
                 Сообщить(Левый.Номер);\n\
                 Сообщить(Правый.Номер);\n\
                 Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                 Если Флаг Тогда\nРабочий = Левый;\nИначе\nРабочий = Правый;\nКонецЕсли;\n\
                 Кэш[Рабочий.Номер] = Адрес;\n\
                 Рабочий = Неопределено;\n\
                 {alias_choices}"
            )
        ),
        0
    );

    // Reusing one temporary variable for state and an independent local container (even when a
    // shared sub-field is read through that temporary) does not pull unobserved writes on the
    // local container into compaction keys.
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Пакет = Новый Структура(\"Вариант1,Вариант2,Вариант3,Вариант4\");\n\
                 Рабочий = Настройки;\n\
                 Сообщить(Рабочий);\n\
                 Рабочий = Пакет;\n\
                 Сообщить(Рабочий);\n\
                 {both_kept}\n\
                 {field_copies}\
                 Е = ПолучитьИзВременногоХранилища(Адрес);"
            )
        ),
        0
    );
    let nested_field_copies = alias_choices.replace("Вариант", "Пакет.Узел.Вариант");
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Настройки = Новый Структура(\"Узел\");\n\
                 Пакет = Новый Структура(\"Узел\");\n\
                 Пакет.Узел = Новый Структура(\"Вариант1,Вариант2,Вариант3,Вариант4\");\n\
                 Рабочий = Настройки;\n\
                 Сообщить(Рабочий.Узел);\n\
                 Рабочий = Пакет;\n\
                 Сообщить(Рабочий.Узел);\n\
                 {both_kept}\n\
                 {nested_field_copies}\
                 Е = ПолучитьИзВременногоХранилища(Адрес);"
            )
        ),
        0
    );

    // Identically named fields accessed on an unrelated state object do not make unobserved
    // sibling fields on a local structure split compaction keys.
    let state_field_logs: String =
        (1..=4).map(|i| format!("Сообщить(Настройки.Вариант{i});\n")).collect();
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Настройки = Новый Структура(\"Вариант1,Вариант2,Вариант3,Вариант4\");\n\
                 {state_field_logs}\
                 Пакет = Новый Структура(\"Основной,Вариант1,Вариант2,Вариант3,Вариант4\");\n\
                 Пакет.Основной = Адрес;\n\
                 {both_kept}\n\
                 {field_copies}\
                 Е = ПолучитьИзВременногоХранилища(Пакет.Основной);"
            )
        ),
        0
    );

    // Unrelated local copy chains do not exhaust the copy-field synthesis budget before an
    // owner's alias field is synthesized.
    let unrelated_fields: String =
        (1..=10).map(|i| format!("Таб[Ряд][Кол].Поле{i} = 0;\n")).collect();
    assert_eq!(
        reported(
            "Адрес, Таб, Ряд, Кол",
            &format!(
                "Т1 = Таб;\nТ2 = Таб;\nР1 = Ряд;\nР2 = Ряд;\nК1 = Кол;\nК2 = Кол;\n\
                 {unrelated_fields}\
                 Кэш = Новый Структура(\"Адрес\");\n\
                 Копия = Кэш;\n\
                 Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                 Копия.Адрес = Адрес;"
            )
        ),
        0
    );

    // Copied state-index owners stay in compaction keys after the original index is cleared.
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Кэш = Новый Массив(1);\n\
                 Номер = 0;\n\
                 Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                 Кэш[Номер] = Адрес;\n\
                 Если Флаг Тогда\nНастройки = Номер;\nИначе\nАдресСхемы = Номер;\nКонецЕсли;\n\
                 Номер = Неопределено;\n\
                 {alias_choices}"
            )
        ),
        0
    );

    // Correlated index writes to a field inside a local matrix stay separated during compaction.
    assert_eq!(
        reported(
            "Таб, Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "ИндексА = 0;\nИндексБ = 1;\n\
                 Д = ПолучитьИзВременногоХранилища(Таб[ИндексА][ИндексА].Адрес);\n\
                 Если Флаг Тогда\nРяд = ИндексА;\nКол = ИндексБ;\n\
                 Иначе\nРяд = ИндексБ;\nКол = ИндексА;\nКонецЕсли;\n\
                 {alias_choices}\
                 Таб[Ряд][Кол].Адрес = Неопределено;\n\
                 УдалитьИзВременногоХранилища(Таб[ИндексА][ИндексА].Адрес);"
            )
        ),
        0
    );

    // Reusing a temporary variable to read a different field on state and a local container does
    // not bridge identically named unobserved sibling fields on the local container.
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Настройки = Новый Структура(\"Основной,Вариант1,Вариант2,Вариант3,Вариант4\");\n\
                 {state_field_logs}\
                 Пакет = Новый Структура(\"Основной,Вариант1,Вариант2,Вариант3,Вариант4\");\n\
                 Рабочий = Настройки;\n\
                 Сообщить(Рабочий.Основной);\n\
                 Рабочий = Пакет;\n\
                 Сообщить(Рабочий.Основной);\n\
                 {both_kept}\n\
                 {field_copies}\
                 Е = ПолучитьИзВременногоХранилища(Адрес);"
            )
        ),
        0
    );

    // Assigning the same literal constant does not bridge an unrelated copy explosion into a
    // multi-hop owner copy chain.
    let matrix_zeroes: String = (1..=8).map(|i| format!("Таб[Ряд][Кол].Поле{i} = 0;\n")).collect();
    assert_eq!(
        reported(
            "Адрес, Таб, Ряд, Кол",
            &format!(
                "Пакет = Новый Структура(\"Адрес,Счет\");\n\
                 Пакет.Адрес = Адрес;\n\
                 Пром = Пакет;\n\
                 Рабочий = Пром;\n\
                 Кэш = Рабочий;\n\
                 Кэш.Счет = 0;\n\
                 Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                 Т1 = Таб;\nТ2 = Таб;\nТ3 = Таб;\n\
                 Р1 = Ряд;\nР2 = Ряд;\nР3 = Ряд;\n\
                 К1 = Кол;\nК2 = Кол;\nК3 = Кол;\n\
                 {matrix_zeroes}"
            )
        ),
        0
    );

    // Branch-dependent kept container assigned before copying the outer container still survives
    // compaction across unobserved sibling writes.
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Кэш = Новый Структура(\"Адрес\");\n\
                 Настройки = Новый Структура(\"Адрес\");\n\
                 Копия = Новый Структура(\"Узел\");\n\
                 Пакет = Новый Структура(\"Вариант1,Вариант2,Вариант3,Вариант4\");\n\
                 Если Флаг Тогда\nКопия.Узел = Кэш;\nИначе\nКопия.Узел = Настройки;\nКонецЕсли;\n\
                 {field_copies}\
                 Пакет = Копия;\n\
                 Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                 Пакет.Узел.Адрес = Адрес;"
            )
        ),
        0
    );

    // Branch-dependent writes into fields of a local container stored into state later survive
    // compaction across unrelated conditional copies.
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Пакет = Новый Структура(\"Основной,Резервный\");\n\
                 Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                 Если Флаг Тогда\nПакет.Основной = Адрес;\nИначе\nПакет.Резервный = Адрес;\nКонецЕсли;\n\
                 {alias_choices}Кэш = Пакет;"
            )
        ),
        0
    );

    // Conditional local copies logged via unrelated calls do not collapse alternative state
    // owners during compaction.
    let logged_copies: String = (1..=4)
        .map(|i| {
            format!("Если Ф{i} Тогда\nВариант{i} = Адрес;\nСообщить(Вариант{i});\nКонецЕсли;\n")
        })
        .collect();
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Если Флаг Тогда\nАдресСхемы = Адрес;\nИначе\nКэш = Адрес;\nКонецЕсли;\n\
                 {logged_copies}Д = ПолучитьИзВременногоХранилища(Адрес);"
            )
        ),
        0
    );

    // A cyclic field chain on another state object does not starve synthesis of an owner alias.
    assert_eq!(
        reported(
            "Адрес",
            "Кэш = Новый Структура(\"Адрес\");\n\
             Копия = Кэш;\n\
             Д = ПолучитьИзВременногоХранилища(Адрес);\n\
             Копия.Адрес = Адрес;\n\
             Позиция = Настройки;\n\
             Настройки = Позиция.Следующий;\n\
             Настройки.Пометка = Истина;"
        ),
        0
    );

    // Many unrelated field reads through one temporary variable complete without quadratic scans.
    let rows: String = (1..=256)
        .map(|i| format!("ТекстСтроки = Источник.Поле{i};\nВывестиСтроку(ТекстСтроки);\n"))
        .collect();
    assert_eq!(
        reported("Источник, Адрес", &format!("Д = ПолучитьИзВременногоХранилища(Адрес);\n{rows}")),
        1
    );

    // Extra conditional fields filled on the same local package do not collapse branch-dependent
    // holders of an open read before the package is stored into state.
    let extra_fields: String = (1..=4)
        .map(|i| format!("Если Ф{i} Тогда\nПакет.Вариант{i} = ЗначениеПоля;\nКонецЕсли;\n"))
        .collect();
    assert_eq!(
        reported(
            "Адрес, ЗначениеПоля, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Пакет = Новый Структура(\"Основной,Резервный,Вариант1,Вариант2,Вариант3,Вариант4\");\n\
                 Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                 Если Флаг Тогда\nПакет.Основной = Адрес;\nИначе\nПакет.Резервный = Адрес;\nКонецЕсли;\n\
                 Сообщить(Пакет.Основной);\n\
                 Сообщить(Пакет.Резервный);\n\
                 {extra_fields}Кэш = Пакет;"
            )
        ),
        0
    );

    // Preserves the address's kept owner even when both alternative owners have permanent local
    // aliases and conditional logging branches choose between the address and fallback state fields.
    let fallback_logs: String = (1..=4)
        .map(|i| {
            format!(
                "Если Ф{i} Тогда\nВариант{i} = Адрес;\nИначе\nВариант{i} = Настройки.Адрес{i};\nКонецЕсли;\nСообщить(Вариант{i});\n"
            )
        })
        .collect();
    assert_eq!(
        reported(
            "Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Первый = АдресСхемы;\nВторой = Кэш;\n\
                 Если Флаг Тогда\nАдрес = Первый;\nИначе\nАдрес = Второй;\nКонецЕсли;\n\
                 {fallback_logs}Д = ПолучитьИзВременногоХранилища(Адрес);"
            )
        ),
        0
    );

    // Unrelated indexed state copies do not starve synthesis of an address container's copy chain.
    let state_matrix_fields: String =
        (1..=8).map(|i| format!("Таб[Ряд][Кол].Поле{i} = Настройки.Поле{i};\n")).collect();
    assert_eq!(
        reported(
            "Пакет, Ф1, Ф2, Т1, Т2, Т3, Р1, Р2, Р3, К1, К2, К3",
            &format!(
                "Если Ф1 Тогда\nТаб = Т1; Ряд = Р1; Кол = К1;\n\
                 ИначеЕсли Ф2 Тогда\nТаб = Т2; Ряд = Р2; Кол = К2;\n\
                 Иначе\nТаб = Т3; Ряд = Р3; Кол = К3;\nКонецЕсли;\n\
                 {state_matrix_fields}\
                 Пром = Пакет;\nРабочий = Пром;\nКэш = Рабочий;\n\
                 Д = ПолучитьИзВременногоХранилища(Пакет.Адрес);"
            )
        ),
        0
    );

    // Copying a kept address into another variable after compaction over logged local copies
    // still preserves both alternative owners.
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Если Флаг Тогда\nАдресСхемы = Адрес;\nИначе\nКэш = Адрес;\nКонецЕсли;\n\
                 {logged_copies}ДляЧтения = Адрес;\n\
                 Д = ПолучитьИзВременногоХранилища(ДляЧтения);"
            )
        ),
        0
    );

    // Generic ValueIsFilled checks on an unrelated indexed matrix do not starve copy-field
    // synthesis for a state owner reached through an intermediate variable.
    let unrelated_checks: String = (1..=8)
        .map(|i| format!("Заполнено{i} = ЗначениеЗаполнено(Таб[Ряд][Кол].Поле{i});\n"))
        .collect();
    assert_eq!(
        reported(
            "Ф1, Ф2, Т1, Т2, Т3, Р1, Р2, Р3, К1, К2, К3",
            &format!(
                "Кэш = Настройки;\nИсходный = Настройки.Адрес;\nАдрес = Исходный;\n\
                 Настройки = Неопределено;\n\
                 Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                 Если Ф1 Тогда\nТаб = Т1; Ряд = Р1; Кол = К1;\n\
                 ИначеЕсли Ф2 Тогда\nТаб = Т2; Ряд = Р2; Кол = К2;\n\
                 Иначе\nТаб = Т3; Ряд = Р3; Кол = К3;\nКонецЕсли;\n\
                 {unrelated_checks}"
            )
        ),
        0
    );

    // Field copied via container alias before Read stays protected in root_owners_key even when
    // another read root already has a constant owner and ValueIsFilled is excluded from roots.
    let field_logs: String = (1..=4)
        .map(|i| {
            format!(
                "Если Ф{i} Тогда\nВариант{i} = Пакет.Адрес;\nСообщить(Вариант{i});\nКонецЕсли;\n"
            )
        })
        .collect();
    assert_eq!(
        reported(
            "Пакет, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Другой = Настройки.Второй;\n\
                 Если Флаг Тогда\nПакет.Адрес = АдресСхемы;\nИначе\nПакет.Адрес = Кэш;\nКонецЕсли;\n\
                 {field_logs}\
                 Если ЗначениеЗаполнено(Пакет.Адрес) Тогда\nКопия = Пакет;\n\
                 Д = ПолучитьИзВременногоХранилища(Копия.Адрес);\nКонецЕсли;\n\
                 Д2 = ПолучитьИзВременногоХранилища(Другой);"
            )
        ),
        0
    );

    // Unrelated return-value copy chains from state do not outvote the read address's owners.
    let return_choices: String = (1..=4)
        .map(|i| {
            format!(
                "Если Ф{i} Тогда\nИст{i} = Настройки.А{i};\nИначе\nИст{i} = Настройки.Б{i};\nКонецЕсли;\nВариант{i} = Ист{i};\n"
            )
        })
        .collect();
    assert_eq!(
        reported(
            "Ф1, Ф2, Ф3, Ф4, Флаг, Номер",
            &format!(
                "{return_choices}\
                 Если Флаг Тогда\nАдрес = АдресСхемы;\nИначе\nАдрес = Кэш;\nКонецЕсли;\n\
                 Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                 Если Номер = 1 Тогда\nИтог = Вариант1;\nИначеЕсли Номер = 2 Тогда\nИтог = Вариант2;\n\
                 ИначеЕсли Номер = 3 Тогда\nИтог = Вариант3;\nИначе\nИтог = Вариант4;\nКонецЕсли;\n\
                 Возврат Итог;"
            )
        ),
        0
    );

    // Compaction with 50 live shared alias groups and > MAX_PATHS distinct root-owner combinations
    // exercises greedy folding while preserving the container alias needed by the final read.
    let shared_fields: String = (1..=50).map(|i| format!("Поле{i} = Копия.Поле{i};\n")).collect();
    let five_root_choices: String = (1..=5)
        .map(|i| {
            format!(
                "Если Ф{i} Тогда\nА{i} = АдресСхемы;\nД{i} = ПолучитьИзВременногоХранилища(А{i});\n\
                 Иначе\nА{i} = Кэш;\nД{i} = ПолучитьИзВременногоХранилища(А{i});\nКонецЕсли;\n"
            )
        })
        .collect();
    let shared_tail = format!(
        "{shared_fields}{five_root_choices}\
         Копия.Адрес = Адрес;\nД = ПолучитьИзВременногоХранилища(Копия.Адрес);"
    );
    assert_eq!(
        reported("Адрес, Ф1, Ф2, Ф3, Ф4, Ф5", &format!("Копия = Настройки;\n{shared_tail}")),
        0
    );
    assert_eq!(
        reported(
            "Адрес, Ф1, Ф2, Ф3, Ф4, Ф5",
            &format!("Копия = Новый Структура(\"Адрес\");\n{shared_tail}")
        ),
        1
    );

    // Reusing the container variable after the read does not let unrelated packages outvote the
    // read field's owners during compaction before the read.
    let other_packages: String = (1..=4)
        .map(|i| {
            format!(
                "Если Ф{i} Тогда\nИст{i} = Настройки.А{i};\nИначе\nИст{i} = Настройки.Б{i};\nКонецЕсли;\nП{i}.Адрес = Ист{i};\n"
            )
        })
        .collect();
    assert_eq!(
        reported(
            "Пакет, П1, П2, П3, П4, Ф1, Ф2, Ф3, Ф4, Флаг, Номер",
            &format!(
                "{other_packages}\
                 Если Флаг Тогда\nПакет.Адрес = АдресСхемы;\nИначе\nПакет.Адрес = Кэш;\nКонецЕсли;\n\
                 Д = ПолучитьИзВременногоХранилища(Пакет.Адрес);\n\
                 Если Номер = 1 Тогда\nПакет = П1;\nИначеЕсли Номер = 2 Тогда\nПакет = П2;\n\
                 ИначеЕсли Номер = 3 Тогда\nПакет = П3;\nИначе\nПакет = П4;\nКонецЕсли;\n\
                 Возврат Пакет;"
            )
        ),
        0
    );

    // A temporary shared owner on a copied field does not collapse branch-dependent future state
    // containers (`Цель = Кэш / Настройки`) before the address is moved into them.
    let target_logs: String = (1..=4)
        .map(|i| {
            format!("Если Ф{i} Тогда\nВариант{i} = Цель;\nСообщить(Вариант{i});\nКонецЕсли;\n")
        })
        .collect();
    assert_eq!(
        reported(
            "Пакет, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Пакет.Адрес = АдресСхемы;\n\
                 Если Флаг Тогда\nЦель = Кэш;\nИначе\nЦель = Настройки;\nКонецЕсли;\n\
                 {target_logs}\
                 Цель.Сохраненный = Пакет.Адрес;\n\
                 АдресСхемы = Неопределено;\n\
                 Копия = Пакет;\n\
                 Д = ПолучитьИзВременногоХранилища(Копия.Адрес);"
            )
        ),
        0
    );

    // Reading via a local copy assigned after compaction preserves the source's owners even when
    // unrelated return-value branches create more state-aliased pairs.
    assert_eq!(
        reported(
            "Ф1, Ф2, Ф3, Ф4, Флаг, Номер",
            &format!(
                "{return_choices}\
                 Если Флаг Тогда\nАдрес = АдресСхемы;\nИначе\nАдрес = Кэш;\nКонецЕсли;\n\
                 ДляЧтения = Адрес;\n\
                 Д = ПолучитьИзВременногоХранилища(ДляЧтения);\n\
                 Если Номер = 1 Тогда\nИтог = Вариант1;\nИначеЕсли Номер = 2 Тогда\nИтог = Вариант2;\n\
                 ИначеЕсли Номер = 3 Тогда\nИтог = Вариант3;\nИначе\nИтог = Вариант4;\nКонецЕсли;\n\
                 Возврат Итог;"
            )
        ),
        0
    );

    // Kept-to-kept backup copies (`Кэш = АдресСхемы` vs `Настройки.Запас = АдресСхемы`) are
    // preserved across conditional logged copies before clearing the original state attribute.
    let state_field_logged_copies: String = (1..=4)
        .map(|i| {
            format!(
                "Если Ф{i} Тогда\nВариант{i} = Настройки.Поле{i};\nСообщить(Вариант{i});\nКонецЕсли;\n"
            )
        })
        .collect();
    assert_eq!(
        reported(
            "Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Если Флаг Тогда\nКэш = АдресСхемы;\nИначе\nНастройки.Запас = АдресСхемы;\nКонецЕсли;\n\
                 {state_field_logged_copies}\
                 Д = ПолучитьИзВременногоХранилища(АдресСхемы);\n\
                 АдресСхемы = Неопределено;"
            )
        ),
        0
    );

    // Sources of already-completed reads via a reused variable do not outvote the upcoming read's
    // owners at a later merge point.
    let completed_reads: String = (1..=4)
        .map(|i| {
            format!(
                "Если Ф{i} Тогда\nИст{i} = Настройки.А{i};\nИначе\nИст{i} = Настройки.Б{i};\nКонецЕсли;\n\
                 ДляЧтения = Ист{i};\nД{i} = ПолучитьИзВременногоХранилища(ДляЧтения);\n"
            )
        })
        .collect();
    assert_eq!(
        reported(
            "Адрес, Флаг, Ф1, Ф2, Ф3, Ф4",
            &format!(
                "Если Не ЭтоАдресВременногоХранилища(Адрес) Тогда\nВозврат 0;\nКонецЕсли;\n\
                 {completed_reads}\
                 Если Флаг Тогда\nАдресСхемы = Адрес;\nИначе\nКэш = Адрес;\nКонецЕсли;\n\
                 ДляЧтения = Адрес;\nД = ПолучитьИзВременногоХранилища(ДляЧтения);"
            )
        ),
        0
    );

    // A shared local copy of a kept address does not mask losing its backup kept partner during
    // compaction against unrelated state chains.
    assert_eq!(
        reported(
            "Ф1, Ф2, Ф3, Ф4, Флаг",
            &format!(
                "{return_choices}\
                 Прежний = АдресСхемы;\nСообщить(Прежний);\n\
                 Если Флаг Тогда\nКэш = АдресСхемы;\nИначе\nНастройки.Запас = АдресСхемы;\nКонецЕсли;\n\
                 Д = ПолучитьИзВременногоХранилища(АдресСхемы);\n\
                 АдресСхемы = Неопределено;"
            )
        ),
        0
    );

    // Local aliases of a kept read target (`АдресСхемы = Основной / Резервный`) are preserved
    // across unrelated state chains when those locals later move the address into backup state.
    assert_eq!(
        reported(
            "Ф1, Ф2, Ф3, Ф4, Флаг, Основной, Резервный, Другой",
            &format!(
                "{return_choices}\
                 Если Флаг Тогда\nАдресСхемы = Основной;\nИначе\nАдресСхемы = Резервный;\nКонецЕсли;\n\
                 Д = ПолучитьИзВременногоХранилища(АдресСхемы);\n\
                 Кэш = Основной;\nНастройки.Запас = Резервный;\n\
                 АдресСхемы = Другой;\n\
                 Д2 = ПолучитьИзВременногоХранилища(АдресСхемы);\n\
                 УдалитьИзВременногоХранилища(АдресСхемы);"
            )
        ),
        0
    );

    // Writing an address through a container alias established earlier (`Копия = Пакет; Пакет.Адрес = Адрес`)
    // keeps the written source live for the upcoming read through `Копия.Адрес`.
    assert_eq!(
        reported(
            "Ф1, Ф2, Ф3, Ф4, Флаг, Адрес, Другой, Пакет",
            &format!(
                "Если Не ЭтоАдресВременногоХранилища(Адрес) Тогда\nВозврат 0;\nКонецЕсли;\n\
                 Копия = Пакет;\n\
                 {return_choices}\
                 Если Флаг Тогда\nАдресСхемы = Адрес;\nИначе\nКэш = Адрес;\nКонецЕсли;\n\
                 Пакет.Адрес = Адрес;\n\
                 Д = ПолучитьИзВременногоХранилища(Копия.Адрес);\n\
                 Копия.Адрес = Другой;\n\
                 Д2 = ПолучитьИзВременногоХранилища(Копия.Адрес);\n\
                 УдалитьИзВременногоХранилища(Копия.Адрес);"
            )
        ),
        0
    );

    // Optional logged local copies of a kept address do not outvote branch-dependent state
    // container choices (`Цель = Кэш / Настройки`) before the address is stored through `Цель`.
    let state_logs: String = (1..=4)
        .map(|i| {
            format!(
                "Если Ф{i} Тогда\nВариант{i} = АдресСхемы;\nСообщить(Вариант{i});\nКонецЕсли;\n"
            )
        })
        .collect();
    assert_eq!(
        reported(
            "Ф1, Ф2, Ф3, Ф4, Флаг",
            &format!(
                "{state_logs}\
                 Если Флаг Тогда\nЦель = Кэш;\nИначе\nЦель = Настройки;\nКонецЕсли;\n\
                 Цель.Сохраненный = АдресСхемы;\n\
                 Д = ПолучитьИзВременногоХранилища(АдресСхемы);\n\
                 АдресСхемы = Неопределено;"
            )
        ),
        0
    );

    // Overwriting a field through a definite container alias (`Копия = Пакет; Пакет.Адрес = Другой`)
    // kills earlier writes to that slot so overwritten values do not outvote another read's owners.
    let overwritten_writes: String =
        (1..=4).map(|i| format!("Пакет.Адрес = Ист{i};\nСообщить(Пакет.Адрес);\n")).collect();
    assert_eq!(
        reported(
            "Ф1, Ф2, Ф3, Ф4, Флаг, Пакет, Адрес, Другой",
            &format!(
                "Копия = Пакет;\n\
                 {return_choices}\
                 Если Флаг Тогда\nАдресСхемы = Адрес;\nИначе\nКэш = Адрес;\nКонецЕсли;\n\
                 {overwritten_writes}\
                 Пакет.Адрес = Другой;\n\
                 Д2 = ПолучитьИзВременногоХранилища(Копия.Адрес);\n\
                 УдалитьИзВременногоХранилища(Копия.Адрес);\n\
                 Д = ПолучитьИзВременногоХранилища(Адрес);"
            )
        ),
        0
    );

    // Shared local alias (`Текущий`) alongside mutually exclusive local owners (`Основной` /
    // `Резервный`) does not collapse the branch-dependent owners during compaction.
    assert_eq!(
        reported(
            "Ф1, Ф2, Ф3, Ф4, Флаг, Основной, Резервный",
            &format!(
                "{return_choices}\
                 Если Флаг Тогда\nАдресСхемы = Основной;\nТекущий = Основной;\n\
                 Иначе\nАдресСхемы = Резервный;\nТекущий = Резервный;\nКонецЕсли;\n\
                 Сообщить(Текущий);\n\
                 Д = ПолучитьИзВременногоХранилища(АдресСхемы);\n\
                 Кэш = Основной;\nНастройки.Запас = Резервный;\n\
                 АдресСхемы = Неопределено;"
            )
        ),
        0
    );

    // Mutually exclusive logged-only copies of a kept address do not outvote branch-dependent
    // state container choices (`Цель = Кэш / Настройки`) before the address is stored through `Цель`.
    let logged_pair_branches: String = (1..=4)
        .map(|i| {
            format!(
                "Если Ф{i} Тогда\nЛев{i} = АдресСхемы; Сообщить(Лев{i});\n\
                 Иначе\nПрав{i} = АдресСхемы; Сообщить(Прав{i});\nКонецЕсли;\n"
            )
        })
        .collect();
    assert_eq!(
        reported(
            "Ф1, Ф2, Ф3, Ф4, Флаг, Другой",
            &format!(
                "Текущий = АдресСхемы; Сообщить(Текущий);\n\
                 {logged_pair_branches}\
                 Если Флаг Тогда\nЦель = Кэш;\nИначе\nЦель = Настройки;\nКонецЕсли;\n\
                 Цель.Код = 1; Цель.Номер = 2; Цель.Метка = 3;\n\
                 Цель.Запас = АдресСхемы;\n\
                 Д = ПолучитьИзВременногоХранилища(АдресСхемы);\n\
                 АдресСхемы = Другой;\n\
                 Д2 = ПолучитьИзВременногоХранилища(АдресСхемы);\n\
                 УдалитьИзВременногоХранилища(АдресСхемы);"
            )
        ),
        0
    );

    // Saving mutually exclusive local owners through a local alias of a state container
    // (`Цель = Кэш; Цель.Запас1 = Основной; Цель.Запас2 = Резервный;`) also preserves them
    // alongside a shared logged local copy.
    assert_eq!(
        reported(
            "Ф1, Ф2, Ф3, Ф4, Флаг, Основной, Резервный",
            &format!(
                "{return_choices}\
                 Если Флаг Тогда\nАдресСхемы = Основной;\nТекущий = Основной;\n\
                 Иначе\nАдресСхемы = Резервный;\nТекущий = Резервный;\nКонецЕсли;\n\
                 Цель = Кэш;\n\
                 Сообщить(Текущий);\n\
                 Д = ПолучитьИзВременногоХранилища(АдресСхемы);\n\
                 Цель.Запас1 = Основной;\nЦель.Запас2 = Резервный;\n\
                 АдресСхемы = Неопределено;"
            )
        ),
        0
    );

    // Copying a container into a slot (`Цель.Метки = Метки`) does not revive dead index
    // variables from earlier logged-only lookups (`Сообщить(Метки[Ключ][Язык])`).
    let logged_index_branches: String = (1..=4)
        .map(|i| {
            format!(
                "Если Ф{i} Тогда\nКлюч{i} = Регламент.А{i}; Язык{i} = Регламент.Б{i};\n\
                 Иначе\nКлюч{i} = Регламент.В{i}; Язык{i} = Регламент.Г{i};\nКонецЕсли;\n\
                 Сообщить(Метки[Ключ{i}][Язык{i}]);\n"
            )
        })
        .collect();
    assert_eq!(
        reported_in(&format!(
            "Перем Регламент;\nПерем Кэш;\n&НаСервере\n\
             Функция Прочитать(Метки, Ф1, Ф2, Ф3, Ф4, Флаг)\n\
             {logged_index_branches}\
             Если Флаг Тогда\nЦель = Кэш;\nИначе\nЦель = Настройки;\nКонецЕсли;\n\
             Цель.Код = 1; Цель.Номер = 2; Цель.Метки = Метки;\n\
             Цель.Запас = АдресСхемы;\n\
             Д = ПолучитьИзВременногоХранилища(АдресСхемы);\n\
             АдресСхемы = Неопределено;\n\
             КонецФункции"
        )),
        0
    );

    // Nested address fields copied only on the RHS (`АдресСхемы = Основной.Адрес / Резервный.Адрес`)
    // stay live when their containers are later saved into state, while unrelated logged-only
    // indexed lookups on another container stay dead even when another array slot is written.
    assert_eq!(
        reported(
            "Ф1, Ф2, Ф3, Ф4, Флаг, Основной, Резервный",
            &format!(
                "{return_choices}\
                 Если Флаг Тогда\nАдресСхемы = Основной.Адрес;\n\
                 Иначе\nАдресСхемы = Резервный.Адрес;\nКонецЕсли;\n\
                 Д = ПолучитьИзВременногоХранилища(АдресСхемы);\n\
                 Кэш = Основной; Настройки.Запас = Резервный;\n\
                 АдресСхемы = Неопределено;\n\
                 Возврат СтрШаблон(\"%1 %2 %3 %4\", Вариант1, Вариант2, Вариант3, Вариант4);"
            )
        ),
        0
    );
    let mut logged_old_and_new = logged_index_branches.clone();
    for i in 1..=4 {
        logged_old_and_new.push_str(&format!("Сообщить(Цель.Метки[Ключ{i}][Язык{i}]);\n"));
    }
    assert_eq!(
        reported_in(&format!(
            "Перем Регламент;\nПерем Кэш;\n&НаСервере\n\
             Функция Прочитать(Метки, Цель, Коды, Ф1, Ф2, Ф3, Ф4, Флаг)\n\
             Коды[0] = 0;\n\
             {logged_old_and_new}\
             Если Флаг Тогда\nЦель = Кэш;\nИначе\nЦель = Настройки;\nКонецЕсли;\n\
             Цель.Код = 1; Цель.Номер = 2; Цель.Метки = Метки;\n\
             Цель.Запас = АдресСхемы;\n\
             Д = ПолучитьИзВременногоХранилища(АдресСхемы);\n\
             АдресСхемы = Неопределено;\n\
             КонецФункции"
        )),
        0
    );

    // Reusing a local buffer variable across earlier logged-only lookups and a later temp-storage
    // read does not link the dead lookup indices to the later address when the container is copied.
    let mut reused_buffer_source = String::from(
        "Перем Регламент;\nПерем Кэш;\n&НаСервере\n\
         Функция Прочитать(Метки, Пакет, Ф1, Ф2, Ф3, Ф4, Флаг)\n",
    );
    for i in 1..=4 {
        reused_buffer_source += &format!(
            "Если Ф{i} Тогда\nКлюч{i} = Регламент.А{i}; Язык{i} = Регламент.Б{i};\n\
             Иначе\nКлюч{i} = Регламент.В{i}; Язык{i} = Регламент.Г{i};\nКонецЕсли;\n\
             Буфер = Метки[Ключ{i}][Язык{i}]; Сообщить(Буфер);\n"
        );
    }
    reused_buffer_source += "Буфер = Неопределено;\n\
                             Если Флаг Тогда\nЦель = Кэш;\nИначе\nЦель = Настройки;\nКонецЕсли;\n\
                             Пакет.Метки = Метки;\n";
    for i in 1..=4 {
        reused_buffer_source += &format!("Сообщить(Пакет.Метки[Ключ{i}][Язык{i}]);\n");
    }
    reused_buffer_source += "Цель.Запас = АдресСхемы;\n\
                             Буфер = АдресСхемы;\n\
                             Д = ПолучитьИзВременногоХранилища(Буфер);\n\
                             АдресСхемы = Неопределено;\n\
                             КонецФункции";
    assert_eq!(reported_in(&reused_buffer_source), 0);

    // Call-defined containers (`Основной = ПолучитьОсновной()`) retain their nested address paths
    // (`Основной.Адрес`) across compaction when saved into state after the read.
    assert_eq!(
        reported(
            "Ф1, Ф2, Ф3, Ф4, Флаг",
            &format!(
                "Основной = ПолучитьОсновной();\n\
                 Резервный = ПолучитьРезервный();\n\
                 {return_choices}\
                 Если Флаг Тогда\nАдресСхемы = Основной.Адрес;\n\
                 Иначе\nАдресСхемы = Резервный.Адрес;\nКонецЕсли;\n\
                 Д = ПолучитьИзВременногоХранилища(АдресСхемы);\n\
                 Кэш = Основной; Настройки.Запас = Резервный;\n\
                 АдресСхемы = Неопределено;\n\
                 Возврат СтрШаблон(\"%1 %2 %3 %4\", Вариант1, Вариант2, Вариант3, Вариант4);"
            )
        ),
        0
    );

    // Call-defined slot writes on aliased containers (`КопияОсн = Основной; Основной.Адрес = ...`)
    // propagate the nested address path to the container alias saved into state (`Кэш = КопияОсн`).
    assert_eq!(
        reported(
            "Ф1, Ф2, Ф3, Ф4, Флаг, Основной, Резервный",
            &format!(
                "КопияОсн = Основной; КопияРез = Резервный;\n\
                 Основной.Адрес = ПолучитьПервыйАдрес(); Резервный.Адрес = ПолучитьВторойАдрес();\n\
                 {return_choices}\
                 Если Флаг Тогда\nАдресСхемы = Основной.Адрес;\n\
                 Иначе\nАдресСхемы = Резервный.Адрес;\nКонецЕсли;\n\
                 Д = ПолучитьИзВременногоХранилища(АдресСхемы);\n\
                 Кэш = КопияОсн; Настройки.Запас = КопияРез;\n\
                 АдресСхемы = Неопределено;\n\
                 Возврат СтрШаблон(\"%1 %2 %3 %4\", Вариант1, Вариант2, Вариант3, Вариант4);"
            )
        ),
        0
    );

    // Long straight-line series of independent slot writes after a closed read stay linear.
    let independent_slot_writes: String =
        (0..256).map(|i| format!("Строки[{i}].Готово = Ложь;\n")).collect();
    assert_eq!(
        reported(
            "Строки, Адрес",
            &format!(
                "Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                 УдалитьИзВременногоХранилища(Адрес);\n\
                 {independent_slot_writes}"
            )
        ),
        0
    );

    // Long straight-line blocks of logged scalar copies complete without building alias snapshots.
    let many_scalar_copies: String =
        (1..=300).map(|i| format!("Вариант{i} = Адрес;\nСообщить(Вариант{i});\n")).collect();
    assert_eq!(
        reported(
            "Адрес",
            &format!("{many_scalar_copies}Д = ПолучитьИзВременногоХранилища(Адрес);")
        ),
        1
    );
}

#[test]
fn details_description_ownership_does_not_leak_to_a_reassigned_variable() {
    let body = "Р = Новый ОписаниеОбработкиРасшифровкиКомпоновкиДанных(Адрес, Код, Настройки);\n\
                Х = Р.Данные;\n\
                Р = Новый Структура(\"Данные\", Вход);\n\
                Д = ПолучитьИзВременногоХранилища(Р.Данные);";
    assert_eq!(reported("Адрес, Код, Вход", body), 1);

    let copied_before_replace =
        "Р = Новый ОписаниеОбработкиРасшифровкиКомпоновкиДанных(Адрес, Код, Настройки);\n\
         АдресДанных = Р.Данные;\n\
         Р = Новый Структура(\"Данные\", Вход);\n\
         Д = ПолучитьИзВременногоХранилища(АдресДанных);";
    assert_eq!(reported("Адрес, Код, Вход", copied_before_replace), 0);

    // Documented parameter inside a header condition (`Если`).
    let in_condition = "// Читает данные расшифровки.\n//\n// Параметры:\n\
                        //  Расшифровка - ОписаниеОбработкиРасшифровкиКомпоновкиДанных - описание\n\
                        //\n&НаСервере\nПроцедура Прочитать(Расшифровка)\n\
                        Если ПолучитьИзВременногоХранилища(Расшифровка.Данные) <> Неопределено Тогда\n\
                        Сообщить(1);\nКонецЕсли;\nКонецПроцедуры\n";
    assert_eq!(reported_in(in_condition), 0);
}

#[test]
fn transitive_object_copies_and_indexed_collection_updates_are_tracked() {
    let chain =
        "Первая = Настройки;\nВторая = Первая;\nД = ПолучитьИзВременногоХранилища(Вторая.Адрес);";
    assert_eq!(reported("", chain), 0);

    let indexed_state_replaced =
        "Копия = Кэш;\nД = ПолучитьИзВременногоХранилища(Копия[0]);\nКопия[0] = Другой;";
    assert_eq!(reported("Другой", indexed_state_replaced), 1);

    let indexed_local_replaced = "Данные = ПолучитьИзВременногоХранилища(Массив[0]);\n\
                                  Копия = Массив;\nКопия[0] = Другой;\n\
                                  УдалитьИзВременногоХранилища(Массив[0]);";
    assert_eq!(reported("Массив, Другой", indexed_local_replaced), 1);

    // Changing only the index variable does not overwrite the element stored in `Кэш`.
    let index_changed = "Д = ПолучитьИзВременногоХранилища(Кэш[Номер]);\nНомер = 1;";
    assert_eq!(reported("Номер", index_changed), 0);

    // Overwriting the container itself after the index changed still loses the address.
    let container_replaced =
        "Д = ПолучитьИзВременногоХранилища(Кэш[Номер]);\nНомер = 1;\nКэш = Новый Массив;";
    assert_eq!(reported("Номер", container_replaced), 1);

    let loop_keys = "Для Каждого Ключ Из Ключи Цикл\nД = ПолучитьИзВременногоХранилища(Кэш[Ключ]);\nКонецЦикла;";
    assert_eq!(reported("Ключи", loop_keys), 0);

    // Overwriting via a saved copy of the key after advancing the index variable loses the address.
    let overwrite_via_key_copy = "Старый = Номер;\n\
                                  Д = ПолучитьИзВременногоХранилища(Кэш[Номер]);\n\
                                  Номер = Номер + 1;\n\
                                  Кэш[Старый] = Другой;";
    assert_eq!(reported("Номер, Другой", overwrite_via_key_copy), 1);
    // Shared DAG nodes in self-indexed copies complete quickly without exponential re-walks.
    let slot = |name: &str| (0..4).fold(name.to_owned(), |s, _| format!("{s}[{s}]"));
    let pair = format!(
        "{} = Б;\nБ = Новый Соответствие;\n{} = Кэш;\nКэш = Новый Соответствие;\n",
        slot("Кэш"),
        slot("Б"),
    );
    let shared_dag = format!("Д = ПолучитьИзВременногоХранилища(Б);\n{}", pair.repeat(5));
    assert_eq!(reported("Б", &shared_dag), 1);
}

#[test]
fn put_to_existing_address_returns_that_address() {
    let stored = "Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                  АдресСхемы = ПоместитьВоВременноеХранилище(Д, Адрес);";
    assert_eq!(reported("Адрес", stored), 0);

    let deleted_via_result = "Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                              Адрес2 = ПоместитьВоВременноеХранилище(Д, Адрес);\n\
                              УдалитьИзВременногоХранилища(Адрес2);";
    assert_eq!(reported("Адрес", deleted_via_result), 0);

    // Two puts with the same owner UUID allocate two distinct addresses.
    let same_uuid = "ИдФормы = Новый УникальныйИдентификатор;\n\
                     Адрес1 = ПоместитьВоВременноеХранилище(1, ИдФормы);\n\
                     Адрес2 = ПоместитьВоВременноеХранилище(2, ИдФормы);\n\
                     Д = ПолучитьИзВременногоХранилища(Адрес1);\n\
                     УдалитьИзВременногоХранилища(Адрес2);";
    assert_eq!(reported("", same_uuid), 1);

    // Untyped UUID parameter aliased to a local before Put must not alias the returned address.
    let copied_uuid_param = "Копия = ИдФормы;\n\
                             Копия = ПоместитьВоВременноеХранилище(1, ИдФормы);\n\
                             Д = ПолучитьИзВременногоХранилища(Копия);\n\
                             УдалитьИзВременногоХранилища(ИдФормы);";
    assert_eq!(reported("ИдФормы", copied_uuid_param), 1);

    // Subsequent read via Put's result stays aliased to the already-proven temp-storage address.
    let reread_via_put_result = "Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                 Адрес2 = ПоместитьВоВременноеХранилище(Д, Адрес);\n\
                                 Е = ПолучитьИзВременногоХранилища(Адрес2);\n\
                                 УдалитьИзВременногоХранилища(Адрес);";
    assert_eq!(reported("Адрес", reread_via_put_result), 0);

    // Repeated inline Put with an owner UUID allocates two distinct addresses.
    let inline_put_same_uuid = "ИдФормы = Новый УникальныйИдентификатор;\n\
                                Д = ПолучитьИзВременногоХранилища(ПоместитьВоВременноеХранилище(1, ИдФормы));\n\
                                Возврат ПоместитьВоВременноеХранилище(1, ИдФормы);";
    assert_eq!(reported("", inline_put_same_uuid), 1);

    // Repeated 1-argument Put allocates two distinct addresses.
    let inline_put_no_addr =
        "Д = ПолучитьИзВременногоХранилища(ПоместитьВоВременноеХранилище(1));\n\
                              Возврат ПоместитьВоВременноеХранилище(1);";
    assert_eq!(reported("", inline_put_no_addr), 1);

    // IsTempStorageURL proves the argument is a temp-storage address on its true branch.
    let checked_temp_storage_url = "Если ЭтоАдресВременногоХранилища(Адрес) Тогда\n\
                                    Копия = ПоместитьВоВременноеХранилище(1, Адрес);\n\
                                    Д = ПолучитьИзВременногоХранилища(Копия);\n\
                                    УдалитьИзВременногоХранилища(Адрес);\n\
                                    КонецЕсли;";
    assert_eq!(reported("Адрес", checked_temp_storage_url), 0);

    // ValueIsFilled does not prove an untyped argument is a temp-storage address rather than UUID.
    let filled_uuid_param = "Если ЗначениеЗаполнено(ИдФормы) Тогда\n\
                             Адрес1 = ПоместитьВоВременноеХранилище(1, ИдФормы);\n\
                             Адрес2 = ПоместитьВоВременноеХранилище(2, ИдФормы);\n\
                             Д = ПолучитьИзВременногоХранилища(Адрес1);\n\
                             УдалитьИзВременногоХранилища(Адрес2);\n\
                             КонецЕсли;";
    assert_eq!(reported("ИдФормы", filled_uuid_param), 1);

    // Conditional read followed by returning or storing Put(value, address) closes that read.
    let conditional_read_then_return_put = "Если Флаг Тогда\n\
                                            Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                            КонецЕсли;\n\
                                            Возврат ПоместитьВоВременноеХранилище(1, Адрес);";
    assert_eq!(reported("Адрес, Флаг", conditional_read_then_return_put), 0);

    let conditional_read_then_store_put = "Если Флаг Тогда\n\
                                           Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                           КонецЕсли;\n\
                                           АдресСхемы = ПоместитьВоВременноеХранилище(1, Адрес);";
    assert_eq!(reported("Адрес, Флаг", conditional_read_then_store_put), 0);

    // Conditional read's Put result aliases the address as a collection key inside that read.
    let conditional_put_key_alias = "Если Флаг Тогда\n\
                                     Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                     КонецЕсли;\n\
                                     Копия = ПоместитьВоВременноеХранилище(1, Адрес);\n\
                                     Кэш[Копия] = Копия;\n\
                                     Кэш[Адрес] = Неопределено;";
    assert_eq!(reported("Адрес, Флаг", conditional_put_key_alias), 1);

    // Rebinding a key obtained from conditional Put does not leave a ghost wildcard when the
    // original slot key is subsequently cleared.
    let conditional_put_key_cleared = "Если Флаг Тогда\n\
                                       Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                       КонецЕсли;\n\
                                       Кэш[Адрес] = Адрес;\n\
                                       Копия = ПоместитьВоВременноеХранилище(1, Адрес);\n\
                                       Сообщить(Кэш[Копия]);\n\
                                       Копия = Неопределено;\n\
                                       Кэш[Адрес] = Неопределено;";
    assert_eq!(reported("Адрес, Флаг", conditional_put_key_cleared), 1);

    // Per-branch key identity survives merging with a branch holding a different kept owner.
    let branch_put_key_identity = "Если Флаг Тогда\n\
                                   Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                   КонецЕсли;\n\
                                   Если ВКэш Тогда\n\
                                   Копия = ПоместитьВоВременноеХранилище(1, Адрес);\n\
                                   Кэш[Адрес] = Адрес;\n\
                                   Сообщить(Кэш[Копия]);\n\
                                   Иначе\nАдресСхемы = Адрес;\nКонецЕсли;\n\
                                   Копия = Неопределено;\n\
                                   Кэш[Адрес] = Неопределено;";
    assert_eq!(reported("Адрес, Флаг, ВКэш", branch_put_key_identity), 1);

    // Must-aliases merged transitively via a shared group stay visible as may-targets on overwrite.
    let transitive_must_key_overwrite = "Буфер = Новый Соответствие;\n\
                                         Буфер[Адрес] = Адрес;\n\
                                         Если Флаг Тогда\n\
                                         Д = ПолучитьИзВременногоХранилища(Адрес);\n\
                                         КонецЕсли;\n\
                                         Копия = ПоместитьВоВременноеХранилище(1, Адрес);\n\
                                         Кэш[Адрес] = Адрес;\n\
                                         Сообщить(Кэш[Буфер[Копия]]);\n\
                                         Кэш[Копия] = Неопределено;";
    assert_eq!(reported("Адрес, Флаг", transitive_must_key_overwrite), 1);

    // Identical inline Put expressions in Read and Release refer to the same address.
    let inline_put = "Д = ПолучитьИзВременногоХранилища(ПоместитьВоВременноеХранилище(Значение, Адрес));\n\
                      УдалитьИзВременногоХранилища(ПоместитьВоВременноеХранилище(Значение, Адрес));";
    assert_eq!(reported("Адрес, Значение", inline_put), 0);
}

#[test]
fn module_variable_named_parameters_and_object_attribute_after_write_are_state() {
    let module_var = "Перем Параметры;\nПроцедура Прочитать()\n\
                      Д = ПолучитьИзВременногоХранилища(Параметры.Адрес);\nКонецПроцедуры";
    assert!(crate::test_utils::check_body_diagnostic(module_var, super::check_body).is_empty());

    let configuration = r#"<MetaDataObject><Configuration><Properties><Name>Тест</Name></Properties><ChildObjects><Catalog>Товары</Catalog></ChildObjects></Configuration></MetaDataObject>"#;
    let catalog = r#"<MetaDataObject><Catalog uuid="10000000-0000-0000-0000-000000000001"><Properties><Name>Товары</Name></Properties><ChildObjects><Attribute uuid="10000000-0000-0000-0000-000000000002"><Properties><Name>Текст</Name><Type><v8:Type xmlns:v8="http://v8.1c.ru/8.1/data/core">xs:string</v8:Type></Type></Properties></Attribute></ChildObjects></Catalog></MetaDataObject>"#;
    let path = "Catalogs/Товары/Ext/ObjectModule.bsl";
    let code = "Процедура Проба(Адрес)\nТекст = \"\";\nТекст = Адрес;\nД = ПолучитьИзВременногоХранилища(Текст);\nКонецПроцедуры";
    let diagnostics = crate::test_utils::check_config_files(
        &[("Configuration.xml", configuration), ("Catalogs/Товары.xml", catalog), (path, code)],
        path,
    );
    assert_eq!(
        diagnostics.iter().filter(|d| d.code == DiagnosticCode::MissingTempStorageDeletion).count(),
        0,
        "{diagnostics:?}"
    );
}
