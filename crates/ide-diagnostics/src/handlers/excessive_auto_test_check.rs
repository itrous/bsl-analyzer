use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use hir::LocalRange;
use stdx::case::eq_ignore_case;
use syntax::ast_utils::field_tail_name_token;
use syntax::{SyntaxKind, SyntaxNode, TextRange};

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

/// Method name and the literal it is checked with: `Свойство` goes with
/// `"АвтоТест"`, `Property` with `"AutoTest"`.
const PROPERTY_CHECKS: [(&str, &str); 2] =
    [("Свойство", r#""АвтоТест""#), ("Property", r#""AutoTest""#)];

fn autotest_literal(node: &SyntaxNode) -> Option<&'static str> {
    if node.kind() != SyntaxKind::LITERAL {
        return None;
    }
    let token = node.first_token()?;
    if token.kind() != SyntaxKind::STRING {
        return None;
    }
    PROPERTY_CHECKS.iter().map(|(_, literal)| *literal).find(|literal| token.text() == *literal)
}

/// The grammar wraps every operand in nested `EXPR` nodes; the operator or
/// the argument list the literal belongs to is the first node above them.
fn owner_above_expr_wrappers(node: &SyntaxNode) -> Option<SyntaxNode> {
    node.ancestors().skip(1).find(|n| n.kind() != SyntaxKind::EXPR)
}

fn has_direct_token(node: &SyntaxNode, kind: SyntaxKind) -> bool {
    node.children_with_tokens().filter_map(|el| el.into_token()).any(|token| token.kind() == kind)
}

fn is_equality_operand(owner: &SyntaxNode) -> bool {
    owner.kind() == SyntaxKind::BINARY_EXPR && has_direct_token(owner, SyntaxKind::EQ)
}

/// A skipped argument leaves only a comma behind, so `Свойство(, "АвтоТест")`
/// has one argument node too; the comma tells it apart.
fn is_sole_argument_of_property_call(owner: &SyntaxNode, literal: &str) -> bool {
    if owner.kind() != SyntaxKind::ARG_LIST
        || owner.children().count() != 1
        || has_direct_token(owner, SyntaxKind::COMMA)
    {
        return false;
    }
    let Some(call) = owner.parent().filter(|n| n.kind() == SyntaxKind::CALL_EXPR) else {
        return false;
    };
    call.children().next().and_then(|callee| field_tail_name_token(&callee)).is_some_and(|name| {
        PROPERTY_CHECKS
            .iter()
            .any(|(method, expected)| *expected == literal && eq_ignore_case(name.text(), method))
    })
}

/// Comments are trivia tokens, not nodes, so a check written only in a
/// comment never reaches this walk.
fn contains_autotest_check(if_node: &SyntaxNode) -> bool {
    if_node.descendants().any(|node| {
        let Some(literal) = autotest_literal(&node) else {
            return false;
        };
        owner_above_expr_wrappers(&node).is_some_and(|owner| {
            is_equality_operand(&owner) || is_sole_argument_of_property_call(&owner, literal)
        })
    })
}

fn has_only_return_statement(stmt_list: &SyntaxNode) -> bool {
    let statements: Vec<_> = stmt_list
        .children()
        .filter(|n| !matches!(n.kind(), SyntaxKind::WHITESPACE | SyntaxKind::COMMENT))
        .collect();

    statements.len() == 1 && statements[0].kind() == SyntaxKind::RETURN_STMT
}

fn check_if_statement_optimized(
    if_node: &SyntaxNode,
    return_stmts_by_parent: &std::collections::HashMap<syntax::TextSize, Vec<SyntaxNode>>,
) -> Option<TextRange> {
    let stmt_list_candidate = if_node.children().find(|n| n.kind() == SyntaxKind::STMT_LIST);

    if stmt_list_candidate.is_none()
        || !has_only_return_statement(stmt_list_candidate.as_ref().unwrap())
    {
        let has_error = if_node.children().any(|n| n.kind() == SyntaxKind::ERROR);

        if has_error {
            let if_range = if_node.text_range();
            let return_count = return_stmts_by_parent
                .values()
                .flatten()
                .filter(|r| if_range.contains_range(r.text_range()))
                .count();

            if return_count != 1 {
                return None;
            }

            if contains_autotest_check(if_node) {
                return Some(if_node.text_range());
            }
        }
        return None;
    }

    if contains_autotest_check(if_node) {
        return Some(if_node.text_range());
    }

    None
}

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::ExcessiveAutoTestCheck;

    if ctx.is_disabled_with_metadata(code) {
        return;
    }

    let mut diagnostics = Vec::new();

    let mut if_stmts = Vec::new();
    let mut return_stmts_by_parent = std::collections::HashMap::new();

    for node in ctx.nodes() {
        match node.kind() {
            SyntaxKind::IF_STMT => {
                if_stmts.push(node);
            }
            SyntaxKind::RETURN_STMT => {
                if let Some(parent) = node.parent() {
                    return_stmts_by_parent
                        .entry(parent.text_range().start())
                        .or_insert_with(Vec::new)
                        .push(node);
                }
            }
            _ => {}
        }
    }

    for if_node in if_stmts {
        if let Some(range) = check_if_statement_optimized(&if_node, &return_stmts_by_parent) {
            diagnostics.push(Diagnostic {
                code,
                message: "Избыточная проверка устаревшего параметра 'АвтоТест'".to_string(),
                severity: ctx.severity(code),
                range: LocalRange::of_detached_node(range),
                tags: ctx.tags(code),
                fixes: vec![],
            });
        }
    }

    acc.extend(diagnostics);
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
