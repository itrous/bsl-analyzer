use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use hir::{
    BinaryOp, Body, BodySourceMap, Expr, ExprId, ExprIdx, IdConversion, Literal, LocalRange, Stmt,
    StmtId, StmtIdx,
};
use stdx::case::eq_ignore_case;
use syntax::ast_utils::significant_tokens;
use syntax::{SyntaxKind, SyntaxNode};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Minor,
    scope: DiagnosticScope::All,
    modules: &[
        bsl_metadata::ModuleType::FormModule,
        bsl_metadata::ModuleType::ObjectModule,
        bsl_metadata::ModuleType::RecordSetModule,
        bsl_metadata::ModuleType::CommonModule,
    ],
    minutes_to_fix: 1,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Deprecated],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

const PROPERTY_CHECKS: [(&str, &str); 2] = [("Свойство", "АвтоТест"), ("Property", "AutoTest")];

fn autotest_literal(
    body: &Body,
    source_map: &BodySourceMap,
    expr: ExprIdx,
) -> Option<&'static str> {
    let Expr::Literal(Literal::String(value)) = body.expr_idx(expr) else {
        return None;
    };
    let literal =
        PROPERTY_CHECKS.iter().map(|(_, literal)| *literal).find(|literal| value == literal)?;
    // shortcut: HIR lowering still reads only the first token of adjacent BSL 4.3.6
    // string segments, so reject multi-segment literals by source byte length;
    // remove once #1270 unifies adjacent string literal decoding in syntax/hir-def.
    let range = source_map.expr_range(ExprId::from_idx(expr))?;
    (usize::from(range.in_root().len()) == literal.len() + 2).then_some(literal)
}

fn is_property_check(body: &Body, source_map: &BodySourceMap, method: &str, arg: ExprIdx) -> bool {
    let Some(literal) = autotest_literal(body, source_map, arg) else {
        return false;
    };
    PROPERTY_CHECKS
        .iter()
        .any(|(name, expected)| *expected == literal && eq_ignore_case(method, name))
}

fn contains_autotest_check(body: &Body, source_map: &BodySourceMap, expr: ExprIdx) -> bool {
    match body.expr_idx(expr) {
        Expr::BinaryOp { lhs, rhs, op } => {
            (*op == BinaryOp::Eq
                && (autotest_literal(body, source_map, *lhs).is_some()
                    || autotest_literal(body, source_map, *rhs).is_some()))
                || contains_autotest_check(body, source_map, *lhs)
                || contains_autotest_check(body, source_map, *rhs)
        }
        Expr::Call { callee, args } => {
            if let [arg] = args.as_ref() {
                if let Expr::Field { field, .. } = body.expr_idx(*callee) {
                    if is_property_check(body, source_map, field.as_str(), *arg) {
                        return true;
                    }
                }
            }
            contains_autotest_check(body, source_map, *callee)
                || args.iter().any(|&arg| contains_autotest_check(body, source_map, arg))
        }
        Expr::MethodCall { receiver, method, args } => {
            if let [arg] = args.as_ref() {
                if is_property_check(body, source_map, method.as_str(), *arg) {
                    return true;
                }
            }
            contains_autotest_check(body, source_map, *receiver)
                || args.iter().any(|&arg| contains_autotest_check(body, source_map, arg))
        }
        Expr::UnaryOp { expr, .. } | Expr::Await { expr } => {
            contains_autotest_check(body, source_map, *expr)
        }
        Expr::Ternary { condition, then_expr, else_expr } => {
            contains_autotest_check(body, source_map, *condition)
                || contains_autotest_check(body, source_map, *then_expr)
                || contains_autotest_check(body, source_map, *else_expr)
        }
        Expr::Index { base, index } => {
            contains_autotest_check(body, source_map, *base)
                || contains_autotest_check(body, source_map, *index)
        }
        Expr::Field { base, .. } => contains_autotest_check(body, source_map, *base),
        Expr::New { args, .. } | Expr::Array(args) => {
            args.iter().any(|&arg| contains_autotest_check(body, source_map, arg))
        }
        Expr::Missing | Expr::Literal(_) | Expr::Path(_) => false,
    }
}

fn is_only_return(body: &Body, stmts: &[StmtIdx]) -> bool {
    matches!(stmts, [only] if matches!(body.stmt_idx(*only), Stmt::Return { .. }))
}

/// Extension `#Вставка` blocks between statements are skipped by HIR lowering, so a
/// branch holding `#Вставка ... #КонецВставки Возврат;` still looks like a lone return
/// in HIR; check the branch's `STMT_LIST` directly.
fn branch_has_extension_insert(
    root: &SyntaxNode,
    source_map: &BodySourceMap,
    return_stmt: StmtIdx,
) -> bool {
    let Some(range) = source_map.stmt_range(StmtId::from_idx(return_stmt)) else {
        return false;
    };
    let Some(stmt_list) = root
        .token_at_offset(range.in_root().start())
        .right_biased()
        .and_then(|tok| tok.parent_ancestors().find(|n| n.kind() == SyntaxKind::STMT_LIST))
    else {
        return false;
    };
    stmt_list.children().any(|child| {
        child.kind() == SyntaxKind::PRE_INSERT_DIR
            && significant_tokens(&child).any(|tok| {
                !matches!(
                    tok.kind(),
                    SyntaxKind::PRE_INSERT | SyntaxKind::PRE_END_INSERT | SyntaxKind::SEMICOLON
                )
            })
    })
}

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::ExcessiveAutoTestCheck;

    if ctx.is_disabled_with_metadata(code) {
        return;
    }

    let body = ctx.body();
    let source_map = ctx.source_map();
    let root = ctx.root();

    for (stmt_id, stmt) in body.stmts_iter() {
        let Stmt::If(if_stmt) = stmt else {
            continue;
        };
        let has_excessive_branch =
            std::iter::once((if_stmt.condition, if_stmt.then_branch.as_ref()))
                .chain(if_stmt.elsif_branches.iter().map(|(cond, branch)| (*cond, branch.as_ref())))
                .any(|(cond, branch)| {
                    is_only_return(body, branch)
                        && !body.is_torn_expression(ExprId::from_idx(cond))
                        && contains_autotest_check(body, source_map, cond)
                        && !branch_has_extension_insert(root, source_map, branch[0])
                });
        if !has_excessive_branch {
            continue;
        }
        let Some(range) = source_map.stmt_range(stmt_id) else {
            continue;
        };
        acc.push(Diagnostic {
            code,
            message: "Избыточная проверка устаревшего параметра 'АвтоТест'".to_string(),
            severity: ctx.severity(code),
            range,
            tags: ctx.tags(code),
            fixes: vec![],
        });
    }
}

#[cfg(test)]
mod tests {
    use super::check_body;
    use crate::test_utils::*;
    use expect_test::expect;

    fn check(code: &str, expected: expect_test::Expect) {
        let diagnostics = check_body_diagnostic(code, check_body);
        expected.assert_eq(&format_diags(code, &diagnostics));
    }

    fn findings_for_condition(procedure_header: &str, condition: &str, end: &str) -> usize {
        let code = format!(
            "{procedure_header}\n\tЕсли {condition} Тогда\n\t\tВозврат;\n\tКонецЕсли;\n{end}\n"
        );
        check_body_diagnostic(&code, check_body).len()
    }

    #[test]
    fn test_check_is_found_regardless_of_spaces_case_and_operand_order() {
        for condition in [
            r#"Параметры.Свойство("АвтоТест")"#,
            r#"Параметры.Свойство( "АвтоТест" )"#,
            r#"Параметры.свойство("АвтоТест")"#,
            r#"ДанныеЗаполнения = "АвтоТест""#,
            r#""АвтоТест" = ДанныеЗаполнения"#,
        ] {
            let found = findings_for_condition(
                "Процедура ОбработкаЗаполнения(Параметры, ДанныеЗаполнения)",
                condition,
                "КонецПроцедуры",
            );
            assert_eq!(found, 1, "{condition}");
        }
    }

    #[test]
    fn test_english_check_is_found_regardless_of_spaces_case_and_operand_order() {
        for condition in [
            r#"Parameters.Property("AutoTest")"#,
            r#"Parameters.Property( "AutoTest" )"#,
            r#"Parameters.PROPERTY("AutoTest")"#,
            r#"FillingData = "AutoTest""#,
            r#""AutoTest" = FillingData"#,
        ] {
            let found = findings_for_condition(
                "Procedure Filling(Parameters, FillingData)",
                condition,
                "EndProcedure",
            );
            assert_eq!(found, 1, "{condition}");
        }
    }

    #[test]
    fn test_check_inside_compound_condition() {
        let code = r#"Процедура ОбработкаЗаполнения(Параметры, ДанныеЗаполнения, Отказ)
	Если Параметры.Свойство("АвтоТест") И Не Отказ Тогда
		Возврат;
	КонецЕсли;
	Если Отказ Или "АвтоТест" = ДанныеЗаполнения Тогда
		Возврат;
	КонецЕсли;
КонецПроцедуры
"#;
        check(
            code,
            expect![[r#"
            ExcessiveAutoTestCheck @ 2:2..4:12
              message: Избыточная проверка устаревшего параметра 'АвтоТест'
              severity: Information
            ExcessiveAutoTestCheck @ 5:2..7:12
              message: Избыточная проверка устаревшего параметра 'АвтоТест'
              severity: Information"#]],
        );
    }

    #[test]
    fn test_not_equal_comparison_is_silent() {
        let code = r#"Процедура ОбработкаЗаполнения(ДанныеЗаполнения)
	Если ДанныеЗаполнения <> "АвтоТест" Тогда
		Возврат;
	КонецЕсли;
КонецПроцедуры
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn test_check_mentioned_only_in_comment_is_silent() {
        let code = r#"Процедура ОбработкаЗаполнения(Параметры, Отказ)
	Если Отказ Тогда // Параметры.Свойство("АвтоТест")
		Возврат;
	КонецЕсли;
КонецПроцедуры
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn test_check_outside_if_condition_is_silent() {
        let code = r#"Функция Проверить(Отказ, Параметры, Режим)
	Если Отказ Тогда
		Возврат;
	ИначеЕсли "АвтоТест" = Режим Тогда
		Сообщить(Режим);
	КонецЕсли;
	Если Отказ Тогда
		Возврат;
	Иначе
		Флаг = (Режим = "АвтоТест");
	КонецЕсли;
	Если Отказ Тогда
		Возврат Параметры.Свойство("АвтоТест");
	КонецЕсли;
КонецФункции
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn test_adjacent_string_literal_is_silent() {
        for condition in [
            r#"Параметры.Свойство("АвтоТест" "Архив")"#,
            "Параметры.Свойство(\"АвтоТест\"\n\t\"Копия\")",
            r#"ДанныеЗаполнения = "АвтоТест" "Копия""#,
            r#"Параметры.Property("AutoTest" "X")"#,
        ] {
            let found = findings_for_condition(
                "Процедура ОбработкаЗаполнения(Параметры, ДанныеЗаполнения)",
                condition,
                "КонецПроцедуры",
            );
            assert_eq!(found, 0, "{condition}");
        }
    }

    #[test]
    fn test_parenthesized_literal_is_found() {
        for condition in [
            r#"ДанныеЗаполнения = ("АвтоТест")"#,
            r#"(("АвтоТест")) = ДанныеЗаполнения"#,
            r#"Параметры.Свойство(("АвтоТест"))"#,
        ] {
            let found = findings_for_condition(
                "Процедура ОбработкаЗаполнения(Параметры, ДанныеЗаполнения)",
                condition,
                "КонецПроцедуры",
            );
            assert_eq!(found, 1, "{condition}");
        }
    }

    #[test]
    fn test_extension_deleted_argument_is_ignored() {
        let code = r#"&ИзменениеИКонтроль("Проверить")
Процедура Расш_Проверить(Параметры)
	Если Параметры.Свойство(
	#Удаление
		"Архив"
	#КонецУдаления
	#Вставка
		"АвтоТест"
	#КонецВставки
	) Тогда
		Возврат;
	КонецЕсли;
КонецПроцедуры
"#;
        check(
            code,
            expect![[r#"
            ExcessiveAutoTestCheck @ 3:2..12:12
              message: Избыточная проверка устаревшего параметра 'АвтоТест'
              severity: Information"#]],
        );
    }

    #[test]
    fn test_elsif_branch_with_own_check_and_return_is_found() {
        let code = r#"Процедура ОбработкаЗаполнения(Параметры, Отказ)
	Если Отказ Тогда
		Возврат;
	ИначеЕсли Параметры.Свойство("АвтоТест") Тогда
		Возврат;
	КонецЕсли;
КонецПроцедуры
"#;
        check(
            code,
            expect![[r#"
            ExcessiveAutoTestCheck @ 2:2..6:12
              message: Избыточная проверка устаревшего параметра 'АвтоТест'
              severity: Information"#]],
        );
    }

    #[test]
    fn test_torn_adjacent_string_literal_is_silent() {
        let code = "&ИзменениеИКонтроль(\"Проверить\")\nПроцедура Расш_Проверить(Режим)\n\tЕсли \"АвтоТест\" \"Архив\n#Вставка\n|Копия\n#КонецВставки\n|Хвост\" = Режим Тогда\n\t\tВозврат;\n\tКонецЕсли;\nКонецПроцедуры\n";
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn test_branch_with_extension_insert_before_return_is_silent() {
        let code = r#"&ИзменениеИКонтроль("Проверить")
Процедура Расш_Проверить(Параметры)
	Если Параметры.Свойство("АвтоТест") Тогда
		#Вставка
		Сообщить("Запуск теста");
		#КонецВставки
		Возврат;
	КонецЕсли;
КонецПроцедуры
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn test_branch_with_comment_only_extension_insert_is_found() {
        let code = r#"&ИзменениеИКонтроль("Проверить")
Процедура Расш_Проверить(Параметры)
	Если Параметры.Свойство("АвтоТест") Тогда
		#Вставка
		// Причина раннего выхода
		#КонецВставки
		Возврат;
	КонецЕсли;
КонецПроцедуры
"#;
        check(
            code,
            expect![[r#"
            ExcessiveAutoTestCheck @ 3:2..8:12
              message: Избыточная проверка устаревшего параметра 'АвтоТест'
              severity: Information"#]],
        );
    }

    #[test]
    fn test_torn_conditional_condition_is_silent() {
        let code = r#"Процедура Проверить(Параметры, Значение)
	Если Параметры.Свойство(
#Если Сервер Тогда
		"АвтоТест"
#Иначе
		"Архив"
#КонецЕсли
#Если Не ТонкийКлиент Тогда
		, Значение
#КонецЕсли
	) Тогда
		Возврат;
	КонецЕсли;
КонецПроцедуры
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn test_skipped_or_extra_property_argument_is_silent() {
        for condition in [
            r#"Параметры.Свойство(, "АвтоТест")"#,
            r#"Параметры.Свойство("АвтоТест", )"#,
            r#"Параметры.Свойство("АвтоТест", Значение)"#,
        ] {
            let found = findings_for_condition(
                "Процедура ОбработкаЗаполнения(Параметры, Значение)",
                condition,
                "КонецПроцедуры",
            );
            assert_eq!(found, 0, "{condition}");
        }
    }

    #[test]
    fn test_branch_with_useful_action_is_silent() {
        let code = r#"&НаСервере
Процедура ПриСозданииНаСервере(Отказ, СтандартнаяОбработка)
	Если Параметры.Свойство("АвтоТест") Тогда
		ЗаполнитьДемоДанными();
		Возврат;
	КонецЕсли;
	ЗагрузитьГрафикПолива();
КонецПроцедуры
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn test_russian_property() {
        let code = r#"&НаСервере
Процедура ПриСозданииНаСервере(Отказ, СтандартнаяОбработка)
	Если Параметры.Свойство("АвтоТест") Тогда
		Возврат;
	КонецЕсли;
	ЗагрузитьГрафикПолива();
КонецПроцедуры
"#;
        check(
            code,
            expect![[r#"
            ExcessiveAutoTestCheck @ 3:2..5:12
              message: Избыточная проверка устаревшего параметра 'АвтоТест'
              severity: Information"#]],
        );
    }

    #[test]
    fn test_russian_property_on_other_structure_with_blank_lines() {
        let code = r#"Процедура ПодготовитьСмену(НастройкиСмены)

	// Служебная проверка для запуска без интерфейса

	Если НастройкиСмены.Свойство("АвтоТест") Тогда

		Возврат;

	КонецЕсли;

	НастройкиСмены.Вставить("Начало", ТекущаяДата());
КонецПроцедуры
"#;
        check(
            code,
            expect![[r#"
            ExcessiveAutoTestCheck @ 5:2..9:12
              message: Избыточная проверка устаревшего параметра 'АвтоТест'
              severity: Information"#]],
        );
    }

    #[test]
    fn test_russian_equality() {
        let code = r#"Процедура ОбработкаЗаполнения(ДанныеЗаполнения, ТекстЗаполнения, СтандартнаяОбработка)
	Если ДанныеЗаполнения = "АвтоТест" Тогда
		Возврат;
	КонецЕсли;
	Ответственный = ПользователиКлиентСервер.ТекущийПользователь();
КонецПроцедуры
"#;
        check(
            code,
            expect![[r#"
            ExcessiveAutoTestCheck @ 2:2..4:12
              message: Избыточная проверка устаревшего параметра 'АвтоТест'
              severity: Information"#]],
        );
    }

    #[test]
    fn test_english_property_with_annotation() {
        let code = r#"&AtServer
Procedure OnCreateAtServer(Cancel, StandardProcessing)

	If Parameters.Property("AutoTest") Then
		Return;
	EndIf;

	LoadSchedule();
EndProcedure
"#;
        check(
            code,
            expect![[r#"
            ExcessiveAutoTestCheck @ 4:2..6:8
              message: Избыточная проверка устаревшего параметра 'АвтоТест'
              severity: Information"#]],
        );
    }

    #[test]
    fn test_english_equality() {
        let code = r#"Procedure Filling(FillingData, StandardProcessing)
	If FillingData = "AutoTest" Then

		Return;

	EndIf;
EndProcedure
"#;
        check(
            code,
            expect![[r#"
            ExcessiveAutoTestCheck @ 2:2..6:8
              message: Избыточная проверка устаревшего параметра 'АвтоТест'
              severity: Information"#]],
        );
    }

    #[test]
    fn test_english_branch_with_useful_action_is_silent() {
        let code = r#"Procedure PrepareShift(ShiftSettings)
	If ShiftSettings.Property("AutoTest") Then
		ShiftSettings.Delete("AutoTest");
		Return;
	EndIf;
EndProcedure
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn test_no_return_no_error() {
        let code = r#"Процедура ПодготовитьСмену(НастройкиСмены)
	Если НастройкиСмены.Свойство("АвтоТест") Тогда
		НастройкиСмены.Удалить("АвтоТест");
	КонецЕсли;
КонецПроцедуры
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn test_no_autotest_check() {
        let code = r#"Процедура ПодготовитьСмену(НастройкиСмены)
	Если НастройкиСмены.Свойство("Ночная") Тогда
		Возврат;
	КонецЕсли;
КонецПроцедуры
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn test_top_level_if_not_in_procedure() {
        let code = r#"Если НеЗапускать Тогда

	Возврат;

КонецЕсли;
"#;
        check(code, expect![[r#""#]]);
    }
}
