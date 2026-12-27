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

    if file_text.is_empty() {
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

    let mut consecutive_empty = 0usize;
    let mut empty_start_line: Option<u32> = None;
    let mut excess_start = line_index.line_start(0);

    for line in 0..num_lines {
        let line_start = line_index.line_start(line);
        // No blank line of the module: neither empty nor ending a run of empty ones.
        if line_index.is_cr_crlf_tail(line) {
            continue;
        }
        let line_range = line_index.line_range(line);

        let is_empty = if let Some(range) = line_range {
            let line_text = &text[usize::from(range.start())..usize::from(range.end())];
            line_text.trim().is_empty()
        } else {
            let start: usize = line_start.into();
            if start < text.len() {
                text[start..].trim().is_empty()
            } else {
                true
            }
        };

        if is_empty {
            if consecutive_empty == 0 {
                empty_start_line = Some(line);
            }
            if consecutive_empty == allowed {
                excess_start = line_start;
            }
            consecutive_empty += 1;
        } else {
            if consecutive_empty > allowed {
                if let Some(start_line) = empty_start_line {
                    diagnostics.push(create_diagnostic(
                        TextRange::new(
                            line_index.line_start(start_line),
                            line_index.line_start(line - 1),
                        ),
                        TextRange::new(excess_start, line_start),
                        consecutive_empty,
                        allowed,
                        code,
                        ctx,
                    ));
                }
            }
            consecutive_empty = 0;
            empty_start_line = None;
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
    code: DiagnosticCode,
    ctx: &DiagnosticsContext,
) -> Diagnostic {
    let message = format!("Найдено {} подряд идущих пустых строк (максимум: {})", count, allowed);

    Diagnostic {
        code,
        message,
        severity: ctx.severity(code),
        range,
        tags: ctx.tags(code),
        fixes: vec![Fix::safe(
            "Удалить лишние пустые строки",
            vec![TextEdit { range: excess, new_text: String::new() }],
        )],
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
        ] {
            let found = check_with_limit(text, allowed);
            assert!(found.is_empty(), "{text:?} with limit {allowed}: {found:?}");
        }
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
