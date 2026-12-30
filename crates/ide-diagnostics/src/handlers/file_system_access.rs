use crate::define_metadata;
use crate::metadata::*;
use crate::AnalysisContext;
use crate::{Diagnostic, DiagnosticCode};
use hir::LocalRange;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Vulnerability,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 3,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Suspicious],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn from_hir(range: LocalRange, ctx: &AnalysisContext) -> Option<Diagnostic<LocalRange>> {
    crate::simple_hir_diagnostic(
        DiagnosticCode::FileSystemAccess,
        "File system access detected (security review required)",
        range,
        ctx,
    )
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{
        check_diagnostics_for, check_diagnostics_snapshot_for, check_snapshot_with_cfe,
    };
    use crate::DiagnosticCode;
    use expect_test::expect;
    use test_fixture::CfeFixtureBuilder;

    #[test]
    fn test_all_constructor_types_in_procedure() {
        let code = r#"Процедура Метод1()
    Значение = Новый File(ИмяФайла);
    Значение = Новый xBase("C:\temp.dbf");
    Значение = Новый HTMLWriter;
    Значение = Новый HTMLReader;
    Значение = Новый FastInfosetReader;
    Значение = Новый FastInfosetWriter;
    Значение = Новый XSLTransform;
    Значение = Новый ZipFileWriter(ИмяФайла);
    Значение = Новый ZipFileReader(ИмяФайла);
    Значение = Новый TextReader(ИмяФайла);
    Значение = Новый TextWriter(ИмяФайла);
    Значение = Новый TextExtraction(ИмяФайла);
    Значение = Новый BinaryData(ИмяФайла);
    Значение = Новый FileStream(ИмяФайла, РежимОткрытия);
КонецПроцедуры"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::FileSystemAccess,
            expect![[r#"
                FileSystemAccess @ 2:16..2:36
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 3:16..3:42
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 4:16..4:32
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 5:16..5:32
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 6:16..6:39
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 7:16..7:39
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 8:16..8:34
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 9:16..9:45
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 10:16..10:45
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 11:16..11:42
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 12:16..12:42
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 13:16..13:46
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 14:16..14:42
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 15:16..15:57
                  message: File system access detected (security review required)
                  severity: Major"#]],
        );
    }

    #[test]
    fn test_cfe_harness_preserves_file_system_access_diagnostic() {
        let code = r#"#Область ПрограммныйИнтерфейс
// Описание
Процедура Тест() Экспорт
    ИмяФайла = "test.txt";
    Если Новый File(ИмяФайла) = Неопределено Тогда
        Возврат;
    КонецЕсли;
КонецПроцедуры
#КонецОбласти"#;
        let mut builder = CfeFixtureBuilder::new("");
        builder.add_extension("SecurityExt", "").add_extension_module(
            "SecurityExt",
            "РасширениеБезопасность",
            "Процедура Заглушка() Экспорт\nКонецПроцедуры",
        );

        check_snapshot_with_cfe(
            code,
            builder.build(),
            expect![[r#"
                FileSystemAccess @ 5:10..5:30
                  message: File system access detected (security review required)
                  severity: Major"#]],
        );
    }

    #[test]
    fn test_all_global_methods() {
        let code = r#"Процедура Метод4()
    ЗначениеВФайл("C:\Temp\PersonalData.txt", ЛичныеДанные);
    КопироватьФайл("C:\Temp\Order.htm", "C:\My Documents\Order.htm");
    МассивИмен = Новый Массив();
    МассивИмен.Добавить("C:\Windows\Temp\Presentation.ppt.1");
    ОбъединитьФайлы(МассивИмен, "C:\Windows\Temp\Presentation.ppt");
    ПереместитьФайл("C:\Temp\Order.htm", "C:\My Documents\Order.htm");
    РазделитьФайл("C:\Windows\Temp\Presentation.ppt", 1024 * 1024);
    СоздатьКаталог("C:\Temp");
    УдалитьФайлы("C:\temp\Works");
КонецПроцедуры"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::FileSystemAccess,
            expect![[r#"
                FileSystemAccess @ 2:5..2:18
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 3:5..3:19
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 6:5..6:20
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 7:5..7:20
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 8:5..8:18
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 9:5..9:19
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 10:5..10:17
                  message: File system access detected (security review required)
                  severity: Major"#]],
        );
    }

    #[test]
    fn test_annotation_does_not_suppress() {
        let code = r#"&НаСервере
Процедура Метод2()
    Значение = Новый xBase("C:\temp.dbf");
КонецПроцедуры

&НаСервереБезКонтекста
Процедура Метод3()
    Значение = Новый xBase;
КонецПроцедуры"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::FileSystemAccess,
            expect![[r#"
                FileSystemAccess @ 3:16..3:42
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 8:16..8:27
                  message: File system access detected (security review required)
                  severity: Major"#]],
        );
    }

    #[test]
    fn test_new_expression_russian() {
        let code = r#"
Процедура Тест()
    Ф = Новый Файл("test.txt");
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::FileSystemAccess,
            expect![[r#"
                FileSystemAccess @ 3:9..3:31
                  message: File system access detected (security review required)
                  severity: Major"#]],
        );
    }

    #[test]
    fn test_new_expression_english() {
        let code = r#"
Procedure Test()
    F = New File("test.txt");
EndProcedure
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::FileSystemAccess,
            expect![[r#"
                FileSystemAccess @ 3:9..3:29
                  message: File system access detected (security review required)
                  severity: Major"#]],
        );
    }

    #[test]
    fn test_global_method_russian() {
        let code = r#"
Процедура Тест()
    КопироватьФайл("src", "dest");
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::FileSystemAccess,
            expect![[r#"
                FileSystemAccess @ 3:5..3:19
                  message: File system access detected (security review required)
                  severity: Major"#]],
        );
    }

    #[test]
    fn test_global_method_english() {
        let code = r#"
Procedure Test()
    FileCopy("src", "dest");
EndProcedure
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::FileSystemAccess,
            expect![[r#"
                FileSystemAccess @ 3:5..3:13
                  message: File system access detected (security review required)
                  severity: Major"#]],
        );
    }

    #[test]
    fn test_case_insensitive() {
        let code = r#"
Процедура Тест()
    Ф1 = Новый файл("test.txt");      // lowercase
    Ф2 = Новый ФАЙЛ("test.txt");      // uppercase
    КОПИРОВАТЬФАЙЛ("src", "dest");    // uppercase method
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::FileSystemAccess,
            expect![[r#"
                FileSystemAccess @ 3:10..3:32
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 4:10..4:32
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 5:5..5:19
                  message: File system access detected (security review required)
                  severity: Major"#]],
        );
    }

    /// Перечисленные методы существуют только в глобальном контексте, поэтому
    /// `Получатель.Имя(...)` — это всегда чужой метод с совпавшим именем.
    #[test]
    fn test_qualified_global_method_not_detected() {
        let code = r#"
Процедура Тест()
    МойМодуль.КопироватьФайл(Источник, Приёмник);
    Таблица.УдалитьФайлы();
    FTPСоединение.СоздатьКаталог(Каталог);
    Настройки.ЗначениеВФайл(Путь, Значение);
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::FileSystemAccess, expect![[r#""#]]);
    }

    /// `МенеджерФайловыхПотоков` конструктора не имеет, к нему ведёт только глобальное
    /// свойство `ФайловыеПотоки`. Получатель сверяется по типу, а не по написанию.
    #[test]
    fn test_file_streams_manager_is_known_by_its_type() {
        let code = r#"
Асинх Процедура Тест(Путь, МойОбъект)
    П = ФайловыеПотоки.ОткрытьДляЧтения(Путь);
    П = МойОбъект.ОткрытьДляЧтения(Путь);
    Менеджер = ФайловыеПотоки;
    П = Менеджер.СоздатьВременныйФайл();
    П = Ждать FileStreams.OpenAsync(Путь, FileOpenMode.Open);
    ФайловыеПотоки.НачатьОткрытие(Оповещение, Путь, РежимОткрытияФайла.Открыть);
    П.Закрыть();
КонецПроцедуры

Процедура СвоёИмя(ФайловыеПотоки, Путь)
    ФайловыеПотоки.ОткрытьДляЧтения(Путь);
КонецПроцедуры
"#;
        let found: Vec<_> = check_diagnostics_for(code, DiagnosticCode::FileSystemAccess)
            .iter()
            .map(|d| &code[d.range])
            .collect();
        assert_eq!(
            found,
            [
                "ФайловыеПотоки.ОткрытьДляЧтения",
                "Менеджер.СоздатьВременныйФайл",
                "FileStreams.OpenAsync",
                "ФайловыеПотоки.НачатьОткрытие",
            ]
        );
    }

    /// Присваивание `ФайловыеПотоки` в ветке с досрочным выходом не достигает
    /// вызовов после `КонецЕсли` и возвращаемого значения (но внутри `Попытка` может
    /// достичь `Исключение`), несовместимые ветки `#Если`, сужение `ТипЗнч` (включая
    /// копии) и недостижимый код не дают ложных срабатываний, а опциональный,
    /// условный или тернарный получатель остаётся видимым.
    #[test]
    fn test_file_streams_manager_respects_reaching_defs_and_unions() {
        let code = r#"
Функция СоздатьРезультат(ВФайл, Путь, ТипДанных, Данные)
    Фабрика = ФабрикаXDTO;
    Если ВФайл Тогда
        Фабрика = ФайловыеПотоки;
        Возврат Фабрика.Создать(Путь);
    КонецЕсли;
    Возврат Фабрика.Создать(ТипДанных, Данные);
КонецФункции

Процедура ПараметрПослеДосрочногоВыхода(Флаг, Путь, Объект)
    Попытка
        Ч = 1;
    Исключение
        Ч = 2;
    КонецПопытки;
    Если Флаг Тогда
        Объект = ФайловыеПотоки;
        ВызватьИсключение "x";
    КонецЕсли;
    Объект.ОткрытьДляЧтения(Путь);
КонецПроцедуры

Функция ВыбратьБезУтечки(Флаг, Текст)
    Попытка
        Ч = Число(Текст);
    Исключение
        Ч = 0;
    КонецПопытки;
    Ф = ФабрикаXDTO;
    Если Флаг Тогда
        Ф = ФайловыеПотоки;
        ВызватьИсключение "Отказ";
    КонецЕсли;
    Возврат Ф;
КонецФункции

Функция ВыбратьИзИсключения(Флаг, Текст)
    Ф = Неопределено;
    Попытка
        Если Флаг Тогда
            Ф = ФайловыеПотоки;
            Ч = Число(Текст);
            Возврат Неопределено;
        КонецЕсли;
    Исключение
        Возврат Ф;
    КонецПопытки;
    Возврат Неопределено;
КонецФункции

Функция ПолучитьПотоки(Разрешено)
    Если Разрешено Тогда
        Возврат ФайловыеПотоки;
    КонецЕсли;
    Возврат Неопределено;
КонецФункции

Процедура ОпциональныйИУсловный(Флаг, Путь, ТипДанных, Данные)
    Р1 = ВыбратьБезУтечки(Флаг, "1");
    Р1.Создать(ТипДанных, Данные);

    Р2 = ВыбратьИзИсключения(Истина, "ошибка");
    Если Р2 <> Неопределено Тогда
        П = Р2.ОткрытьДляЧтения(Путь);
    КонецЕсли;

    М = ПолучитьПотоки(Флаг);
    Если М <> Неопределено Тогда
        П = М.ОткрытьДляЧтения(Путь);
    КонецЕсли;

    Если Флаг Тогда
        Альтернатива = ФайловыеПотоки;
    Иначе
        Альтернатива = Неопределено;
    КонецЕсли;
    Если Альтернатива <> Неопределено Тогда
        П = Альтернатива.ОткрытьДляЗаписи(Путь);
    КонецЕсли;

    П = ?(Флаг, ФайловыеПотоки, Неопределено).ОткрытьДляДописывания(Путь);
    П = ?(Истина, ФайловыеПотоки, ФабрикаXDTO).Создать(Путь);
    Результат = ?(Ложь, ФайловыеПотоки, ФабрикаXDTO).Создать(ТипДанных, Данные);

    Если Флаг Тогда
        Смешанный = ФабрикаXDTO;
    Иначе
        Смешанный = ФайловыеПотоки;
    КонецЕсли;
    Если ТипЗнч(Смешанный) = Тип("ФабрикаXDTO") Тогда
        Копия = Смешанный;
        Копия.Создать(ТипДанных, Данные);
        Смешанный.Создать(ТипДанных, Данные);
    КонецЕсли;

#Если Не Сервер Тогда
    Платформа = ФабрикаXDTO;
#Иначе
    Платформа = ФайловыеПотоки;
#КонецЕсли
    Копия2 = Платформа;
#Если Не Сервер Тогда
    Копия2.Создать(ТипДанных, Данные);
#КонецЕсли

    Мертвый = ФайловыеПотоки;
    Возврат;
    П = Мертвый.ОткрытьДляЧтения(Путь);
КонецПроцедуры
"#;
        let found: Vec<_> = check_diagnostics_for(code, DiagnosticCode::FileSystemAccess)
            .iter()
            .map(|d| &code[d.range])
            .collect();
        assert_eq!(
            found,
            [
                "Фабрика.Создать",
                "Р2.ОткрытьДляЧтения",
                "М.ОткрытьДляЧтения",
                "Альтернатива.ОткрытьДляЗаписи",
                "?(Флаг, ФайловыеПотоки, Неопределено).ОткрытьДляДописывания",
                "?(Истина, ФайловыеПотоки, ФабрикаXDTO).Создать",
            ]
        );

        let mut chain = String::from("Процедура Цепочка(Путь)\n    М1 = ФайловыеПотоки;\n");
        for i in 2..=16 {
            chain += &format!("    М{i} = М{};\n", i - 1);
        }
        chain += "    П = М16.ОткрытьДляЧтения(Путь);\nКонецПроцедуры\n";
        assert_eq!(check_diagnostics_for(&chain, DiagnosticCode::FileSystemAccess).len(), 1);

        let mut tree = String::from("Процедура Дерево(Узел, Шаги)\nДля Каждого Шаг Из Шаги Цикл\n");
        for i in 1..=15 {
            let kw = if i == 1 { "Если" } else { "ИначеЕсли" };
            tree += &format!("{kw} Шаг = {i} Тогда Узел = Узел[{i}];\n");
        }
        tree += "КонецЕсли;\nКонецЦикла;\nУзел.Открыть();\nКонецПроцедуры\n";
        assert!(check_diagnostics_for(&tree, DiagnosticCode::FileSystemAccess).is_empty());
    }

    /// Имя, объявленное в самой конфигурации, принадлежит ей: вызывают свою
    /// процедуру, а не глобальный контекст.
    #[test]
    fn test_shadowed_global_method_not_detected() {
        let code = r#"
Процедура КопироватьФайл(Источник, Приёмник)
КонецПроцедуры

Процедура Тест()
    КопироватьФайл("src", "dest");
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::FileSystemAccess, expect![[r#""#]]);
    }

    /// Идиома БСП: локаль называется как платформенная функция и получает её же
    /// значение. Платформа различает переменные и методы по пространствам имён,
    /// поэтому `Имя()` в правой части — вызов, а не обращение к переменной, и
    /// замечание обязано остаться. На proit_crm таких мест 17.
    #[test]
    fn test_local_named_after_the_global_keeps_the_call() {
        let code = r#"Процедура Тест()
    КаталогПрограммы = КаталогПрограммы();
КонецПроцедуры"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::FileSystemAccess,
            expect![[r#"
                FileSystemAccess @ 2:24..2:40
                  message: File system access detected (security review required)
                  severity: Major"#]],
        );
    }

    /// Сбор фактов инференса отсекается списком включённых кодов раньше
    /// диспетчера, поэтому одного отображения категории в код мало. Прочие
    /// тесты идут со всеми включёнными кодами и пропуск в списке не замечают.
    #[test]
    fn test_bare_call_survives_only_enabled_config() {
        let code = r#"
Процедура Тест()
    КопироватьФайл("src", "dest");
КонецПроцедуры
"#;
        let mut config = crate::DiagnosticsConfig::all_enabled();
        config.only_enabled = Some(vec![DiagnosticCode::FileSystemAccess]);
        let diagnostics =
            crate::test_utils::check_hir_diagnostic_with_config(code, config, crate::diagnostics);
        assert!(
            diagnostics.iter().any(|d| d.code == DiagnosticCode::FileSystemAccess),
            "bare guarded call must survive a config that enables only this code, got {:?}",
            diagnostics.iter().map(|d| d.code).collect::<Vec<_>>()
        );
    }

    /// Справка 8.3.27 переименовала английский синоним `КопироватьФайл`
    /// в `CopyFile`; прежнее написание остаётся вызываемым.
    #[test]
    fn test_english_copy_file_both_spellings() {
        let code = r#"
Procedure Test()
    CopyFile("src", "dest");
    FileCopy("src", "dest");
EndProcedure
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::FileSystemAccess,
            expect![[r#"
                FileSystemAccess @ 3:5..3:13
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 4:5..4:13
                  message: File system access detected (security review required)
                  severity: Major"#]],
        );
    }

    #[test]
    fn test_standard_types_ignored() {
        let code = r#"
Процедура Тест()
    М = Новый Массив();
    С = Новый Структура();
    Т = Новый ТаблицаЗначений();
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::FileSystemAccess, expect![[r#""#]]);
    }

    #[test]
    fn test_all_constructor_types() {
        let code = r#"
Процедура Тест()
    Ф1 = Новый Файл();
    Ф2 = Новый File();
    Х = Новый xBase();
    Зап1 = Новый ЗаписьHTML();
    Зап2 = Новый HTMLWriter();
    Чт1 = Новый ЧтениеHTML();
    Чт2 = Новый HTMLReader();
    Зап3 = Новый ЗаписьТекста();
    Зап4 = Новый TextWriter();
    Чт3 = Новый ЧтениеТекста();
    Чт4 = Новый TextReader();
    Дв1 = Новый ДвоичныеДанные();
    Дв2 = Новый BinaryData();
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::FileSystemAccess,
            expect![[r#"
                FileSystemAccess @ 3:10..3:22
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 4:10..4:22
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 5:9..5:22
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 6:12..6:30
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 7:12..7:30
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 8:11..8:29
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 9:11..9:29
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 10:12..10:32
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 11:12..11:30
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 12:11..12:31
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 13:11..13:29
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 14:11..14:33
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 15:11..15:29
                  message: File system access detected (security review required)
                  severity: Major"#]],
        );
    }

    #[test]
    fn test_mixed_russian_english() {
        let code = r#"
Процедура Тест()
    // Mix of Russian and English
    Ф = Новый File("test.txt");
    FileCopy("a", "b");
    К = Новый TextWriter();
    СоздатьКаталог("dir");
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::FileSystemAccess,
            expect![[r#"
                FileSystemAccess @ 4:9..4:31
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 5:5..5:13
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 6:9..6:27
                  message: File system access detected (security review required)
                  severity: Major
                FileSystemAccess @ 7:5..7:19
                  message: File system access detected (security review required)
                  severity: Major"#]],
        );
    }
}
