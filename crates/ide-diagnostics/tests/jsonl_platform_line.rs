//! `DiagnosticOutput::start_line_platform`: the line the 1C platform compiler reports for a
//! finding, next to the LSP `start_line`. The platform does not count a lone `\r` as a line
//! break; the analyzer (like every LSP client) does, so on such files the two numbers differ
//! by the number of lone `\r` above the finding.

use ide_db::TextRange;
use ide_diagnostics::{Diagnostic, DiagnosticCode, DiagnosticOutput, Severity};
use text_size::TextSize;

fn output_over(source: &str, token: &str) -> DiagnosticOutput {
    let start = TextSize::try_from(source.find(token).unwrap()).unwrap();
    let end = start + TextSize::try_from(token.len()).unwrap();
    Diagnostic {
        code: DiagnosticCode::QueryParseError,
        message: String::new(),
        severity: Severity::Warning,
        range: TextRange::new(start, end),
        tags: Vec::new(),
        fixes: Vec::new(),
    }
    .to_output(source)
}

/// The token every fixture below puts its finding on.
const FIXTURE_FIND: &str = "FIND";

#[test]
fn lone_crs_above_the_finding_are_subtracted() {
    // LSP breaks: after A, B (lone CR), C (CRLF), D (lone CR), so `FIND` is on line 4.
    // The platform breaks a line only at the CRLF, so `FIND` is on line 1.
    let source = "A\rB\rC\r\nD\rFIND;\r\n";
    let output = output_over(source, FIXTURE_FIND);
    assert_eq!(output.start_line, 4);
    // Three lone CRs above it (after A, B, D); the `\r\n` after C is one break, not a lone CR.
    assert_eq!(output.start_line_platform, Some(1));
}

#[test]
fn cr_before_crlf_is_one_lone_cr_and_one_break() {
    // `\r\r\n`: the first CR is lone, the second starts the CRLF pair.
    let source = "A\r\r\nFIND;\r\n";
    let output = output_over(source, FIXTURE_FIND);
    // LSP lines: A=0, empty (between CR and CRLF)=1, FIND=2. Platform: FIND=1.
    assert_eq!(output.start_line, 2);
    assert_eq!(output.start_line_platform, Some(1));
}

#[test]
fn crlf_only_text_shows_no_offset() {
    let source = "A\r\nB\r\nC\r\nFIND;\r\n";
    let output = output_over(source, FIXTURE_FIND);
    assert_eq!(output.start_line, 3);
    assert_eq!(output.start_line_platform, None);
}

#[test]
fn lone_lf_only_text_shows_no_offset() {
    let source = "A\nB\nC\nFIND;\n";
    let output = output_over(source, FIXTURE_FIND);
    assert_eq!(output.start_line, 3);
    assert_eq!(output.start_line_platform, None);
}

#[test]
fn lone_cr_below_the_finding_is_not_counted() {
    let source = "A\r\nFIND;\rB\r\n";
    let output = output_over(source, FIXTURE_FIND);
    assert_eq!(output.start_line, 1);
    assert_eq!(output.start_line_platform, None);
}

#[test]
fn finding_on_the_first_line_has_nothing_above_it() {
    let output = output_over("FIND;\rB\r\n", FIXTURE_FIND);
    assert_eq!(output.start_line, 0);
    assert_eq!(output.start_line_platform, None);
}

#[test]
fn field_is_absent_from_json_unless_it_differs() {
    let clean = serde_json::to_string(&output_over("A\r\nFIND;\r\n", FIXTURE_FIND)).unwrap();
    assert!(!clean.contains("start_line_platform"), "{clean}");

    let shifted = serde_json::to_string(&output_over("A\rFIND;\r\n", FIXTURE_FIND)).unwrap();
    assert!(shifted.contains(r#""start_line":1"#), "{shifted}");
    assert!(shifted.contains(r#""start_line_platform":0"#), "{shifted}");
}
