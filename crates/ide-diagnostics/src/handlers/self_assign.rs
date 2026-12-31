use crate::define_metadata;
use crate::metadata::*;
use crate::BodyContext;
use crate::{Diagnostic, DiagnosticCode, Fix, TextEdit};
use hir::LocalRange;
use ide_db::TextRange;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 10,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Suspicious],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn from_hir(range: LocalRange, ctx: &BodyContext) -> Option<Diagnostic<LocalRange>> {
    let mut diagnostic = crate::simple_hir_diagnostic(
        DiagnosticCode::SelfAssign,
        "Присваивание переменной самой себе",
        range,
        ctx,
    )?;

    let text = ctx.root().text().to_string();
    // `Контекст = Контекст; // см. НовыйКонтекст` is written for the comment: this is how a
    // variable that has no declaration of its own is given a type.
    let names_a_value = |target: &hir::QualifiedName| ctx.reference_names_a_value(target);
    if comment_after(&text, range.in_root())
        .is_some_and(|comment| hir::comment_declares_a_type(&comment, &names_a_value))
    {
        return None;
    }

    // A self-assignment is a no-op, so the fix removes its whole line — but only when the
    // line holds nothing else (no trailing comment or statement to preserve). Deletion is
    // opt-in, never an unattended `source.fixAll` edit.
    if let Some(line) = self_assign_line_to_delete(&text, range.in_root()) {
        diagnostic.fixes = vec![Fix::manual(
            "Удалить самоприсваивание",
            vec![TextEdit { range: LocalRange::of_detached_node(line), new_text: String::new() }],
        )];
    }

    Some(diagnostic)
}

pub(crate) fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    for body_diag in &ctx.lower().diagnostics {
        if let hir::BodyDiagnostic::SelfAssign { range } = body_diag {
            if let Some(diag) = from_hir(*range, ctx) {
                acc.push(diag);
            }
        }
    }
}

/// The text of the comment that follows the statement on its line.
fn comment_after(text: &str, range: TextRange) -> Option<String> {
    let rest = text[usize::from(range.end())..].trim_start_matches([' ', '\t', '\u{00A0}']);
    let rest = rest.strip_prefix(';').unwrap_or(rest);
    syntax::ast_utils::trailing_comment(text, text.len() - rest.len())
}

/// The full line to delete for a self-assignment: from its indentation through the
/// terminating newline. Returns `None` if anything other than the statement and its
/// optional `;` shares the line, so no comment or sibling statement is lost.
fn self_assign_line_to_delete(text: &str, range: TextRange) -> Option<TextRange> {
    let stmt_start: usize = range.start().into();
    let stmt_end: usize = range.end().into();
    let line_start = text[..stmt_start].rfind('\n').map_or(0, |nl| nl + 1);

    // A statement may precede the self-assign on the same line; deleting the whole line
    // would drop it, so only proceed when the prefix is indentation.
    if !text[line_start..stmt_start].trim().is_empty() {
        return None;
    }

    // Skip whitespace, then an optional `;`, to find where the statement really ends.
    let rest = &text[stmt_end..];
    let mut cursor = stmt_end + rest.len() - rest.trim_start().len();
    if text[cursor..].starts_with(';') {
        cursor += 1;
    }

    // The remainder of the line must be blank; otherwise deleting it would drop content.
    let line_end = text[cursor..].find('\n').map_or(text.len(), |nl| cursor + nl);
    if !text[cursor..line_end].trim().is_empty() {
        return None;
    }
    let delete_end = if line_end < text.len() { line_end + 1 } else { line_end };

    Some(TextRange::new((line_start as u32).into(), (delete_end as u32).into()))
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{
        check_config_files_with_unreadable, check_diagnostics_for, check_diagnostics_snapshot_for,
        check_fix_snapshot_for,
    };
    use crate::DiagnosticCode;
    use expect_test::expect;

    #[test]
    fn test_unary_minus_changes_the_value() {
        let code = include_str!("fixtures/self_assign_unary.bsl");
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::SelfAssign,
            expect![[r#"
                SelfAssign @ 4:5..4:46
                  message: Присваивание переменной самой себе
                  severity: Major"#]],
        );
    }

    #[test]
    fn test_fix_deletes_line_only_when_alone() {
        // Only the assignment that owns its line is deleted; the trailing comment and the
        // leading statement on the other two lines would be lost, so they get no fix.
        let code = "Процедура ПересчитатьОстаток(Остаток, Резерв)\n\tРезерв = Резерв; // оставить\n\tОстаток = Остаток;\n\tИтог = 0; Резерв = Резерв;\nКонецПроцедуры\n";
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::SelfAssign,
            expect![[r#"
            SelfAssign @ 2:2..2:17
              message: Присваивание переменной самой себе
              severity: Major
            SelfAssign @ 3:2..3:19
              message: Присваивание переменной самой себе
              severity: Major
            SelfAssign @ 4:12..4:27
              message: Присваивание переменной самой себе
              severity: Major"#]],
        );
        check_fix_snapshot_for(
            code,
            DiagnosticCode::SelfAssign,
            expect![[r#"
            SelfAssign @ 3:2..3:19 — Удалить самоприсваивание [fix_all=false]
            Процедура ПересчитатьОстаток(Остаток, Резерв)
            	Резерв = Резерв; // оставить
            	Итог = 0; Резерв = Резерв;
            КонецПроцедуры
        "#]],
        );
    }

    #[test]
    fn test_a_type_declared_for_the_variable_is_silent() {
        let code = r#"Процедура ОбновитьТаблицу(Контекст, Объект, Таблицы, Остаток)
	Контекст = Контекст; // см. НовыйКонтекст
	Объект = Объект; // СправочникОбъект.Валюты
	Таблицы = Таблицы; // Массив из ТаблицаЗначений
	Остаток = Остаток; // пока не считаем
	Остаток = Остаток;
КонецПроцедуры

Функция НовыйКонтекст()
	Возврат Новый Структура;
КонецФункции
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::SelfAssign,
            expect![[r#"
            SelfAssign @ 5:2..5:19
              message: Присваивание переменной самой себе
              severity: Major
            SelfAssign @ 6:2..6:19
              message: Присваивание переменной самой себе
              severity: Major"#]],
        );
    }

    /// The comments that leave `Значение = Значение;` reported, in a module that has the function
    /// `НовыйКонтекст` and the procedure `МестноеДействие` beside a common module and a catalog
    /// manager module.
    fn reported<'a>(comments: &[&'a str]) -> Vec<&'a str> {
        let lines: String =
            comments.iter().map(|text| format!("\tЗначение = Значение; // {text}\n")).collect();
        let source = format!(
            "Процедура Проверить(Значение)\n{lines}КонецПроцедуры\n\n\
             Функция НовыйКонтекст()\n\tВозврат Новый Структура;\nКонецФункции\n\n\
             Процедура МестноеДействие()\nКонецПроцедуры\n"
        );
        let object = |kind: &str, name: &str, uuid: u8| {
            format!(
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <{kind} uuid="00000000-0000-0000-0000-00000000000{uuid}">
        <Properties><Name>{name}</Name></Properties>
        <ChildObjects>
            <CommonModule>ОбщийКонтекст</CommonModule>
            <CommonModule>Закрытый</CommonModule>
            <CommonModule>Проверяемый</CommonModule>
            <Catalog>Валюты</Catalog>
        </ChildObjects>
    </{kind}>
</MetaDataObject>"#
            )
        };
        let checked = "CommonModules/Проверяемый/Ext/Module.bsl";
        let unreadable = "CommonModules/Закрытый/Ext/Module.bsl";
        let files = [
            ("Configuration.xml", object("Configuration", "Проверка", 1)),
            ("CommonModules/ОбщийКонтекст.xml", object("CommonModule", "ОбщийКонтекст", 2)),
            ("CommonModules/Закрытый.xml", object("CommonModule", "Закрытый", 3)),
            ("CommonModules/Проверяемый.xml", object("CommonModule", "Проверяемый", 4)),
            ("Catalogs/Валюты.xml", object("Catalog", "Валюты", 5)),
            (
                "CommonModules/ОбщийКонтекст/Ext/Module.bsl",
                "Функция НовыйКонтекст(Знач Отборы) Экспорт\nКонецФункции\n\n\
                 Процедура Действие(Знач Отборы) Экспорт\nКонецПроцедуры\n"
                    .to_owned(),
            ),
            (
                "Catalogs/Валюты/Ext/ManagerModule.bsl",
                "Функция НоваяВалюта() Экспорт\nКонецФункции\n\n\
                 Процедура Действие() Экспорт\nКонецПроцедуры\n"
                    .to_owned(),
            ),
            (unreadable, String::new()),
            (checked, source.clone()),
        ];
        let files = files.each_ref().map(|(path, text)| (*path, text.as_str()));
        let mut found: Vec<usize> =
            check_config_files_with_unreadable(&files, checked, &[unreadable])
                .into_iter()
                .filter(|diagnostic| diagnostic.code == DiagnosticCode::SelfAssign)
                .map(|diagnostic| {
                    source[..usize::from(diagnostic.range.start())].matches('\n').count() - 1
                })
                .collect();
        found.sort_unstable();
        found.into_iter().map(|line| comments[line]).collect()
    }

    const NOTHING: [&str; 0] = [];

    #[test]
    fn test_a_reference_counts_only_when_the_project_has_the_method() {
        let missing = [
            "см. README.md",
            "см. т.д.",
            "см. п.п",
            "see example.com",
            "см. ТЗ.docx",
            "см. Модуль.Метод",
            "см. ОбщийКонтекст.ДругойКонтекст",
            "см. ОбщийКонтекст.НовыйКонтекст.Другое",
            "см. Справочники.Валюты.ДругаяВалюта",
            "см. Справочники.Страны.НоваяВалюта",
            "см. ниже",
            "см.ниже",
            "см. НовыйКонтекст ниже",
            "Массив из см. ДругойКонтекст",
            "Массив из см. НесуществующийXML",
            "см. Закрытый.НовыйКонтекст ниже",
            "см. Закрытый..Отборы",
            "см. ...Закрытый.Отборы",
            "Массив из см. .НовыйКонтекст",
            "см. Закрытый.\u{2160}",
        ];
        assert_eq!(reported(&missing), missing);
        assert_eq!(
            reported(&[
                "см. НовыйКонтекст",
                "See НовыйКонтекст.",
                "см. ОбщийКонтекст.НовыйКонтекст - пояснение",
                "см. ОбщийКонтекст.НовыйКонтекст.Отборы",
                "см. Справочники.Валюты.НоваяВалюта",
                "Массив из см. НовыйКонтекст",
                // Nobody could read this module, so nobody can say it lacks the method.
                "см. Закрытый.НовыйКонтекст",
            ]),
            NOTHING
        );
    }

    #[test]
    fn test_a_reference_to_a_procedure_names_no_type() {
        let procedures = [
            "см. МестноеДействие",
            "см. ОбщийКонтекст.Действие",
            "см. Справочники.Валюты.Действие",
            "см. ОбщийКонтекст.Действие - пояснение",
            "Массив из см. МестноеДействие",
        ];
        assert_eq!(reported(&procedures), procedures);
        // A procedure returns nothing, but its parameter has a type.
        assert_eq!(reported(&["см. ОбщийКонтекст.Действие.Отборы"]), NOTHING);
    }

    #[test]
    fn test_a_reference_without_a_space_is_read() {
        assert_eq!(reported(&["см.НовыйКонтекст", "см.ОбщийКонтекст.НовыйКонтекст"]), NOTHING);
    }

    #[test]
    fn test_an_ordinary_word_is_no_type() {
        let words = [
            "Отбор",
            "Документы",
            "Запрос",
            "Файл",
            "Форма",
            "Блокировка",
            "Соединение",
            "Действие",
            "Задачи",
            "Цвет",
            "Тип",
            "дата",
            "ДАТА",
            "ФАЙЛ",
            "таблицазначений",
            "Дата - потом исправить",
            "Строка - удалить",
            "Строка, Число - разобраться",
            "отбор; дата",
            "Дата; Отбор",
            "Дата...",
            "ТаблицаЗначений...",
            "ПростоПояснение",
            "ОбъектМетаданных не изменять",
            "Расширение Формы пока не трогать",
            "РегистрыСведений",
            "DataProcessors",
            "Дата; Строка",
            "Строка;",
        ];
        assert_eq!(reported(&words), words);
        assert_eq!(
            reported(&[
                "Строка",
                "Число",
                "Дата",
                "Булево",
                "Строка, Число",
                "Массив",
                "Структура:",
                "Соответствие",
                "ТаблицаЗначений",
                "ValueTable",
                "ТаблицаЗначений - остатки",
                "УдалениеОбъекта",
                "СправочникСсылка",
                "СправочникСсылка.Валюты, Неопределено - основная валюта",
            ]),
            NOTHING
        );
    }

    #[test]
    fn test_a_collection_names_the_type_of_its_element() {
        assert_eq!(
            reported(&[
                "Соответствие из КлючИЗначение",
                "ФиксированныйМассив из Строка",
                "Структура из КлючИЗначение",
                "Массив из Файл",
                "Массив из СправочникСсылка.Валюты - валюты",
                "Array of String",
            ]),
            NOTHING
        );
        let prose = [
            "Соответствие из старой версии",
            "Структура из запроса",
            "Массив из формы",
            "Данные из Строка",
            "Массив из задачи",
            "Массив из роли",
            "Массив из Расширение формы старой",
        ];
        assert_eq!(reported(&prose), prose);
    }

    #[test]
    fn test_every_kind_of_metadata_value_is_a_type() {
        assert_eq!(
            reported(&[
                "СправочникТабличнаяЧастьСтрока.Валюты.Состав",
                "СправочникТабличнаяЧасть.Валюты.Состав",
                "ДокументТабличнаяЧастьСтрока.Заказ.Товары",
                "CatalogTabularSectionRow.Currencies.Items",
                "СправочникМенеджер.Валюты",
                "СправочникВыборка.Валюты",
                "СправочникСписок.Валюты",
                "РегистрСведенийВыборка.Курсы",
                "РегистрСведенийЗапись.Курсы",
                "РегистрНакопленияЗапись.Остатки",
                "КонстантаМенеджерЗначения.Валюта",
                "ПеречислениеМенеджер.Виды",
                "ПеречислениеСсылка.Виды",
                "ОбработкаМенеджер.Загрузка",
                "ОпределяемыйТип.Сумма",
            ]),
            NOTHING
        );
    }

    #[test]
    fn test_a_dotted_name_of_no_metadata_kind_is_no_type() {
        let prose = [
            "Таблица.Поле",
            "Справочник.Валюты",
            "СправочникСсылка.Валюты.Код",
            "СправочникТабличнаяЧастьСтрока.Валюты",
            "СправочникВыборка.Валюты устарела",
            "СправочникСсылка.Валюты...",
            "СправочникСсылка..Валюты",
            "ДокументТабличнаяЧастьСтрока.Заказ..Товары",
            "СправочникСсылка.Валюты\u{2160}",
        ];
        assert_eq!(reported(&prose), prose);
    }

    #[test]
    fn test_a_type_declared_for_a_property_or_an_element_is_silent() {
        let code = r#"Процедура Проверить(А)
	А.Б = А.Б; // Дата
	А[0] = А[0]; // Строка
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::SelfAssign, expect![[r#""#]]);
    }

    #[test]
    fn test_only_a_comment_on_the_same_line_counts() {
        for newline in ["\n", "\r\n", "\r"] {
            let code =
                format!("Процедура Проверить(А)\n\tА = А;{newline}\t// Дата\nКонецПроцедуры\n");
            let found = check_diagnostics_for(&code, DiagnosticCode::SelfAssign);
            assert_eq!(found.len(), 1, "{newline:?}");
        }
    }

    #[test]
    fn test_comment_boundaries_follow_bsl_lexer_cr_and_nbsp() {
        let code = "Процедура Проверить(А)\n\tА = А; // Дата\r\tБ = 1;\n\tА = А;\u{a0}// Дата\nКонецПроцедуры\n";
        assert!(check_diagnostics_for(code, DiagnosticCode::SelfAssign).is_empty());
    }

    #[test]
    fn test_conditional_same_name_declarations_resolve_function() {
        let code = r#"#Если Клиент Тогда
Процедура Контекст()
КонецПроцедуры
#Иначе
Функция Контекст()
	Возврат Новый Структура;
КонецФункции
Процедура Проверить(А)
	А = А; // см. Контекст
КонецПроцедуры
#КонецЕсли
"#;
        assert!(check_diagnostics_for(code, DiagnosticCode::SelfAssign).is_empty());
    }

    #[test]
    fn test_extension_sees_base_module_function_in_see_reference() {
        let mut builder = test_fixture::CfeFixtureBuilder::new("");
        builder.add_base_module(
            "Сервер",
            "Процедура Цель(А) Экспорт\n\tБ = 1;\nКонецПроцедуры\n\n\
             Функция НовыйКонтекст()\n\tВозврат Новый Структура;\nКонецФункции\n",
        );
        builder.add_extension("Расш", "");
        let ext = "&ИзменениеИКонтроль(\"Цель\")\n\
                   Процедура Расш_Цель(А)\n\
                   \tБ = 1;\n\
                   #Вставка\n\
                   \tА = А; // см. НовыйКонтекст\n\
                   \tА = А; // см. Расш_НовыйКонтекст\n\
                   \tВ = В;\n\
                   #КонецВставки\n\
                   КонецПроцедуры\n\n\
                   &После(\"Цель\")\n\
                   Процедура Расш_После(А)\n\
                   \tА = А; // см. НовыйКонтекст\n\
                   КонецПроцедуры\n\n\
                   Функция Расш_НовыйКонтекст()\n\
                   \tВозврат Новый Структура;\n\
                   КонецФункции\n";
        let diags = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Сервер/Ext/Module.bsl",
            ext,
            builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        let self_assigns: Vec<_> =
            diags.iter().filter(|d| d.code == DiagnosticCode::SelfAssign).collect();
        assert_eq!(
            self_assigns.len(),
            1,
            "only the unannotated `В = В;` inside `#Вставка` must be reported: {self_assigns:#?}"
        );
        let reported_slice = &ext
            [usize::from(self_assigns[0].range.start())..usize::from(self_assigns[0].range.end())];
        assert_eq!(reported_slice, "В = В");
        assert_eq!(self_assigns[0].fixes.len(), 1);
        let edit_range = self_assigns[0].fixes[0].edits[0].range;
        assert_eq!(
            &ext[usize::from(edit_range.start())..usize::from(edit_range.end())],
            "\tВ = В;\n"
        );
    }

    #[test]
    fn test_extension_keeps_self_assign_when_base_module_is_unreadable() {
        let mut builder = test_fixture::CfeFixtureBuilder::new("");
        builder.add_base_module("Сервер", "Процедура Цель(А) Экспорт\n\tБ = 1;\nКонецПроцедуры\n");
        builder.add_extension("Расш", "");
        let ext = "&ИзменениеИКонтроль(\"Цель\")\n\
                   Процедура Расш_Цель(А)\n\
                   \tБ = Б;\n\
                   #Вставка\n\
                   \tА = 1;\n\
                   #КонецВставки\n\
                   КонецПроцедуры\n";
        let diags = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Сервер/Ext/Module.bsl",
            ext,
            builder.build(),
            &["CommonModules/Сервер/Ext/Module.bsl"],
            crate::DiagnosticsConfig::all_enabled(),
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert_eq!(
            diags.iter().filter(|d| d.code == DiagnosticCode::SelfAssign).count(),
            1,
            "SelfAssign inside an unspliced `&ИзменениеИКонтроль` body must survive: {diags:#?}"
        );
    }

    #[test]
    fn test_a_reference_to_no_method_of_the_module_is_reported() {
        let code = r#"Процедура ОбновитьТаблицу(Контекст, Остаток)
	Остаток = Остаток; // см. ниже
	Остаток = Остаток; // см. выше
	Остаток = Остаток; // see below
	Контекст = Контекст; // см. НовыйКонтекст
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::SelfAssign,
            expect![[r#"
            SelfAssign @ 2:2..2:19
              message: Присваивание переменной самой себе
              severity: Major
            SelfAssign @ 3:2..3:19
              message: Присваивание переменной самой себе
              severity: Major
            SelfAssign @ 4:2..4:19
              message: Присваивание переменной самой себе
              severity: Major
            SelfAssign @ 5:2..5:21
              message: Присваивание переменной самой себе
              severity: Major"#]],
        );
    }

    #[test]
    fn test_distinct_paths_are_silent() {
        let code = r#"Процедура ОбновитьКарточку(Карточка, ВесБрутто)
	Вес = ВесБрутто;
	Карточка.Артикул = Карточка.Код;
	Если Вес = ВесБрутто Тогда
		Вес = 0;
	КонецЕсли;
	Упаковка = Новый Упаковка;
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::SelfAssign, expect![[r#""#]]);
    }

    #[test]
    fn test_self_assign() {
        let code = r#"Процедура ОбновитьКарточку(Карточка, ВесБрутто)
	Вес = Вес;
	Карточка.Артикул = Карточка.Код;
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::SelfAssign,
            expect![[r#"
            SelfAssign @ 2:2..2:11
              message: Присваивание переменной самой себе
              severity: Major"#]],
        );
    }

    #[test]
    fn test_self_assign_case_insensitive() {
        let code = r#"Процедура ОбновитьКарточку(Карточка, ВесБрутто)
	ВЕС = вес;
	Карточка.Артикул = Карточка.Код;
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::SelfAssign,
            expect![[r#"
            SelfAssign @ 2:2..2:11
              message: Присваивание переменной самой себе
              severity: Major"#]],
        );
    }

    #[test]
    fn test_property_self_assign_case_insensitive() {
        let code = r#"Процедура ОбновитьКарточку(Карточка, ВесБрутто)
	Вес = ВесБрутто;
	Карточка.Артикул = КАРТОЧКА.артикул; // путь тот же
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::SelfAssign,
            expect![[r#"
            SelfAssign @ 3:2..3:37
              message: Присваивание переменной самой себе
              severity: Major"#]],
        );
    }

    /// Текст под каждой находкой процедуры с телом `body`.
    fn reported_in(body: &str) -> Vec<String> {
        let code = format!("Процедура Обновить(Элементы, Цены)\n{body}\nКонецПроцедуры\n");
        check_diagnostics_for(&code, DiagnosticCode::SelfAssign)
            .iter()
            .map(|d| code[d.range].to_string())
            .collect()
    }

    #[test]
    fn calls_with_different_arguments_are_different_targets() {
        for body in [
            r#"Элементы.Найти("Склад").Видимость = Элементы.Найти("Касса").Видимость;"#,
            r#"Элементы.Найти("Склад").Видимость = Элементы.Найти("склад").Видимость;"#,
            r#"Цены["Цена" "Опт"] = Цены["Цена" "Розница"];"#,
            "Цены[\"а\n\n|б\"] = Цены[\"а\n|б\"];",
            "Цены[\"а\n// к\n|б\"] = Цены[\"а\n|б\"];",
            "Цены[\"а\n\"б\"] = Цены[\"а\"];",
            "Цены[\"а\r|б\"] = Цены[\"аб\"];",
            "Цены[\"а\r\r|б\"] = Цены[\"а\r|б\"];",
            "Цены[Номер(1)] = Цены[Номер(2)];",
            "Цены[Номер(1)] = Цены[Номер(1, 2)];",
            "Цены[0] = Цены[1];",
            "Цены[9007199254740992] = Цены[9007199254740993];",
            "Цены[-9007199254740992] = Цены[-9007199254740993];",
            "Цены[10000000000000000001] = Цены[10000000000000000002];",
            "Цены[0.1000000000000000001] = Цены[0.1000000000000000002];",
            "Цены[1] = Цены[1.0000000000000000001];",
            "Цены[Н + 1] = Цены[Н - 1];",
            "Цены[Н] = Цены[-Н];",
            "Цены[?(А, 1, 2)] = Цены[?(А, 1, 3)];",
            "Цены['2024-01-01'] = Цены['2024-01-02'];",
        ] {
            assert_eq!(reported_in(body), Vec::<String>::new(), "{body}");
        }
    }

    #[test]
    fn await_and_torn_preprocessor_differ_in_index_expressions() {
        let async_code = r#"Асинх Процедура Перенести(Цены, П)
    Цены[?(ТипЗнч(П) = Тип("Строка"), 0, 1)] = Цены[?(ТипЗнч(Ждать П) = Тип("Строка"), 0, 1)];
    П = Ждать П;
КонецПроцедуры
"#;
        assert!(check_diagnostics_for(async_code, DiagnosticCode::SelfAssign).is_empty());

        let torn_code = r#"&НаСервере
Процедура Перенести(Цены, Флаг)
    Цены[?(Флаг, 0, 2)] = Цены[?(Флаг,
#Если Клиент Тогда
        0
#Иначе
        1
#КонецЕсли
        , 2)];
    Цены[0] =
#Если Не Клиент Тогда
        1 +
#КонецЕсли
        Цены[0];
КонецПроцедуры
"#;
        assert!(check_diagnostics_for(torn_code, DiagnosticCode::SelfAssign).is_empty());
    }

    #[test]
    fn the_same_place_named_twice_is_reported() {
        for body in [
            r#"Элементы.Найти("Склад").Видимость = элементы.найти("Склад").видимость;"#,
            "Цены[Номер(1)] = Цены[Номер(1)];",
            "Цены[0] = Цены[0];",
            "Цены[0] = Цены[-0.0];",
            "Цены[1] = Цены[1.0];",
            "Цены[9007199254740992] = Цены[9007199254740992.0];",
            r#"Цены["Опт"] = Цены["Опт"];"#,
            r#"Цены["Цена" "Опт"] = Цены["ЦенаОпт"];"#,
            "Цены[Н + 1] = Цены[Н + 1];",
            "Цены[?(А, 1, 2)] = Цены[?(А, 1, 2)];",
            "Цены['20240101'] = Цены['2024-01-01'];",
            "Цены['20240101'] = Цены['2024.01.01 00:00:00'];",
            "Цены['2024-01-01 12:30'] = Цены['20240101123000'];",
        ] {
            assert_eq!(reported_in(body), [body.trim_end_matches(';')], "{body}");
        }
    }
}
