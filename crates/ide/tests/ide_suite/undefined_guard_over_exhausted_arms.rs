//! A value read from a `Соответствие` whose extract carries no return type is typed as the lone
//! `Неопределено`. Inside a branch that proves it is not `Неопределено` there is nothing left to
//! narrow to, and the argument check must not report the stale lone type; outside the branch the
//! value is still `Неопределено` and the report stays.

use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use ide_diagnostics::{DiagnosticCode, DiagnosticsConfig};
use vfs::{FileId, FileSet, VfsPath};

fn setup(code: &str) -> (RootDatabaseImpl, FileId) {
    let mut db = RootDatabaseImpl::new();
    let file_id = FileId(0);
    let mut file_set = FileSet::default();
    file_set.insert(file_id, VfsPath::new("/test.bsl"));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(file_id, SourceRootId(0));
    db.set_file_text(file_id, code);
    (db, file_id)
}

/// `(line, message)` of every `TypeMismatch`, lines 0-based.
fn type_mismatch_findings(code: &str) -> Vec<(usize, String)> {
    let (db, file_id) = setup(code);
    let mut found: Vec<(usize, String)> =
        ide_diagnostics::file_diagnostics(&db, file_id, &DiagnosticsConfig::all_enabled())
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::TypeMismatch)
            .map(|d| (code[..usize::from(d.range.start())].matches('\n').count(), d.message))
            .collect();
    found.sort();
    found
}

fn assert_silent(code: &str) {
    assert_eq!(type_mismatch_findings(code), Vec::<(usize, String)>::new());
}

fn assert_reported(code: &str) {
    let findings = type_mismatch_findings(code);
    assert!(!findings.is_empty(), "expected a TypeMismatch, found none");
}

#[test]
fn the_then_branch_of_a_not_undefined_check_is_silent() {
    assert_silent(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса <> Неопределено Тогда
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_call_after_an_is_undefined_branch_is_still_reported() {
    assert_reported(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса = Неопределено Тогда
        Пропуск = Истина;
    КонецЕсли;
    Результат = СтрСоединить(Адреса, \"; \");
КонецПроцедуры
",
    );
}

#[test]
fn the_else_branch_of_an_is_undefined_check_is_silent() {
    assert_silent(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса = Неопределено Тогда
        Пропуск = Истина;
    Иначе
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn the_type_name_spelling_of_the_check_is_silent() {
    assert_silent(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если ТипЗнч(Адреса) <> Тип(\"Неопределено\") Тогда
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_call_after_a_nested_check_inside_an_outer_branch_is_still_reported() {
    assert_reported(
        "\
Процедура Тест(Условие)
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Условие Тогда
        Если Адреса <> Неопределено Тогда
            Пропуск = Истина;
        КонецЕсли;
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn the_body_of_a_not_undefined_loop_is_silent() {
    assert_silent(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Пока Адреса <> Неопределено Цикл
        Результат = СтрСоединить(Адреса, \"; \");
        Прервать;
    КонецЦикла;
КонецПроцедуры
",
    );
}

#[test]
fn a_write_inside_the_guarded_branch_keeps_the_report() {
    // The dataflow answers for the read, so the lexical guard must not override it.
    assert_reported(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса <> Неопределено Тогда
        Адреса = Неопределено;
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn control_without_any_check_is_reported() {
    assert_reported(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Результат = СтрСоединить(Адреса, \"; \");
КонецПроцедуры
",
    );
}

#[test]
fn control_a_guard_over_a_different_variable_is_reported() {
    assert_reported(
        "\
Процедура Тест(Другая)
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Другая <> Неопределено Тогда
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_union_keeps_its_present_behaviour_inside_the_check() {
    // `Число | Неопределено` is narrowed by the dataflow already; the lexical repair stays out.
    assert_reported(
        "\
Процедура Тест(Условие)
    Адреса = Неопределено;
    Если Условие Тогда
        Адреса = 1;
    КонецЕсли;
    Если Адреса <> Неопределено Тогда
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_reread_before_the_call_inside_the_branch_keeps_the_report() {
    // The check proved the first value; the second read is untested.
    assert_reported(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса <> Неопределено Тогда
        Адреса = Хранилище.Получить(\"другой\");
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_reread_after_the_call_inside_the_branch_is_silent_without_loop() {
    // In straight-line CFG code the write executes after the call and never reaches it.
    assert_silent(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса <> Неопределено Тогда
        Результат = СтрСоединить(Адреса, \"; \");
        Адреса = Хранилище.Получить(\"другой\");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_reread_after_the_call_inside_a_loop_keeps_the_report() {
    // Inside a loop the later write flows back to the call on the back-edge.
    assert_reported(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса <> Неопределено Тогда
        Для Н = 1 По 2 Цикл
            Результат = СтрСоединить(Адреса, \"; \");
            Адреса = Хранилище.Получить(\"другой\");
        КонецЦикла;
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn early_return_on_is_undefined_silences_following_call() {
    assert_silent(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса = Неопределено Тогда
        Возврат;
    КонецЕсли;
    Результат = СтрСоединить(Адреса, \"; \");
КонецПроцедуры
",
    );
}

#[test]
fn repeated_reads_of_the_guarded_variable_are_silent() {
    assert_silent(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса <> Неопределено Тогда
        Р1 = СтрСоединить(Адреса, \"; \");
        Р2 = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn variadic_tail_by_val_call_preserves_guard_for_following_read() {
    assert_silent(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса <> Неопределено Тогда
        Текст = СтрШаблон(\"%1 %2\", 1, Адреса);
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_read_repeated_in_an_inner_loop_without_rebinding_is_silent() {
    assert_silent(
        "\
Процедура Тест(Ключ)
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, Новый Массив);
    Адреса = Данные.Получить(Ключ);
    Если Адреса <> Неопределено Тогда
        Для Н = 1 По 2 Цикл
            Р = СтрСоединить(Адреса, \";\");
        КонецЦикла;
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_write_after_the_read_in_a_while_body_is_retested_at_the_header() {
    assert_silent(
        "\
Процедура Тест(Ключ)
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, Новый Массив);
    Адреса = Данные.Получить(Ключ);
    Пока Адреса <> Неопределено Цикл
        Р = СтрСоединить(Адреса, \";\");
        Адреса = Данные.Получить(\"следующий\");
    КонецЦикла;
КонецПроцедуры
",
    );
}

#[test]
fn a_sibling_root_rebind_in_the_same_statement_without_loop_keeps_the_report() {
    assert_reported(
        "\
Функция Сбросить(П)
    П = Неопределено;
    Возврат 0;
КонецФункции

Процедура Тест()
    Таб = Новый Массив(1);
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса <> Неопределено Тогда
        Таб[Сбросить(Адреса)] = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );

    // Control without a sibling rebind stays silent.
    assert_silent(
        "\
Процедура Тест()
    Таб = Новый Массив(1);
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса <> Неопределено Тогда
        Таб[0] = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn an_execute_inside_the_guarded_branch_keeps_the_report() {
    assert_reported(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса <> Неопределено Тогда
        Выполнить(\"Адреса = 1\");
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_proven_undefined_literal_keeps_the_report() {
    assert_reported(
        "\
Процедура Тест()
    Адреса = Неопределено;
    Если Адреса <> Неопределено Тогда
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );

    assert_reported(
        "\
Процедура Тест()
    Адреса = Неопределено;
    Если Адреса = Неопределено Тогда
        Адреса = 1;
    КонецЕсли;
    Если Адреса <> Неопределено Тогда
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_known_flow_arm_other_than_undefined_is_not_taken_for_exhaustion() {
    assert_reported(
        "\
Процедура Тест(Флаг)
    Адреса = Новый Структура;
    Если Флаг Тогда
        Адреса = Неопределено;
        Возврат;
    КонецЕсли;
    Если Адреса <> Неопределено Тогда
        Р = СтрСоединить(Адреса, \";\");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn an_elsif_condition_that_rebinds_the_guarded_variable_keeps_the_report() {
    assert_reported(
        "\
Функция Проверить(Адреса)
    Адреса = Неопределено;
    Возврат Истина;
КонецФункции

Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса = Неопределено Тогда
        Пропуск = Истина;
    ИначеЕсли Проверить(Адреса) Тогда
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_property_output_in_an_elsif_condition_keeps_the_report() {
    assert_reported(
        "\
Процедура Тест()
    Источник = Новый Структура(\"К\", Неопределено);
    Адреса = Новый Массив;
    Если Адреса = Неопределено Тогда
        Возврат;
    ИначеЕсли Источник.Свойство(\"К\", Адреса) Тогда
        Р = СтрСоединить(Адреса, \";\");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_rebind_in_a_sibling_if_condition_is_seen_from_an_elsif_condition() {
    assert_reported(
        "\
Функция Проверить(Адреса)
    Адреса = Неопределено;
    Возврат Истина;
КонецФункции

Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса <> Неопределено Тогда
        Если Проверить(Адреса) Тогда
            Пропуск = Истина;
        ИначеЕсли СтрСоединить(Адреса, \"; \") = \"\" Тогда
            Пропуск = Истина;
        КонецЕсли;
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_rebind_later_in_the_same_statement_reaches_the_next_loop_iteration() {
    assert_reported(
        "\
Функция Сбросить(П)
    П = Неопределено;
    Возврат Истина;
КонецФункции

Процедура Тест(Ключ)
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, Новый Массив);
    Адреса = Данные.Получить(Ключ);
    Если Адреса <> Неопределено Тогда
        Для Н = 1 По 2 Цикл
            Р = (СтрСоединить(Адреса, \";\") = \"\") И Сбросить(Адреса);
        КонецЦикла;
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn an_assignment_to_the_read_variable_in_the_same_loop_statement_keeps_the_report() {
    assert_reported(
        "\
Функция Следующее(Знач Копия)
    Возврат Неопределено;
КонецФункции

Процедура Тест(Ключ)
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, Новый Массив);
    Адреса = Данные.Получить(Ключ);
    Если Адреса <> Неопределено Тогда
        Для Н = 1 По 2 Цикл
            Адреса = Следующее(Новый ФиксированныйМассив(Адреса));
        КонецЦикла;
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_nested_while_body_write_keeps_the_report_for_its_condition_read() {
    assert_reported(
        "\
Процедура Тест(Ключ)
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(Ключ);
    Пока Адреса <> Неопределено Цикл
        Пока СтрСоединить(Адреса, \";\") <> \"\" Цикл
            Адреса = Неопределено;
        КонецЦикла;
    КонецЦикла;
КонецПроцедуры
",
    );
}

#[test]
fn a_nested_foreach_binding_under_a_while_guard_keeps_the_report() {
    assert_reported(
        "\
// Возвращаемое значение:
//   Массив из Неопределено - пустые элементы
Функция ПустыеЭлементы() Экспорт
    Возврат Новый Массив(1);
КонецФункции

Процедура Тест()
    Х = Новый Массив;
    Пока Х <> Неопределено Цикл
        Для Каждого Х Из ПустыеЭлементы() Цикл
            Копия = Новый ФиксированныйМассив(Х);
        КонецЦикла;
        Прервать;
    КонецЦикла;
КонецПроцедуры
",
    );
}

#[test]
fn a_preproc_divergent_val_overload_still_counts_as_possible_rebind() {
    assert_reported(
        "\
#Если Сервер Тогда
Функция Сбросить(Знач П)
    Возврат Истина;
КонецФункции
#Иначе
Функция Сбросить(П)
    П = Неопределено;
    Возврат Истина;
КонецФункции
#КонецЕсли

Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса <> Неопределено Тогда
        Флаг = Сбросить(Адреса);
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_one_sided_preproc_else_branch_with_reread_keeps_the_report() {
    assert_reported(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса <> Неопределено Тогда
#Если Сервер Тогда
        Пропуск = Истина;
#Иначе
        Адреса = Хранилище.Получить(\"другой\");
        Результат = СтрСоединить(Адреса, \"; \");
#КонецЕсли
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_loop_carrying_two_values_converges_without_false_mismatch() {
    assert_silent(
        "\
Процедура Тест(Флаг)
    Х = Неопределено;
    У = 1;
    Список = Новый Массив;
    Для Счетчик = 1 По 3 Цикл
        Если Флаг Тогда
            Х = У;
        Иначе
            У = Х;
        КонецЕсли;
        Если У <> Неопределено Тогда
            Список.Удалить(У);
        КонецЕсли;
    КонецЦикла;
КонецПроцедуры
",
    );
}

#[test]
fn value_filled_guard_over_lone_undefined_is_silent() {
    assert_silent(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если ЗначениеЗаполнено(Адреса) Тогда
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );

    assert_reported(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если ЗначениеЗаполнено(Адреса) Тогда
        Пропуск = Истина;
    Иначе
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_write_through_another_by_ref_parameter_keeps_the_report() {
    assert_reported(
        "\
Процедура Проверить(А, Б, Знач Ключ)
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, Новый Массив);
    А = Данные.Получить(Ключ);
    Если А <> Неопределено Тогда
        Б = Неопределено;
        Р = СтрСоединить(А, \";\");
    КонецЕсли;
КонецПроцедуры

Процедура Запуск() Экспорт
    Х = Неопределено;
    Проверить(Х, Х, \"ключ\");
КонецПроцедуры
",
    );
}

#[test]
fn a_write_through_a_by_val_parameter_stays_silent() {
    assert_silent(
        "\
Процедура Проверить(А, Знач Б, Знач Ключ)
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, Новый Массив);
    А = Данные.Получить(Ключ);
    Если А <> Неопределено Тогда
        Б = Неопределено;
        Р = СтрСоединить(А, \";\");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_sibling_root_rebind_through_another_by_ref_parameter_keeps_the_report() {
    assert_reported(
        "\
Функция Сбросить(П)
    П = Неопределено;
    Возврат 0;
КонецФункции

Процедура Проверить(А, Б, Знач Ключ)
    Таб = Новый Массив(1);
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, Новый Массив);
    А = Данные.Получить(Ключ);
    Если А <> Неопределено Тогда
        Таб[Сбросить(Б)] = СтрСоединить(А, \";\");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn swap_loop_with_variadic_by_val_call_converges() {
    use hir::{DefDatabase, DefWithBodyId, HirDatabase, ModuleId};

    let code = "\
Процедура Тест(Ключ)
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, Новый Массив);
    Адреса = Данные.Получить(Ключ);
    Если ТипЗнч(Адреса) = Тип(\"Массив\") Тогда
        Р = СтрСоединить(Адреса, \";\");
    КонецЕсли;
    Х = Данные.Получить(Ключ);
    У = 1;
    Для Счетчик = 1 По 3 Цикл
        Текст = СтрШаблон(\"%1 %2\", 1, Х);
        Если Х = Неопределено Тогда Прервать; КонецЕсли;
        Если ТипЗнч(У) = Тип(\"Число\") Тогда Прервать; КонецЕсли;
        Врем = Х;
        Х = У;
        У = Врем;
    КонецЦикла;
КонецПроцедуры
";
    let (db, file) = setup(code);
    let bodies = db.module_bodies(ModuleId::new(file));
    let (key, _) = bodies.iter_bodies().next().expect("method body");
    assert!(db.narrow(file, DefWithBodyId::Method(key)).is_some());
    assert_eq!(type_mismatch_findings(code), Vec::<(usize, String)>::new());
}

#[test]
fn loop_with_exhausted_first_iter_guard_does_not_report_possibly_undefined_value() {
    let code = "\
Процедура Тест()
    Позиция = Неопределено;
    Для Счетчик = 1 По 3 Цикл
        Если Позиция <> Неопределено Тогда
            Результат = Лев(\"abc\", Позиция);
        КонецЕсли;
        Позиция = 1;
    КонецЦикла;
КонецПроцедуры
";
    let (db, file) = setup(code);
    let diags = ide_diagnostics::file_diagnostics(&db, file, &DiagnosticsConfig::all_enabled());
    assert!(
        !diags.iter().any(|d| d.code == DiagnosticCode::PossiblyUndefinedValue),
        "guarded loop branch must not keep first-iteration Неопределено: {diags:?}"
    );
    assert!(
        !diags.iter().any(|d| d.code == DiagnosticCode::TypeMismatch),
        "guarded loop branch must not report TypeMismatch: {diags:?}"
    );
}

#[test]
fn a_call_mutating_an_unmentioned_module_var_aliased_by_ref_param_keeps_the_report() {
    assert_reported(
        "\
Перем Буфер;

Процедура Сбросить()
    Буфер = Неопределено;
КонецПроцедуры

Процедура Проверить(Позиция, Знач Ключ)
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, 1);
    Позиция = Данные.Получить(Ключ);
    Если ЗначениеЗаполнено(Позиция) Тогда
        Сбросить();
        Результат = Лев(\"abc\", Позиция);
    КонецЕсли;
КонецПроцедуры

Процедура Запуск() Экспорт
    Проверить(Буфер, \"ключ\");
КонецПроцедуры
",
    );

    // Same aliasing mutation occurring in a sibling expression root of the reading statement.
    assert_reported(
        "\
Перем Буфер;

Функция Сбросить()
    Буфер = Неопределено;
    Возврат 0;
КонецФункции

Процедура Проверить(Позиция, Знач Ключ)
    Таб = Новый Массив(1);
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, 1);
    Позиция = Данные.Получить(Ключ);
    Если ЗначениеЗаполнено(Позиция) Тогда
        Таб[Сбросить()] = Лев(\"abc\", Позиция);
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn nested_loop_inside_guarded_branch_does_not_keep_first_iteration_undefined() {
    let code = "\
Процедура Тест()
    Позиция = Неопределено;
    Для Счетчик = 1 По 3 Цикл
        Если Позиция <> Неопределено Тогда
            Для Шаг = 1 По 2 Цикл
                Результат = Лев(\"abc\", Позиция);
                Позиция = 2;
            КонецЦикла;
        КонецЕсли;
        Позиция = 1;
    КонецЦикла;
КонецПроцедуры
";
    let (db, file) = setup(code);
    let diags = ide_diagnostics::file_diagnostics(&db, file, &DiagnosticsConfig::all_enabled());
    assert!(
        !diags.iter().any(|d| d.code == DiagnosticCode::PossiblyUndefinedValue),
        "nested loop header inside guarded branch must not retain first-iteration Неопределено: {diags:?}"
    );
    assert!(
        !diags.iter().any(|d| d.code == DiagnosticCode::TypeMismatch),
        "nested loop header inside guarded branch must not report TypeMismatch: {diags:?}"
    );
}

#[test]
fn pure_platform_global_calls_do_not_invalidate_guarded_by_ref_param() {
    // Prior statement calling a pure platform global (`СтрДлина`).
    assert_silent(
        "\
Процедура Проверить(Позиция, Знач Ключ)
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, 1);
    Позиция = Данные.Получить(Ключ);
    Если ЗначениеЗаполнено(Позиция) Тогда
        Длина = СтрДлина(\"abc\");
        Результат = Лев(\"abc\", Позиция);
    КонецЕсли;
КонецПроцедуры
",
    );

    // Pure platform global evaluated in an earlier argument of the same call (`СокрЛП`).
    assert_silent(
        "\
Процедура Проверить(Позиция, Знач Ключ)
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, 1);
    Позиция = Данные.Получить(Ключ);
    Если ЗначениеЗаполнено(Позиция) Тогда
        Результат = Лев(СокрЛП(\"abcdef\"), Позиция);
    КонецЕсли;
КонецПроцедуры
",
    );

    // Multiple sequential pure platform calls reading the same guarded by-ref parameter.
    assert_silent(
        "\
Процедура Проверить(Позиция, Знач Ключ)
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, 1);
    Позиция = Данные.Получить(Ключ);
    Если Позиция <> Неопределено Тогда
        А = Лев(\"abcdef\", Позиция);
        Б = Прав(\"abcdef\", Позиция);
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn shadowed_pure_global_or_eval_still_invalidates_guarded_by_ref_param() {
    // A same-module declaration shadows `СтрДлина`, so it may mutate aliased module state.
    assert_reported(
        "\
Перем Буфер;

Функция СтрДлина(С)
    Буфер = Неопределено;
    Возврат 0;
КонецФункции

Процедура Проверить(Позиция, Знач Ключ)
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, 1);
    Позиция = Данные.Получить(Ключ);
    Если ЗначениеЗаполнено(Позиция) Тогда
        Длина = СтрДлина(\"abc\");
        Результат = Лев(\"abc\", Позиция);
    КонецЕсли;
КонецПроцедуры
",
    );

    // `Вычислить` can execute arbitrary code and is NOT in the pure allowlist.
    assert_reported(
        "\
Процедура Проверить(Позиция, Знач Ключ)
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, 1);
    Позиция = Данные.Получить(Ключ);
    Если ЗначениеЗаполнено(Позиция) Тогда
        ЗначВыр = Вычислить(\"1 + 1\");
        Результат = Лев(\"abc\", Позиция);
    КонецЕсли;
КонецПроцедуры
",
    );

    // A mutating call nested inside an earlier argument of an otherwise pure call still invalidates.
    assert_reported(
        "\
Перем Буфер;

Функция Сбросить()
    Буфер = Неопределено;
    Возврат \"abc\";
КонецФункции

Процедура Проверить(Позиция, Знач Ключ)
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, 1);
    Позиция = Данные.Получить(Ключ);
    Если ЗначениеЗаполнено(Позиция) Тогда
        Результат = Лев(Сбросить(), Позиция);
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn late_converging_nested_loop_does_not_reintroduce_excluded_undefined() {
    let mut code = String::from("Процедура Тест()\n");
    for i in 0..=24 {
        code.push_str(&format!("    П{i} = Неопределено;\n"));
    }
    code.push_str(
        "    Для Счетчик = 1 По 30 Цикл\n\
             Если П0 <> Неопределено Тогда\n\
                 Для Шаг = 1 По 2 Цикл\n\
                     Результат = Лев(\"abc\", П0);\n\
                     П0 = 2;\n\
                 КонецЦикла;\n\
             КонецЕсли;\n",
    );
    for i in 0..24 {
        code.push_str(&format!("        П{i} = П{};\n", i + 1));
    }
    code.push_str("        П24 = 1;\n    КонецЦикла;\nКонецПроцедуры\n");
    let (db, file) = setup(&code);
    let diags = ide_diagnostics::file_diagnostics(&db, file, &DiagnosticsConfig::all_enabled());
    assert!(
        !diags.iter().any(|d| d.code == DiagnosticCode::PossiblyUndefinedValue),
        "converging nested loop must not reintroduce Неопределено after >16 header visits: {diags:?}"
    );
    assert!(
        !diags.iter().any(|d| d.code == DiagnosticCode::TypeMismatch),
        "converging nested loop must not report TypeMismatch: {diags:?}"
    );
}

#[test]
fn pure_platform_global_does_not_invalidate_by_ref_param_when_module_var_is_also_read() {
    // Statement position (`СтрДлина`).
    assert_silent(
        "\
Перем Буфер;

Процедура Проверить(Позиция, Знач Ключ)
    Копия = Буфер;
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, 1);
    Позиция = Данные.Получить(Ключ);
    Если ЗначениеЗаполнено(Позиция) Тогда
        Длина = СтрДлина(\"abc\");
        Результат = Лев(\"abc\", Позиция);
    КонецЕсли;
КонецПроцедуры
",
    );

    // Header position (`СтрДлина` inside nested `Если` condition) and sibling argument (`СокрЛП`).
    assert_silent(
        "\
Перем Буфер;

Процедура Проверить(Позиция, Знач Ключ)
    Копия = Буфер;
    Данные = Новый Соответствие;
    Данные.Вставить(Ключ, 1);
    Позиция = Данные.Получить(Ключ);
    Если ЗначениеЗаполнено(Позиция) Тогда
        Если СтрДлина(\"abc\") > 0 Тогда
            Результат = Лев(СокрЛП(\"abcdef\"), Позиция);
        КонецЕсли;
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn oscillating_second_loop_does_not_widen_earlier_or_later_converging_nested_loop() {
    // Converging nested loop BEFORE an independent oscillating swap loop.
    let before_code = "\
Перем Позиция;
Процедура Тест()
    Позиция = Неопределено;
    Для Счетчик = 1 По 3 Цикл
        Если Позиция <> Неопределено Тогда
            Для Шаг = 1 По 2 Цикл
                Результат = Лев(\"abc\", Позиция);
                Позиция = 2;
            КонецЦикла;
        КонецЕсли;
        Позиция = 1;
    КонецЦикла;
    Х = Неопределено;
    У = 1;
    Для Номер = 1 По 3 Цикл
        Если Х = Неопределено Тогда Прервать; КонецЕсли;
        Если ТипЗнч(У) = Тип(\"Число\") Тогда Прервать; КонецЕсли;
        Врем = Х;
        Х = У;
        У = Врем;
    КонецЦикла;
КонецПроцедуры
";
    let (db, file) = setup(before_code);
    let diags = ide_diagnostics::file_diagnostics(&db, file, &DiagnosticsConfig::all_enabled());
    assert!(
        !diags.iter().any(|d| d.code == DiagnosticCode::PossiblyUndefinedValue),
        "earlier converging nested loop must not widen due to later oscillating loop: {diags:?}"
    );
    assert!(
        !diags.iter().any(|d| d.code == DiagnosticCode::TypeMismatch),
        "earlier converging nested loop must not report TypeMismatch: {diags:?}"
    );

    // Oscillating swap loop BEFORE a converging nested loop.
    let after_code = "\
Перем Позиция;
Процедура Тест()
    Х = Неопределено;
    У = 1;
    Для Номер = 1 По 3 Цикл
        Если Х = Неопределено Тогда Прервать; КонецЕсли;
        Если ТипЗнч(У) = Тип(\"Число\") Тогда Прервать; КонецЕсли;
        Врем = Х;
        Х = У;
        У = Врем;
    КонецЦикла;
    Позиция = Неопределено;
    Для Счетчик = 1 По 3 Цикл
        Если Позиция <> Неопределено Тогда
            Для Шаг = 1 По 2 Цикл
                Результат = Лев(\"abc\", Позиция);
                Позиция = 2;
            КонецЦикла;
        КонецЕсли;
        Позиция = 1;
    КонецЦикла;
КонецПроцедуры
";
    let (db, file) = setup(after_code);
    let diags = ide_diagnostics::file_diagnostics(&db, file, &DiagnosticsConfig::all_enabled());
    assert!(
        !diags.iter().any(|d| d.code == DiagnosticCode::PossiblyUndefinedValue),
        "later converging nested loop must not widen due to earlier oscillating loop: {diags:?}"
    );
    assert!(
        !diags.iter().any(|d| d.code == DiagnosticCode::TypeMismatch),
        "later converging nested loop must not report TypeMismatch: {diags:?}"
    );
}

#[test]
fn pure_call_assigned_to_by_ref_alias_keeps_clearing_narrowed_module_var() {
    assert_silent(
        "\
Перем Буфер;

Процедура Проверить(Позиция)
    Если Буфер = Неопределено Тогда
        Позиция = СтрДлина(\"abc\");
        Результат = Лев(\"abc\", Буфер);
    КонецЕсли;
КонецПроцедуры

Процедура Запуск() Экспорт
    Буфер = Неопределено;
    Проверить(Буфер);
КонецПроцедуры
",
    );
}
