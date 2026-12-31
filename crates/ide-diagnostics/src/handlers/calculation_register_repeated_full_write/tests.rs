use crate::test_utils::check_config_files;
use crate::DiagnosticCode;

const MODULE: &str = "Documents/Движение/Ext/ObjectModule.bsl";
const ACTION_PERIOD: &str = "<ActionPeriod>true</ActionPeriod>";
const CALCULATE: &str =
    "Для Каждого Запись Из Движения.Начисления Цикл Запись.Результат = 1; КонецЦикла;\n";
const FULL: &str = "Движения.Начисления.Записать();\n";

/// The source lines the rule reports in the object module, for a register with `properties`
/// that the document writes as a register of `kind`.
fn reported(code: &str, kind: &str, properties: &str) -> Vec<String> {
    let header = format!(
        "<MetaDataObject><Configuration><Properties><Name>Тест</Name></Properties>\
         <ChildObjects><Document>Движение</Document><{kind}>Начисления</{kind}></ChildObjects>\
         </Configuration></MetaDataObject>"
    );
    let document = format!(
        r#"<MetaDataObject xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><Document uuid="10000000-0000-0000-0000-000000000001"><Properties><Name>Движение</Name><RegisterRecords><xr:Item xsi:type="xr:MDObjectRef">{kind}.Начисления</xr:Item></RegisterRecords></Properties><ChildObjects/></Document></MetaDataObject>"#
    );
    let field = |tag: &str, name: &str, id: u8| {
        format!(
            r#"<{tag} uuid="10000000-0000-0000-0000-0000000000{id}"><Properties><Name>{name}</Name><Type/></Properties></{tag}>"#
        )
    };
    let register = format!(
        r#"<MetaDataObject><{kind} uuid="10000000-0000-0000-0000-000000000002"><Properties><Name>Начисления</Name>{properties}</Properties><ChildObjects>{}{}{}</ChildObjects></{kind}></MetaDataObject>"#,
        field("Resource", "Результат", 11),
        field("Attribute", "График", 12),
        field("Dimension", "Сотрудник", 13),
    );
    let mut found: Vec<_> = check_config_files(
        &[
            ("Configuration.xml", &header),
            ("Documents/Движение.xml", &document),
            (&format!("{kind}s/Начисления.xml"), &register),
            (MODULE, code),
        ],
        MODULE,
    )
    .into_iter()
    .filter(|d| d.code == DiagnosticCode::CalculationRegisterRepeatedFullWrite)
    .inspect(|d| assert!(d.message.contains("«Начисления»"), "{}", d.message))
    .map(|d| d.range)
    .collect();
    found.sort_by_key(|range| range.start());
    found
        .into_iter()
        .map(|range| {
            let start = usize::from(range.start());
            let line = code[..start].matches('\n').count() + 1;
            format!("{line}: {}", &code[start..usize::from(range.end())])
        })
        .collect()
}

fn check(code: &str) -> Vec<String> {
    reported(code, "CalculationRegister", ACTION_PERIOD)
}

fn posting(body: &str) -> String {
    format!("Процедура ОбработкаПроведения(Отказ, Режим)\n{body}\nКонецПроцедуры\n")
}

#[track_caller]
fn fires(code: &str) {
    assert_eq!(check(code).len(), 1, "{code}");
}

#[track_caller]
fn silent(code: &str) {
    assert_eq!(check(code), Vec::<String>::new(), "{code}");
}

#[test]
fn reports_the_write_after_the_calculation_in_another_method() {
    let code = "Процедура ОбработкаПроведения(Отказ, РежимПроведения)
	Запись = Движения.Начисления.Добавить();
	Запись.ПериодРегистрации = НачалоМесяца(Дата);
	Запись.ПериодДействияНачало = НачалоМесяца(Дата);
	Запись.ПериодДействияКонец = КонецМесяца(Дата);
	Движения.Начисления.Записать();
	Рассчитать();
	Движения.Начисления.Записать();
КонецПроцедуры

Процедура Рассчитать()
	Запрос = Новый Запрос;
	Запрос.УстановитьПараметр(\"Регистратор\", Ссылка);
	Выборка = Запрос.Выполнить().Выбрать();
	Для Каждого Запись Из Движения.Начисления Цикл
		Если Выборка.НайтиСледующий(Новый Структура(\"НомерСтроки\", Запись.НомерСтроки)) Тогда
			Запись.Результат = Выборка.Часы * 100;
		КонецЕсли;
		Выборка.Сбросить();
	КонецЦикла;
КонецПроцедуры
";
    assert_eq!(check(code), ["8: Движения.Начисления.Записать()"]);
}

#[test]
fn follows_the_set_through_methods_names_and_both_languages() {
    let in_callee = format!(
        "{}Процедура Рассчитать(Набор)\nДля Каждого Строка Из Набор Цикл Строка.Результат = 1; \
         КонецЦикла;\nНабор.Записать();\nКонецПроцедуры\n",
        posting(&format!("{FULL}Рассчитать(Движения.Начисления);"))
    );
    let through_result = format!(
        "{}Функция Набор()\nВозврат ЭтотОбъект.Движения.Начисления;\nКонецФункции\n",
        posting(&format!("Н = Набор();\nН.Записать();\n{CALCULATE}Н.Записать();"))
    );
    let through_parameter = format!(
        "{}Процедура Взять(Набор)\nНабор = Движения.Начисления;\nКонецПроцедуры\n",
        posting(&format!("Взять(Н);\n{FULL}{CALCULATE}Н.Записать();"))
    );
    let english = "Procedure Posting(Cancel, Mode)
RegisterRecords.Начисления.Write();
For Each Item In ThisObject.RegisterRecords.Начисления Do Item.Результат = 1; EndDo;
RegisterRecords.Начисления.Write();
EndProcedure
";
    for code in [
        posting(&format!("{FULL}{CALCULATE}{FULL}")),
        posting(&format!("Н = Движения.Начисления;\nН.Записать();\n{CALCULATE}Н.Записать();")),
        posting(&format!("{FULL}Движения[\"Начисления\"][0].Результат = 1;\n{FULL}")),
        posting(&format!("{FULL}Движения.Начисления.ЗагрузитьКолонку(М, \"Результат\");\n{FULL}")),
        posting(&format!("{FULL}Если Отказ Тогда Возврат; КонецЕсли;\n{CALCULATE}{FULL}")),
        posting(&format!(
            "{FULL}Попытка\n{CALCULATE}Исключение\nВызватьИсключение;\nКонецПопытки;\n{FULL}"
        )),
        in_callee,
        through_result,
        through_parameter,
        english.to_string(),
    ] {
        fires(&code);
    }
}

#[test]
fn an_attribute_neither_starts_nor_hides_the_finding() {
    let attribute = "Движения.Начисления[0].График = 1;\n";
    silent(&posting(&format!("{FULL}{attribute}{FULL}")));
    fires(&posting(&format!("{FULL}{CALCULATE}{attribute}{FULL}")));
}

#[test]
fn the_kind_of_each_write_is_read_from_its_arguments() {
    for (second, reported) in [
        ("", true),
        ("Истина", true),
        (", Ложь", true),
        (", , Истина", true),
        ("Истина, Ложь, Истина, Ложь", true),
        ("Истина, Ложь, Истина, Истина", false),
        ("Истина, Ложь, Истина, Не Отказ", false),
        (", Истина", false),
        (", , Ложь", false),
        ("Ложь", false),
        (", Режим", false),
        (", , Режим", false),
    ] {
        let code = posting(&format!("{FULL}{CALCULATE}Движения.Начисления.Записать({second});"));
        assert_eq!(check(&code).len(), usize::from(reported), "{second}");
    }
    let main_table = "Движения.Начисления.Записать(, Истина);\n";
    // The first write did not fill the table of the actual period.
    silent(&posting(&format!("{main_table}{CALCULATE}{FULL}")));
    // The calculated resources are written already.
    silent(&posting(&format!("{FULL}{CALCULATE}{main_table}{FULL}")));
}

#[test]
fn stays_silent_when_the_period_may_have_to_be_recalculated() {
    for between in [
        "Движения.Начисления.Добавить();",
        "Движения.Начисления.Очистить();",
        "Движения.Начисления.Прочитать();",
        "Движения.Начисления[0].ПериодДействияКонец = Дата;",
        "Движения.Начисления[0].ВидРасчета = Вид;",
        "Движения.Начисления[0].Сотрудник = Сотрудник;",
        "Движения.Начисления[0][ИмяПоля] = 1;",
        "ЗаполнитьЗначенияСвойств(Движения.Начисления[0], Источник);",
        "ОбщийМодуль.Дополнить(Движения.Начисления);",
        "ОбщийМодуль.Дополнить(Движения);",
        "ОбщийМодуль.Дополнить(ЭтотОбъект);",
        "Движения.Начисления.Отбор.Регистратор.Установить(Ссылка);",
        "Выполнить(Код);",
        "Движения.Записать();",
        "Для Каждого Набор Из Движения Цикл Набор.Очистить(); КонецЦикла;",
        "ОбщийМодуль.Положить(Движения.Начисления);\nДвижения.Начисления.Записать();\nОбщийМодуль.Пересчитать();\nДля Каждого Запись Из Движения.Начисления Цикл Запись.Результат = 1; КонецЦикла;",
    ] {
        silent(&posting(&format!("{FULL}{CALCULATE}{between}\n{FULL}")));
    }

    // Mid-block exception inside `Попытка` carries the period change past the inner full write.
    silent(&posting(&format!(
        "{FULL}Попытка\nДвижения.Начисления[0].ПериодДействияКонец = Дата;\n\
         Если Дата < ТекущаяДата() Тогда ВызватьИсключение \"Стоп\"; КонецЕсли;\n\
         {FULL}Исключение\nКонецПопытки;\n{CALCULATE}{FULL}"
    )));

    // Exception raised inside a called helper after mutating the record set propagates to `Исключение`.
    let raising_helper = format!(
        "{}Процедура ИзменитьИУпасть(Набор)\nНабор[0].ПериодДействияКонец = Дата;\n\
         Если Ошибка Тогда ВызватьИсключение \"Стоп\"; КонецЕсли;\n\
         Набор.Записать();\nКонецПроцедуры\n",
        posting(&format!(
            "{FULL}Попытка\nИзменитьИУпасть(Движения.Начисления);\nИсключение\nКонецПопытки;\n{CALCULATE}{FULL}"
        ))
    );
    silent(&raising_helper);

    // Mid-block failure inside a single-block helper carries the period change before the inner write.
    let single_block_helper = format!(
        "{}Процедура Пересчитать(Набор)\nНабор[0].ПериодДействияКонец = Дата;\nХ = 1 / 0;\n\
         Набор.Записать();\nКонецПроцедуры\n",
        posting(&format!(
            "{FULL}Попытка\nПересчитать(Движения.Начисления);\nИсключение\nКонецПопытки;\n{CALCULATE}{FULL}"
        ))
    );
    silent(&single_block_helper);

    // By-ref parameter bound before a raise inside a callee stays tracked in `Исключение`.
    let by_ref_exc = format!(
        "{}Процедура ПолучитьНабор(Н, Флаг)\nЕсли Флаг Тогда\nН = Движения.Начисления;\n\
         ВызватьИсключение \"Стоп\";\nКонецЕсли;\nКонецПроцедуры\n",
        posting(&format!(
            "Н = Неопределено;\n{FULL}Попытка\nПолучитьНабор(Н, Отказ);\n\
             Исключение\nН[0].ПериодДействияКонец = Дата;\nКонецПопытки;\n{CALCULATE}{FULL}"
        ))
    );
    silent(&by_ref_exc);

    // A callee that always raises terminates the normal path in its caller.
    let always_raises = format!(
        "{}Процедура ЗавершитьСОшибкой(Набор)\nВызватьИсключение \"Стоп\";\nКонецПроцедуры\n",
        posting(&format!("{FULL}{CALCULATE}ЗавершитьСОшибкой(Движения.Начисления);\n{FULL}"))
    );
    silent(&always_raises);

    // Normal resource calculation in a callee must not leak into the `Исключение` path.
    let calc_only_on_normal = format!(
        "{}Процедура Дополнить()\nЕсли Условие Тогда\nВызватьИсключение \"Стоп\";\nКонецЕсли;\n\
         Движения.Начисления[0].Результат = 1;\nКонецПроцедуры\n",
        posting(&format!(
            "{FULL}Попытка\nДополнить();\nВозврат;\nИсключение\nКонецПопытки;\n{FULL}"
        ))
    );
    silent(&calc_only_on_normal);

    // Passing a set to an unreadable local helper escapes it across a subsequent full write.
    let unreadable_escape = format!(
        "{}Процедура СохранитьСсылку(Контейнер, Набор)\nКонтейнер.Вставить(\"Н\", Набор);\n\
         #Вставка\nСообщить(1);\n#КонецВставки\nКонецПроцедуры\n",
        posting(&format!(
            "К = Новый Структура;\nСохранитьСсылку(К, Движения.Начисления);\n\
             {FULL}К.Н[0].ПериодДействияКонец = Дата;\n{CALCULATE}{FULL}"
        ))
    );
    silent(&unreadable_escape);

    // A thin-client preprocessor branch never compiles in a document object module.
    silent(&posting(&format!("{FULL}#Если ТонкийКлиент Тогда\n{CALCULATE}#КонецЕсли\n{FULL}")));

    // Ternary / short-circuit conditions with an aborting branch keep exception edges and
    // prune unreachable normal branches.
    let fail_fn = "Функция Сбой()\nВызватьИсключение \"Стоп\";\nКонецФункции\n";
    silent(
        &(posting(&format!(
            "{FULL}Попытка\nЕсли ?(Отказ, Истина, Сбой()) Тогда\nХ = 1;\nКонецЕсли;\n\
         Исключение\nДвижения.Начисления[0].ПериодДействияКонец = Дата;\nКонецПопытки;\n\
         {CALCULATE}{FULL}"
        )) + fail_fn),
    );
    silent(
        &(posting(&format!("{FULL}{CALCULATE}Если Отказ И Сбой() Тогда\n{FULL}КонецЕсли;"))
            + fail_fn),
    );
    silent(
        &(posting(&format!(
            "{FULL}{CALCULATE}Если Не (Отказ И Сбой()) Тогда\nИначе\n{FULL}КонецЕсли;"
        )) + fail_fn),
    );

    // An aborting lower bound of `Для` preserves its exception edge across the upper bound.
    silent(
        &(posting(&format!(
            "{FULL}Если Отказ Тогда\nПопытка\nДля Индекс = НачальныйИндекс() По 10 Цикл\n\
         Х = Индекс;\nКонецЦикла;\nИсключение\nДвижения.Начисления[0].ПериодДействияКонец = Дата;\n\
         КонецПопытки;\nКонецЕсли;\n{CALCULATE}{FULL}"
        )) + "Функция НачальныйИндекс()\nВызватьИсключение \"Нет границы\";\nКонецФункции\n"),
    );

    // A transient record assignment in a callee does not turn an untracked struct in `Исключение`
    // into a proven resource calculation.
    silent(
        &(posting(&format!(
            "Н = Новый Структура(\"Результат\", 0);\n{FULL}Попытка\nПодготовить(Н, Отказ);\n\
         Возврат;\nИсключение\nН.Результат = 1;\nКонецПопытки;\n{FULL}"
        )) + "Процедура Подготовить(П, Флаг)\nЕсли Флаг Тогда\nВызватьИсключение \"Стоп\";\n\
          КонецЕсли;\nП = Движения.Начисления[0];\nП = 0;\nКонецПроцедуры\n"),
    );

    // A non-boolean literal result of a ternary condition still raises on conversion to Boolean.
    silent(&posting(&format!(
        "{FULL}Попытка\nЕсли ?(Истина, Неопределено, Ложь) Тогда\nХ = 1;\nКонецЕсли;\n\
         Исключение\nДвижения.Начисления[0].ПериодДействияКонец = Дата;\nКонецПопытки;\n\
         {CALCULATE}{FULL}"
    )));

    // A method reached via an alias of `ЭтотОбъект` shadows a module variable with its parameter.
    silent(
        "Перем Данные;\n\
         Процедура ОбработкаПроведения(Отказ, Режим)\n\
         Док = ЭтотОбъект;\n\
         Движения.Начисления.Записать();\n\
         Док.Подготовить(Движения.Начисления[0]);\n\
         Движения.Начисления.Записать();\n\
         КонецПроцедуры\n\
         Процедура Подготовить(Знач Данные) Экспорт\n\
         Данные = Новый Структура(\"Результат\", 0);\n\
         Данные.Результат = 1;\n\
         КонецПроцедуры\n",
    );

    // An exported helper reached only via a `ЭтотОбъект` alias is still checked as an external entry point.
    silent(&format!(
        "{}Процедура Сохранить(Набор) Экспорт\nНабор.Записать();\nКонецПроцедуры\n",
        posting(&format!(
            "Док = ЭтотОбъект;\n{FULL}{CALCULATE}Док.Сохранить(Движения.Начисления);"
        ))
    ));

    // Re-entering an exported method reached via `ЭтотОбъект` alias also visits its nested helpers.
    silent(
        "Перем Данные;\n\
         Процедура ОбработкаПроведения(Отказ, Режим)\n\
         Док = ЭтотОбъект;\n\
         Движения.Начисления.Записать();\n\
         Док.Рассчитать(Движения.Начисления, Неопределено);\n\
         КонецПроцедуры\n\
         Процедура Рассчитать(Знач Набор, Знач Данные) Экспорт\n\
         Данные = Набор[0];\n\
         Данные.Результат = 1;\n\
         Сохранить(Набор);\n\
         КонецПроцедуры\n\
         Процедура Сохранить(Набор)\n\
         Набор.Записать();\n\
         КонецПроцедуры\n",
    );

    // Numeric literals coerce to Boolean without raising, while `Неопределено` raises directly.
    silent(&posting(&format!(
        "{FULL}Попытка\nЕсли ?(Истина, 1, 0) Тогда Х = 1; КонецЕсли;\n\
         Исключение\n{CALCULATE}КонецПопытки;\n{FULL}"
    )));
    silent(&posting(&format!(
        "{FULL}Попытка\nЕсли Неопределено Тогда Х = 1; КонецЕсли;\n\
         Исключение\nДвижения.Начисления[0].ПериодДействияКонец = Дата;\nКонецПопытки;\n\
         {CALCULATE}{FULL}"
    )));
}

#[test]
fn stays_silent_when_the_first_write_or_the_set_is_not_certain() {
    for body in [
        FULL.to_string(),
        format!("{FULL}{FULL}"),
        format!("{CALCULATE}{FULL}"),
        format!("Если Отказ Тогда\n{FULL}КонецЕсли;\n{CALCULATE}{FULL}"),
        format!("Попытка\n{FULL}Исключение\nКонецПопытки;\n{CALCULATE}{FULL}"),
        format!("Пока Отказ Цикл\n{FULL}КонецЦикла;\n{CALCULATE}{FULL}"),
        format!("С = Новый Структура(\"Н\", Движения.Начисления);\n{FULL}{CALCULATE}{FULL}"),
        format!("{FULL}{CALCULATE}Перейти ~М;\n~М:\n{FULL}"),
        format!("{FULL}{CALCULATE}Движения.Прочее.Записать();"),
    ] {
        silent(&posting(&body));
    }
    let shadowed = format!("Процедура Провести(Движения)\n{FULL}{CALCULATE}{FULL}КонецПроцедуры\n");
    silent(&shadowed);
}

#[test]
fn a_shared_write_is_reported_only_when_every_caller_repeats_the_period() {
    let write = format!("Процедура Записать1()\n{FULL}КонецПроцедуры\n");
    let twice = posting(&format!("Записать1();\n{CALCULATE}Записать1();"));
    silent(&format!("{twice}{write}"));
    let once = posting(&format!("{FULL}{CALCULATE}Записать1();"));
    fires(&format!("{once}{write}"));
    // An exported method is also called from outside, where no write precedes it.
    let exported = write.replace("()\n", "() Экспорт\n");
    silent(&format!("{once}{exported}"));

    // An exported helper taking the record set as a parameter may be called from outside
    // with an unwritten record set even if every internal caller passed a calculated one.
    let exported_param = format!(
        "{}Процедура Сохранить(Набор) Экспорт\nНабор.Записать();\nКонецПроцедуры\n",
        posting(&format!("{FULL}{CALCULATE}Сохранить(Движения.Начисления);"))
    );
    silent(&exported_param);

    // A helper also called from an unreadable method may perform a first write there.
    let called_from_unreadable = format!(
        "{}Процедура ПервичнаяЗапись() Экспорт\nСохранить(Движения.Начисления);\n\
         #Вставка\nСообщить(1);\n#КонецВставки\nКонецПроцедуры\n\
         Процедура Сохранить(Набор)\nНабор.Записать();\nКонецПроцедуры\n",
        posting(&format!("{FULL}{CALCULATE}Сохранить(Движения.Начисления);"))
    );
    silent(&called_from_unreadable);

    // A helper also called from module body code may run without a preceding write.
    let called_from_module_code = format!(
        "{}Процедура Сохранить(Набор)\nНабор.Записать();\nКонецПроцедуры\n\
         Сохранить(Движения.Начисления);\n",
        posting(&format!("{FULL}{CALCULATE}Сохранить(Движения.Начисления);"))
    );
    silent(&called_from_module_code);

    // A shared write site also called with `ЭтотОбъект` writes the document itself.
    let called_with_this_object = format!(
        "{}Процедура СохранитьДокумент() Экспорт\nСохранить(ЭтотОбъект);\nКонецПроцедуры\n\
         Процедура Сохранить(ОбъектЗаписи)\nОбъектЗаписи.Записать();\nКонецПроцедуры\n",
        posting(&format!("{FULL}{CALCULATE}Сохранить(Движения.Начисления);"))
    );
    silent(&called_with_this_object);
}

#[test]
fn stays_silent_on_a_body_with_raw_extension_insert() {
    let code = "Процедура ОбработкаПроведения(Отказ, Режим)\n\
                \tДвижения.Начисления.Записать();\n\
                #Вставка\n\
                \tДвижения.Начисления[0].ПериодДействияКонец = КонецМесяца(Дата);\n\
                #КонецВставки\n\
                \tДля Каждого Запись Из Движения.Начисления Цикл Запись.Результат = 1; КонецЦикла;\n\
                \tДвижения.Начисления.Записать();\n\
                КонецПроцедуры\n";
    silent(code);
}

#[test]
fn recursion_ends_and_hides_nothing_certain() {
    let recursive =
        "Процедура Обойти()\nДвижения.Начисления.Количество();\nОбойти();\nКонецПроцедуры\n";
    silent(&format!("{}{recursive}", posting(&format!("{FULL}{CALCULATE}Обойти();\n{FULL}"))));
    fires(&format!("{}{recursive}", posting(&format!("Обойти();\n{FULL}{CALCULATE}{FULL}"))));
}

#[test]
fn stays_silent_without_an_action_period_and_for_another_kind_of_register() {
    let code = posting(&format!("{FULL}{CALCULATE}{FULL}"));
    for properties in ["", "<ActionPeriod>false</ActionPeriod>"] {
        assert!(reported(&code, "CalculationRegister", properties).is_empty(), "{properties}");
    }
    assert!(reported(&code, "AccumulationRegister", ACTION_PERIOD).is_empty());
}
