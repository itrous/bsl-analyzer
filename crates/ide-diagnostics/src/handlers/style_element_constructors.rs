use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use hir::{Body, Expr, ExprId, IdConversion, LocalRange, Name, Stmt};
use stdx::case::eq_ignore_case;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Minor,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Badpractice],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "warning",
};

pub fn from_hir(
    type_name: &str,
    range: LocalRange,
    ctx: &BodyContext,
) -> Option<Diagnostic<LocalRange>> {
    let code = DiagnosticCode::StyleElementConstructors;

    if ctx.is_disabled_with_metadata(code) {
        return None;
    }
    let constructor = ctx.body().exprs_iter().find_map(|(id, expr)| {
        let here = matches!(expr, Expr::New { .. }) && ctx.source_map().expr_range(id)? == range;
        here.then_some(id)
    });
    if constructor.is_some_and(|new| {
        is_computed_color(ctx.body(), new, type_name) || decorates_spreadsheet(ctx, new)
    }) {
        return None;
    }

    Some(Diagnostic {
        code,
        message: format!("Замените конструктор {} на получение элемента стиля", type_name),
        severity: ctx.severity(code),
        range,
        tags: ctx.tags(code),
        fixes: vec![],
    })
}

/// A color whose components the program computes, `Новый Цвет(Красный, Зеленый, Синий)`, is a
/// value from the data. A style item is fixed in the configuration and cannot stand for it.
fn is_computed_color(body: &Body, new: ExprId, type_name: &str) -> bool {
    let Expr::New { type_name: spelled, args } = body.expr(new) else { return false };
    if !eq_ignore_case(type_name, "Цвет") && !eq_ignore_case(type_name, "Color") {
        return false;
    }
    // In the string form, `Новый("Цвет", …)`, the first argument is the type name.
    let components = args.get(usize::from(spelled.is_none())..).unwrap_or_default();
    components.iter().any(|arg| !is_constant(body, ExprId::from_idx(*arg)))
}

fn is_constant(body: &Body, expr: ExprId) -> bool {
    match body.expr(expr) {
        Expr::Missing | Expr::Literal(_) => true,
        Expr::UnaryOp { expr, .. } => is_constant(body, ExprId::from_idx(*expr)),
        Expr::BinaryOp { lhs, rhs, .. } => {
            is_constant(body, ExprId::from_idx(*lhs)) && is_constant(body, ExprId::from_idx(*rhs))
        }
        _ => false,
    }
}

/// Whether the value goes to a property of a spreadsheet document and nowhere else: directly or
/// through a local variable. A document is saved to a file and printed, so its look is a part of
/// the data, while style items are for the interface.
fn decorates_spreadsheet(ctx: &BodyContext, new: ExprId) -> bool {
    let body = ctx.body();
    let Some(target) = assigned_to(body, new) else { return false };
    let Expr::Path(variable) = body.expr(target) else {
        return is_spreadsheet_property(ctx, target);
    };
    if is_visible_outside(ctx, variable) {
        return false;
    }
    let mut reads = body
        .exprs_iter()
        .filter(|(id, expr)| {
            matches!(expr, Expr::Path(name) if name.eq_ignore_case(variable))
                && !is_assignment_target(body, *id)
        })
        .peekable();
    reads.peek().is_some()
        && reads.all(|(read, _)| {
            assigned_to(body, read).is_some_and(|target| is_spreadsheet_property(ctx, target))
        })
}

fn is_spreadsheet_property(ctx: &BodyContext, target: ExprId) -> bool {
    let Expr::Field { base, .. } = ctx.body().expr(target) else { return false };
    ctx.infer()
        .type_id_of_expr(ExprId::from_idx(*base))
        .is_some_and(|ty| ctx.kernel_type_is_spreadsheet_part(ty))
}

/// The left side of the assignment that stores the value of `expr`.
fn assigned_to(body: &Body, expr: ExprId) -> Option<ExprId> {
    body.stmts_iter().find_map(|(_, stmt)| match stmt {
        Stmt::Assign { target, value } if yields(body, ExprId::from_idx(*value), expr) => {
            Some(ExprId::from_idx(*target))
        }
        _ => None,
    })
}

/// Whether `expr` is `wanted` itself or a `?(…)` with it in a branch.
fn yields(body: &Body, expr: ExprId, wanted: ExprId) -> bool {
    expr == wanted
        || matches!(body.expr(expr), Expr::Ternary { then_expr, else_expr, .. }
            if yields(body, ExprId::from_idx(*then_expr), wanted)
                || yields(body, ExprId::from_idx(*else_expr), wanted))
}

fn is_assignment_target(body: &Body, expr: ExprId) -> bool {
    body.stmts_iter().any(|(_, stmt)| {
        matches!(stmt, Stmt::Assign { target, .. } if ExprId::from_idx(*target) == expr)
    })
}

/// A parameter hands its value back to the caller, a module variable to the other methods.
fn is_visible_outside(ctx: &BodyContext, name: &Name) -> bool {
    ctx.body().params().any(|param| ctx.body().binding(param).name.eq_ignore_case(name))
        || ctx.interface_variable_named(name).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{check_diagnostics_for, check_diagnostics_snapshot_for};
    use expect_test::expect;

    #[test]
    fn test_style_items_and_other_constructors_are_silent() {
        let code = r#"Процедура ОформитьПоле(Поле)
	Поле.ЦветТекста = ЦветаСтиля.ЦветОсобогоТекста;
	Поле.Шрифт = ШрифтыСтиля.ШрифтЗаголовка;
	Параметры = Новый Структура("Цвет, Шрифт", Поле.ЦветТекста, Поле.Шрифт);
	Отбор = Новый("Массив");
	Текст = Новый ТекстовыйДокумент;
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::StyleElementConstructors,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_direct_constructor_russian() {
        let code = r#"Процедура ОформитьПоле(Поле)
	Поле.ЦветТекста = Новый Цвет(200, 30, 30);
	Поле.Шрифт = Новый Шрифт(, 12, Истина);
	Поле.Рамка = Новый Рамка(ТипРамкиЭлементаУправления.Одинарная, 1);
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::StyleElementConstructors,
            expect![[r#"
                StyleElementConstructors @ 2:20..2:43
                  message: Замените конструктор Цвет на получение элемента стиля
                  severity: Warning
                StyleElementConstructors @ 3:15..3:40
                  message: Замените конструктор Шрифт на получение элемента стиля
                  severity: Warning
                StyleElementConstructors @ 4:15..4:67
                  message: Замените конструктор Рамка на получение элемента стиля
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_string_constructor_russian() {
        let code = r#"ЦветПредупреждения = Новый("Цвет", 250, 180, 0);
ШрифтПримечания = Новый("Шрифт", , 8);
РамкаКарточки = Новый("Рамка", ТипРамкиЭлементаУправления.Двойная);
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::StyleElementConstructors,
            expect![[r#"
                StyleElementConstructors @ 1:22..1:48
                  message: Замените конструктор Цвет на получение элемента стиля
                  severity: Warning
                StyleElementConstructors @ 2:19..2:38
                  message: Замените конструктор Шрифт на получение элемента стиля
                  severity: Warning
                StyleElementConstructors @ 3:17..3:67
                  message: Замените конструктор Рамка на получение элемента стиля
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_english_constructors() {
        let code = r#"Procedure Decorate(Field)
	Field.TextColor = New Color(10, 120, 60);
	Field.Font = New Font(, 10);
	Field.Border = New Border(ControlBorderType.Single);
EndProcedure
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::StyleElementConstructors,
            expect![[r#"
                StyleElementConstructors @ 2:20..2:42
                  message: Замените конструктор Color на получение элемента стиля
                  severity: Warning
                StyleElementConstructors @ 3:15..3:29
                  message: Замените конструктор Font на получение элемента стиля
                  severity: Warning
                StyleElementConstructors @ 4:17..4:53
                  message: Замените конструктор Border на получение элемента стиля
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_auto_value_constructors_are_silent() {
        let code = r#"Процедура СброситьОформление(Надпись, Ячейка)
	Надпись.ЦветТекста = Новый Цвет;
	Надпись.ЦветФона = Новый Цвет();
	Надпись.Шрифт = Новый Шрифт;
	Ячейка.Шрифт = Новый Шрифт();
	Ячейка.ЦветРамки = Новый("Цвет");
	Ячейка.Шрифт = Новый("Шрифт");
	ЗапомнитьОформление(Новый Цвет, Новый Шрифт);
КонецПроцедуры

Procedure ResetLook(Caption)
	Caption.TextColor = New Color;
	Caption.BackColor = New Color();
	Caption.Font = New Font;
	Caption.Font = New("Font");
EndProcedure
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::StyleElementConstructors,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_comparison_operands_are_silent() {
        let code = r#"Функция ЯчейкаОтмечена(Ячейка)
	Если Ячейка.ЦветФона = Новый Цвет(250, 230, 10) Тогда
		Возврат Истина;
	ИначеЕсли Ячейка.ЦветТекста <> Новый Цвет(120, 120, 120) Тогда
		Возврат Ложь;
	КонецЕсли;
	Отметка = (Ячейка.ЦветФона = Новый Цвет(5, 15, 25));
	Возврат Отметка Или Новый Шрифт("Courier New", 11) = Ячейка.Шрифт
		Или Ячейка.ЦветРамки = (Новый("Цвет", 40, 50, 60));
КонецФункции

Function IsMarked(Cell)
	Return Cell.BackColor = New Color(1, 99, 199);
EndFunction
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::StyleElementConstructors,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_ternary_branch_compared_is_silent_but_condition_is_reported() {
        let code = r#"Функция ЯчейкаОтмечена(Ячейка, Выделить, А, Б)
	Если ?(Выделить, Новый Цвет(1, 2, 3), Новый Цвет(4, 5, 6)) = Ячейка.ЦветФона Тогда
		Возврат Истина;
	КонецЕсли;
	Возврат Ячейка.Шрифт <> ?(Выделить, (Новый Шрифт("Arial", 10)), Ячейка.Шрифт)
		Или ?(Новый Цвет(7, 8, 9), А, Б) = А;
КонецФункции
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::StyleElementConstructors,
            expect![[r#"
                StyleElementConstructors @ 6:9..6:28
                  message: Замените конструктор Цвет на получение элемента стиля
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_torn_if_inside_arguments_is_reported() {
        let code = r#"Процедура Оформить(Надпись)
	Надпись.ЦветТекста = Новый Цвет(#Если Сервер Тогда
#Иначе
255, 0, 0
#КонецЕсли);
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::StyleElementConstructors,
            expect![[r#"
                StyleElementConstructors @ 2:23..5:12
                  message: Замените конструктор Цвет на получение элемента стиля
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_constructors_with_values_are_still_reported() {
        let code = r#"Функция ОформитьЯчейку(Надпись, Ячейка, Выделить)
	Надпись.ЦветТекста = Новый Цвет(130, 0, 70);
	Ячейка.Шрифт = Новый Шрифт(, , Истина);
	Ячейка.Шрифт = Новый Шрифт(,);
	Надпись.Рамка = Новый Рамка;
	ЗапомнитьОформление(Новый Цвет(1, 2, 3));
	Ячейка.ЦветФона = ?(Выделить, Новый Цвет(7, 8, 9), Новый Цвет);
	Возврат Новый Color(64, 64, 64);
КонецФункции
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::StyleElementConstructors,
            expect![[r#"
                StyleElementConstructors @ 2:23..2:45
                  message: Замените конструктор Цвет на получение элемента стиля
                  severity: Warning
                StyleElementConstructors @ 3:17..3:40
                  message: Замените конструктор Шрифт на получение элемента стиля
                  severity: Warning
                StyleElementConstructors @ 4:17..4:31
                  message: Замените конструктор Шрифт на получение элемента стиля
                  severity: Warning
                StyleElementConstructors @ 5:18..5:29
                  message: Замените конструктор Рамка на получение элемента стиля
                  severity: Warning
                StyleElementConstructors @ 6:22..6:41
                  message: Замените конструктор Цвет на получение элемента стиля
                  severity: Warning
                StyleElementConstructors @ 7:32..7:51
                  message: Замените конструктор Цвет на получение элемента стиля
                  severity: Warning
                StyleElementConstructors @ 8:10..8:33
                  message: Замените конструктор Color на получение элемента стиля
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_nested_constructors() {
        let code = r#"Настройки = Новый Соответствие;
Настройки.Вставить("Акцент", Новый ХранилищеЗначения(Новый Цвет(0, 90, 160)));
Настройки.Вставить("Подпись", Новый ХранилищеЗначения(Новый("Шрифт", , 9)));
Настройки.Вставить("Окантовка", Новый("ХранилищеЗначения", Новый Рамка(ТипРамкиЭлементаУправления.Выпуклая)));
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::StyleElementConstructors,
            expect![[r#"
                StyleElementConstructors @ 2:54..2:76
                  message: Замените конструктор Цвет на получение элемента стиля
                  severity: Warning
                StyleElementConstructors @ 3:55..3:74
                  message: Замените конструктор Шрифт на получение элемента стиля
                  severity: Warning
                StyleElementConstructors @ 4:60..4:108
                  message: Замените конструктор Рамка на получение элемента стиля
                  severity: Warning"#]],
        );
    }

    /// The constructors the rule reports, in file order.
    fn reported(code: &str) -> Vec<&str> {
        check_diagnostics_for(code, DiagnosticCode::StyleElementConstructors)
            .iter()
            .map(|d| &code[d.range])
            .collect()
    }

    #[test]
    fn the_look_of_a_spreadsheet_document_is_silent() {
        let code = r#"Процедура Вывести(Выделить)
	ТабДок = Новый ТабличныйДокумент;
	Ячейка = ТабДок.Область(1, 1, 1, 1);
	Ячейка.ЦветТекста = Новый Цвет(10, 20, 30);
	Ячейка.Шрифт = Новый("Шрифт", , 9);
	Ячейка.ЦветФона = ?(Выделить, Новый Цвет(1, 2, 3), Новый Цвет(4, 5, 6));
	ТабДок.ВерхнийКолонтитул.Шрифт = Новый Шрифт(, 8);
	ТабДок.ЦветФонаЗаголовков = Новый Цвет(7, 7, 7);
	ШрифтШапки = Новый Шрифт(, , Истина);
	Ячейка.Шрифт = ШрифтШапки;
	ТабДок.Область(2, 1).Шрифт = ШрифтШапки;
КонецПроцедуры

Procedure Print()
	Sheet = New SpreadsheetDocument;
	Sheet.Area(1, 1, 1, 1).TextColor = New Color(10, 20, 30);
EndProcedure
"#;
        assert_eq!(reported(code), Vec::<&str>::new());
    }

    #[test]
    fn a_value_that_also_goes_elsewhere_is_reported() {
        let code = r#"Перем ЦветМодуля;

Процедура Вывести(Надпись, ЦветНаружу)
	ТабДок = Новый ТабличныйДокумент;
	Ячейка = ТабДок.Область(1, 1, 1, 1);
	Надпись.ЦветТекста = Новый Цвет(1, 1, 1);
	Общий = Новый Цвет(2, 2, 2);
	Ячейка.ЦветТекста = Общий;
	Надпись.ЦветТекста = Общий;
	Забытый = Новый Цвет(3, 3, 3);
	ЦветНаружу = Новый Цвет(4, 4, 4);
	Ячейка.ЦветТекста = ЦветНаружу;
	ЦветМодуля = Новый Цвет(5, 5, 5);
	Ячейка.ЦветФона = ЦветМодуля;
КонецПроцедуры
"#;
        assert_eq!(
            reported(code),
            [
                "Новый Цвет(1, 1, 1)",
                "Новый Цвет(2, 2, 2)",
                "Новый Цвет(3, 3, 3)",
                "Новый Цвет(4, 4, 4)",
                "Новый Цвет(5, 5, 5)",
            ]
        );
    }

    #[test]
    fn a_color_computed_from_the_data_is_silent() {
        let code = r#"Функция ЦветИзСтроки(Красный, Зеленый, Синий, Размер)
	Запасной = Новый("Цвет", Красный, 0, 0);
	Если Размер = 0 Тогда
		Возврат Новый Цвет(255, 128 + 1, -0);
	КонецЕсли;
	Крупный = Новый Шрифт(, Размер);
	Возврат Новый Цвет(Красный, Зеленый, Синий);
КонецФункции
"#;
        assert_eq!(reported(code), ["Новый Цвет(255, 128 + 1, -0)", "Новый Шрифт(, Размер)"]);
    }
}
