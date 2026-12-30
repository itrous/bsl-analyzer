use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use bsl_analyzer::reporters::SuppressedFindings;
use ide::DiagnosticOutput;
use vfs::FileId;

/// Pairs the hidden findings, index-aligned with `files`, with the paths a report names.
pub(super) fn by_file(
    files: &[(FileId, PathBuf)],
    hidden: Vec<Vec<DiagnosticOutput>>,
    workspace_dir: &Path,
) -> Vec<SuppressedFindings> {
    files
        .iter()
        .zip(hidden)
        .filter(|(_, diagnostics)| !diagnostics.is_empty())
        .map(|((_, path), diagnostics)| SuppressedFindings {
            relative_path: path.strip_prefix(workspace_dir).unwrap_or(path).to_path_buf(),
            diagnostics,
        })
        .collect()
}

/// Tells the operator how many findings in-code directives hid; silent when there are none.
pub(super) fn print_summary(files: &[Vec<DiagnosticOutput>]) {
    if let Some(summary) = summary(files) {
        println!("{summary}");
    }
}

fn summary(files: &[Vec<DiagnosticOutput>]) -> Option<String> {
    let mut by_code: BTreeMap<&str, usize> = BTreeMap::new();
    for finding in files.iter().flatten() {
        *by_code.entry(finding.code.as_str()).or_default() += 1;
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
        assert_eq!(summary(&[vec![], vec![]]), None);
        let files = [
            vec![finding("SelfAssign"), finding("MagicNumber")],
            vec![],
            vec![finding("LineLength"), finding("SelfAssign")],
        ];
        assert_eq!(
            summary(&files).unwrap(),
            "Suppressed by in-code directives: 4 (SelfAssign: 2, LineLength: 1, MagicNumber: 1)"
        );
    }
}
