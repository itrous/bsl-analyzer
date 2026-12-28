use crate::define_metadata;
use crate::metadata::*;
use crate::AnalysisContext;
use crate::{Diagnostic, DiagnosticCode};
use hir::LocalRange;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 2,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Badpractice, MetadataTag::Performance],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    clean_code_attribute: CleanCodeAttribute::Intentional,
};

pub fn from_hir(range: LocalRange, ctx: &AnalysisContext) -> Option<Diagnostic<LocalRange>> {
    crate::simple_hir_diagnostic(
        DiagnosticCode::UsingFindElementByString,
        "Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру",
        range,
        ctx,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{
        check_config_files, check_diagnostics_for, check_diagnostics_snapshot_for,
    };
    use expect_test::expect;
    #[test]
    fn test_comprehensive() {
        let code = r#"Функция ПростоФункция(Строка1)
    Возврат Неопределено;
КонецФункции

Процедура ТочкаВхода()

    // Сработает
    Должность = Справочники.Должности.найтиПонаименованию("Ведущий бухгалтер");
    // Сработает. Вообще это не компилируемый код
    Должность2 = Справочники.Должности2.НайтиПоНаименованию();
    // Не сработает
    Должность3 = ПростоФункция("Ведущий бухгалтер");
    // Сработает
    Справочники.Должности4.НайтиПоНаименованию("Бухгалтер");

КонецПроцедуры

Процедура ТочкаВхода2()

    // Пока не сработает
    Наименование = "Рога и Копыта";
    Значение = Справочники.Организации.НайтиПоНаименованию(Наименование);

    // Сработает
    Значение2 = Справочники.Валюты.НайтиПоКоду("777");

    // Сработает
    Значение2 = Справочники.Валюты.НайтиПоКоду(777);

    А = Справочники.Валюты.Функция(
        Справочники.Валюты.НайтиПоНаименованию("777") // сработает
    );
КонецПроцедуры

Процедура Тест3()

    Наименование = "333"; // Пока не сработает
    Значение = Документы.Реализация.НайтиПоНомеру(Наименование);

    ОбъектНазначения = Документы.ПередачаТоваровМеждуОрганизациями.НайтиПоНомеру("0000-000001", ТекущаяДата()); // замечание

    Значение3 = БизнесПроцессы.БП1.НайтиПоНомеру(333);  // замечание

    А = Документы.Реализация.Функция(
        Документы.Реализация.НайтиПоНомеру("333") // замечание
    );
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingFindElementByString,
            expect![[r#"
            UsingFindElementByString @ 8:39..8:79
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning
            UsingFindElementByString @ 10:41..10:62
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning
            UsingFindElementByString @ 14:28..14:60
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning
            UsingFindElementByString @ 25:36..25:54
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning
            UsingFindElementByString @ 28:36..28:52
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning
            UsingFindElementByString @ 31:28..31:54
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning
            UsingFindElementByString @ 40:68..40:111
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning
            UsingFindElementByString @ 42:36..42:54
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning
            UsingFindElementByString @ 45:30..45:50
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_find_by_description_string() {
        let code = r#"
Процедура Тест()
    Должность = Справочники.Должности.НайтиПоНаименованию("Бухгалтер");
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingFindElementByString,
            expect![[r#"
            UsingFindElementByString @ 3:39..3:71
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_find_by_code_number() {
        let code = r#"
Процедура Тест()
    Валюта = Справочники.Валюты.НайтиПоКоду(777);
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingFindElementByString,
            expect![[r#"
            UsingFindElementByString @ 3:33..3:49
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_find_by_number_string() {
        let code = r#"
Процедура Тест()
    Документ = Документы.Реализация.НайтиПоНомеру("0000-000001");
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingFindElementByString,
            expect![[r#"
            UsingFindElementByString @ 3:37..3:65
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_empty_call() {
        let code = r#"
Процедура Тест()
    Должность = Справочники.Должности.НайтиПоНаименованию();
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingFindElementByString,
            expect![[r#"
            UsingFindElementByString @ 3:39..3:60
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_variable_argument_no_trigger() {
        let code = r#"
Процедура Тест()
    Наименование = "Бухгалтер";
    Должность = Справочники.Должности.НайтиПоНаименованию(Наименование);
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingFindElementByString,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_case_insensitive() {
        let code = r#"
Процедура Тест()
    Справочники.Должности.НАЙТИПОНАИМЕНОВАНИЮ("Бухгалтер");
    Catalogs.Positions.FINDBYDESCRIPTION("Accountant");
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingFindElementByString,
            expect![[r#"
            UsingFindElementByString @ 3:27..3:59
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning
            UsingFindElementByString @ 4:24..4:55
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_english_names() {
        let code = r#"
Procedure Test()
    Position = Catalogs.Positions.FindByDescription("Accountant");
    Currency = Catalogs.Currencies.FindByCode("USD");
    Document = Documents.Sales.FindByNumber("0001");
EndProcedure
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingFindElementByString,
            expect![[r#"
            UsingFindElementByString @ 3:35..3:66
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning
            UsingFindElementByString @ 4:36..4:53
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning
            UsingFindElementByString @ 5:32..5:52
              message: Использование НайтиПоНаименованию, НайтиПоКоду и НайтиПоНомеру
              severity: Warning"#]],
        );
    }

    /// The text of each finding, in file order.
    fn found(code: &str) -> Vec<&str> {
        texts(code, check_diagnostics_for(code, DiagnosticCode::UsingFindElementByString))
    }

    fn texts(code: &str, mut diagnostics: Vec<Diagnostic>) -> Vec<&str> {
        diagnostics.retain(|d| d.code == DiagnosticCode::UsingFindElementByString);
        diagnostics.sort_by_key(|d| d.range.start());
        diagnostics.iter().map(|d| &code[d.range]).collect()
    }

    #[test]
    fn a_receiver_that_is_not_a_manager_is_silent() {
        for code in [
            "Перем Справочники;\nПроцедура Тест()\n    Справочники.Справочник1.НайтиПоКоду(\"1\");\nКонецПроцедуры\n",
            "Процедура Тест(Справочники)\n    Справочники.Справочник1.НайтиПоКоду(\"1\");\nКонецПроцедуры\n",
            "Процедура Тест()\n    М = Новый Массив;\n    М.НайтиПоКоду(\"1\");\nКонецПроцедуры\n",
            "Процедура Тест()\n    Стр = Новый Структура;\n    Стр.НайтиПоНомеру(\"1\");\nКонецПроцедуры\n",
            "Процедура Тест()\n    ОбщегоНазначения.НайтиПоКоду(\"1\");\nКонецПроцедуры\n",
            "Процедура Тест(Параметр)\n    Параметр.НайтиПоНаименованию(\"1\");\nКонецПроцедуры\n",
        ] {
            assert_eq!(found(code), Vec::<&str>::new(), "{code}");
        }
    }

    #[test]
    fn an_object_taken_from_a_collection_is_a_manager() {
        let code = r#"Процедура Тест(Имя)
    Справочники[Имя].НайтиПоКоду("1");
    Коллекция = Справочники;
    Коллекция.Валюты.НайтиПоКоду ( "2" );
КонецПроцедуры
"#;
        assert_eq!(found(code), [r#"НайтиПоКоду("1")"#, r#"НайтиПоКоду ( "2" )"#]);
    }

    #[test]
    fn the_configuration_decides_what_a_variable_holds() {
        const MODULE: &str = "Catalogs/Валюты/Ext/ManagerModule.bsl";
        let code = r#"Процедура Тест(Условие)
    М = Справочники.Валюты;
    М.НайтиПоКоду("1");
    Если Условие Тогда
        Н = Справочники.Валюты;
    Иначе
        Н = Документы.Счет;
    КонецЕсли;
    Н.НайтиПоКоду("2");
    ЭтотОбъект.НайтиПоКоду("3");
    Справочники.НетТакого.НайтиПоКоду("4");
    Ссылка = Справочники.Валюты.ПустаяСсылка();
    Ссылка.НайтиПоКоду("5");
КонецПроцедуры
"#;
        let object = |kind: &str, name: &str, number: u32| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <{kind} uuid="00000000-0000-0000-0000-00000000000{number}">
        <Properties><Name>{name}</Name></Properties>
        <ChildObjects/>
    </{kind}>
</MetaDataObject>"#
            )
        };
        let configuration = object("Configuration", "Тест", 1).replace(
            "<ChildObjects/>",
            "<ChildObjects><Catalog>Валюты</Catalog><Document>Счет</Document></ChildObjects>",
        );
        let (catalog, document) = (object("Catalog", "Валюты", 2), object("Document", "Счет", 3));
        let files = [
            ("Configuration.xml", configuration.as_str()),
            ("Catalogs/Валюты.xml", catalog.as_str()),
            ("Documents/Счет.xml", document.as_str()),
            (MODULE, code),
        ];
        assert_eq!(
            texts(code, check_config_files(&files, MODULE)),
            ["1", "2", "3", "4"].map(|value| format!("НайтиПоКоду(\"{value}\")"))
        );
    }

    #[test]
    fn non_search_collections_and_palette_colors_are_silent() {
        for code in [
            "Процедура Тест()\n    ЦветаПалитры.Синий.НайтиПоКоду(\"1\");\nКонецПроцедуры\n",
            "Процедура Тест(Имя)\n    ЦветаПалитры[Имя].НайтиПоКоду(\"1\");\nКонецПроцедуры\n",
            "Процедура Тест()\n    Обработки.Помощник.НайтиПоКоду(\"1\");\nКонецПроцедуры\n",
            "Процедура Тест()\n    Константы.Основная.НайтиПоКоду(\"1\");\nКонецПроцедуры\n",
            "Процедура Тест()\n    Документы.Счет.НайтиПоКоду(\"1\");\nКонецПроцедуры\n",
        ] {
            assert_eq!(found(code), Vec::<&str>::new(), "{code}");
        }
    }

    #[test]
    fn generic_manager_return_from_docs_is_checked_by_platform_methods() {
        let catalog_manager = r#"// Возвращаемое значение:
//   СправочникМенеджер - менеджер справочника
Функция ПолучитьМенеджер()
    Возврат Неопределено;
КонецФункции

Процедура Тест()
    Менеджер = ПолучитьМенеджер();
    Менеджер.НайтиПоКоду("840");
КонецПроцедуры
"#;
        assert_eq!(found(catalog_manager), [r#"НайтиПоКоду("840")"#]);

        let processor_manager = r#"// Возвращаемое значение:
//   ОбработкаМенеджер - менеджер обработки
Функция ПолучитьМенеджер()
    Возврат Неопределено;
КонецФункции

Процедура Тест()
    Менеджер = ПолучитьМенеджер();
    Менеджер.НайтиПоКоду("840");
КонецПроцедуры
"#;
        assert_eq!(found(processor_manager), Vec::<&str>::new());
    }

    #[test]
    fn parenthesised_callee_keeps_valid_method_range() {
        let code =
            "Процедура Тест()\n    Х = ( Справочники.Валюты.НайтиПоКоду)(\"1\");\nКонецПроцедуры\n";
        assert_eq!(found(code), [r#"НайтиПоКоду)("1")"#]);
    }

    #[test]
    fn collection_union_and_reaching_assignments_decide_the_receiver() {
        let union_collection = r#"Процедура Тест(Условие, Имя)
    Если Условие Тогда
        К = Справочники;
    Иначе
        К = Документы;
    КонецЕсли;
    К[Имя].НайтиПоКоду("1");
КонецПроцедуры
"#;
        assert_eq!(found(union_collection), [r#"НайтиПоКоду("1")"#]);

        const MODULE: &str = "CommonModules/Тестовый/Ext/Module.bsl";
        let code = r#"Функция Тест(Флаг)
    М = Справочники.Валюты;
    Если Флаг Тогда
        М = МойМодуль;
        Возврат М.НайтиПоКоду("0");
    КонецЕсли;
    Возврат М.НайтиПоКоду("1");
КонецФункции

Функция ТестМертвойВетки(Флаг)
    М = Новый Массив;
    Если Флаг Тогда
        М = Справочники.Валюты;
        Возврат М.НайтиПоКоду("2");
    КонецЕсли;
    Возврат М.НайтиПоКоду("3");
КонецФункции

Функция ТестУсловия(Флаг)
    М = МойМодуль;
    Если Флаг Тогда
        М = Справочники.Валюты;
        Возврат 0;
    КонецЕсли;
    Если М.НайтиПоКоду("4") <> Неопределено Тогда
        Возврат 1;
    КонецЕсли;
    Возврат 0;
КонецФункции

Функция ТестУсловияСМенеджером(Флаг)
    М = Справочники.Валюты;
    Если Флаг Тогда
        М = МойМодуль;
        Возврат 0;
    КонецЕсли;
    Если М.НайтиПоКоду("5") <> Неопределено Тогда
        Возврат 1;
    КонецЕсли;
    Возврат 0;
КонецФункции

Функция ТестБазыПоля(Флаг)
    К = Новый Структура("Валюты", МойМодуль);
    Если Флаг Тогда
        К = Справочники;
        Возврат 0;
    КонецЕсли;
    Возврат К.Валюты.НайтиПоКоду("6");
КонецФункции

Функция ТестПрепроцессора()
    М = Справочники.Валюты;
#Если Сервер Тогда
    М = МойМодуль;
#КонецЕсли
#Если Сервер Тогда
    Возврат М.НайтиПоКоду("7");
#КонецЕсли
    Возврат 0;
КонецФункции

Процедура ТестОбратногоРебраЦикла()
    М = МойМодуль;
    Для Счетчик = 1 По 2 Цикл
        М.НайтиПоКоду("8");
        М = Справочники.Валюты;
    КонецЦикла;
КонецПроцедуры
"#;
        let configuration = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Configuration uuid="00000000-0000-0000-0000-000000000001">
        <Properties><Name>Тест</Name></Properties>
        <ChildObjects>
            <Catalog>Валюты</Catalog>
            <CommonModule>МойМодуль</CommonModule>
            <CommonModule>Тестовый</CommonModule>
        </ChildObjects>
    </Configuration>
</MetaDataObject>"#;
        let catalog = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Catalog uuid="00000000-0000-0000-0000-000000000002">
        <Properties><Name>Валюты</Name></Properties>
        <ChildObjects/>
    </Catalog>
</MetaDataObject>"#;
        let common_module = |name: &str, id: u32| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <CommonModule uuid="00000000-0000-0000-0000-00000000000{id}">
        <Properties><Name>{name}</Name><Server>true</Server></Properties>
    </CommonModule>
</MetaDataObject>"#
            )
        };
        let other_xml = common_module("МойМодуль", 3);
        let self_xml = common_module("Тестовый", 4);
        let files = [
            ("Configuration.xml", configuration),
            ("Catalogs/Валюты.xml", catalog),
            ("CommonModules/МойМодуль.xml", other_xml.as_str()),
            (
                "CommonModules/МойМодуль/Ext/Module.bsl",
                "Функция НайтиПоКоду(Код) Экспорт Возврат Неопределено; КонецФункции",
            ),
            ("CommonModules/Тестовый.xml", self_xml.as_str()),
            (MODULE, code),
        ];
        assert_eq!(
            texts(code, check_config_files(&files, MODULE)),
            [
                r#"НайтиПоКоду("1")"#,
                r#"НайтиПоКоду("2")"#,
                r#"НайтиПоКоду("5")"#,
                r#"НайтиПоКоду("8")"#,
            ]
        );
    }

    #[test]
    fn user_method_in_manager_module_is_not_a_platform_search() {
        const MODULE: &str = "Catalogs/Валюты/Ext/ManagerModule.bsl";
        let code = r#"Функция НайтиПоКоду(Код) Экспорт
    Возврат Неопределено;
КонецФункции

Процедура Тест()
    Справочники.Валюты.НайтиПоКоду("1");
    Справочники["Валюты"].НайтиПоКоду("2");
    ЭтотОбъект.НайтиПоКоду("3");
КонецПроцедуры
"#;
        let configuration = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Configuration uuid="00000000-0000-0000-0000-000000000001">
        <Properties><Name>Тест</Name></Properties>
        <ChildObjects><Catalog>Валюты</Catalog></ChildObjects>
    </Configuration>
</MetaDataObject>"#;
        let catalog = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Catalog uuid="00000000-0000-0000-0000-000000000002">
        <Properties><Name>Валюты</Name></Properties>
        <ChildObjects/>
    </Catalog>
</MetaDataObject>"#;
        let files = [
            ("Configuration.xml", configuration),
            ("Catalogs/Валюты.xml", catalog),
            (MODULE, code),
        ];
        assert_eq!(texts(code, check_config_files(&files, MODULE)), Vec::<&str>::new());
    }
}
