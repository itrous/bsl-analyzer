use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 10,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Sql, MetadataTag::Unpredictable],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "warning",
};

pub(crate) fn dispatch(
    config: &DiagnosticsConfig,
    diag: &sdbl_hir::SdblDiagnostic,
    mapper: &crate::sdbl_utils::SdblPositionMapper,
    query_text: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if let sdbl_hir::SdblDiagnostic::LikeUsage {
        range,
        kind: sdbl_hir::LikeUsageKind::Incorrect | sdbl_hir::LikeUsageKind::Computed,
    } = diag
    {
        crate::sdbl_utils::dispatch_simple(
            config,
            DiagnosticCode::IncorrectUseLikeInQuery,
            "Нужно исправить выражение в соответствии со стандартом",
            *range,
            mapper,
            query_text,
            diagnostics,
        );
    }
}

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    crate::sdbl_utils::collect_sdbl_via_dispatch(
        ctx,
        DiagnosticCode::IncorrectUseLikeInQuery,
        dispatch,
    )
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{check_diagnostics_snapshot_for, check_hir_diagnostic};
    use crate::DiagnosticCode;
    use expect_test::expect;

    fn check(code: &str, expected: expect_test::Expect) {
        check_diagnostics_snapshot_for(code, DiagnosticCode::IncorrectUseLikeInQuery, expected);
    }

    #[test]
    fn test_detects_invalid_like_patterns() {
        // Allowed patterns: a string literal or a query parameter (also as the right side
        // of a parameter); anything computed or a field is reported, in the selection, in a
        // nested query, in ON and in WHERE.
        let code = r#"Функция ЗапросПоиска()
	Возврат
	"ВЫБРАТЬ
	|	Книги.Название ПОДОБНО ""%роман%"" КАК ЭтоРоман,
	|	Книги.Название ПОДОБНО &Маска КАК ПоМаске,
	|	Книги.Название ПОДОБНО Книги.Подзаголовок КАК ПоПолю,
	|	&Маска ПОДОБНО (Книги.Автор) КАК МаскаПоАвтору,
	|	&Маска ПОДОБНО &ВтораяМаска КАК ДвеМаски,
	|	&Маска ПОДОБНО ПОДСТРОКА(""абв%"", 1, 2) КАК ПоФункции
	|ИЗ
	|	Справочник.Книги КАК Книги
	|	ВНУТРЕННЕЕ СОЕДИНЕНИЕ (
	|		ВЫБРАТЬ
	|			Отзывы.Книга КАК Книга,
	|			Отзывы.Текст ПОДОБНО Отзывы.Заголовок КАК Повтор
	|		ИЗ
	|			РегистрСведений.Отзывы КАК Отзывы) КАК Обзор
	|	ПО Книги.Ссылка = Обзор.Книга
	|		И Книги.Серия ПОДОБНО Обзор.Книга
	|		И Книги.Серия ПОДОБНО ""Классика%""
	|ГДЕ
	|	Книги.Автор ПОДОБНО &Маска
	|	И ""Классика"" ПОДОБНО Книги.Серия";
КонецФункции
"#;
        check(
            code,
            expect![[r#"
            IncorrectUseLikeInQuery @ 6:4..6:45
              message: Нужно исправить выражение в соответствии со стандартом
              severity: Warning
            IncorrectUseLikeInQuery @ 7:4..7:32
              message: Нужно исправить выражение в соответствии со стандартом
              severity: Warning
            IncorrectUseLikeInQuery @ 9:4..9:44
              message: Нужно исправить выражение в соответствии со стандартом
              severity: Warning
            IncorrectUseLikeInQuery @ 15:6..15:43
              message: Нужно исправить выражение в соответствии со стандартом
              severity: Warning
            IncorrectUseLikeInQuery @ 19:7..19:38
              message: Нужно исправить выражение в соответствии со стандартом
              severity: Warning
            IncorrectUseLikeInQuery @ 23:6..23:38
              message: Нужно исправить выражение в соответствии со стандартом
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_correct_like_with_literal() {
        let code = r#"Функция ЗапросПоиска()
	Возврат "ВЫБРАТЬ Книги.Название ИЗ Справочник.Книги КАК Книги ГДЕ Книги.Название ПОДОБНО ""Сказ%""";
КонецФункции
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn test_correct_like_with_parameter() {
        let code = r#"Функция ЗапросПоиска()
	Возврат "ВЫБРАТЬ Книги.Название ИЗ Справочник.Книги КАК Книги ГДЕ Книги.Название ПОДОБНО &Маска";
КонецФункции
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn test_incorrect_like_with_column_ref() {
        let code = r#"Функция ЗапросПоиска()
	Возврат "ВЫБРАТЬ Книги.Название ИЗ Справочник.Книги КАК Книги ГДЕ Книги.Название ПОДОБНО Книги.Автор";
КонецФункции
"#;
        check(
            code,
            expect![[r#"
            IncorrectUseLikeInQuery @ 2:68..2:102
              message: Нужно исправить выражение в соответствии со стандартом
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_incorrect_like_with_computed_pattern() {
        for pattern in [
            r#"""Сказ"" + ""%"""#,
            r#"&Маска + ""%"""#,
            r#"(&Маска + ""%"")"#,
            r#"&Маска + ""%"" СПЕЦСИМВОЛ ""~"""#,
            r#"ПОДСТРОКА(""Сказки"", 1, 3)"#,
            r#"ВЫРАЗИТЬ(&Маска КАК СТРОКА(10))"#,
            r#"ВЫБОР КОГДА ИСТИНА ТОГДА &Маска ИНАЧЕ ""%"" КОНЕЦ"#,
            "123",
            "'20240101'",
            "ИСТИНА",
            "NULL",
            "НЕОПРЕДЕЛЕНО",
            "(&Ссылка).Наименование",
            "((&Ссылка).Наименование)",
            "&Маска % 2",
        ] {
            assert_eq!(count(pattern), 1, "a computed pattern is reported: {pattern}");
        }
    }

    #[test]
    fn test_correct_like_with_parenthesized_or_escaped_pattern() {
        for pattern in [r#"(""Сказ%"")"#, "(&Маска)", r#"""10~%%"" СПЕЦСИМВОЛ ""~"""#]
        {
            assert_eq!(count(pattern), 0, "a literal or a parameter is allowed: {pattern}");
        }
    }

    #[test]
    fn test_correct_like_with_template_placeholders_and_foreign_sql() {
        for code in [
            r#"Функция Тест()
	Возврат СтрШаблон("ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО &Маска%1", "Поиска");
КонецФункции
"#,
            r#"Функция Тест()
	Возврат СтрШаблон("ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО &Маска%(1)", "Поиска");
КонецФункции
"#,
            r#"Функция Тест()
	Возврат СтрШаблон("ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО ""Книга"" %1", "И Т.Код = &Код");
КонецФункции
"#,
            r#"Функция Тест()
	Возврат СтрШаблон("ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО %1", """%Поиск%""");
КонецФункции
"#,
            r#"Функция Тест()
	Возврат СтрЗаменить("ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО &Маска %Отбор%", "%Отбор%", "И Т.Код = &Код");
КонецФункции
"#,
            r#"Функция Тест()
	Возврат СтрЗаменить("ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО &Маска %Связка% Т.Цена * Т.Количество > 0", "%Связка%", "И");
КонецФункции
"#,
            r#"Функция Найти(WMI)
	Возврат WMI.ExecQuery("SELECT Name FROM Win32_Process WHERE Name LIKE '%my-app%'");
КонецФункции
"#,
            r#"Функция Найти(WMI)
	Возврат WMI.ExecQuery("SELECT Name FROM Win32_Process WHERE Name LIKE CONCAT(Other, Name)");
КонецФункции
"#,
            r#"Функция Тест(Соединение)
	Возврат Соединение.Execute("SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern)");
КонецФункции
"#,
            r#"Функция Тест(Соединение)
	Возврат Соединение.Execute("SELECT Task.Name FROM Tasks AS Task WHERE Task.Name LIKE UPPER(Task.Pattern)");
КонецФункции
"#,
            r#"Функция Тест(Соединение)
	Возврат Соединение.Execute("SELECT Задача.Name FROM Tasks AS Задача WHERE Задача.Name LIKE UPPER(Задача.Pattern)");
КонецФункции
"#,
            r#"Функция Тест(Соединение)
	Возврат Соединение.Execute("SELECT Задача.* FROM Tasks AS Задача WHERE Задача.Name LIKE UPPER(Задача.Pattern)");
КонецФункции
"#,
            r#"Функция Тест(Соединение)
	Возврат Соединение.Execute("SELECT Name FROM Employees WHERE Истина = 1 AND Name LIKE UPPER(Pattern)");
КонецФункции
"#,
            r#"Функция Тест(Соединение)
	Возврат Соединение.Execute("SELECT E.Дата FROM Employees AS E WHERE E.Name LIKE UPPER(E.Pattern)");
КонецФункции
"#,
            r#"Функция Тест(Соединение)
	Возврат Соединение.Execute("SELECT Начало, Конец FROM Events WHERE Name LIKE UPPER(Pattern)");
КонецФункции
"#,
            r#"Функция Тест(Соединение)
	Возврат Соединение.Execute("SELECT Конец FROM Employees WHERE Name LIKE UPPER(Pattern)");
КонецФункции
"#,
            r#"Функция Тест(Соединение)
	Возврат Соединение.Execute("SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern) AND Есть = 1");
КонецФункции
"#,
            r#"Функция Тест(Соединение)
	Возврат Соединение.Execute("SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern) ORDER BY Общие");
КонецФункции
"#,
            r#"Функция Тест()
	Текст = "ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО NULL";
	Текст = СтрЗаменить(Текст, "NULL", "&Маска");
	Возврат Текст;
КонецФункции
"#,
            r#"Функция Тест()
	Текст = "ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО NULL";
	Возврат СтрЗаменить(Текст, "NULL", "&Маска");
КонецФункции
"#,
            r#"Функция Тест()
	Возврат СтрЗаменить("ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО NULL", "NULL", "&Маска");
КонецФункции
"#,
            r#"Функция Тест()
	Возврат СтрЗаменить("ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО ВРЕГ(&Маска)", "ПОДОБНО", "=");
КонецФункции
"#,
            r#"Функция Тест()
	Текст = СтрЗаменить("ВЫБРАТЬ Т.Код ИЗ Справочник.ИмяТаблицы КАК Т ГДЕ Т.Код ПОДОБНО NULL", "ИмяТаблицы", "Книги");
	Возврат СтрЗаменить(Текст, "NULL", "&Маска");
КонецФункции
"#,
            r#"Функция Тест()
	Текст = СтрЗаменить("ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL", "ИмяТаблицы", "Книги");
	Возврат СтрЗаменить(Текст, "NULL", "&Маска");
КонецФункции
"#,
            r#"Функция Тест(Флаг)
	Возврат СтрЗаменить(?(Флаг, "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО NULL", "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО &Маска"), "NULL", "&Маска");
КонецФункции
"#,
            r#"Функция Тест(Флаг)
	Текст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL";
	Возврат СтрЗаменить(?(Флаг, Текст, "ВЫБРАТЬ 1 КАК Номер"), "NULL", "&Маска");
КонецФункции
"#,
            r#"Функция Тест(Флаг)
	Если Флаг Тогда
		Текст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL";
		Возврат СтрЗаменить(Текст, "NULL", "&Маска");
	Иначе
		Текст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т";
		Возврат Текст;
	КонецЕсли;
КонецФункции
"#,
            r#"Функция Тест(Флаг)
	Текст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL";
	Если Флаг Тогда
		Текст = СтрЗаменить(Текст, "NULL", "&Маска");
	Иначе
		Текст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т";
	КонецЕсли;
	Возврат Текст;
КонецФункции
"#,
            r#"Функция Тест()
	Текст = "ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО NULL";
	Попытка
		Текст = СтрЗаменить(Текст, "NULL", "&Маска");
	Исключение
		Текст = СтрЗаменить(Текст, "NULL", "&Маска");
	КонецПопытки;
	Возврат Текст;
КонецФункции
"#,
            r#"Функция Тест()
	Запрос = Новый Запрос;
	Запрос.Текст = "ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО NULL";
	Текст = СтрЗаменить(Запрос.Текст, "NULL", "&Маска");
	Запрос = Новый Запрос(Текст);
	Возврат Запрос.Выполнить();
КонецФункции
"#,
            r#"Функция Тест()
	Запрос = Новый Запрос("ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL");
	Запрос = Новый Запрос(СтрЗаменить(Запрос.Текст, "NULL", "&Маска"));
	Запрос.УстановитьПараметр("Маска", "А%");
	Возврат Запрос.Выполнить();
КонецФункции
"#,
            r#"Функция Тест()
	Текст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL";
	Если ЕстьДанные(СтрЗаменить(Текст, "NULL", "&Маска")) Тогда
		Возврат Истина;
	КонецЕсли;
	Возврат Ложь;
КонецФункции
"#,
            r#"Текст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL";
Текст = СтрЗаменить(Текст, "NULL", "&Маска");
З = Новый Запрос(Текст);
З.УстановитьПараметр("Маска", "А%");
З.Выполнить();
"#,
            r#"Функция Тест(Флаг)
	Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Если Флаг Тогда
		Текст = СтрЗаменить(Текст, "NULL", "&Маска");
		Возврат Текст;
	КонецЕсли;
	Возврат "";
КонецФункции
"#,
            r#"Функция Тест(Флаг, Соединение)
	Q = Новый Запрос;
	Если Флаг Тогда
		Q = Новый Структура("Text,Mode", "", 1);
	Иначе
		Q = Новый Структура("Text,Mode", "", 2);
	КонецЕсли;
	Q.Text = "SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern)";
	Возврат Соединение.Execute(Q.Text);
КонецФункции
"#,
            r#"Функция Тест()
	Возврат СтрЗаменить(СтрЗаменить("ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Активен И Т.Код ПОДОБНО NULL", "Т.Активен", "ИСТИНА"), "ИСТИНА И Т.Код ПОДОБНО NULL", "Т.Код ПОДОБНО &Маска");
КонецФункции
"#,
            r#"Функция Тест(Команды, Соединение)
	Команда = Новый Запрос;
	Для Каждого Команда Из Команды Цикл
		Команда.Text = "SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern)";
		Соединение.Execute(Команда.Text);
	КонецЦикла;
КонецФункции
"#,
            r#"Функция Тест()
	Шаблон = "ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО NULL";
	Текст = Шаблон;
	Возврат СтрЗаменить(Текст, "NULL", "&Маска");
КонецФункции
"#,
            r#"Функция Тест(Флаг)
	Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Если Флаг Тогда
		Текст = СтрЗаменить(Текст, "NULL", "&Маска");
		Возврат Текст;
	Иначе
		Возврат "";
	КонецЕсли;
КонецФункции
"#,
            r#"Функция Тест(Флаг)
	Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Если Флаг Тогда
		Возврат "";
	Иначе
		Текст = СтрЗаменить(Текст, "NULL", "&Маска");
	КонецЕсли;
	Возврат Текст;
КонецФункции
"#,
            r#"Функция Тест()
	Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Если Текст = "" Тогда
		Возврат "";
	КонецЕсли;
	Возврат СтрЗаменить(Текст, "NULL", "&Маска");
КонецФункции
"#,
            r#"Функция Тест()
	Д = Новый Структура("Текст,Text", "", "");
	Д.Текст = "ВЫБРАТЬ 1 КАК Номер";
	Д.Text = "SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern)";
	Возврат Новый Запрос(Д.Текст);
КонецФункции
"#,
            r#"Функция Тест()
	Д = Новый Структура("Текст", "SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern)");
	Д.Вставить("Текст", "ВЫБРАТЬ 1 КАК Номер");
	Возврат Новый Запрос(Д.Текст);
КонецФункции
"#,
            r#"Функция Тест(Д)
	Д["SQL"] = "ВЫБРАТЬ 1 КАК Номер";
	Д["sql"] = "SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern)";
	Возврат Новый Запрос(Д["SQL"]);
КонецФункции
"#,
            r#"Функция Тест(Флаг)
	З = ?(Флаг, Новый Запрос("ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало"), Новый Запрос("ВЫБРАТЬ 1 КАК Номер"));
	З.Текст = СтрЗаменить(З.Текст, "NULL", "&Маска");
	Возврат З;
КонецФункции
"#,
            r#"Функция Тест(Соединение)
	Возврат Соединение.Execute("SELECT Id Ссылка, Name FROM Employees WHERE Name LIKE UPPER(Pattern)");
КонецФункции
"#,
            r#"Процедура Тест()
	Для Инд = 1 По 2 Цикл
		З = Новый Запрос("ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало");
		З.Текст = СтрЗаменить(З.Текст, "NULL", "&Маска");
		З.Выполнить();
	КонецЦикла;
КонецПроцедуры
"#,
            r#"Перем ГлобальныйТекст;
Процедура Подготовить()
	ГлобальныйТекст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL";
	ГлобальныйТекст = СтрЗаменить(ГлобальныйТекст, "NULL", "&Маска");
КонецПроцедуры
"#,
            r#"Перем ТекстЗапроса;
Процедура Подготовить()
	ТекстЗапроса = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Длина = СтрДлина("abc");
	ТекстЗапроса = СтрЗаменить(ТекстЗапроса, "NULL", "&Маска");
КонецПроцедуры
"#,
            r#"Перем ГлобальныйТекст;
Процедура Подготовить()
	Перем ГлобальныйТекст;
	ГлобальныйТекст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL";
	Копия = СтрЗаменить(ГлобальныйТекст, "NULL", "&Маска");
КонецПроцедуры
"#,
            r#"Функция Тест(Соединение)
	Д = Новый Структура("SQL,SDBL", "SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern)", "ВЫБРАТЬ 1 КАК Номер");
	Ключ = "SDBL";
	З = Новый Запрос(Д[Ключ]);
	Возврат Соединение.Execute(Д.SQL);
КонецФункции
"#,
            r#"Процедура Подготовить(Знач Исходный, Исправленный)
	Исходный = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Исправленный = СтрЗаменить(Исходный, "NULL", "&Маска");
КонецПроцедуры
"#,
            r#"Функция Тест()
	Текст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL";
	Текст = Текст + " И Т.Активен";
	Возврат СтрЗаменить(Текст, "NULL И", "&Маска И");
КонецФункции
"#,
            r#"Перем ТекстЗапроса;
Процедура Тест()
	ТекстЗапроса = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Попытка
		ВызватьИсключение "Ошибка";
	Исключение
	КонецПопытки;
	ТекстЗапроса = СтрЗаменить(ТекстЗапроса, "NULL", "&Маска");
КонецПроцедуры
"#,
            r#"Процедура Тест()
	З = Новый Запрос("ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало");
	З.Текст = СтрЗаменить(З.Текст, "NULL", "&Маска");
	Использовать(З);
КонецПроцедуры
Процедура Использовать(Знач З)
	З.Выполнить();
КонецПроцедуры
"#,
            r#"Процедура Подменить(Команда)
	Команда = Новый Структура("Text", "");
КонецПроцедуры
Функция Тест(Соединение)
	Команда = Новый Запрос;
	Подменить(Команда);
	Команда.Text = "SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern)";
	Возврат Соединение.Execute(Команда.Text);
КонецФункции
"#,
            r#"Функция Тест()
	Запрос = Новый Запрос("ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL");
	Запрос.Параметры.Вставить("Маска", "А%");
	Запрос.Текст = СтрЗаменить(Запрос.Текст, "NULL", "&Маска");
	Возврат Запрос.Выполнить();
КонецФункции
"#,
            r#"Функция Подменить(Команда)
	Команда = Новый Структура("Text", "");
	Возврат Истина;
КонецФункции
Функция Тест(Соединение)
	Команда = Новый Запрос;
	Если Подменить(Команда) Тогда
		Команда.Text = "SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern)";
		Возврат Соединение.Execute(Команда.Text);
	КонецЕсли;
КонецФункции
"#,
            r#"Перем Команда;
Процедура Подменить()
	Команда = Новый Структура("Text", "");
КонецПроцедуры
Функция Тест(Соединение)
	Команда = Новый Запрос;
	Подменить();
	Команда.Text = "SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern)";
	Возврат Соединение.Execute(Команда.Text);
КонецФункции
"#,
            r#"Функция Тест()
	Текст = "" + "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Возврат СтрЗаменить(Текст, "NULL", "&Маска");
КонецФункции
"#,
            r#"Функция Тест(Сервис)
	Текст = "";
	Попытка
		Сервис.Подготовить();
		Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Исключение
		Возврат Текст;
	КонецПопытки;
	Возврат СтрЗаменить(Текст, "NULL", "&Маска");
КонецФункции
"#,
            r#"Функция ТекстЗапроса()
	Возврат "&Маска";
КонецФункции
Функция Тест()
	ТекстЗапроса = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Замена = ТекстЗапроса();
	Возврат СтрЗаменить(ТекстЗапроса, "NULL", Замена);
КонецФункции
"#,
        ] {
            let hits = check_hir_diagnostic(code)
                .into_iter()
                .filter(|diagnostic| diagnostic.code == DiagnosticCode::IncorrectUseLikeInQuery)
                .count();
            assert_eq!(hits, 0, "template placeholder or foreign SQL is allowed:\n{code}");
        }
    }

    #[test]
    fn explicit_query_constructor_type_and_noop_str_replace_still_report() {
        for code in [
            r#"Function Test()
	Return New Query("SELECT &Text LIKE &P + ""%"" AS Matched");
EndFunction
"#,
            r#"Function Test()
	Q = New Query;
	Q.Text = "SELECT &Text LIKE &P + ""%"" AS Matched";
	Q.SetParameter("Text", "ABC");
	Q.SetParameter("P", "A");
	Return Q.Execute();
EndFunction
"#,
            r#"Функция Тест()
	Возврат "SELECT TYPE(Catalog.Goods) AS K, T.Name FROM Temp AS T WHERE T.Name LIKE UPPER(T.Name)";
КонецФункции
"#,
            r#"Функция Тест()
	Возврат "SELECT Shelf ShelfCode FROM Library WHERE CAST(Shelf AS СТРОКА(10)) LIKE UPPER(&Mask)";
КонецФункции
"#,
            r#"Функция Тест()
	Возврат СтрЗаменить("ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО NULL", "НЕТ_ТАКОГО", "&Маска");
КонецФункции
"#,
            r#"Функция Тест(Флаг)
	Текст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL";
	Если Флаг Тогда
		Возврат СтрЗаменить(Текст, "NULL", "&Маска");
	КонецЕсли;
	Возврат Текст;
КонецФункции
"#,
            r#"Функция Тест(Флаг)
	Текст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL";
	Если Флаг Тогда
		Текст = СтрЗаменить(Текст, "NULL", "&Маска");
	КонецЕсли;
	Возврат Новый Запрос(Текст);
КонецФункции
"#,
            r#"Функция Тест(Флаг)
	Текст = "ВЫБРАТЬ Т.Имя ИЗ Справочник.Товары КАК Т ГДЕ Т.Имя ПОДОБНО ПОДСТРКА(Т.Имя, 1, 2)";
	Если Флаг Тогда
		Текст = СтрЗаменить(Текст, "ПОДСТРКА(Т.Имя, 1, 2)", "&Маска");
	КонецЕсли;
	Возврат Текст;
КонецФункции
"#,
            r#"Функция Тест(Флаг)
	Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Текст = ?(Флаг, СтрЗаменить(Текст, "NULL", "&Маска"), Текст);
	Возврат Текст;
КонецФункции
"#,
            r#"Функция Тест()
	Возврат СтрШаблон("ВЫБРАТЬ &Имя ПОДОБНО ВРЕГ(&Маска) КАК Совпало");
КонецФункции
"#,
            r#"Функция Тест()
	Возврат "ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО 1%2";
КонецФункции
"#,
            r#"Функция Тест(Элементы, Флаг)
	Элементы[0].Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Если Флаг Тогда
		Элементы[0].Текст = СтрЗаменить(Элементы[0].Текст, "NULL", "&Маска");
	КонецЕсли;
	Возврат Элементы[0].Текст;
КонецФункции
"#,
            r#"Функция Тест()
	Данные = Новый Структура("Текст,Маска", "", "");
	Данные.Текст = "ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО NULL";
	Данные.Маска = СтрЗаменить(Данные.Текст, "NULL", "&Маска");
	Возврат Данные;
КонецФункции
"#,
            r#"Функция Тест()
	Шаблон = "ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО NULL";
	Текст = Шаблон;
	Текст = СтрЗаменить(Текст, "NULL", "&Маска");
	Возврат Шаблон;
КонецФункции
"#,
            r#"Функция Тест(Флаг)
	З = ?(Флаг, "ВЫБРАТЬ &Имя ПОДОБНО &Маска + ""%"" КАК Совпало", "ВЫБРАТЬ 1 КАК А");
	З = Новый Запрос(З);
	Возврат З.Выполнить();
КонецФункции
"#,
            r#"Функция Тест()
	Возврат СтрШаблон("ВЫБРАТЬ &Имя ПОДОБНО &Маска + ""%"" КАК Совпало", "Лишний");
КонецФункции
"#,
            r#"Функция Тест()
	Возврат СтрШаблон("ВЫБРАТЬ &Поле%1 ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО &Маска + ""%""", "Код");
КонецФункции
"#,
            r#"Функция Тест(Флаг)
	Если Флаг Тогда
		Q = Новый Запрос;
	Иначе
		Q = Новый Запрос;
	КонецЕсли;
	Q.Text = "SELECT &Text LIKE &P + ""%"" AS Matched";
	Возврат Q.Выполнить();
КонецФункции
"#,
            r#"Функция Тест(Флаг)
	Если Флаг Тогда
		Q = Новый Запрос("ВЫБРАТЬ 1 КАК А");
	Иначе
		Q = Новый Запрос("ВЫБРАТЬ 2 КАК Б");
	КонецЕсли;
	Q.Text = "SELECT &Text LIKE &P + ""%"" AS Matched";
	Возврат Q.Выполнить();
КонецФункции
"#,
            r#"Функция Тест(Порядок)
	Текст = "ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО &Маска + ""%""";
	Текст = Текст + Порядок;
	Возврат Новый Запрос(Текст);
КонецФункции
"#,
            r#"Функция Тест()
	Текст = "ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО NULL";
	Попытка
		ВыполнитьОперацию();
		Текст = СтрЗаменить(Текст, "NULL", "&Маска");
	Исключение
	КонецПопытки;
	Возврат Текст;
КонецФункции
"#,
            r#"Функция Тест(Маркер)
	Возврат СтрЗаменить("ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало", Маркер, Маркер);
КонецФункции
"#,
            r#"Функция Тест(Флаг)
	З1 = Новый Запрос("ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало");
	З2 = Новый Запрос("ВЫБРАТЬ 1 КАК Номер");
	З = ?(Флаг, З1, З2);
	З.Текст = СтрЗаменить(З.Текст, "NULL", "&Маска");
	Возврат З1;
КонецФункции
"#,
            r#"Функция Тест()
	Предыдущий = Неопределено;
	Для Инд = 1 По 2 Цикл
		З = Новый Запрос("ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало");
		Если Инд = 1 Тогда
			Предыдущий = З;
		КонецЕсли;
		Если Инд = 2 Тогда
			З.Текст = СтрЗаменить(З.Текст, "NULL", "&Маска");
		КонецЕсли;
	КонецЦикла;
	Возврат Предыдущий;
КонецФункции
"#,
            r#"Перем ГлобальныйТекст;
Процедура Подготовить()
	ГлобальныйТекст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL";
	Копия = СтрЗаменить(ГлобальныйТекст, "NULL", "&Маска");
КонецПроцедуры
Процедура Использовать()
	З = Новый Запрос(ГлобальныйТекст);
	З.Выполнить();
КонецПроцедуры
"#,
            r#"Перем ГлобальныйТекст;
Процедура Подготовить()
	ГлобальныйТекст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL";
	Использовать();
	ГлобальныйТекст = СтрЗаменить(ГлобальныйТекст, "NULL", "&Маска");
КонецПроцедуры
"#,
            r#"Процедура Подготовить(Исходный, Исправленный)
	Исходный = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Исправленный = СтрЗаменить(Исходный, "NULL", "&Маска");
КонецПроцедуры
"#,
            r#"Процедура Подготовить(Запрос)
	Текст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL";
	Запрос.Текст = Текст;
	Текст = СтрЗаменить(Текст, "NULL", "&Маска");
КонецПроцедуры
"#,
            r#"Функция ВыполнитьИТаблица(Текст)
	З = Новый Запрос(Текст);
	Возврат З.Выполнить().Выгрузить();
КонецФункции
Функция Тест()
	Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	ВыполнитьИТаблица(Текст)[0].Совпало = Истина;
	Возврат СтрЗаменить(Текст, "NULL", "&Маска");
КонецФункции
"#,
            r#"Функция Тест()
	Список = Новый Массив;
	З = Новый Запрос;
	Список.Добавить(З);
	З.Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Копия = СтрЗаменить(З.Текст, "NULL", "&Маска");
	Возврат Список;
КонецФункции
"#,
            r#"Функция Тест()
	Текст = "ВЫБРАТЬ &Имя " + "ПОДОБНО NULL КАК Совпало";
	Возврат СтрЗаменить(Текст, "НЕТ_ТАКОГО", "&Маска");
КонецФункции
"#,
            r#"Процедура Подготовить(Знач З1, Знач З2, Флаг)
	З1.Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	З = ?(Флаг, З1, З2);
	З.Текст = СтрЗаменить(З.Текст, "NULL", "&Маска");
КонецПроцедуры
"#,
            r#"Процедура Тест()
	А = Новый Запрос;
	Б = А;
	Б.Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	А.Выполнить();
	Б.Текст = СтрЗаменить(Б.Текст, "NULL", "&Маска");
КонецПроцедуры
"#,
            r#"Функция Тест()
	А = Новый Запрос;
	Б = А;
	Б.Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Копия = СтрЗаменить(Б.Текст, "NULL", "&Маска");
	А.Выполнить();
КонецФункции
"#,
            r#"Функция Тест()
	Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Копия = Вычислить("Текст");
	Текст = СтрЗаменить(Текст, "NULL", "&Маска");
	Возврат Копия;
КонецФункции
"#,
            r#"Функция СтрЗаменить(Знач Текст, Знач Поиск, Знач Замена)
	Возврат Текст;
КонецФункции
Функция Тест()
	Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Копия = СтрЗаменить(Текст, "NULL", "&Маска");
	Возврат Копия;
КонецФункции
"#,
            r#"Функция СтрЗаменить(Знач Исходный, Знач Что, Знач Чем)
	Возврат Исходный;
КонецФункции
Функция Тест()
	Возврат СтрЗаменить("ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало", "NULL", "&Маска");
КонецФункции
"#,
            r#"Функция Тест()
	Д = Новый Структура("Команда");
	З = Новый Запрос;
	Д.Команда = З;
	З.Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Копия = СтрЗаменить(З.Текст, "NULL", "&Маска");
	Возврат Д.Команда.Текст;
КонецФункции
"#,
            r#"Функция Тест()
	Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Копия = СтрЗаменить(Текст, "NULL", "&Маска");
	Список = Новый Массив;
	Для Каждого Текст Из Список Цикл
	КонецЦикла;
	Возврат Текст;
КонецФункции
"#,
        ] {
            let hits = check_hir_diagnostic(code)
                .into_iter()
                .filter(|diagnostic| diagnostic.code == DiagnosticCode::IncorrectUseLikeInQuery)
                .count();
            assert_eq!(hits, 1, "expected computed LIKE diagnostic:\n{code}");
        }
    }

    #[test]
    fn mixed_cyrillic_cast_order_and_mdo_ref_keep_assign_alias_diagnostic() {
        for code in [
            "Процедура Тест()\n\tТекст = \"SELECT T.Name FROM Temp AS T WHERE T.Owner = Справочник.Книги.Наименование\";\nКонецПроцедуры\n",
            "Функция Тест()\n\tВозврат \"SELECT Shelf ShelfCode FROM Library WHERE CAST(Shelf AS СТРОКА(10)) LIKE UPPER(&Mask)\";\nКонецФункции\n",
            "Функция Тест()\n\tВозврат \"SELECT Shelf ShelfCode FROM Library ORDER BY Shelf ИЕРАРХИЯ\";\nКонецФункции\n",
        ] {
            let diags = check_hir_diagnostic(code);
            assert_eq!(
                diags.iter().filter(|d| d.code == DiagnosticCode::AssignAliasFieldsInQuery).count(),
                1,
                "AssignAliasFieldsInQuery must remain active:\n{code}"
            );
        }
    }

    #[test]
    fn indexed_holder_rewrite_conservatively_escapes_container_element() {
        // Container elements (`Тексты[0]`) conservatively escape in `query_text_dataflow`
        // until container/field alias analysis is modeled separately.
        let code = r#"Функция Тест(Тексты)
	Тексты[0] = "ВЫБРАТЬ 1 КАК Ч ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ 2 КАК Ч, 3 КАК Доп";
	Тексты[0] = СтрЗаменить(Тексты[0], ", 3 КАК Доп", "");
	Возврат Тексты[0];
КонецФункции
"#;
        assert_eq!(
            check_hir_diagnostic(code)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::UnionFieldCountMismatch)
                .count(),
            1
        );
    }

    #[test]
    fn repeated_str_replace_on_holder_stays_linear() {
        let code = format!(
            "Функция Тест()\nТекст = \"ВЫБРАТЬ Т.Код КАК X ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL\";\n{}Возврат Текст;\nКонецФункции\n",
            "Текст = СтрЗаменить(Текст, \"X\", \"XX\");\n".repeat(25)
        );
        // 25x doubling stays linear without timing out, and replacing `X` outside `ПОДОБНО NULL`
        // does not suppress the untouched computed LIKE.
        let hits = check_hir_diagnostic(&code)
            .into_iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::IncorrectUseLikeInQuery)
            .count();
        assert_eq!(hits, 1);
    }

    #[test]
    fn many_distinct_local_template_holders_stay_linear_and_unbounded() {
        let mut body = String::from("Функция Тест()\n");
        for i in 0..128 {
            body.push_str(&format!(
                "\tТекст{i} = \"ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало\";\n\tТекст{i} = СтрЗаменить(Текст{i}, \"NULL\", \"&Маска\");\n"
            ));
        }
        // Include one unrewritten computed LIKE in the same body so `hits == 1` proves the
        // solver actually converged (rather than returning `None` and suppressing the whole body).
        body.push_str(
            "\tНеисправленный = \"ВЫБРАТЬ &Имя ПОДОБНО &Маска + \"\"%\"\" КАК Совпало\";\n",
        );
        body.push_str("\tВозврат Неисправленный;\nКонецФункции\n");
        let hits = check_hir_diagnostic(&body)
            .into_iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::IncorrectUseLikeInQuery)
            .count();
        assert_eq!(hits, 1);
    }

    #[test]
    fn large_acyclic_cfg_does_not_exhaust_flow_iteration_limit() {
        // One rewritten template (0) + one unrewritten computed LIKE (1) in the same 350-If
        // method proves `query_literal_flow_facts` converged (`Some`) instead of bailing out.
        let code = format!(
            "Функция Тест(Флаг)\n{}Исправленный = СтрЗаменить(\"ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало\", \"NULL\", \"&Маска\");\nВозврат \"ВЫБРАТЬ &Имя ПОДОБНО &Маска + \"\"%\"\" КАК Совпало\";\nКонецФункции\n",
            "Если Флаг Тогда\n\tА = 1;\nКонецЕсли;\n".repeat(350)
        );
        let hits = check_hir_diagnostic(&code)
            .into_iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::IncorrectUseLikeInQuery)
            .count();
        assert_eq!(hits, 1);
    }

    #[test]
    fn deep_chained_string_indices_and_many_module_vars_stay_linear() {
        let chain_code = format!(
            "Функция Тест(Д)\n\tХ = Д{};\n\tВозврат \"ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало\";\nКонецФункции\n",
            "[\"След\"]".repeat(48)
        );
        let chain_hits = check_hir_diagnostic(&chain_code)
            .into_iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::IncorrectUseLikeInQuery)
            .count();
        assert_eq!(chain_hits, 1);

        let add_chain = format!(
            "Функция Тест(А)\n\tХ = А{};\n\tВозврат \"ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало\";\nКонецФункции\n",
            " + А".repeat(256)
        );
        let add_hits = check_hir_diagnostic(&add_chain)
            .into_iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::IncorrectUseLikeInQuery)
            .count();
        assert_eq!(add_hits, 1);

        let mut mod_code: String = (0..500).map(|i| format!("Перем Гл{i};\n")).collect();
        mod_code.push_str("Процедура Вызов()\nКонецПроцедуры\nФункция Тест()\n\tТекст = \"ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало\";\n");
        for i in 0..500 {
            mod_code.push_str(&format!("\tГл{i} = 1; Вызов();\n"));
        }
        mod_code.push_str("\tВозврат Текст;\nКонецФункции\n");
        let mod_hits = check_hir_diagnostic(&mod_code)
            .into_iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::IncorrectUseLikeInQuery)
            .count();
        assert_eq!(mod_hits, 1);

        let mut scalar_code = String::from("Функция Тест()\n");
        for i in 0..1500 {
            scalar_code.push_str(&format!("\tЛок{i} = 1;\n"));
        }
        scalar_code
            .push_str("\tВозврат \"ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало\";\nКонецФункции\n");
        let scalar_hits = check_hir_diagnostic(&scalar_code)
            .into_iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::IncorrectUseLikeInQuery)
            .count();
        assert_eq!(scalar_hits, 1);

        let calls_code = format!(
            "Процедура Печать(Знач А)\nКонецПроцедуры\nФункция Тест(Х)\n{}Возврат \"ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало\";\nКонецФункции\n",
            "\tПечать(Х);\n".repeat(1024)
        );
        let calls_hits = check_hir_diagnostic(&calls_code)
            .into_iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::IncorrectUseLikeInQuery)
            .count();
        assert_eq!(calls_hits, 1);
    }

    #[test]
    fn global_common_module_shadowing_str_replace_still_reports_computed_like() {
        let mut f = test_fixture::CfeFixtureBuilder::new("");
        f.add_base_module_global(
            "Глобальный",
            "Функция СтрЗаменить(Знач А, Знач Б, Знач В) Экспорт\n\tВозврат А;\nКонецФункции\n",
        );
        let d = crate::test_utils::check_with_cfe(
            r#"Функция Тест()
	Возврат СтрЗаменить("ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало", "NULL", "&Маска");
КонецФункции
"#,
            f.build(),
        );
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::IncorrectUseLikeInQuery).count(),
            1
        );
    }

    #[test]
    fn many_methods_with_many_module_vars_stay_linear() {
        let mut code: String = (0..500).map(|i| format!("Перем Гл{i};\n")).collect();
        for i in 0..500 {
            code.push_str(&format!(
                "Функция Тест{i}()\n\tВозврат СтрЗаменить(\"ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало\", \"NULL\", \"&Маска\");\nКонецФункции\n"
            ));
        }
        code.push_str(
            "Функция Проверка()\n\tВозврат \"ВЫБРАТЬ &Имя ПОДОБНО &Маска + \"\"%\"\" КАК Совпало\";\nКонецФункции\n",
        );
        let hits = check_hir_diagnostic(&code)
            .into_iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::IncorrectUseLikeInQuery)
            .count();
        assert_eq!(hits, 1);
    }

    #[test]
    fn ternary_query_constructor_keeps_union_field_count_mismatch() {
        let code = r#"Функция Тест(Флаг)
	З = ?(Флаг, "ВЫБРАТЬ 1 КАК А ОБЪЕДИНИТЬ ВЫБРАТЬ 1, 2", "ВЫБРАТЬ 1 КАК А");
	З = Новый Запрос(З);
	Возврат З.Выполнить();
КонецФункции
"#;
        let diags = check_hir_diagnostic(code);
        assert_eq!(
            diags.iter().filter(|d| d.code == DiagnosticCode::UnionFieldCountMismatch).count(),
            1
        );
    }

    #[test]
    fn compact_modulo_operator_does_not_mark_query_incomplete_for_other_rules() {
        let code = r#"Функция Тест()
	Возврат "ВЫБРАТЬ 1%2 КАК А ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ 1 КАК А, 2 КАК Б";
КонецФункции
"#;
        let diags = check_hir_diagnostic(code);
        assert_eq!(
            diags.iter().filter(|d| d.code == DiagnosticCode::UnionFieldCountMismatch).count(),
            1
        );
    }

    #[test]
    fn standalone_query_reports_english_computed_like_without_metadata_roots() {
        let diags = crate::validate_query_text(
            &crate::DiagnosticsConfig::all_enabled(),
            None,
            r#"SELECT &Text LIKE &Mask + "%" AS Matched"#,
        );
        assert_eq!(
            diags.iter().filter(|d| d.code == DiagnosticCode::IncorrectUseLikeInQuery).count(),
            1
        );
    }

    #[test]
    fn using_like_in_query_is_not_suppressed_on_incomplete_or_template_fragments() {
        for code in [
            r#"Функция Тест(Хвост)
	Возврат "ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО ВРЕГ(&Маска) " + Хвост;
КонецФункции
"#,
            r#"Функция Тест()
	Возврат СтрШаблон("ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Книги КАК Т ГДЕ Т.Наименование ПОДОБНО &Маска%1", "Поиска");
КонецФункции
"#,
        ] {
            let diags = check_hir_diagnostic(code);
            assert_eq!(
                diags.iter().filter(|d| d.code == DiagnosticCode::UsingLikeInQuery).count(),
                1,
                "UsingLikeInQuery must still fire:\n{code}"
            );
            assert_eq!(
                diags.iter().filter(|d| d.code == DiagnosticCode::IncorrectUseLikeInQuery).count(),
                0,
                "IncorrectUseLikeInQuery stays quiet:\n{code}"
            );
        }
    }

    #[test]
    fn weaving_interceptor_sees_base_module_shadowing_of_str_replace() {
        let mut f = test_fixture::CfeFixtureBuilder::new("");
        f.add_base_module(
            "Caller",
            "Процедура Test() Экспорт\nКонецПроцедуры\nФункция СтрЗаменить(Знач А, Знач Б, Знач В)\n\tВозврат А;\nКонецФункции\n",
        )
        .add_extension("Own", "");
        let src = "&После(\"Test\")\nПроцедура Changed()\n\tТ = СтрЗаменить(\"ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало\", \"NULL\", \"&Маска\");\n\tЗ = Новый Запрос(Т);\n\tЗ.Выполнить();\nКонецПроцедуры\n";
        let d = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            src,
            f.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::IncorrectUseLikeInQuery).count(),
            1
        );
    }

    #[test]
    fn raising_call_self_write_and_user_helpers_invalidate_query_receiver() {
        for code in [
            // Raising call mutates module variable `Команда` before entering `Исключение`.
            r#"Перем Команда;
Процедура Подменить()
	Команда = Новый Структура("Text", "");
	ВызватьИсключение "Ошибка";
КонецПроцедуры
Функция Тест(Соединение)
	Команда = Новый Запрос;
	Попытка
		Подменить();
	Исключение
		Команда.Text = "SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern)";
		Возврат Соединение.Execute(Команда.Text);
	КонецПопытки;
	Возврат Неопределено;
КонецФункции
"#,
            // Writing export module variable through `ЭтотОбъект["Команда"]`.
            r#"Перем Команда Экспорт;
Функция Тест(Соединение) Экспорт
	Команда = Новый Запрос;
	ЭтотОбъект["Команда"] = Новый Структура("Text", "");
	Команда.Text = "SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern)";
	Возврат Соединение.Execute(Команда.Text);
КонецФункции
"#,
            // User `ПодставитьПараметрыВСтроку` rebinding a ByRef argument.
            r#"Функция ПодставитьПараметрыВСтроку(Знач Шаблон, Команда)
	Команда = Новый Структура("Text", "");
	Возврат Шаблон;
КонецФункции
Функция Тест(Соединение)
	Команда = Новый Запрос;
	Результат = ПодставитьПараметрыВСтроку("Пример", Команда);
	Команда.Text = "SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern)";
	Возврат Соединение.Execute(Команда.Text);
КонецФункции
"#,
            // Non-Query `УстановитьПараметр` rebinding a ByRef argument.
            r#"Функция Тест(Объект, Соединение)
	Команда = Новый Запрос;
	Объект.УстановитьПараметр("Ключ", Команда);
	Команда.Text = "SELECT Name FROM Employees WHERE Name LIKE UPPER(Pattern)";
	Возврат Соединение.Execute(Команда.Text);
КонецФункции
"#,
        ] {
            let hits = check_hir_diagnostic(code)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::IncorrectUseLikeInQuery)
                .count();
            assert_eq!(hits, 0, "receiver was invalidated before foreign SQL:\n{code}");
        }
    }

    #[test]
    fn form_attribute_and_inactive_preproc_local_still_escape() {
        let form_src = "&НаКлиенте\nПроцедура Подготовить()\n\tТекстЗапроса = \"ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало\";\n\tКопия = СтрЗаменить(ТекстЗапроса, \"NULL\", \"&Маска\");\nКонецПроцедуры\n&НаКлиенте\nФункция Прочитать()\n\tВозврат ТекстЗапроса;\nКонецФункции\n";
        let form_xml = r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.10"><Attributes><Attribute name="ТекстЗапроса" id="1"/></Attributes></Form>"#;
        let form_hits = crate::test_utils::check_form_with_form_xml(form_src, form_xml)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseLikeInQuery)
            .count();
        assert_eq!(form_hits, 1, "form attribute write escapes to other form methods");

        let app_src = "Перем Текст;\nПроцедура Подготовить()\n#Если Сервер Тогда\n\tПерем Текст;\n#КонецЕсли\n\tТекст = \"ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало\";\n\tКопия = СтрЗаменить(Текст, \"NULL\", \"&Маска\");\nКонецПроцедуры\n";
        let app_hits = crate::test_utils::check_cfe_at_with_db(
            "Ext/ManagedApplicationModule.bsl",
            app_src,
            test_fixture::CfeFixtureBuilder::new("").build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        )
        .into_iter()
        .filter(|d| d.code == DiagnosticCode::IncorrectUseLikeInQuery)
        .count();
        assert_eq!(app_hits, 1, "inactive #Если Сервер VarDecl must not hide module variable");
    }

    #[test]
    fn type_ctor_string_wrapper_and_unread_query_sink() {
        // Dynamic `Новый(Тип("Запрос"))` tracks `.Текст` rewrites.
        let type_ctor = r#"Функция Тест()
	З = Новый(Тип("Запрос"));
	З.Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	З.Текст = СтрЗаменить(З.Текст, "NULL", "&Маска");
	Возврат З;
КонецФункции
"#;
        assert_eq!(
            check_hir_diagnostic(type_ctor)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::IncorrectUseLikeInQuery)
                .count(),
            0
        );

        // Platform `Строка(Т)` on a proven string preserves its origin before `СтрЗаменить`.
        let string_wrap = r#"Функция Тест()
	Т = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Возврат Новый Запрос(СтрЗаменить(Строка(Т), "NULL", "&Маска"));
КонецФункции
"#;
        assert_eq!(
            check_hir_diagnostic(string_wrap)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::IncorrectUseLikeInQuery)
                .count(),
            0
        );

        // Reading `.Текст` on a ternary of local `Query` vars does not alias them.
        let ternary_text_read = r#"Функция Тест(Флаг)
	Первый = Новый Запрос("ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало");
	Второй = Новый Запрос("ВЫБРАТЬ 1 КАК Номер");
	Возврат СтрЗаменить(?(Флаг, Первый, Второй).Текст, "NULL", "&Маска");
КонецФункции
"#;
        assert_eq!(
            check_hir_diagnostic(ternary_text_read)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::IncorrectUseLikeInQuery)
                .count(),
            0
        );

        // Unread dead `Query` receiving an unmodified template still reports even if another copy
        // was rewritten.
        let unread_dead_query = r#"Процедура Тест()
	Текст = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Т2 = СтрЗаменить(Текст, "NULL", "&Маска");
	З = Новый Запрос(Текст);
КонецПроцедуры
"#;
        assert_eq!(
            check_hir_diagnostic(unread_dead_query)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::IncorrectUseLikeInQuery)
                .count(),
            1
        );
    }

    #[test]
    fn query_text_flow_boundary_regressions() {
        let count_code = |code: &str| {
            check_hir_diagnostic(code)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::IncorrectUseLikeInQuery)
                .count()
        };

        // Adjacent non-overlapping replacement right after `NULL` must not suppress LIKE.
        assert_eq!(
            count_code(
                r#"Функция Тест()
	Т = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Возврат СтрЗаменить(Т, " КАК Совпало", " КАК Флаг");
КонецФункции
"#
            ),
            1
        );

        // Rewriting only one of two identical `ПОДОБНО NULL` spans leaves the other reported.
        assert_eq!(
            count_code(
                r#"Функция Тест()
	Т = "ВЫБРАТЬ &А ПОДОБНО NULL КАК Первое, &Б ПОДОБНО NULL КАК Второе";
	Возврат СтрЗаменить(Т, "&А ПОДОБНО NULL", "&А ПОДОБНО &Маска");
КонецФункции
"#
            ),
            1
        );

        // Exception raised in `Если` condition inside `Попытка` reaches `Исключение`.
        assert_eq!(
            count_code(
                r#"Функция Тест(Делитель)
	Т = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Попытка
		Если 1 / Делитель > 0 Тогда
			Т = СтрЗаменить(Т, "NULL", "&Маска");
		КонецЕсли;
	Исключение
		Возврат Т;
	КонецПопытки;
	Возврат СтрЗаменить(Т, "NULL", "&Маска");
КонецФункции
"#
            ),
            1
        );

        // Non-path `Query` base under `.Параметры` evaluates its constructor `СтрЗаменить`.
        assert_eq!(
            count_code(
                r#"Процедура Тест()
	К = (Новый Запрос(СтрЗаменить("ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало", "NULL", "&Маска"))).Параметры.Количество();
КонецПроцедуры
"#
            ),
            0
        );

        // Write-only `З.Текст = Т` does not count as reading `З.Текст`, so unread `З` escapes `Т`.
        assert_eq!(
            count_code(
                r#"Процедура Тест()
	Т = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Т2 = СтрЗаменить(Т, "NULL", "&Маска");
	З = Новый Запрос;
	З.Текст = Т;
КонецПроцедуры
"#
            ),
            1
        );

        // Short-circuited `Ложь И ...` does not evaluate its RHS and does not escape `Т`.
        assert_eq!(
            count_code(
                r#"Функция Тест()
	Т = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Если Ложь И Проверить(Т) Тогда
		Сообщить(Т);
	КонецЕсли;
	Возврат СтрЗаменить(Т, "NULL", "&Маска");
КонецФункции
"#
            ),
            0
        );

        // Case-folded `СтрЗаменить(НРег(Т), "null", "&Маска")` still matches `ПОДОБНО NULL`.
        assert_eq!(
            count_code(
                r#"Функция Тест()
	Т = "ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало";
	Возврат СтрЗаменить(НРег(Т), "null", "&Маска");
КонецФункции
"#
            ),
            0
        );
    }

    fn count(pattern: &str) -> usize {
        let code = format!(
            "Функция ЗапросПоиска()\n\tВозврат \"ВЫБРАТЬ Книги.Название ИЗ Справочник.Книги КАК Книги ГДЕ Книги.Название ПОДОБНО {pattern}\";\nКонецФункции\n"
        );
        check_hir_diagnostic(&code)
            .into_iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::IncorrectUseLikeInQuery)
            .count()
    }
}
