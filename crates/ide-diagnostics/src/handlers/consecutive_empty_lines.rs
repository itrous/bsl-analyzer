use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext, Fix, TextEdit};
use ide_db::TextRange;
use line_index::LineIndex;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Info,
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
        RuleParameter::non_negative("allowedEmptyLinesCount"),
    ],
};

const DEFAULT_ALLOWED_EMPTY_LINES: usize = 1;

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let _span = tracing::debug_span!("ConsecutiveEmptyLines::check").entered();

    let code = DiagnosticCode::ConsecutiveEmptyLines;

    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let allowed_empty_lines: usize = ctx
        .config
        .get_int(DiagnosticCode::ConsecutiveEmptyLines, "allowedEmptyLinesCount")
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(DEFAULT_ALLOWED_EMPTY_LINES);

    let file_text = ctx.file_text();

    if file_text.len() == LineIndex::bom_len(&file_text, 0) as usize {
        return Vec::new();
    }

    let line_index = ctx.line_index();

    scan_consecutive_empty_lines(&file_text, &line_index, allowed_empty_lines, code, ctx)
}

fn scan_consecutive_empty_lines(
    text: &str,
    line_index: &LineIndex,
    allowed: usize,
    code: DiagnosticCode,
    ctx: &DiagnosticsContext,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    // A line break at the very end of the text opens no further line of the module.
    let num_lines = line_index.len_lines() - u32::from(text.ends_with(['\n', '\r']));

    let has_leading_bom = LineIndex::bom_len(text, 0) > 0;
    let mut consecutive_empty = 0usize;
    let mut empty_start_line: Option<u32> = None;
    let mut excess_start = line_index.line_start(0);
    let mut prev_line_has_comment = false;

    for line in 0..num_lines {
        let line_start = line_index.line_start(line);
        // No blank line of the module: neither empty nor ending a run of empty ones.
        if line_index.is_cr_crlf_tail(line) {
            continue;
        }
        let line_range = line_index.line_text_range(text, line);

        let trimmed = if let Some(range) = line_range {
            text[usize::from(range.start())..usize::from(range.end())].trim()
        } else {
            let start: usize = line_start.into();
            if start < text.len() {
                text[start..].trim()
            } else {
                ""
            }
        };

        if trimmed.is_empty() {
            if consecutive_empty == 0 {
                empty_start_line = Some(line);
            }
            if consecutive_empty == allowed {
                // Keep a leading BOM intact when removing excess lines from line 0.
                excess_start = line_range.map_or(line_start, |r| r.start());
            }
            consecutive_empty += 1;
        } else {
            if consecutive_empty > allowed {
                if let Some(start_line) = empty_start_line {
                    // At limit 0 deleting every blank line can join a comment (or trailing `//`)
                    // with the next line, or move a leading comment onto the file BOM.
                    let attaches_comment = prev_line_has_comment
                        || (start_line == 0 && has_leading_bom && trimmed.starts_with("//"));
                    let safe_for_fix_all = allowed > 0 || !attaches_comment;
                    diagnostics.push(create_diagnostic(
                        TextRange::new(
                            line_index.line_start(start_line),
                            line_index.line_start(line - 1),
                        ),
                        TextRange::new(excess_start, line_start),
                        consecutive_empty,
                        allowed,
                        safe_for_fix_all,
                        code,
                        ctx,
                    ));
                }
            }
            consecutive_empty = 0;
            empty_start_line = None;
            prev_line_has_comment = allowed == 0 && trimmed.contains("//");
        }
    }

    if consecutive_empty > allowed {
        if let Some(start_line) = empty_start_line {
            diagnostics.push(create_diagnostic(
                TextRange::new(
                    line_index.line_start(start_line),
                    line_index.line_start(num_lines - 1),
                ),
                TextRange::new(excess_start, line_index.text_len()),
                consecutive_empty,
                allowed,
                true,
                code,
                ctx,
            ));
        }
    }

    tracing::debug!(count = diagnostics.len(), "ConsecutiveEmptyLines diagnostics found");

    diagnostics
}

/// `excess` covers the empty lines past the allowed ones, line breaks included: deleting it
/// leaves exactly the allowed number.
fn create_diagnostic(
    range: TextRange,
    excess: TextRange,
    count: usize,
    allowed: usize,
    safe_for_fix_all: bool,
    code: DiagnosticCode,
    ctx: &DiagnosticsContext,
) -> Diagnostic {
    let message = format!("Найдено {} подряд идущих пустых строк (максимум: {})", count, allowed);
    let label = "Удалить лишние пустые строки";
    let edits = vec![TextEdit { range: excess, new_text: String::new() }];
    let fix = if safe_for_fix_all { Fix::safe(label, edits) } else { Fix::manual(label, edits) };

    Diagnostic {
        code,
        message,
        severity: ctx.severity(code),
        range,
        tags: ctx.tags(code),
        fixes: vec![fix],
    }
}

#[cfg(test)]
mod tests {
    use super::check;
    use crate::test_utils::{
        apply_edits, check_ast_diagnostic, check_fix_snapshot_for, create_test_db, format_diags,
    };
    use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};
    use expect_test::expect;
    use ide_db::base_db::SourceDatabase;

    /// Sets the text past the fixture parser, which does not keep the line break at the end.
    fn check_with_limit(text: &str, allowed: usize) -> Vec<Diagnostic> {
        let mut config = DiagnosticsConfig::all_enabled();
        config.parameters.insert(
            DiagnosticCode::ConsecutiveEmptyLines,
            serde_json::json!({ "allowedEmptyLinesCount": allowed }),
        );
        let (mut db, file_id) = create_test_db("");
        db.set_file_text(file_id, text);
        let provider = ide_db::SalsaProvider::new(&db, None);
        check(&DiagnosticsContext::new(&config, file_id, &provider))
    }

    #[track_caller]
    fn assert_fixed(text: &str, allowed: usize, expected: &str) {
        let diagnostics = check_with_limit(text, allowed);
        assert_eq!(diagnostics.len(), 1, "{text:?} with limit {allowed}");
        let fixed = apply_edits(text, &diagnostics[0].fixes[0].edits);
        assert_eq!(fixed, expected, "{text:?} with limit {allowed}");
        assert!(check_with_limit(&fixed, allowed).is_empty(), "{fixed:?} with limit {allowed}");
    }

    #[test]
    fn test_fix_leaves_the_allowed_number_of_lines() {
        assert_fixed("А = 1;\n\nБ = 2;\n", 0, "А = 1;\nБ = 2;\n");
        assert_fixed("А = 1;\n\n \t\n\nБ = 2;\n", 0, "А = 1;\nБ = 2;\n");
        assert_fixed("А = 1;\n\n\n\nБ = 2;\n", 1, "А = 1;\n\nБ = 2;\n");
        assert_fixed("А = 1;\n\n\n\n\nБ = 2;\n", 2, "А = 1;\n\n\nБ = 2;\n");
        assert_fixed("А = 1;\r\n\r\n\r\nБ = 2;\r\n", 1, "А = 1;\r\n\r\nБ = 2;\r\n");
        assert_fixed("А = 1;\r\r\n\r\r\n\r\r\nБ = 2;", 1, "А = 1;\r\r\n\r\r\nБ = 2;");
    }

    #[test]
    fn test_fix_at_the_end_of_the_file() {
        assert_fixed("А = 1;\n\n", 0, "А = 1;\n");
        assert_fixed("А = 1;\n  ", 0, "А = 1;\n");
        assert_fixed("А = 1;\n\n\n", 1, "А = 1;\n\n");
    }

    #[test]
    fn test_final_line_break_is_not_an_empty_line() {
        for (text, allowed) in [
            ("А = 1;", 0),
            ("А = 1;\n", 0),
            ("А = 1;\r\n", 0),
            ("А = 1;\r\r\n", 0),
            ("А = 1;\n\n", 1),
            ("\n", 1),
            ("\u{feff}", 0),
            ("\u{feff}", 1),
        ] {
            let found = check_with_limit(text, allowed);
            assert!(found.is_empty(), "{text:?} with limit {allowed}: {found:?}");
        }
    }

    #[test]
    fn test_leading_bom_counts_empty_first_line_and_is_preserved() {
        assert_fixed("\u{feff}\n\n\n\nА = 1;", 2, "\u{feff}\n\nА = 1;");
        assert_fixed("\u{feff}\n\nА = 1;", 0, "\u{feff}А = 1;");
        assert_fixed("\u{feff}\n\n", 1, "\u{feff}\n");
        assert_fixed("\u{feff}\n", 0, "\u{feff}");
    }

    #[test]
    fn test_zero_limit_fix_after_comment_is_manual() {
        let with_directive = "Процедура Тест()\n    // bsl-analyzer:disable-next-line SelfAssign\n\n    А = А;\nКонецПроцедуры";
        let diags = check_with_limit(with_directive, 0);
        assert_eq!(diags.len(), 1);
        assert!(!diags[0].fixes[0].safe_for_fix_all);

        let with_trailing = "А = 1; // bsl-analyzer:disable-next-line SelfAssign\n\nБ = Б;";
        let diags = check_with_limit(with_trailing, 0);
        assert_eq!(diags.len(), 1);
        assert!(!diags[0].fixes[0].safe_for_fix_all);

        let detached_doc = "// Описание\n\nПроцедура Тест()\nКонецПроцедуры";
        let diags = check_with_limit(detached_doc, 0);
        assert_eq!(diags.len(), 1);
        assert!(!diags[0].fixes[0].safe_for_fix_all);

        let trailing_comment_before_comment =
            "Процедура П()\nА = 1; // Пример: начальное значение\n\n// Б = 2;\nКонецПроцедуры";
        let diags = check_with_limit(trailing_comment_before_comment, 0);
        assert_eq!(diags.len(), 1);
        assert!(!diags[0].fixes[0].safe_for_fix_all);

        let bom_before_comment = "\u{feff}\n// Описание\nПерем Данные;";
        let diags = check_with_limit(bom_before_comment, 0);
        assert_eq!(diags.len(), 1);
        assert!(!diags[0].fixes[0].safe_for_fix_all);

        // Code-to-code, BOM-to-code, EOF after comment, and limit >= 1 remain safe for fixAll.
        assert!(check_with_limit("А = 1;\n\nБ = 2;\n", 0)[0].fixes[0].safe_for_fix_all);
        assert!(check_with_limit("\u{feff}\nА = 1;", 0)[0].fixes[0].safe_for_fix_all);
        assert!(check_with_limit("// Комментарий\n\n", 0)[0].fixes[0].safe_for_fix_all);
        assert!(
            check_with_limit(
                "Процедура Тест()\n    // bsl-analyzer:disable-next-line SelfAssign\n\n\n    А = А;\nКонецПроцедуры",
                1
            )[0]
            .fixes[0]
                .safe_for_fix_all
        );
    }

    #[test]
    fn test_fix_collapses_to_single_blank_line() {
        let code = "Процедура А()\n\n\n\nКонецПроцедуры";
        check_fix_snapshot_for(
            code,
            DiagnosticCode::ConsecutiveEmptyLines,
            expect![[r#"
            ConsecutiveEmptyLines @ 2:1..4:1 — Удалить лишние пустые строки [fix_all=true]
            Процедура А()

            КонецПроцедуры"#]],
        );
    }

    #[test]
    fn test_empty_file() {
        let code = "";
        let diagnostics = check_ast_diagnostic(code, check);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_single_empty_line() {
        let code = "Процедура А()\n\nКонецПроцедуры";
        let diagnostics = check_ast_diagnostic(code, check);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_two_empty_lines() {
        let code = "Процедура А()\n\n\nКонецПроцедуры";
        let diagnostics = check_ast_diagnostic(code, check);
        expect![[r#"
            ConsecutiveEmptyLines @ 2:1..3:1
              message: Найдено 2 подряд идущих пустых строк (максимум: 1)
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_spaces_only_line() {
        let code = "Процедура А()\n  \n  \nКонецПроцедуры";
        let diagnostics = check_ast_diagnostic(code, check);
        expect![[r#"
            ConsecutiveEmptyLines @ 2:1..3:1
              message: Найдено 2 подряд идущих пустых строк (максимум: 1)
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_single_newline_file() {
        let text = "\n";
        let diagnostics = check_ast_diagnostic(text, check);
        expect![[r#""#]].assert_eq(&format_diags(text, &diagnostics));
    }

    #[test]
    fn test_three_consecutive_empty_lines() {
        let code = "Процедура А()\n\n\n\nКонецПроцедуры";
        let diagnostics = check_ast_diagnostic(code, check);
        expect![[r#"
            ConsecutiveEmptyLines @ 2:1..4:1
              message: Найдено 3 подряд идущих пустых строк (максимум: 1)
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_multiple_groups_of_consecutive_empty_lines() {
        let code = "А = 1;\n\n\nБ = 2;\n\n\nВ = 3;";
        let diagnostics = check_ast_diagnostic(code, check);
        expect![[r#"
            ConsecutiveEmptyLines @ 2:1..3:1
              message: Найдено 2 подряд идущих пустых строк (максимум: 1)
              severity: Hint
            ConsecutiveEmptyLines @ 5:1..6:1
              message: Найдено 2 подряд идущих пустых строк (максимум: 1)
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_no_diagnostic_for_exactly_one_empty_line_between_methods() {
        let code = "Процедура А()\nКонецПроцедуры\n\nПроцедура Б()\nКонецПроцедуры";
        let diagnostics = check_ast_diagnostic(code, check);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }
}
