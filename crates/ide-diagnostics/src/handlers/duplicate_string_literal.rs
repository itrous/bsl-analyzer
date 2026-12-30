use crate::define_metadata;
use crate::metadata::*;
use crate::{AnalysisContext, BodyContext, Diagnostic, DiagnosticCode, DiagnosticsContext};
use hir::LocalRange;
use ide_db::TextRange;
use std::collections::{HashMap, HashSet};
use stdx::case::CaseExt;
use syntax::ast_utils::{active_children, active_children_with_tokens};
use syntax::{SyntaxKind, SyntaxNode};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Minor,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 1,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Badpractice],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    parameters: &[
        RuleParameter::non_negative("allowedNumberCopies"),
        RuleParameter::boolean("analyzeFile"),
        RuleParameter::boolean("caseSensitive"),
        RuleParameter::non_negative("minTextLength"),
        RuleParameter::text_list("excludedMethods"),
    ],
};

/// Файловый вход: только свод по файлу (`analyzeFile=true`). Область по
/// умолчанию — метод, и её считает [`check_body`] по отсоединённому корню:
/// файловая проверка при `analyzeFile=false` молчит, иначе находки
/// удвоились бы.
pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::DuplicateStringLiteral;
    if ctx.is_disabled_with_metadata(code) || !Config::from_context(ctx).analyze_file {
        return Vec::new();
    }
    check_file(ctx)
}

/// Прежний файловый алгоритм в обоих режимах: эталон для проверки сборки
/// по методам и тело файлового входа при `analyzeFile=true`.
pub(crate) fn check_file(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let _span = tracing::debug_span!("DuplicateStringLiteral::check").entered();
    let code = DiagnosticCode::DuplicateStringLiteral;

    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let config = Config::from_context(ctx);

    let parse = ctx.parse();
    let root = parse.syntax_node();

    let scopes = find_scopes(&root, config.analyze_file);
    let mut diagnostics = Vec::new();

    for scope in scopes {
        let groups = collect_strings(&scope, &config);
        diagnostics.extend(report_duplicates(groups, &config, code, ctx, |range| range));
    }

    tracing::debug!(count = diagnostics.len(), "DuplicateStringLiteral diagnostics found");
    diagnostics
}

/// Область по умолчанию — метод: литералы тела и их вызовы-исключения лежат
/// в узле метода, позиций проверка не читает, так что отсоединённый корень
/// даёт ровно то, что дал бы обход файла по этому методу. Модульный код в
/// этом режиме не судится, а при `analyzeFile=true` свод делает файл.
pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::DuplicateStringLiteral;
    if ctx.is_module_code() || ctx.is_disabled_with_metadata(code) {
        return;
    }
    let config = Config::from_context(ctx);
    if config.analyze_file {
        return;
    }
    let groups = collect_strings(ctx.root(), &config);
    acc.extend(report_duplicates(groups, &config, code, ctx, LocalRange::of_detached_node));
}

#[derive(Debug, Clone)]
struct Config {
    allowed_number_copies: usize,
    analyze_file: bool,
    case_sensitive: bool,
    min_text_length: usize,
    excluded_methods: Vec<String>,
}

impl Config {
    fn from_context(ctx: &AnalysisContext) -> Self {
        let code = DiagnosticCode::DuplicateStringLiteral;

        let mut allowed = ctx.config_int(code, "allowedNumberCopies", 2) as usize;
        if allowed < 1 {
            tracing::warn!("allowedNumberCopies < 1 ({}), resetting to default (2)", allowed);
            allowed = 2;
        }

        let analyze_file = ctx.config_bool(code, "analyzeFile", false);

        let case_sensitive = ctx.config_bool(code, "caseSensitive", false);

        let min_length = ctx.config_int(code, "minTextLength", 5) as usize;
        let min_text_length = min_length.max(5);

        let excluded_methods = ctx
            .config
            .get_string_array(code, "excludedMethods")
            .unwrap_or_else(|| {
                vec![
                    "Тип".to_string(),
                    "Type".to_string(),
                    "ОписаниеТипов".to_string(),
                    "TypeDescription".to_string(),
                ]
            })
            .iter()
            .map(|s| s.fold_lower())
            .collect();

        tracing::debug!(
            allowed_number_copies = allowed,
            analyze_file = analyze_file,
            case_sensitive = case_sensitive,
            min_text_length = min_text_length,
            ?excluded_methods,
            "Config loaded"
        );

        Self {
            allowed_number_copies: allowed,
            analyze_file,
            case_sensitive,
            min_text_length,
            excluded_methods,
        }
    }
}

fn find_scopes(root: &SyntaxNode, analyze_file: bool) -> Vec<SyntaxNode> {
    if analyze_file {
        return vec![root.clone()];
    }

    root.descendants()
        .filter(|n| matches!(n.kind(), SyntaxKind::PROCEDURE_DEF | SyntaxKind::FUNCTION_DEF))
        .collect()
}

fn collect_strings(
    scope: &SyntaxNode,
    config: &Config,
) -> HashMap<String, Vec<(String, TextRange)>> {
    let mut groups: HashMap<String, Vec<(String, TextRange)>> = HashMap::new();
    let mut format_masks: HashSet<TextRange> = HashSet::new();
    let mut string_count = 0;

    for node in scope.descendants() {
        if node.kind() == SyntaxKind::CALL_EXPR {
            if let Some(mask_arg) = format_mask_arg(&node) {
                collect_format_mask_literals(mask_arg, &mut format_masks);
            }
            continue;
        }

        if node.kind() == SyntaxKind::LITERAL {
            let has_string = node.children_with_tokens().any(|elem| {
                elem.as_token()
                    .map(|t| {
                        matches!(
                            t.kind(),
                            SyntaxKind::STRING
                                | SyntaxKind::STRING_START
                                | SyntaxKind::STRING_TAIL
                                | SyntaxKind::STRING_PART
                        )
                    })
                    .unwrap_or(false)
            });

            if !has_string {
                continue;
            }

            if !config.excluded_methods.is_empty()
                && is_excluded_call_argument(&node, &config.excluded_methods)
            {
                continue;
            }

            string_count += 1;
            let text = node.text().to_string();

            tracing::trace!(
                text = %text,
                len = text.chars().count(),
                min_len = config.min_text_length,
                "Found string literal"
            );

            if text.chars().count() < config.min_text_length {
                tracing::trace!("Filtered by min_text_length");
                continue;
            }

            if !format_masks.is_empty() && format_masks.contains(&node.text_range()) {
                continue;
            }

            let key = if config.case_sensitive { text.clone() } else { text.fold_lower() };

            groups.entry(key).or_default().push((text, node.text_range()));
        }
    }

    tracing::debug!(string_count = string_count, groups = groups.len(), "Collected strings");

    groups
}

fn report_duplicates<R: Copy>(
    groups: HashMap<String, Vec<(String, TextRange)>>,
    config: &Config,
    code: DiagnosticCode,
    ctx: &AnalysisContext,
    range: impl Fn(TextRange) -> R,
) -> Vec<Diagnostic<R>> {
    let mut diagnostics = Vec::new();

    for (_, occurrences) in groups {
        if occurrences.len() > config.allowed_number_copies {
            let (first_text, first_range) = &occurrences[0];

            let message = format!(
                "Необходимо избавиться от многократного использования строкового литерала \"{}\"",
                first_text
            );

            diagnostics.push((
                *first_range,
                Diagnostic {
                    code,
                    message,
                    severity: ctx.severity(code),
                    range: range(*first_range),
                    tags: ctx.tags(code),
                    fixes: vec![],
                },
            ));
        }
    }

    // The groups map iterates in hash order, which varies run to run; emit in source
    // order (position of each literal's first occurrence) so the output is stable.
    diagnostics.sort_by_key(|(range, _)| (range.start(), range.end()));

    diagnostics.into_iter().map(|(_, diagnostic)| diagnostic).collect()
}

// shortcut: syntactic match like `excludedMethods` (does not distinguish a bare user-defined
// `Format` shadowing the global builtin), upgrade to semantic resolution only if real false negatives appear.
fn format_mask_arg(call: &SyntaxNode) -> Option<SyntaxNode> {
    let mut call_children = active_children(call);
    let callee = call_children.next().filter(|n| n.kind() == SyntaxKind::IDENT)?;
    let arg_list = call_children.next().filter(|n| n.kind() == SyntaxKind::ARG_LIST)?;
    if call_children.next().is_some() {
        return None;
    }
    let ident = callee.first_token().filter(|t| t.kind() == SyntaxKind::IDENT)?;
    let name = ident.text();
    if !(name.eq_ignore_ascii_case("format") || name.fold_lower() == "формат") {
        return None;
    }

    let mut slot = 0usize;
    let mut mask_arg: Option<SyntaxNode> = None;
    for elem in active_children_with_tokens(&arg_list) {
        match elem.kind() {
            SyntaxKind::L_PAREN | SyntaxKind::R_PAREN => continue,
            kind if kind.is_trivia() => continue,
            SyntaxKind::COMMA => slot += 1,
            _ => match slot {
                0 => {}
                1 => {
                    if mask_arg.is_some() {
                        return None;
                    }
                    mask_arg = elem.into_node();
                    mask_arg.as_ref()?;
                }
                _ => return None,
            },
        }
    }
    mask_arg
}

/// Top-down iterative walk over a `Format` mask argument: each node in a long `+` chain
/// is visited once (O(n), no stack recursion), stopping at nested calls, indexes, and
/// ternary conditions.
fn collect_format_mask_literals(root: SyntaxNode, exempt: &mut HashSet<TextRange>) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node.kind() {
            SyntaxKind::LITERAL => {
                exempt.insert(node.text_range());
            }
            SyntaxKind::EXPR => {
                // `unary_expr` keeps unary `+`/`-` as direct tokens on `EXPR`.
                if !active_children_with_tokens(&node)
                    .any(|elem| matches!(elem.kind(), SyntaxKind::PLUS | SyntaxKind::MINUS))
                {
                    stack.extend(active_children(&node));
                }
            }
            SyntaxKind::PAREN_EXPR => {
                stack.extend(active_children(&node));
            }
            SyntaxKind::BINARY_EXPR => {
                if active_children_with_tokens(&node).any(|elem| elem.kind() == SyntaxKind::PLUS) {
                    stack.extend(active_children(&node));
                }
            }
            SyntaxKind::TERNARY_EXPR => {
                let mut commas = 0usize;
                for elem in active_children_with_tokens(&node) {
                    if elem.kind() == SyntaxKind::COMMA {
                        commas += 1;
                    } else if matches!(commas, 1 | 2) {
                        if let Some(child) = elem.into_node() {
                            stack.push(child);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn is_excluded_call_argument(literal: &SyntaxNode, excluded: &[String]) -> bool {
    let call = literal
        .ancestors()
        .find(|n| matches!(n.kind(), SyntaxKind::CALL_EXPR | SyntaxKind::NEW_EXPR));
    let Some(call) = call else { return false };

    let callee_name = extract_callee_name(&call);

    match callee_name {
        Some(name) => {
            let lower = name.fold_lower();
            excluded.contains(&lower)
        }
        None => false,
    }
}

fn extract_callee_name(node: &SyntaxNode) -> Option<String> {
    for child in node.children() {
        if child.kind() == SyntaxKind::IDENT {
            return Some(child.text().to_string());
        }
    }
    for elem in node.children_with_tokens() {
        if let Some(token) = elem.as_token() {
            if token.kind() == SyntaxKind::IDENT {
                return Some(token.text().to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::*;
    use expect_test::expect;

    fn snapshot(code: &str, expected: expect_test::Expect) -> Vec<Diagnostic> {
        let diagnostics = check_body_diagnostic(code, check_body);
        expected.assert_eq(&format_diags(code, &diagnostics));
        diagnostics
    }

    #[test]
    fn test_duplicate_in_method() {
        let code = r#"Функция ВидУчастка(Участок)
	Если Участок.Вид = "Поливочный" Тогда
		Возврат СтрШаблон("%1", "Поливочный");
	КонецЕсли;
	Участок.Вид = "Поливочный";
	Возврат "Сухой";
КонецФункции
"#;
        let diagnostics = snapshot(
            code,
            expect![[r#"
            DuplicateStringLiteral @ 2:21..2:33
              message: Необходимо избавиться от многократного использования строкового литерала ""Поливочный""
              severity: Information"#]],
        );
        assert!(diagnostics[0].message.contains("Поливочный"));
    }

    #[test]
    fn test_duplicate_case_insensitive_in_method() {
        let code = r#"Процедура ОтметитьЗасуху(Журнал)
	Журнал.Добавить("засуха");
	Журнал.Добавить("ЗАСУХА" + "!");
	Если Журнал[0] = "Засуха" Тогда
		Журнал.Очистить();
	КонецЕсли;
КонецПроцедуры
"#;
        let diagnostics = snapshot(
            code,
            expect![[r#"
            DuplicateStringLiteral @ 2:18..2:26
              message: Необходимо избавиться от многократного использования строкового литерала ""засуха""
              severity: Information"#]],
        );
        assert!(diagnostics[0].message.contains("засуха"));
    }

    #[test]
    fn test_case_sensitive_mode_keeps_spellings_apart() {
        let code = r#"Процедура ОтметитьЗасуху(Журнал)
	Журнал.Добавить("засуха");
	Журнал.Добавить("ЗАСУХА" + "!");
	Если Журнал[0] = "Засуха" Тогда
		Журнал.Очистить();
	КонецЕсли;
КонецПроцедуры
"#;
        let mut config = crate::DiagnosticsConfig::all_enabled();
        config.parameters.insert(
            DiagnosticCode::DuplicateStringLiteral,
            serde_json::json!({"caseSensitive": true}),
        );
        let diagnostics = check_body_diagnostic_with_config(code, config, check_body);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_threshold() {
        let code = r#"Процедура Подписать(Табличка)
	Табличка.Верх = "Огурцы, сорт Апрельский";
	Табличка.Низ = "Огурцы, сорт Апрельский";
КонецПроцедуры
"#;
        snapshot(code, expect![[r#""#]]);
    }

    #[test]
    fn test_exceeds_threshold() {
        let code = r#"Процедура Подписать(Табличка)
	Табличка.Верх = "Огурцы, сорт Апрельский";
	Табличка.Низ = "Огурцы, сорт Апрельский";
	Табличка.Бок = "Огурцы, сорт Апрельский";
КонецПроцедуры
"#;
        snapshot(
            code,
            expect![[r#"
            DuplicateStringLiteral @ 2:18..2:43
              message: Необходимо избавиться от многократного использования строкового литерала ""Огурцы, сорт Апрельский""
              severity: Information"#]],
        );
    }

    #[test]
    fn test_min_length_filter() {
        // Literal length is measured in characters with the quotes: `"ab"` is four.
        let code = r#"Процедура Разметить(Ряд)
	Ряд.Начало = "ab";
	Ряд.Середина = "ab";
	Ряд.Конец = "ab";
КонецПроцедуры
"#;
        snapshot(code, expect![[r#""#]]);
    }

    #[test]
    fn test_min_length_boundary() {
        let code = r#"Процедура Разметить(Ряд)
	Ряд.Начало = "abc";
	Ряд.Середина = "abc";
	Ряд.Конец = "abc";
КонецПроцедуры
"#;
        snapshot(
            code,
            expect![[r#"
            DuplicateStringLiteral @ 2:15..2:20
              message: Необходимо избавиться от многократного использования строкового литерала ""abc""
              severity: Information"#]],
        );
    }

    #[test]
    fn format_masks_are_exempt_but_values_still_count() {
        let code = r#"Процедура Печать()
	Первая = Формат("Значение", "ЧГ=0; ЧН=0");
	Вторая = Формат("Значение", "ЧГ=0; ЧН=0");
	Третья = fOrMaT("Значение", "ЧГ=0; ЧН=0");
КонецПроцедуры
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("Значение"));
    }

    #[test]
    fn format_masks_handle_trailing_comma_concat_ternary_and_raise() {
        let code = r#"Процедура Печать(Флаг, Код, Точность)
	Рез1 = Формат(1, "ЧГ=0",);
	Рез2 = Формат(2, "ЧГ=0",);
	Рез3 = Формат(3, "ЧГ=0",);
	Рез4 = Формат(1, "ЧДЦ=" + Точность + "; ЧН=0");
	Рез5 = Формат(2, "ЧДЦ=" + Точность + "; ЧН=0");
	Рез6 = Формат(3, "ЧДЦ=" + Точность + "; ЧН=0");
	Рез7 = Формат(1, ?(Флаг, "ДФ=dd.MM.yyyy", "ДФ=yyyy-MM-dd"));
	Рез8 = Формат(2, ?(Флаг, "ДФ=dd.MM.yyyy", "ДФ=yyyy-MM-dd"));
	Рез9 = Формат(3, ?(Флаг, "ДФ=dd.MM.yyyy", "ДФ=yyyy-MM-dd"));
	Рез10 = "ЧЛЦ=2";
	Рез11 = "ЧЛЦ=2";
	ВызватьИсключение("Сбой", , , Формат(Код, "ЧЛЦ=2"));
КонецПроцедуры
"#;
        assert!(parser::parse(code).errors().is_empty());
        assert!(check_body_diagnostic(code, check_body).is_empty());

        let with_bom = "Процедура Печать()\n\tРез1 = Формат(1, \u{FEFF}\"ЧГ=0\");\n\tРез2 = Формат(2, \u{FEFF}\"ЧГ=0\");\n\tРез3 = Формат(3, \u{FEFF}\"ЧГ=0\");\nКонецПроцедуры\n";
        assert!(parser::parse(with_bom).errors().is_empty());
        assert!(check_body_diagnostic(with_bom, check_body).is_empty());
    }

    #[test]
    fn non_mask_positions_and_qualified_format_calls_still_count() {
        let code = r#"Процедура Печать(Объект, Маски, Режим)
	Рез1 = Объект.Формат(1, "Квалиф");
	Рез2 = Объект.Формат(2, "Квалиф");
	Рез3 = Объект.Формат(3, "Квалиф");
	Рез4 = Формат(1, Маски["Индекс"]);
	Рез5 = Формат(2, Маски["Индекс"]);
	Рез6 = Формат(3, Маски["Индекс"]);
	Рез7 = Формат(1, ?(Режим = "Условие", "ЧГ=0", "ЧГ=3"));
	Рез8 = Формат(2, ?(Режим = "Условие", "ЧГ=0", "ЧГ=3"));
	Рез9 = Формат(3, ?(Режим = "Условие", "ЧГ=0", "ЧГ=3"));
	Рез10 = Формат(1, СтрШаблон("Шаблон", 1));
	Рез11 = Формат(2, СтрШаблон("Шаблон", 2));
	Рез12 = Формат(3, СтрШаблон("Шаблон", 3));
	Рез13 = Формат(1, "ТриАрг", "Третий");
	Рез14 = Формат(2, "ТриАрг", "Третий");
	Рез15 = Формат(3, "ТриАрг", "Третий");
	Рез16 = "Унарн";
	Рез17 = "Унарн";
	Рез18 = Формат(1, "ЧДЦ=" + (5 + (-"Унарн")));
КонецПроцедуры
"#;
        assert!(parser::parse(code).errors().is_empty());
        let diagnostics = check_body_diagnostic(code, check_body);
        let texts: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(diagnostics.len(), 7, "{texts:?}");
        for expected in ["Квалиф", "Индекс", "Условие", "Шаблон", "ТриАрг", "Третий", "Унарн"]
        {
            assert!(
                texts.iter().any(|m| m.contains(expected)),
                "expected duplicate diagnostic for {expected}, got {texts:?}"
            );
        }
    }

    #[test]
    fn long_concat_chain_inside_format_mask_exempts_literals() {
        let chain = vec!["\"ЧГ=0;\""; 400].join(" + ");
        let code = format!("Процедура Печать()\n\tСтр = Формат(1, {chain});\nКонецПроцедуры\n");
        assert!(parser::parse(&code).errors().is_empty());
        assert!(check_body_diagnostic(&code, check_body).is_empty());
    }

    #[test]
    fn file_mode_exempts_unqualified_format_masks_across_methods() {
        let code = r#"Процедура СтрокаОтчета(Номер, Помощник)
	Строка = Формат(Номер, "ЧГ=0");
	Подпись = Помощник.Format(Номер, "Итого");
КонецПроцедуры

Процедура КолонкаОтчета(Номер, Помощник)
	Колонка = Формат(Номер, "ЧГ=0");
	Заголовок = Помощник.Format(Номер, "Итого");
КонецПроцедуры
"#;
        let mut config = crate::DiagnosticsConfig::all_enabled();
        config.parameters.insert(
            DiagnosticCode::DuplicateStringLiteral,
            serde_json::json!({"analyzeFile": true, "allowedNumberCopies": 1}),
        );
        let diagnostics = check_ast_diagnostic_with_config(code, config, check);
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("Итого"));
    }

    #[test]
    fn test_excluded_methods_type() {
        let code = r#"Процедура ПроверитьТипы(Значение)
	Ссылка = Тип("СправочникСсылка.Культуры");
	Пустая = Тип("СправочникСсылка.Культуры");
	Если ТипЗнч(Значение) = Тип("СправочникСсылка.Культуры") Тогда
		Возврат;
	КонецЕсли;
КонецПроцедуры
"#;
        snapshot(code, expect![[r#""#]]);
    }

    #[test]
    fn test_excluded_methods_type_english() {
        let code = r#"Procedure CheckTypes(Value)
	First = Type("CatalogRef.Crops");
	Second = Type("CatalogRef.Crops");
	Third = Type("CatalogRef.Crops");
EndProcedure
"#;
        snapshot(code, expect![[r#""#]]);
    }

    #[test]
    fn test_excluded_methods_mixed_with_regular() {
        let code = r#"Процедура ПроверитьТипы(Значение)
	Ссылка = Тип("СправочникСсылка.Культуры");
	Пустая = Тип("СправочникСсылка.Культуры");
	Имя1 = "СправочникСсылка.Культуры";
	Имя2 = "СправочникСсылка.Культуры";
	Имя3 = "СправочникСсылка.Культуры";
КонецПроцедуры
"#;
        snapshot(
            code,
            expect![[r#"
            DuplicateStringLiteral @ 4:9..4:36
              message: Необходимо избавиться от многократного использования строкового литерала ""СправочникСсылка.Культуры""
              severity: Information"#]],
        );
    }

    #[test]
    fn test_excluded_type_description_constructor() {
        let code = r#"Процедура ДобавитьКолонки(Таблица)
	Таблица.Колонки.Добавить("Литры", Новый ОписаниеТипов("Число", , , Новый КвалификаторыЧисла(8, 2)));
	Таблица.Колонки.Добавить("Норма", Новый ОписаниеТипов("Число", , , Новый КвалификаторыЧисла(8, 2)));
	Таблица.Колонки.Добавить("Остаток", Новый ОписаниеТипов("Число", , , Новый КвалификаторыЧисла(8, 2)));
КонецПроцедуры
"#;
        snapshot(code, expect![[r#""#]]);
    }

    #[test]
    fn test_groups_emitted_in_source_order() {
        let code = r#"Процедура Распределить(Схема)
	Схема.А1 = "Северная грядка";
	Схема.А2 = "Южная грядка";
	Схема.Б1 = "Северная грядка";
	Схема.Б2 = "Южная грядка";
	Схема.В1 = "Северная грядка";
	Схема.В2 = "Южная грядка";
КонецПроцедуры
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 2);
        assert!(diagnostics[0].message.contains("Северная грядка"));
        assert!(diagnostics[1].message.contains("Южная грядка"));
    }

    #[test]
    fn test_separate_scopes() {
        let code = r#"Процедура Утро(Журнал)
	Журнал.Добавить("Полив выполнен");
	Журнал.Добавить("Полив выполнен");
КонецПроцедуры

Процедура Вечер(Журнал)
	Журнал.Добавить("Полив выполнен");
	Журнал.Добавить("Полив выполнен");
КонецПроцедуры
"#;
        snapshot(code, expect![[r#""#]]);
    }

    /// Свод по файлу: одинаковые литералы двух методов считаются вместе и
    /// отмечаются по первому вхождению; в режиме по умолчанию тот же текст
    /// молчит на файловом входе — область там метод.
    #[test]
    fn file_mode_counts_across_methods() {
        let code = "Процедура Утро(Ж)\n\tЖ.Добавить(\"Полив\");\nКонецПроцедуры\nПроцедура Вечер(Ж)\n\tЖ.Добавить(\"Полив\");\n\tЖ.Добавить(\"Полив\");\nКонецПроцедуры\n";
        let mut config = crate::DiagnosticsConfig::all_enabled();
        config.parameters.insert(
            DiagnosticCode::DuplicateStringLiteral,
            serde_json::json!({"analyzeFile": true}),
        );
        let file = check_ast_diagnostic_with_config(code, config.clone(), check);
        assert_eq!(file.len(), 1, "{file:?}");
        let first = code.find("\"Полив\"").unwrap();
        assert_eq!(u32::from(file[0].range.start()) as usize, first, "первое вхождение — в Утро");
        let bodies = check_body_diagnostic_with_config(code, config, check_body);
        assert!(bodies.is_empty(), "в режиме файла тела молчат");

        let default_file = check_ast_diagnostic(code, check);
        assert!(default_file.is_empty(), "в режиме метода файловый вход молчит");
    }

    #[test]
    fn the_length_is_counted_in_characters() {
        let reported = |literal: &str| {
            let code = format!(
                "Процедура Тест()\n\tА({literal});\n\tБ({literal});\n\tВ({literal});\nКонецПроцедуры\n"
            );
            check_body_diagnostic(&code, check_body).len()
        };
        // Порог по умолчанию — 5 знаков вместе с кавычками.
        for short in [r#""ab""#, r#""да""#] {
            assert_eq!(reported(short), 0, "{short}");
        }
        for long in [r#""abc""#, r#""нет""#] {
            assert_eq!(reported(long), 1, "{long}");
        }
    }
}
