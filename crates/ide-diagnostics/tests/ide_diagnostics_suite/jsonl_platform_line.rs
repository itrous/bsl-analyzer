//! `DiagnosticOutput::start_line_platform`: the line the 1C platform compiler reports for a
//! finding, next to the LSP `start_line`. Both counts break a line on a lone `\r`; they
//! differ only on `\r\r\n`, one break for the platform and two for an LSP client, so the two
//! numbers differ by the number of `\r\r\n` sequences above the finding.

use ide_db::TextRange;
use ide_diagnostics::{Diagnostic, DiagnosticCode, DiagnosticOutput, Severity};
use text_size::TextSize;

fn output_over(source: &str, token: &str) -> DiagnosticOutput {
    let start = TextSize::try_from(source.find(token).unwrap()).unwrap();
    let end = start + TextSize::try_from(token.len()).unwrap();
    let line_index = line_index::LineIndex::new(source);
    Diagnostic {
        code: DiagnosticCode::QueryParseError,
        message: String::new(),
        severity: Severity::Warning,
        range: TextRange::new(start, end),
        tags: Vec::new(),
        fixes: Vec::new(),
    }
    .to_output_with_index(source, &line_index)
}

/// The token every fixture below puts its finding on.
const FIXTURE_FIND: &str = "FIND";

#[test]
fn lone_crs_above_the_finding_do_not_shift_the_line() {
    // Breaks for both counts: after A, B (lone CR), C (CRLF), D (lone CR) - `FIND` is on
    // line 4 for the LSP client and for the platform alike.
    let source = "A\rB\rC\r\nD\rFIND;\r\n";
    let output = output_over(source, FIXTURE_FIND);
    assert_eq!(output.start_line, 4);
    assert_eq!(output.start_line_platform, None);
}

#[test]
fn cr_before_crlf_is_one_break_for_the_platform() {
    // `\r\r\n`: a lone `\r` and a `\r\n` - two breaks for an LSP client, one for the platform.
    let source = "A\r\r\nFIND;\r\n";
    let output = output_over(source, FIXTURE_FIND);
    // LSP lines: A=0, the empty line between the CR and the CRLF=1, FIND=2.
    assert_eq!(output.start_line, 2);
    assert_eq!(output.start_line_platform, Some(1));
}

#[test]
fn two_cr_crlf_sequences_lower_the_line_by_two() {
    let source = "A\r\r\nB\r\r\nFIND;\r\n";
    let output = output_over(source, FIXTURE_FIND);
    assert_eq!(output.start_line, 4);
    assert_eq!(output.start_line_platform, Some(2));
}

#[test]
fn cr_cr_crlf_hides_one_break_of_three() {
    // `\r\r\r\n` is three breaks for an LSP client and two for the platform: only the
    // trailing `\r\r\n` collapses, the first `\r` breaks a line for both.
    let source = "A\r\r\r\nFIND;\r\n";
    let output = output_over(source, FIXTURE_FIND);
    assert_eq!(output.start_line, 3);
    assert_eq!(output.start_line_platform, Some(2));
}

#[test]
fn two_lone_crs_are_two_breaks_for_both() {
    let source = "A\r\rFIND;\r\n";
    let output = output_over(source, FIXTURE_FIND);
    assert_eq!(output.start_line, 2);
    assert_eq!(output.start_line_platform, None);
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
fn cr_crlf_below_the_finding_is_not_counted() {
    let source = "A\r\nFIND;\r\r\nB\r\n";
    let output = output_over(source, FIXTURE_FIND);
    assert_eq!(output.start_line, 1);
    assert_eq!(output.start_line_platform, None);
}

#[test]
fn finding_on_the_first_line_has_nothing_above_it() {
    let output = output_over("FIND;\r\r\nB\r\n", FIXTURE_FIND);
    assert_eq!(output.start_line, 0);
    assert_eq!(output.start_line_platform, None);
}

#[test]
fn field_is_absent_from_json_unless_it_differs() {
    let clean = serde_json::to_string(&output_over("A\r\nFIND;\r\n", FIXTURE_FIND)).unwrap();
    assert!(!clean.contains("start_line_platform"), "{clean}");

    let lone_cr = serde_json::to_string(&output_over("A\rFIND;\r\n", FIXTURE_FIND)).unwrap();
    assert!(!lone_cr.contains("start_line_platform"), "{lone_cr}");

    let shifted = serde_json::to_string(&output_over("A\r\r\nFIND;\r\n", FIXTURE_FIND)).unwrap();
    assert!(shifted.contains(r#""start_line":2"#), "{shifted}");
    assert!(shifted.contains(r#""start_line_platform":1"#), "{shifted}");
}
