use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use bsl_analyzer::reporters::SuppressedFindings;
use ide::{Diagnostic, DiagnosticCode, DiagnosticOutput};
use vfs::FileId;

/// How much detail about directive-suppressed findings a run needs to retain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Retention {
    /// Neither SARIF nor the operator summary will read hidden findings.
    Drop,
    /// Only the operator summary needs counts by diagnostic code.
    CountsOnly,
    /// The operator summary needs counts after author-filtering by line span.
    AuthorFilterCounts,
    /// SARIF needs full `DiagnosticOutput` entries (also feeds author filter and summary).
    Full,
}

impl Retention {
    pub(super) fn select(
        emit_sarif_suppressed: bool,
        emit_summary: bool,
        author_filter_active: bool,
    ) -> Self {
        if emit_sarif_suppressed {
            Self::Full
        } else if !emit_summary {
            Self::Drop
        } else if author_filter_active {
            Self::AuthorFilterCounts
        } else {
            Self::CountsOnly
        }
    }

    pub(super) fn is_active(self) -> bool {
        !matches!(self, Self::Drop)
    }

    pub(super) fn needs_text(self, defer_scope_line_gate: bool) -> bool {
        match self {
            Self::Drop => false,
            Self::CountsOnly => defer_scope_line_gate,
            Self::AuthorFilterCounts | Self::Full => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HiddenSpan {
    code: DiagnosticCode,
    start_line: usize,
    end_line: usize,
    end_column: usize,
}

/// Per-file storage for directive-suppressed findings, sized to the run's [`Retention`].
#[derive(Debug, Default)]
pub(super) enum FileHidden {
    #[default]
    Empty,
    Counts(Vec<(DiagnosticCode, usize)>),
    Spans(Vec<HiddenSpan>),
    Full(Vec<DiagnosticOutput>),
}

impl FileHidden {
    pub(super) fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Counts(counts) => counts.is_empty(),
            Self::Spans(spans) => spans.is_empty(),
            Self::Full(diagnostics) => diagnostics.is_empty(),
        }
    }

    pub(super) fn from_counts(diagnostics: &[Diagnostic]) -> Self {
        Self::count_codes(diagnostics.iter())
    }

    pub(super) fn collect(
        retention: Retention,
        diagnostics: &[Diagnostic],
        file_text: &str,
        line_index: &line_index::LineIndex,
        in_scope: impl Fn(&Diagnostic) -> bool,
    ) -> Self {
        if diagnostics.is_empty() || !retention.is_active() {
            return Self::Empty;
        }
        match retention {
            Retention::Drop => Self::Empty,
            Retention::CountsOnly => Self::count_codes(diagnostics.iter().filter(|d| in_scope(d))),
            Retention::AuthorFilterCounts => {
                let spans: Vec<_> = diagnostics
                    .iter()
                    .filter(|d| in_scope(d))
                    .map(|d| {
                        let start = line_index.line_col(d.range.start());
                        let end = line_index.line_col(d.range.end());
                        HiddenSpan {
                            code: d.code,
                            start_line: start.line as usize,
                            end_line: end.line as usize,
                            end_column: end.col as usize,
                        }
                    })
                    .collect();
                if spans.is_empty() {
                    Self::Empty
                } else {
                    Self::Spans(spans)
                }
            }
            Retention::Full => {
                let outputs: Vec<_> = diagnostics
                    .iter()
                    .filter(|d| in_scope(d))
                    .map(|d| d.to_output_with_index(file_text, line_index))
                    .collect();
                if outputs.is_empty() {
                    Self::Empty
                } else {
                    Self::Full(outputs)
                }
            }
        }
    }

    pub(super) fn retain_spans(&mut self, mut keep: impl FnMut(usize, usize, usize) -> bool) {
        match self {
            Self::Empty | Self::Counts(_) => {}
            Self::Spans(spans) => {
                spans.retain(|s| keep(s.start_line, s.end_line, s.end_column));
                if spans.is_empty() {
                    *self = Self::Empty;
                }
            }
            Self::Full(diagnostics) => {
                diagnostics.retain(|d| keep(d.start_line, d.end_line, d.end_column));
                if diagnostics.is_empty() {
                    *self = Self::Empty;
                }
            }
        }
    }

    fn count_codes<'a>(diagnostics: impl IntoIterator<Item = &'a Diagnostic>) -> Self {
        let mut counts: Vec<(DiagnosticCode, usize)> = Vec::new();
        for diagnostic in diagnostics {
            if let Some((_, count)) = counts.iter_mut().find(|(code, _)| *code == diagnostic.code) {
                *count += 1;
            } else {
                counts.push((diagnostic.code, 1));
            }
        }
        if counts.is_empty() {
            Self::Empty
        } else {
            Self::Counts(counts)
        }
    }
}

/// Pairs the hidden findings, index-aligned with `files`, with the paths a report names.
pub(super) fn by_file(
    files: &[(FileId, PathBuf)],
    hidden: Vec<FileHidden>,
    workspace_dir: &Path,
) -> Vec<SuppressedFindings> {
    files
        .iter()
        .zip(hidden)
        .filter_map(|((_, path), hidden)| match hidden {
            FileHidden::Full(diagnostics) if !diagnostics.is_empty() => Some(SuppressedFindings {
                relative_path: path.strip_prefix(workspace_dir).unwrap_or(path).to_path_buf(),
                diagnostics,
            }),
            _ => None,
        })
        .collect()
}

/// Tells the operator how many findings in-code directives hid; silent when there are none.
pub(super) fn print_summary(files: &[FileHidden]) {
    if let Some(summary) = summary(files) {
        println!("{summary}");
    }
}

fn summary(files: &[FileHidden]) -> Option<String> {
    let mut by_code: BTreeMap<&str, usize> = BTreeMap::new();
    for hidden in files {
        match hidden {
            FileHidden::Empty => {}
            FileHidden::Counts(counts) => {
                for &(code, count) in counts {
                    *by_code.entry(code.as_str()).or_default() += count;
                }
            }
            FileHidden::Spans(spans) => {
                for span in spans {
                    *by_code.entry(span.code.as_str()).or_default() += 1;
                }
            }
            FileHidden::Full(diagnostics) => {
                for finding in diagnostics {
                    *by_code.entry(finding.code.as_str()).or_default() += 1;
                }
            }
        }
    }
    if by_code.is_empty() {
        return None;
    }
    let total: usize = by_code.values().sum();
    let mut codes: Vec<_> = by_code.into_iter().collect();
    // Stable: equal counts keep the order of the codes.
    codes.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
    let codes: Vec<String> =
        codes.into_iter().map(|(code, count)| format!("{code}: {count}")).collect();
    Some(format!("Suppressed by in-code directives: {total} ({})", codes.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(code: &str) -> DiagnosticOutput {
        DiagnosticOutput {
            code: code.to_owned(),
            message: String::new(),
            severity: "Warning".to_owned(),
            start_line: 0,
            start_line_platform: None,
            start_column: 0,
            end_line: 0,
            end_column: 1,
            tags: vec![],
        }
    }

    #[test]
    fn summary_counts_codes_over_all_files() {
        assert_eq!(summary(&[FileHidden::Empty, FileHidden::Empty]), None);
        let files = [
            FileHidden::Full(vec![finding("SelfAssign"), finding("MagicNumber")]),
            FileHidden::Empty,
            FileHidden::Counts(vec![
                (DiagnosticCode::LineLength, 1),
                (DiagnosticCode::SelfAssign, 1),
            ]),
        ];
        assert_eq!(
            summary(&files).unwrap(),
            "Suppressed by in-code directives: 4 (SelfAssign: 2, LineLength: 1, MagicNumber: 1)"
        );
    }

    #[test]
    fn retention_selects_lightest_representation_needed() {
        assert_eq!(Retention::select(false, false, false), Retention::Drop);
        assert_eq!(Retention::select(false, false, true), Retention::Drop);
        assert_eq!(Retention::select(false, true, false), Retention::CountsOnly);
        assert_eq!(Retention::select(false, true, true), Retention::AuthorFilterCounts);
        assert_eq!(Retention::select(true, false, false), Retention::Full);
        assert_eq!(Retention::select(true, true, true), Retention::Full);
    }
}
