#![allow(dead_code)] // Shared by process and resident tests, which use different adapters.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const MODULE: &str = include_str!("Module.bsl");
pub const WARNING: &str = "invalid value for diagnostic code";
pub const PRIVATE_VALUE: &str = "shape-value-must-stay-private";
pub type Finding = (String, u64, u64, u64, u64);

/// A key the analyzer does not know: its warning comes only from loading a config that carries
/// it, so the warning tells the load of the reloaded config from every load before it.
pub const RELOAD_KEY: &str = "ReloadMarker = true\n";
pub const RELOAD_WARNING: &str = "unknown diagnostic code `ReloadMarker`";

/// Each config load logs its warning once, and a backend that is starting (or replaced by a
/// reload) still loads the config a few times after it answers its first request, so the
/// counts of loads and of resident revisions have no stable sampling point. A load per request
/// cannot hide in that noise: it grows them by at least one for every request, so this many
/// requests outgrow any startup sequence (at most 5 loads per backend, 8 with an in-place
/// reload before a replacement).
pub const PULLS_PER_LOAD_BOUND: usize = 16;

pub fn config(min_word_length: usize) -> String {
    format!(
        r#"[source]
root = "src"
[platform_help]
source = "none"
[diagnostics.parameters]
Typo = {{ minWordLength = {min_word_length} }}
RewriteMethodParameter = true
LineLength = "{PRIVATE_VALUE}"
"#
    )
}

pub fn project(root: &Path) -> String {
    let source = MODULE.replace("\r\n", "\n").replace('\n', "\r\n");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/Module.bsl"), &source).unwrap();
    std::fs::write(root.join("bsl-analyzer.toml"), config(3)).unwrap();
    source
}

pub fn replace_config(root: &Path, min_word_length: usize) {
    let next = root.join("bsl-analyzer.toml.next");
    std::fs::write(&next, config(min_word_length)).unwrap();
    std::fs::rename(next, root.join("bsl-analyzer.toml")).unwrap();
}

/// [`replace_config`] with a key the analyzer does not know, which makes the load of this
/// config log [`RELOAD_WARNING`].
pub fn replace_config_marked(root: &Path, min_word_length: usize) {
    let next = root.join("bsl-analyzer.toml.next");
    std::fs::write(&next, format!("{}{RELOAD_KEY}", config(min_word_length))).unwrap();
    std::fs::rename(next, root.join("bsl-analyzer.toml")).unwrap();
}

/// The `BSL_LOG_FILE` value that gives every analyzer process its own log in `dir`. A config
/// change can replace the backend, which inherits the variable; an explicit file is truncated
/// on start, so a shared name would let the replacement erase what the old backend logged.
/// Keep `dir` outside the project root, which the server watches: a log inside it turns every
/// log line into a file change that reloads the project and logs again.
pub fn log_template(dir: &Path) -> PathBuf {
    dir.join("analyzer-{pid}.log")
}

/// How long a read of a live child's log may keep retrying before the test fails. A log writer
/// on Windows holds a mandatory lock on its file for the duration of a write, so only that
/// short window — not a stalled writer — is tolerated.
const LOG_READ_BUDGET: Duration = Duration::from_secs(10);

/// Reads one `analyzer-*.log` while its child is still running. The Windows log writer locks
/// the whole file for every write, and a read that lands in that window fails with
/// `ERROR_LOCK_VIOLATION`; a log listed by [`session_log`] can also be gone for a moment. Both
/// are retried within [`LOG_READ_BUDGET`]; any other error, and one that outlasts the budget,
/// is returned to the caller.
fn read_live_log(path: &Path) -> std::io::Result<String> {
    let deadline = Instant::now() + LOG_READ_BUDGET;
    loop {
        match std::fs::read_to_string(path) {
            Ok(text) => return Ok(text),
            Err(error) if is_transient_log_error(&error) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
}

fn is_transient_log_error(error: &std::io::Error) -> bool {
    // Windows `ERROR_SHARING_VIOLATION` and `ERROR_LOCK_VIOLATION`, raised by a mandatory lock
    // of the live writer.
    matches!(error.raw_os_error(), Some(32) | Some(33))
        || error.kind() == std::io::ErrorKind::NotFound
}

/// Everything every process that logged into `dir` through [`log_template`] has written. The
/// logs only grow, so a count over them never goes down.
pub fn session_log(dir: &Path) -> String {
    let mut logs: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("analyzer-") && name.ends_with(".log"))
        })
        .collect();
    logs.sort();
    logs.iter()
        .map(|path| {
            read_live_log(path)
                .unwrap_or_else(|error| panic!("reading {} kept failing: {error}", path.display()))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn selected(code: &str) -> bool {
    matches!(code, "Typo" | "RewriteMethodParameter")
}

pub fn expected(source: &str, utf16: bool, include_typos: bool) -> Vec<Finding> {
    let mut findings = Vec::new();
    let mut add = |code: &str, offset: usize, word: &str| {
        let prefix = &source[..offset];
        let line = prefix.bytes().filter(|&b| b == b'\n').count() as u64;
        let line_prefix = prefix.rsplit('\n').next().unwrap();
        let column =
            if utf16 { line_prefix.encode_utf16().count() } else { line_prefix.chars().count() }
                as u64;
        let length = if utf16 { word.encode_utf16().count() } else { word.chars().count() } as u64;
        findings.push((code.to_owned(), line, column, line, column + length));
    };
    add("RewriteMethodParameter", source.find("Value = 21").unwrap(), "Value");
    if include_typos {
        for (offset, word) in source.match_indices("гатово") {
            add("Typo", offset, word);
        }
    }
    findings.sort();
    findings
}

pub fn legacy_ranges(findings: &[Value]) -> Vec<Finding> {
    let mut ranges: Vec<_> = findings
        .iter()
        .filter_map(|finding| {
            let code = finding["code"].as_str().unwrap();
            if !selected(code) {
                return None;
            }
            let range = finding.get("range").unwrap_or(finding);
            Some((
                code.to_owned(),
                range["start_line"].as_u64().unwrap(),
                range["start_column"].as_u64().unwrap(),
                range["end_line"].as_u64().unwrap(),
                range["end_column"].as_u64().unwrap(),
            ))
        })
        .collect();
    ranges.sort();
    ranges
}

pub fn lsp_ranges(findings: &[Value]) -> Vec<Finding> {
    let mut ranges: Vec<_> = findings
        .iter()
        .filter_map(|finding| {
            let code = finding["code"].as_str().unwrap();
            if !selected(code) {
                return None;
            }
            let range = &finding["range"];
            Some((
                code.to_owned(),
                range["start"]["line"].as_u64().unwrap(),
                range["start"]["character"].as_u64().unwrap(),
                range["end"]["line"].as_u64().unwrap(),
                range["end"]["character"].as_u64().unwrap(),
            ))
        })
        .collect();
    ranges.sort();
    ranges
}

pub fn warning_count(log: &str) -> usize {
    assert!(!log.contains(PRIVATE_VALUE), "invalid config value leaked: {log}");
    let warnings: Vec<_> = log.lines().filter(|line| line.contains(WARNING)).collect();
    for warning in &warnings {
        for field in [
            "LineLength",
            "[diagnostics.parameters]",
            "bsl-analyzer.toml",
            "bool",
            "table",
            "default",
        ] {
            assert!(warning.contains(field), "missing {field}: {warning}");
        }
    }
    warnings.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_live_writer_lock_and_a_vanished_log_are_retried() {
        for code in [32, 33] {
            assert!(
                is_transient_log_error(&std::io::Error::from_raw_os_error(code)),
                "Windows sharing/lock violation {code}"
            );
        }
        assert!(is_transient_log_error(&std::io::ErrorKind::NotFound.into()));
        assert!(!is_transient_log_error(&std::io::ErrorKind::PermissionDenied.into()));
    }
}
