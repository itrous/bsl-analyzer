use crate::define_metadata;
use crate::metadata::*;
use crate::AnalysisContext;
use crate::{Diagnostic, DiagnosticCode};
use hir::LocalRange;
use hir::TypeId;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Suspicious],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

/// Union members kept in a message; the rest is summarised as a count.
const MESSAGE_UNION_MEMBERS: usize = 3;

/// Shortens a union for a diagnostic message. `members` are the union's own members, each
/// already rendered whole: a union nested inside a member prints with the same separator and
/// is not another member. Callers must compare full labels BEFORE shortening: two different
/// unions can share their first members.
pub(crate) fn shorten_union_members(members: &[String]) -> String {
    if members.len() <= MESSAGE_UNION_MEMBERS {
        return members.join(" | ");
    }
    let kept = members[..MESSAGE_UNION_MEMBERS].join(" | ");
    format!("{kept} | … и ещё {}", members.len() - MESSAGE_UNION_MEMBERS)
}

/// The label to print. A long union keeps the first [`MESSAGE_UNION_MEMBERS`] members; every
/// other type, including one whose own label contains ` | `, is printed in full.
fn message_type_label(ctx: &AnalysisContext, id: TypeId, full_label: String) -> String {
    match ctx.kernel_union_member_labels(id, ctx.russian_sentence_locale()) {
        Some(members) if members.len() > MESSAGE_UNION_MEMBERS => shorten_union_members(&members),
        _ => full_label,
    }
}

/// Shortened labels for a message. When shortening would make the two sides read the same,
/// the full labels are kept: the tail was the only difference, and a message that says the
/// two sides are identical is not actionable. Callers have already dropped a pair whose full
/// labels are equal.
pub(crate) fn labels_for_message(
    ctx: &AnalysisContext,
    expected: TypeId,
    actual: TypeId,
    expected_full: String,
    actual_full: String,
) -> (String, String) {
    let expected_short = message_type_label(ctx, expected, expected_full.clone());
    let actual_short = message_type_label(ctx, actual, actual_full.clone());
    if expected_short == actual_short {
        (expected_full, actual_full)
    } else {
        (expected_short, actual_short)
    }
}

pub fn from_hir(
    expected: TypeId,
    actual: TypeId,
    range: LocalRange,
    ctx: &AnalysisContext,
) -> Option<Diagnostic<LocalRange>> {
    if ctx.kernel_types_overlap(expected, actual) {
        return None;
    }
    from_property_assignment_hir(expected, actual, range, ctx)
}

/// Render an incompatibility already established for a writable property in HIR.
/// Shared optional members do not admit other incompatible assigned values.
pub fn from_property_assignment_hir(
    expected: TypeId,
    actual: TypeId,
    range: LocalRange,
    ctx: &AnalysisContext,
) -> Option<Diagnostic<LocalRange>> {
    let locale = ctx.russian_sentence_locale();
    let expected_label = ctx.kernel_type_display(expected, locale);
    let actual_label = ctx.kernel_type_display(actual, locale);
    // Identical labels would make the message contradict itself.
    if expected_label == actual_label {
        return None;
    }
    let (expected_label, actual_label) =
        labels_for_message(ctx, expected, actual, expected_label, actual_label);
    let message =
        format!("Несоответствие типов: ожидалось '{expected_label}', получено '{actual_label}'");
    crate::simple_hir_diagnostic(DiagnosticCode::TypeMismatch, message, range, ctx)
}

#[cfg(test)]
mod tests {
    use super::shorten_union_members;
    use crate::test_utils::{
        built_in_facts_are_served, check_config_files, check_diagnostics_snapshot_for, format_diags,
    };
    use crate::DiagnosticCode;
    use expect_test::expect;

    fn members(labels: &[&str]) -> Vec<String> {
        labels.iter().map(|label| (*label).to_owned()).collect()
    }

    #[test]
    fn shorten_leaves_up_to_three_members_alone() {
        assert_eq!(shorten_union_members(&members(&["А"])), "А");
        assert_eq!(shorten_union_members(&members(&["А", "Б", "В"])), "А | Б | В");
        assert_eq!(shorten_union_members(&[]), "");
    }

    #[test]
    fn shorten_cuts_the_fourth_member_onwards() {
        assert_eq!(shorten_union_members(&members(&["А", "Б", "В", "Г"])), "А | Б | В | … и ещё 1");
    }

    #[test]
    fn shorten_bounds_a_sixty_member_union() {
        let labels: Vec<String> = (0..60).map(|i| format!("ОбъектМетаданных: Вид{i}")).collect();
        let short = shorten_union_members(&labels);
        assert!(short.ends_with(" | … и ещё 57"), "{short}");
        assert_eq!(short.split(" | ").count(), 4);
        assert!(short.chars().count() < 120, "{} chars", short.chars().count());
        assert!(labels.join(" | ").chars().count() > 1000);
    }

    #[test]
    fn shorten_keeps_a_member_that_prints_a_separator_intact() {
        let labels = members(&[
            "ОбъектМетаданных: HTTPСервис",
            "Строка",
            "ПолеФормы:Значение -> Булево | Число",
            "Дата",
        ]);
        assert_eq!(
            shorten_union_members(&labels),
            "ОбъектМетаданных: HTTPСервис | Строка | ПолеФормы:Значение -> Булево | Число | … и ещё 1"
        );
    }

    #[test]
    fn distinct_unions_sharing_three_members_differ_in_full_but_not_shortened() {
        // The guard in `from_hir` must compare the full labels: shortened they are
        // equal, and comparing after shortening would drop a real finding.
        let expected = members(&["А", "Б", "В", "Г"]);
        let actual = members(&["А", "Б", "В", "Д"]);
        assert_ne!(expected, actual);
        assert_eq!(shorten_union_members(&expected), shorten_union_members(&actual));
    }

    // The arguments below are variables whose union the analyzer computed from
    // branches: a union the documentation gave is relieved earlier, in hir-ty.

    #[test]
    fn expected_number_actual_number_or_undefined_is_silent() {
        let code = r#"
Процедура Тест(Условие)
    Позиция = Неопределено;
    Если Условие Тогда
        Позиция = 5;
    КонецЕсли;
    Результат = Лев("abc", Позиция);
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::TypeMismatch, expect![[""]]);
    }

    #[test]
    fn expected_number_actual_string_is_reported() {
        let code = "Процедура Тест()\n    Результат = Лев(\"abc\", \"x\");\nКонецПроцедуры\n";
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::TypeMismatch,
            expect![[r#"
                TypeMismatch @ 2:28..2:31
                  message: Несоответствие типов: ожидалось 'Число', получено 'Строка'
                  severity: Major"#]],
        );
    }

    #[test]
    fn a_type_list_before_omitted_added_and_removed_types_is_silent() {
        if !built_in_facts_are_served() {
            return;
        }
        let code = r#"
Процедура Тест()
    Типы = Новый Массив;
    Типы.Добавить(Тип("Строка"));
    О1 = Новый ОписаниеТипов("Строка", , , , Новый КвалификаторыСтроки(50));
    О2 = Новый ОписаниеТипов(Типы, , , , Новый КвалификаторыСтроки(50));
    О3 = Новый ОписаниеТипов("Дата", , , , , Новый КвалификаторыДаты(ЧастиДаты.Дата));
    О4 = New TypeDescription("String", , , , New StringQualifiers(50));
    О5 = Новый ОписаниеТипов(О1, , , , Новый КвалификаторыСтроки(50));
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::TypeMismatch, expect![[""]]);
    }

    #[test]
    fn a_type_list_before_added_or_removed_types_is_reported() {
        if !built_in_facts_are_served() {
            return;
        }
        let code = r#"
Процедура Тест()
    О1 = Новый ОписаниеТипов("Строка", "Число");
    О2 = Новый ОписаниеТипов("Строка", , "Число");
    О3 = Новый ОписаниеТипов("Строка", "Число", , , Новый КвалификаторыСтроки(50));
    О4 = Новый ОписаниеТипов("Строка", , , , "50");
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::TypeMismatch,
            expect![[r#"
                TypeMismatch @ 3:30..3:38
                  message: Несоответствие типов: ожидалось 'ОписаниеТипов', получено 'Строка'
                  severity: Major
                TypeMismatch @ 4:30..4:38
                  message: Несоответствие типов: ожидалось 'ОписаниеТипов', получено 'Строка'
                  severity: Major
                TypeMismatch @ 5:30..5:38
                  message: Несоответствие типов: ожидалось 'ОписаниеТипов', получено 'Строка'
                  severity: Major
                TypeMismatch @ 6:46..6:50
                  message: Несоответствие типов: ожидалось 'КвалификаторыДаты | КвалификаторыДвоичныхДанных | КвалификаторыСтроки | … и ещё 1', получено 'Строка'
                  severity: Major"#]],
        );
    }

    #[test]
    fn an_overlapping_qualifier_union_stays_silent_for_both_type_description_forms() {
        if !built_in_facts_are_served() {
            return;
        }
        let code = r#"
Функция ПодобратьКвалификатор(ДляДаты)
    Если ДляДаты Тогда
        Возврат Новый КвалификаторыДаты(ЧастиДаты.Дата);
    КонецЕсли;
    Возврат Новый КвалификаторыСтроки(50);
КонецФункции

Функция ПодобратьКвалификаторДаты(Условие)
    Если Условие Тогда
        Возврат Новый КвалификаторыДаты(ЧастиДаты.Дата);
    КонецЕсли;
    Возврат Неопределено;
КонецФункции

Процедура Тест(Условие)
    Р1 = Новый ОписаниеТипов("Дата", , , ПодобратьКвалификатор(Истина));
    Р2 = Новый ОписаниеТипов("Строка", , , , ПодобратьКвалификатор(Ложь));
    Р3 = Новый ОписаниеТипов("Дата", , , ПодобратьКвалификаторДаты(Условие));
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::TypeMismatch, expect![[""]]);
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::PossiblyUndefinedValue,
            expect![[r#"
                PossiblyUndefinedValue @ 19:42..19:76
                  message: Значение может быть 'Неопределено': ожидалось 'КвалификаторыДаты | КвалификаторыДвоичныхДанных | КвалификаторыСтроки | КвалификаторыЧисла', получено 'КвалификаторыДаты | Неопределено'
                  severity: Hint"#]],
        );
    }

    #[test]
    fn type_description_accepts_qualifiers_in_any_order_and_rejects_unrelated_types() {
        if !built_in_facts_are_served() {
            return;
        }
        let ok = r#"
Процедура Тест()
    О1 = Новый ОписаниеТипов("Строка", Новый КвалификаторыСтроки(80));
    О2 = Новый ОписаниеТипов("Дата", Новый КвалификаторыДаты(ЧастиДаты.Дата));
    О3 = Новый ОписаниеТипов("Строка,Число", Новый КвалификаторыСтроки(80), Новый КвалификаторыЧисла(10, 2));
    О4 = Новый ОписаниеТипов("ДвоичныеДанные", Новый КвалификаторыДвоичныхДанных(16));
    О5 = New TypeDescription("String", New StringQualifiers(80));
    О6 = Новый ОписаниеТипов(О1, , , Новый КвалификаторыДаты(ЧастиДаты.Дата));
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(ok, DiagnosticCode::TypeMismatch, expect![[""]]);

        let bad = r#"
Процедура Тест()
    О1 = Новый ОписаниеТипов("Строка", Новый Структура);
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            bad,
            DiagnosticCode::TypeMismatch,
            expect![[r#"
                TypeMismatch @ 3:40..3:55
                  message: Несоответствие типов: ожидалось 'КвалификаторыДаты | КвалификаторыДвоичныхДанных | КвалификаторыСтроки | … и ещё 1', получено 'Структура'
                  severity: Major"#]],
        );
    }

    #[test]
    fn formatted_document_add_accepts_item_type_enum_and_rejects_unrelated_type() {
        if !built_in_facts_are_served() {
            return;
        }
        let ok = r#"
// Параметры:
//   Значение - ТекстФорматированногоДокумента - текст.
Процедура ПринятьТекст(Значение) Экспорт
КонецПроцедуры

Процедура Тест()
    Док = Новый ФорматированныйДокумент;
    Док.Добавить("Текст", ТипЭлементаФорматированногоДокумента.Текст);
    ПринятьТекст(Док.Добавить("Текст", Тип("ТекстФорматированногоДокумента")));
    Закладка = Док.ПолучитьЗакладкуКонца();
    Док.Вставить(Закладка, "Текст", ТипЭлементаФорматированногоДокумента.Текст);
    ПринятьТекст(Док.Вставить(Закладка, "Текст", Тип("ТекстФорматированногоДокумента")));
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(ok, DiagnosticCode::TypeMismatch, expect![[""]]);
        check_diagnostics_snapshot_for(ok, DiagnosticCode::TypeMismatchByDocComment, expect![[""]]);

        let bad = r#"
Процедура Тест()
    Док = Новый ФорматированныйДокумент;
    Док.Добавить("Текст", 123);
    Закладка = Док.ПолучитьЗакладкуКонца();
    Док.Вставить(Закладка, "Текст", 123);
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            bad,
            DiagnosticCode::TypeMismatch,
            expect![[r#"
                TypeMismatch @ 4:27..4:30
                  message: Несоответствие типов: ожидалось 'ТипЭлементаФорматированногоДокумента | Тип', получено 'Число'
                  severity: Major
                TypeMismatch @ 6:37..6:40
                  message: Несоответствие типов: ожидалось 'ТипЭлементаФорматированногоДокумента | Тип', получено 'Число'
                  severity: Major"#]],
        );
    }

    #[test]
    fn formatted_string_accepts_explicit_undefined_for_font_and_text_color() {
        if !built_in_facts_are_served() {
            return;
        }
        let ok = r#"
Функция ПроверитьШрифт() Экспорт
    Значок = БиблиотекаКартинок.ФорматированнаяСтрока;
    ШрифтТекста = Неопределено;
    Возврат Новый ФорматированнаяСтрока(Значок, ШрифтТекста, WebЦвета.Красный);
КонецФункции

Функция ПроверитьЦвет() Экспорт
    ЦветТекста = Неопределено;
    Возврат Новый ФорматированнаяСтрока("Текст", , ЦветТекста, WebЦвета.Белый);
КонецФункции

Функция ПроверитьЦветФонаИСсылку() Экспорт
    Возврат Новый ФорматированнаяСтрока("Текст", Неопределено, Неопределено, Неопределено, Неопределено);
КонецФункции

Функция ПроверитьАнгл() Экспорт
    Возврат New FormattedString("Text", Undefined, Undefined, Undefined, Undefined);
КонецФункции
"#;
        check_diagnostics_snapshot_for(ok, DiagnosticCode::TypeMismatch, expect![[""]]);
        check_diagnostics_snapshot_for(ok, DiagnosticCode::PossiblyUndefinedValue, expect![[""]]);

        let bad = r#"
Процедура Тест()
    С1 = Новый ФорматированнаяСтрока("Текст", 123, WebЦвета.Красный);
    С2 = Новый ФорматированнаяСтрока("Текст", , 123, WebЦвета.Белый);
    С3 = Новый ФорматированнаяСтрока("Текст", , , 123);
    С4 = Новый ФорматированнаяСтрока("Текст", , , , 123);
    С5 = Новый ФорматированнаяСтрока(Неопределено);
    С6 = Новый ФорматированнаяСтрока("a", "b", "c", "d", "e", Неопределено);
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            bad,
            DiagnosticCode::TypeMismatch,
            expect![[r#"
                TypeMismatch @ 3:47..3:50
                  message: Несоответствие типов: ожидалось 'Шрифт | Неопределено', получено 'Число'
                  severity: Major
                TypeMismatch @ 4:49..4:52
                  message: Несоответствие типов: ожидалось 'Цвет | Неопределено', получено 'Число'
                  severity: Major
                TypeMismatch @ 5:51..5:54
                  message: Несоответствие типов: ожидалось 'Цвет | Неопределено', получено 'Число'
                  severity: Major
                TypeMismatch @ 6:53..6:56
                  message: Несоответствие типов: ожидалось 'Строка | Неопределено', получено 'Число'
                  severity: Major
                TypeMismatch @ 7:38..7:50
                  message: Несоответствие типов: ожидалось 'Массив | Картинка | ФорматированнаяСтрока | … и ещё 1', получено 'Неопределено'
                  severity: Major
                TypeMismatch @ 8:63..8:75
                  message: Несоответствие типов: ожидалось 'Массив | Картинка | ФорматированнаяСтрока | … и ещё 1', получено 'Неопределено'
                  severity: Major"#]],
        );
    }

    #[test]
    fn overlapping_unions_sharing_a_member_are_silent() {
        // `УстановитьБезопасныйРежим(Булево | Строка)` against `Строка | Неопределено`:
        // neither set contains the other, they meet in `Строка`.
        let code = r#"
Процедура Тест(Условие)
    Режим = Неопределено;
    Если Условие Тогда
        Режим = "";
    КонецЕсли;
    УстановитьБезопасныйРежим(Режим);
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::TypeMismatch, expect![[""]]);
    }

    #[test]
    fn expected_number_actual_undefined_alone_is_reported() {
        let code =
            "Процедура Тест()\n    Результат = Лев(\"abc\", Неопределено);\nКонецПроцедуры\n";
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::TypeMismatch,
            expect![[r#"
                TypeMismatch @ 2:28..2:40
                  message: Несоответствие типов: ожидалось 'Число', получено 'Неопределено'
                  severity: Major"#]],
        );
    }

    #[test]
    fn undefined_instead_of_a_message_box_notification_is_silent_and_a_string_is_reported() {
        if !built_in_facts_are_served() {
            return;
        }
        let code = r#"
&НаКлиенте
Процедура Тест()
    ПоказатьПредупреждение(Неопределено, "Готово");
    ПоказатьПредупреждение(, "Готово");
    ПоказатьПредупреждение("Готово", "Готово");
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::TypeMismatch,
            expect![[r#"
                TypeMismatch @ 6:28..6:36
                  message: Несоответствие типов: ожидалось 'ОписаниеОповещения | Неопределено', получено 'Строка'
                  severity: Major"#]],
        );
    }

    #[test]
    fn undefined_instead_of_a_show_value_notification_is_silent_and_a_string_is_reported() {
        if !built_in_facts_are_served() {
            return;
        }
        let code = r#"
&НаКлиенте
Процедура Тест(Ссылка)
    ПоказатьЗначение(Неопределено, Ссылка);
    ПоказатьЗначение(, Ссылка);
    ПоказатьЗначение("Готово", Ссылка);
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::TypeMismatch,
            expect![[r#"
                TypeMismatch @ 6:22..6:30
                  message: Несоответствие типов: ожидалось 'ОписаниеОповещения | Неопределено', получено 'Строка'
                  severity: Major"#]],
        );
    }

    #[test]
    fn expected_number_actual_disjoint_union_is_reported() {
        let code = r#"
Процедура Тест(Условие)
    Позиция = Неопределено;
    Если Условие Тогда
        Позиция = "а";
    КонецЕсли;
    Результат = Лев("abc", Позиция);
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::TypeMismatch,
            expect![[r#"
                TypeMismatch @ 7:28..7:35
                  message: Несоответствие типов: ожидалось 'Число', получено 'Строка | Неопределено'
                  severity: Major"#]],
        );
    }

    #[test]
    fn a_union_nested_in_a_member_is_not_a_member_of_the_outer_set() {
        // The control's label reads `ПолеФормы:Значение -> Булево | Число`, yet the value
        // passed is the control, not a number.
        let form_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.10">
    <ChildItems>
        <InputField name="ПолеВвода" id="1">
            <DataPath>Значение</DataPath>
        </InputField>
    </ChildItems>
    <Attributes>
        <Attribute name="Значение" id="2">
            <Type>
                <v8:Type>xs:boolean</v8:Type>
                <v8:Type>xs:decimal</v8:Type>
            </Type>
        </Attribute>
    </Attributes>
</Form>"#;
        let code = "&НаКлиенте\nПроцедура Тест()\n    Р = Лев(\"abc\", Элементы.ПолеВвода);\nКонецПроцедуры\n";
        let messages: Vec<String> = crate::test_utils::check_form_with_form_xml(code, form_xml)
            .into_iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::TypeMismatch)
            .map(|diagnostic| diagnostic.message)
            .collect();
        assert_eq!(
            messages,
            ["Несоответствие типов: ожидалось 'Число', получено 'ПолеФормы:Значение -> Булево | Число'"]
        );
    }

    #[test]
    fn a_four_member_union_message_keeps_three_members() {
        // Each `Если` without `Иначе` leaves the previous value reachable, and a literal
        // assignment is a member narrowing can join. The message must name three of them
        // and count the fourth, not print the whole union.
        let code = r#"
Процедура Тест(У1, У2, У3)
    Значение = "а";
    Если У1 Тогда
        Значение = Истина;
    КонецЕсли;
    Если У2 Тогда
        Значение = Неопределено;
    КонецЕсли;
    Если У3 Тогда
        Значение = '20240101';
    КонецЕсли;
    Результат = Лев("abc", Значение);
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::TypeMismatch,
            expect![[r#"
                TypeMismatch @ 13:28..13:36
                  message: Несоответствие типов: ожидалось 'Число', получено 'Булево | ДатаВремя | Строка | … и ещё 1'
                  severity: Major"#]],
        );
    }

    #[test]
    fn a_form_control_whose_value_is_a_long_union_is_not_cut() {
        // The control is one type. Its value prints four members with the same separator a
        // union uses; splitting that label would hide the control and invent a count.
        let form_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.10">
    <ChildItems>
        <InputField name="ПолеВвода" id="1">
            <DataPath>Значение</DataPath>
        </InputField>
    </ChildItems>
    <Attributes>
        <Attribute name="Значение" id="2">
            <Type>
                <v8:Type>xs:boolean</v8:Type>
                <v8:Type>xs:decimal</v8:Type>
                <v8:Type>xs:string</v8:Type>
                <v8:Type>xs:dateTime</v8:Type>
            </Type>
        </Attribute>
    </Attributes>
</Form>"#;
        let code = "&НаКлиенте\nПроцедура Тест()\n    Р = Лев(\"abc\", Элементы.ПолеВвода);\nКонецПроцедуры\n";
        let messages: Vec<String> = crate::test_utils::check_form_with_form_xml(code, form_xml)
            .into_iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::TypeMismatch)
            .map(|diagnostic| diagnostic.message)
            .collect();
        assert_eq!(
            messages,
            ["Несоответствие типов: ожидалось 'Число', получено 'ПолеФормы:Значение -> Булево | ДатаВремя | Число | Строка'"]
        );
    }

    #[test]
    fn an_overlapping_argument_does_not_hide_a_disjoint_one_after_it() {
        let code = r#"
Процедура Тест(Условие)
    Начало = Неопределено;
    Если Условие Тогда
        Начало = 1;
    КонецЕсли;
    Результат = Сред("abc", Начало, "x");
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::TypeMismatch,
            expect![[r#"
                TypeMismatch @ 7:37..7:40
                  message: Несоответствие типов: ожидалось 'Число', получено 'Строка'
                  severity: Major"#]],
        );
    }

    #[test]
    fn shortened_doc_union_sides_stay_distinguishable() {
        // The first three members match, so shortening would print the same text on both
        // sides. The finding stays, and the full labels keep the tail that tells them apart.
        let code = r#"
// Параметры:
//   П1 - Число, Строка, Булево, ТаблицаЗначений - значение.
Процедура Принять(П1) Экспорт
КонецПроцедуры

Процедура Тест(У1, У2, У3)
    Значение = Неопределено;
    Если У1 Тогда
        Значение = Истина;
    КонецЕсли;
    Если У2 Тогда
        Значение = 1;
    КонецЕсли;
    Если У3 Тогда
        Значение = "а";
    КонецЕсли;
    Принять(Значение);
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::TypeMismatchByDocComment,
            expect![[r#"
                TypeMismatchByDocComment @ 18:13..18:21
                  message: Несоответствие типов: ожидалось 'Булево | Число | Строка | ТаблицаЗначений', получено 'Булево | Число | Строка | Неопределено' (тип параметра из описания)
                  severity: Error"#]],
        );
    }

    const BOOLEAN_SLOT_MODULE: &str = "CommonModules/Проба/Ext/Module.bsl";

    const BOOLEAN_SLOT_CONFIGURATION_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Configuration uuid="00000000-0000-0000-0000-000000000001">
        <Properties><Name>Тест</Name></Properties>
        <ChildObjects>
            <Catalog>Товары</Catalog>
            <CommonModule>Проба</CommonModule>
        </ChildObjects>
    </Configuration>
</MetaDataObject>"#;

    const BOOLEAN_SLOT_CATALOG_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Catalog uuid="00000000-0000-0000-0000-000000000002">
        <Properties>
            <Name>Товары</Name>
            <Hierarchical>true</Hierarchical>
            <CodeLength>9</CodeLength>
            <DescriptionLength>100</DescriptionLength>
        </Properties>
    </Catalog>
</MetaDataObject>"#;

    const BOOLEAN_SLOT_MODULE_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <CommonModule uuid="00000000-0000-0000-0000-000000000008">
        <Properties>
            <Name>Проба</Name>
            <Server>true</Server>
        </Properties>
    </CommonModule>
</MetaDataObject>"#;

    fn boolean_slot_mismatches(body: &str) -> (String, Vec<crate::Diagnostic>) {
        let source = format!("Процедура Тест()\n{body}КонецПроцедуры\n");
        let files = [
            ("Configuration.xml", BOOLEAN_SLOT_CONFIGURATION_XML),
            ("Catalogs/Товары.xml", BOOLEAN_SLOT_CATALOG_XML),
            ("CommonModules/Проба.xml", BOOLEAN_SLOT_MODULE_XML),
            (BOOLEAN_SLOT_MODULE, source.as_str()),
        ];
        let found = check_config_files(&files, BOOLEAN_SLOT_MODULE)
            .into_iter()
            .filter(|diag| diag.code == DiagnosticCode::TypeMismatch)
            .collect();
        (source, found)
    }

    #[test]
    fn a_number_in_a_boolean_platform_parameter_of_a_manager_method_is_silent() {
        if !built_in_facts_are_served() {
            return;
        }
        let (source, found) = boolean_slot_mismatches(
            "    Первый = Справочники.Товары.НайтиПоКоду(\"001\", 5);\n    \
             Второй = Справочники.Товары.НайтиПоКоду(\"001\", 0);\n",
        );
        expect![[""]].assert_eq(&format_diags(&source, &found));
    }

    #[test]
    fn a_number_in_a_boolean_parameter_of_a_global_function_is_silent() {
        if !built_in_facts_are_served() {
            return;
        }
        let (source, found) = boolean_slot_mismatches(
            "    Первый = СтрРазделить(\"a,b\", \",\", 5);\n    \
             Второй = СтрРазделить(\"a,b\", \",\", 0);\n",
        );
        expect![[""]].assert_eq(&format_diags(&source, &found));
    }

    #[test]
    fn a_date_and_an_array_in_a_boolean_platform_parameter_are_still_reported() {
        if !built_in_facts_are_served() {
            return;
        }
        let (source, found) = boolean_slot_mismatches(
            "    Первый = Справочники.Товары.НайтиПоКоду(\"001\", ТекущаяДата());\n    \
             Второй = Справочники.Товары.НайтиПоКоду(\"001\", Новый Массив);\n",
        );
        expect![[r#"
            TypeMismatch @ 2:52..2:65
              message: Несоответствие типов: ожидалось 'Булево', получено 'ДатаВремя'
              severity: Major
            TypeMismatch @ 3:52..3:64
              message: Несоответствие типов: ожидалось 'Булево', получено 'Массив'
              severity: Major"#]]
        .assert_eq(&format_diags(&source, &found));
    }

    const REFERENCE_SLOT_CONFIGURATION_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Configuration uuid="00000000-0000-0000-0000-000000000001">
        <Properties><Name>Тест</Name></Properties>
        <ChildObjects>
            <Catalog>Товары</Catalog>
            <Catalog>Контрагенты</Catalog>
            <CommonModule>Проба</CommonModule>
        </ChildObjects>
    </Configuration>
</MetaDataObject>"#;

    const REFERENCE_SLOT_PARTNERS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Catalog uuid="00000000-0000-0000-0000-000000000003">
        <Properties>
            <Name>Контрагенты</Name>
            <CodeLength>9</CodeLength>
            <DescriptionLength>100</DescriptionLength>
        </Properties>
    </Catalog>
</MetaDataObject>"#;

    // The 3rd parameter of `НайтиПоКоду` is `Родитель`, declared as the bare kind
    // name `СправочникСсылка`.
    fn reference_slot_mismatches(argument: &str) -> (String, Vec<crate::Diagnostic>) {
        reference_call_mismatches(&format!("\"001\", Истина, {argument}"))
    }

    fn reference_call_mismatches(arguments: &str) -> (String, Vec<crate::Diagnostic>) {
        let source = format!(
            "Процедура Тест()
    Значение = Справочники.Товары.НайтиПоКоду({arguments});
КонецПроцедуры
"
        );
        let files = [
            ("Configuration.xml", REFERENCE_SLOT_CONFIGURATION_XML),
            ("Catalogs/Товары.xml", BOOLEAN_SLOT_CATALOG_XML),
            ("Catalogs/Контрагенты.xml", REFERENCE_SLOT_PARTNERS_XML),
            ("CommonModules/Проба.xml", BOOLEAN_SLOT_MODULE_XML),
            (BOOLEAN_SLOT_MODULE, source.as_str()),
        ];
        let found = check_config_files(&files, BOOLEAN_SLOT_MODULE)
            .into_iter()
            .filter(|diag| diag.code == DiagnosticCode::TypeMismatch)
            .collect();
        (source, found)
    }

    #[test]
    fn a_reference_of_the_receivers_own_catalog_in_a_manager_reference_slot_is_silent() {
        if !built_in_facts_are_served() {
            return;
        }
        let (source, found) = reference_slot_mismatches("Справочники.Товары.ПустаяСсылка()");
        expect![[""]].assert_eq(&format_diags(&source, &found));
    }

    #[test]
    fn undefined_in_a_manager_reference_slot_is_silent() {
        if !built_in_facts_are_served() {
            return;
        }
        let (source, found) = reference_slot_mismatches("Неопределено");
        expect![[""]].assert_eq(&format_diags(&source, &found));
    }

    #[test]
    fn a_number_in_a_manager_reference_slot_is_reported() {
        if !built_in_facts_are_served() {
            return;
        }
        let (source, found) = reference_slot_mismatches("5");
        expect![[r#"
            TypeMismatch @ 2:62..2:63
              message: Несоответствие типов: ожидалось 'СправочникСсылка.Товары | Неопределено', получено 'Число'
              severity: Major"#]].assert_eq(&format_diags(&source, &found));
    }

    #[test]
    fn a_reference_of_another_catalog_in_a_manager_reference_slot_is_reported() {
        if !built_in_facts_are_served() {
            return;
        }
        let (source, found) = reference_slot_mismatches("Справочники.Контрагенты.ПустаяСсылка()");
        expect![[r#"
            TypeMismatch @ 2:62..2:100
              message: Несоответствие типов: ожидалось 'СправочникСсылка.Товары | Неопределено', получено 'СправочникСсылка.Контрагенты'
              severity: Major"#]].assert_eq(&format_diags(&source, &found));
    }

    // Regression: the owner is a reference to a DIFFERENT catalog (one of the
    // catalog's `Владельцы`), so it must not be narrowed to the receiver's own
    // reference. Measured: 239 correct calls in the corpus.
    #[test]
    fn a_reference_of_another_catalog_in_the_owner_slot_is_not_reported() {
        if !built_in_facts_are_served() {
            return;
        }
        let (source, found) =
            reference_call_mismatches("\"001\", , , Справочники.Контрагенты.ПустаяСсылка()");
        expect![[""]].assert_eq(&format_diags(&source, &found));
    }

    // The owner slot is not narrowed to the receiver, yet it still takes only a catalog
    // reference: a number there is reported. Which catalog is checked against
    // `Владельцы` is a separate question.
    #[test]
    fn a_number_in_the_owner_slot_is_reported() {
        if !built_in_facts_are_served() {
            return;
        }
        let (source, found) = reference_call_mismatches("\"001\", , , 5");
        expect![[r#"
            TypeMismatch @ 2:58..2:59
              message: Несоответствие типов: ожидалось 'СправочникСсылка', получено 'Число'
              severity: Major"#]]
        .assert_eq(&format_diags(&source, &found));
    }

    #[test]
    fn a_manager_without_a_concrete_object_keeps_its_reference_slot_permissive() {
        if !built_in_facts_are_served() {
            return;
        }
        let source = "Процедура Тест(ИмяСправочника)
                 Значение = Справочники[ИмяСправочника].НайтиПоКоду(\"001\", Истина, 5);
             КонецПроцедуры
";
        let files = [
            ("Configuration.xml", REFERENCE_SLOT_CONFIGURATION_XML),
            ("Catalogs/Товары.xml", BOOLEAN_SLOT_CATALOG_XML),
            ("Catalogs/Контрагенты.xml", REFERENCE_SLOT_PARTNERS_XML),
            ("CommonModules/Проба.xml", BOOLEAN_SLOT_MODULE_XML),
            (BOOLEAN_SLOT_MODULE, source),
        ];
        let found: Vec<_> = check_config_files(&files, BOOLEAN_SLOT_MODULE)
            .into_iter()
            .filter(|diag| diag.code == DiagnosticCode::TypeMismatch)
            .collect();
        expect![[""]].assert_eq(&format_diags(source, &found));
    }

    #[test]
    fn a_number_in_a_boolean_documented_parameter_is_silent_and_a_date_is_still_reported() {
        // The language itself turns a number into a Boolean where one is expected (a
        // condition, a logical operator, a Boolean attribute), so a configuration
        // procedure documented as taking Булево accepts it as a platform method does.
        let code = r#"
// Параметры:
//   Флаг - Булево - флаг.
//   Признак - Булево, Неопределено - признак.
Процедура Принять(Флаг, Признак = Неопределено) Экспорт
КонецПроцедуры

Процедура Тест()
    Принять(5);
    Принять(0, 1);
    Принять(ТекущаяДата());
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::TypeMismatchByDocComment,
            expect![[r#"
                TypeMismatchByDocComment @ 11:13..11:26
                  message: Несоответствие типов: ожидалось 'Булево', получено 'ДатаВремя' (тип параметра из описания)
                  severity: Error"#]],
        );
    }

    #[test]
    fn a_documented_slot_reports_its_first_incompatible_argument_as_before() {
        let code = r#"
// Параметры:
//   Первый - Число - значение.
//   Второй - Число - значение.
Процедура Принять(Первый, Второй) Экспорт
КонецПроцедуры

Процедура Тест(Условие)
    Начало = Неопределено;
    Если Условие Тогда
        Начало = 1;
    КонецЕсли;
    Принять(Начало, "x");
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::TypeMismatchByDocComment,
            expect![[r#"
                TypeMismatchByDocComment @ 13:13..13:19
                  message: Несоответствие типов: ожидалось 'Число', получено 'Число | Неопределено' (тип параметра из описания)
                  severity: Error"#]],
        );
    }

    /// A message sentence that exists only in Russian must name its types in Russian: the
    /// editor's locale (the client's UI language) reaches the type label, so an English
    /// client got `ожидалось 'Number'` while the SARIF run of the same project, on the
    /// default locale, printed `'Число'` for the very same finding.
    fn messages_under_english_locale(source: &str, code: DiagnosticCode) -> Vec<String> {
        let mut config = crate::DiagnosticsConfig::all_enabled();
        config.locale = base_db::Locale::En;
        crate::test_utils::check_diagnostics_for_with_config(source, config, code)
            .into_iter()
            .map(|diagnostic| diagnostic.message)
            .collect()
    }

    #[test]
    fn type_mismatch_names_types_in_russian_under_english_locale() {
        let code = "Процедура Тест()
    Результат = Лев(\"abc\", \"x\");
КонецПроцедуры
";
        assert_eq!(
            messages_under_english_locale(code, DiagnosticCode::TypeMismatch),
            ["Несоответствие типов: ожидалось 'Число', получено 'Строка'"]
        );
    }

    #[test]
    fn a_long_union_is_shortened_in_russian_under_english_locale() {
        let code = r#"
Процедура Тест(У1, У2, У3)
    Значение = "а";
    Если У1 Тогда
        Значение = Истина;
    КонецЕсли;
    Если У2 Тогда
        Значение = Неопределено;
    КонецЕсли;
    Если У3 Тогда
        Значение = '20240101';
    КонецЕсли;
    Результат = Лев("abc", Значение);
КонецПроцедуры
"#;
        assert_eq!(
            messages_under_english_locale(code, DiagnosticCode::TypeMismatch),
            [
                "Несоответствие типов: ожидалось 'Число', получено 'Булево | ДатаВремя | Строка | … и ещё 1'"
            ]
        );
    }

    #[test]
    fn possibly_undefined_value_names_types_in_russian_under_english_locale() {
        let code = r#"
Процедура Тест(Условие)
    Позиция = Неопределено;
    Если Условие Тогда
        Позиция = 5;
    КонецЕсли;
    Результат = Лев("abc", Позиция);
КонецПроцедуры
"#;
        assert_eq!(
            messages_under_english_locale(code, DiagnosticCode::PossiblyUndefinedValue),
            ["Значение может быть 'Неопределено': ожидалось 'Число', получено 'Число | Неопределено'"]
        );
    }

    #[test]
    fn type_mismatch_by_doc_comment_names_types_in_russian_under_english_locale() {
        let code = r#"
// Параметры:
//   Флаг - Булево - флаг.
Процедура Принять(Флаг) Экспорт
КонецПроцедуры

Процедура Тест()
    Принять(ТекущаяДата());
КонецПроцедуры
"#;
        assert_eq!(
            messages_under_english_locale(code, DiagnosticCode::TypeMismatchByDocComment),
            ["Несоответствие типов: ожидалось 'Булево', получено 'ДатаВремя' (тип параметра из описания)"]
        );
    }

    #[test]
    fn unresolved_field_names_the_receiver_type_in_russian_under_english_locale() {
        let code = "Процедура Тест()
    К = Новый Структура(\"Есть\", 5);
    Х = К.Белый;
КонецПроцедуры
";
        assert_eq!(
            messages_under_english_locale(code, DiagnosticCode::UnresolvedField),
            ["Поле 'Белый' не найдено у типа 'Структура(Есть)'"]
        );
    }

    /// Control: the Russian default is untouched, and a type without a Russian counterpart
    /// in the corpus keeps printing as written in both locales (`bsl-types` display tests
    /// pin the latter: `uncorpused_platform_object_is_shown_as_written`).
    #[test]
    fn russian_locale_output_is_unchanged() {
        let code = "Процедура Тест()
    Результат = Лев(\"abc\", \"x\");
КонецПроцедуры
";
        let messages: Vec<String> = crate::test_utils::check_diagnostics_for_with_config(
            code,
            crate::DiagnosticsConfig::all_enabled(),
            DiagnosticCode::TypeMismatch,
        )
        .into_iter()
        .map(|diagnostic| diagnostic.message)
        .collect();
        assert_eq!(messages, ["Несоответствие типов: ожидалось 'Число', получено 'Строка'"]);
    }

    #[test]
    fn awaiting_an_async_platform_call_unwraps_the_promise_type() {
        let awaited = r#"&НаКлиенте
Асинх Процедура Тест()
    Текст = ПолучитьСтрокуИзДвоичныхДанных(Ждать СоздатьДвоичныеДанныеИзФайлаАсинх("a.txt"));
    ОбещаниеДанных = СоздатьДвоичныеДанныеИзФайлаАсинх("b.txt");
    Данные = Ждать ОбещаниеДанных;
    ДругойТекст = ПолучитьСтрокуИзДвоичныхДанных(Данные);
КонецПроцедуры
"#;
        let diags = crate::test_utils::check_diagnostics_for_with_config(
            awaited,
            crate::DiagnosticsConfig::all_enabled(),
            DiagnosticCode::TypeMismatch,
        );
        assert!(diags.is_empty(), "awaited promise must not trigger TypeMismatch: {diags:?}");

        let unawaited = r#"&НаКлиенте
Асинх Процедура Тест()
    Текст = ПолучитьСтрокуИзДвоичныхДанных(СоздатьДвоичныеДанныеИзФайлаАсинх("a.txt"));
КонецПроцедуры
"#;
        let unawaited_diags = crate::test_utils::check_diagnostics_for_with_config(
            unawaited,
            crate::DiagnosticsConfig::all_enabled(),
            DiagnosticCode::TypeMismatch,
        );
        assert_eq!(
            unawaited_diags.len(),
            1,
            "passing an unawaited Обещание where ДвоичныеДанные is required must report TypeMismatch: {unawaited_diags:?}"
        );

        let narrowed_awaited = r#"&НаКлиенте
Асинх Процедура Тест(Читать)
    Если Не Читать Тогда
        П = Неопределено;
    Иначе
        П = СоздатьДвоичныеДанныеИзФайлаАсинх("a.txt");
    КонецЕсли;
    Если П <> Неопределено Тогда
        Данные = Ждать П;
        Текст1 = ПолучитьСтрокуИзДвоичныхДанных(Данные);
        Текст2 = ПолучитьСтрокуИзДвоичныхДанных(Ждать П);
    КонецЕсли;
    Если ТипЗнч(П) = Тип("Обещание") И ПолучитьСтрокуИзДвоичныхДанных(Ждать П) <> "" Тогда
    КонецЕсли;
КонецПроцедуры
"#;
        let narrowed_diags = crate::test_utils::check_diagnostics_for_with_config(
            narrowed_awaited,
            crate::DiagnosticsConfig::all_enabled(),
            DiagnosticCode::TypeMismatch,
        );
        assert!(
            narrowed_diags.is_empty(),
            "narrowing must not restore Обещание after Ждать: {narrowed_diags:?}"
        );

        let branch_merged = r#"&НаКлиенте
Асинх Процедура Тест(ИзКеша)
    П = СоздатьДвоичныеДанныеИзФайлаАсинх("a.txt");
    Если ИзКеша Тогда
        П = "кэш";
    КонецЕсли;
    Если ТипЗнч(П) = Тип("Обещание") Тогда
        Текст1 = ПолучитьСтрокуИзДвоичныхДанных(Ждать П);
        Данные = Ждать П;
        Текст2 = ПолучитьСтрокуИзДвоичныхДанных(Данные);
    КонецЕсли;
КонецПроцедуры
"#;
        let branch_diags = crate::test_utils::check_diagnostics_for_with_config(
            branch_merged,
            crate::DiagnosticsConfig::all_enabled(),
            DiagnosticCode::TypeMismatch,
        );
        assert!(
            branch_diags.is_empty(),
            "awaited promise in narrowed branch must not fall back to excluded-branch type: {branch_diags:?}"
        );

        let negative_promise_guard = r#"&НаКлиенте
Асинх Процедура Тест(ИзФайла)
    П = ПолучитьДвоичныеДанныеИзСтроки("кэш");
    Если ИзФайла Тогда
        П = СоздатьДвоичныеДанныеИзФайлаАсинх("a.txt");
    КонецЕсли;
    Если ТипЗнч(П) <> Тип("Обещание") Тогда
        Текст = ПолучитьСтрокуИзДвоичныхДанных(П);
    КонецЕсли;
КонецПроцедуры
"#;
        for guard_code in [
            negative_promise_guard.to_owned(),
            negative_promise_guard.replace("Обещание", "Promise"),
        ] {
            let neg_diags = crate::test_utils::check_diagnostics_for_with_config(
                &guard_code,
                crate::DiagnosticsConfig::all_enabled(),
                DiagnosticCode::TypeMismatch,
            );
            assert!(
                neg_diags.is_empty(),
                "excluding Тип(\"Обещание\"/\"Promise\") must narrow union back to ДвоичныеДанные: {neg_diags:?}"
            );
        }

        let awaited_receiver = r#"&НаКлиенте
Асинх Процедура Тест()
    П = СоздатьДвоичныеДанныеИзФайлаАсинх("k");
    Если ТипЗнч(П) = Тип("Обещание") Тогда
        Значение = (Ждать П).Размер();
    КонецЕсли;
КонецПроцедуры
"#;
        let receiver_kind = |code: &str| {
            use hir::IdConversion as _;
            let (db, file_id) = crate::test_utils::create_test_db(code);
            let bodies = hir::DefDatabase::module_bodies(&db, hir::ModuleId::new(file_id));
            let (local_id, body, _) = bodies.method_bodies().next().unwrap();
            let routed = hir::infer_owner(&db, file_id, hir::DefWithBodyId::Method(local_id));
            let base = body
                .exprs_iter()
                .find_map(|(_, expr)| match expr {
                    hir::Expr::Field { base, field } if field.as_str() == "Размер" => {
                        Some(hir::ExprId::from_idx(*base))
                    }
                    _ => None,
                })
                .expect("call receiver for `.Размер()`");
            let ty = routed.type_id_of_expr(base).unwrap();
            match hir::TypeKernelDb::lookup_type(&db, ty) {
                hir::TypeKind::Unknown => None,
                hir::TypeKind::PlatformObject(f) => Some(f.name.to_string()),
                other => Some(format!("{other:?}")),
            }
        };
        assert_eq!(
            receiver_kind(awaited_receiver),
            None,
            "awaited receiver under ТипЗнч(П) = Тип(\"Обещание\") must infer as Unknown"
        );
        assert_eq!(
            receiver_kind(&awaited_receiver.replace("(Ждать П)", "П")).as_deref(),
            Some("Обещание"),
            "unawaited receiver under ТипЗнч(П) = Тип(\"Обещание\") must stay Обещание"
        );

        let awaited_guard = r#"&НаКлиенте
Асинх Процедура Тест()
    П = СоздатьДвоичныеДанныеИзФайлаАсинх("k");
    Если ТипЗнч(Ждать П) = Тип("ДвоичныеДанные") Тогда
        Текст = ПолучитьСтрокуИзДвоичныхДанных(П);
    КонецЕсли;
КонецПроцедуры
"#;
        let awaited_guard_diags = crate::test_utils::check_diagnostics_for_with_config(
            awaited_guard,
            crate::DiagnosticsConfig::all_enabled(),
            DiagnosticCode::TypeMismatch,
        );
        assert_eq!(
            awaited_guard_diags.len(),
            1,
            "ТипЗнч(Ждать П) = Тип(\"ДвоичныеДанные\") must not narrow П to ДвоичныеДанные: {awaited_guard_diags:?}"
        );

        let awaited_first_then_raw = r#"&НаКлиенте
Асинх Процедура Тест()
    П = СоздатьДвоичныеДанныеИзФайлаАсинх("a.txt");
    Данные = Ждать П;
    Текст = ПолучитьСтрокуИзДвоичныхДанных(П);
КонецПроцедуры
"#;
        let first_await_diags = crate::test_utils::check_diagnostics_for_with_config(
            awaited_first_then_raw,
            crate::DiagnosticsConfig::all_enabled(),
            DiagnosticCode::TypeMismatch,
        );
        assert_eq!(
            first_await_diags.len(),
            1,
            "reading Ждать П first must not erase Обещание for a later unawaited use of П: {first_await_diags:?}"
        );

        let union_promise_return = r#"&НаКлиенте
Асинх Процедура Тест()
    #Если МобильныйКлиент Тогда
    Неожиданное = ПолучитьСтрокуИзДвоичныхДанных(БезопасноеХранилище.ПолучитьДанныеАсинх("k"));
    Ожидаемое = ПолучитьСтрокуИзДвоичныхДанных(Ждать БезопасноеХранилище.ПолучитьДанныеАсинх("k"));
    #КонецЕсли
КонецПроцедуры
"#;
        let union_diags = crate::test_utils::check_diagnostics_for_with_config(
            union_promise_return,
            crate::DiagnosticsConfig::all_enabled(),
            DiagnosticCode::TypeMismatch,
        );
        assert_eq!(
            union_diags.len(),
            1,
            "unawaited union `Обещание, Неопределено` must report TypeMismatch while awaited call stays silent: {union_diags:?}"
        );
    }
}
