//! The completeness gate: no inline conventional-name literal outside the
//! dictionary crate.
//!
//! The scan is STRUCTURAL — string literals shaped like conventional names
//! (`*.bsl`/`*.xml`/`*.bin` suffixes, bare extension literals, bare
//! `…Module` stems, service segment names) — rather than dictionary-driven,
//! so a name missing from the dictionary still lands in the findings instead
//! of hiding behind its own omission. Every finding must be covered by an
//! explicit allowlist row (`gate_allowlist.tsv`: path, literal, count,
//! cause); an uncovered finding, a count drift or a stale row each fail the
//! test. Rows exist for exactly three causes: constructing a canonical
//! spelling, a site outside the class (XML element tags, analyzer config
//! names), or a comparison not yet routed through the dictionary — the last
//! kind is the migration's shrinking frontier.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Normal,
    LineComment,
    BlockComment(u32),
}

/// A string literal's inner text plus its byte span in the file.
struct Literal {
    text: String,
    start: usize,
}

/// Lex one source file: collect string literals and a masked copy where
/// comments and literal contents are blanked, so brace/attribute scanning
/// cannot be confused by code-shaped text inside them.
fn lex(source: &str) -> (Vec<Literal>, String) {
    let bytes = source.as_bytes();
    let mut masked = bytes.to_vec();
    let mut literals = Vec::new();
    let mut state = State::Normal;
    let mut i = 0;

    while i < bytes.len() {
        match state {
            State::LineComment => {
                if bytes[i] == b'\n' {
                    state = State::Normal;
                } else {
                    masked[i] = b' ';
                }
                i += 1;
            }
            State::BlockComment(depth) => {
                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    masked[i] = b' ';
                    masked[i + 1] = b' ';
                    i += 2;
                    state = if depth == 1 { State::Normal } else { State::BlockComment(depth - 1) };
                } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    masked[i] = b' ';
                    masked[i + 1] = b' ';
                    i += 2;
                    state = State::BlockComment(depth + 1);
                } else {
                    if bytes[i] != b'\n' {
                        masked[i] = b' ';
                    }
                    i += 1;
                }
            }
            State::Normal => {
                let prev_is_ident =
                    i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
                    state = State::LineComment;
                    masked[i] = b' ';
                    i += 1;
                } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    state = State::BlockComment(1);
                    masked[i] = b' ';
                    i += 1;
                } else if !prev_is_ident && raw_string_open(bytes, i).is_some() {
                    let (content_start, hashes) = raw_string_open(bytes, i).unwrap();
                    let end = raw_string_end(bytes, content_start, hashes);
                    for m in &mut masked[content_start..end] {
                        if *m != b'\n' {
                            *m = b' ';
                        }
                    }
                    literals.push(Literal {
                        text: source[content_start..end].to_string(),
                        start: content_start,
                    });
                    i = (end + 1 + hashes).min(bytes.len());
                } else if bytes[i] == b'"' {
                    let content_start = i + 1;
                    let end = plain_string_end(bytes, content_start);
                    for m in &mut masked[content_start..end] {
                        if *m != b'\n' {
                            *m = b' ';
                        }
                    }
                    literals.push(Literal {
                        text: source[content_start..end].to_string(),
                        start: content_start,
                    });
                    i = (end + 1).min(bytes.len());
                } else if bytes[i] == b'\'' {
                    i = skip_char_or_lifetime(bytes, i, &mut masked);
                } else {
                    i += 1;
                }
            }
        }
    }

    let masked = String::from_utf8_lossy(&masked).into_owned();
    (literals, masked)
}

fn raw_string_open(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    let mut j = i;
    if matches!(bytes.get(j), Some(b'b') | Some(b'c')) {
        j += 1;
    }
    if bytes.get(j) != Some(&b'r') {
        return None;
    }
    j += 1;
    let mut hashes = 0;
    while bytes.get(j) == Some(&b'#') {
        hashes += 1;
        j += 1;
    }
    (bytes.get(j) == Some(&b'"')).then_some((j + 1, hashes))
}

fn raw_string_end(bytes: &[u8], content_start: usize, hashes: usize) -> usize {
    let mut i = content_start;
    while i < bytes.len() {
        if bytes[i] == b'"'
            && bytes[i + 1..].len() >= hashes
            && bytes[i + 1..i + 1 + hashes].iter().all(|&b| b == b'#')
        {
            return i;
        }
        i += 1;
    }
    bytes.len()
}

fn plain_string_end(bytes: &[u8], content_start: usize) -> usize {
    let mut i = content_start;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return i,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// Advance past a char literal, or past a bare lifetime tick. Char contents
/// are masked so a `'{'` cannot unbalance the brace scan.
fn skip_char_or_lifetime(bytes: &[u8], i: usize, masked: &mut [u8]) -> usize {
    match bytes.get(i + 1) {
        Some(b'\\') => {
            let mut j = i + 3;
            while j < bytes.len() && bytes[j] != b'\'' {
                j += 1;
            }
            for m in masked.iter_mut().take(j).skip(i + 1) {
                *m = b' ';
            }
            j + 1
        }
        Some(&c) if bytes.get(i + 2) == Some(&b'\'') => {
            let _ = c;
            masked[i + 1] = b' ';
            i + 3
        }
        _ => i + 1,
    }
}

/// Byte ranges of items behind a test-only `#[cfg(...)]`, found on the masked
/// text: attribute, any stacked attributes after it, then either a braced
/// body to its matching brace or a semicolon item.
fn test_regions(masked: &str) -> Vec<(usize, usize)> {
    let bytes = masked.as_bytes();
    let mut regions = Vec::new();
    let mut search_from = 0;
    while let Some(found) = masked[search_from..].find("#[") {
        let attr_start = search_from + found;
        let Some((attr_text, attr_end)) = balanced(bytes, attr_start + 1, b'[', b']') else {
            search_from = attr_start + 2;
            continue;
        };
        let attr_text = &masked[attr_text.0..attr_text.1];
        if !is_test_only_cfg(attr_text) {
            search_from = attr_end;
            continue;
        }
        let mut cursor = attr_end;
        loop {
            while bytes.get(cursor).is_some_and(|b| b.is_ascii_whitespace()) {
                cursor += 1;
            }
            if bytes.get(cursor) == Some(&b'#') && bytes.get(cursor + 1) == Some(&b'[') {
                match balanced(bytes, cursor + 1, b'[', b']') {
                    Some((_, end)) => cursor = end,
                    None => break,
                }
            } else {
                break;
            }
        }
        let mut depth = 0i32;
        let mut end = cursor;
        while end < bytes.len() {
            match bytes[end] {
                b'{' if depth == 0 => {
                    end = balanced(bytes, end, b'{', b'}').map(|(_, e)| e).unwrap_or(bytes.len());
                    break;
                }
                b';' if depth == 0 => {
                    end += 1;
                    break;
                }
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth -= 1,
                _ => {}
            }
            end += 1;
        }
        regions.push((attr_start, end));
        search_from = end.max(attr_end);
    }
    regions
}

/// From an opener at `open_at`, the inner span and the index just past the
/// matching closer.
fn balanced(bytes: &[u8], open_at: usize, open: u8, close: u8) -> Option<((usize, usize), usize)> {
    debug_assert_eq!(bytes[open_at], open);
    let mut depth = 0;
    for (offset, &b) in bytes[open_at..].iter().enumerate() {
        if b == open {
            depth += 1;
        } else if b == close {
            depth -= 1;
            if depth == 0 {
                let end = open_at + offset;
                return Some(((open_at + 1, end), end + 1));
            }
        }
    }
    None
}

/// Whether this attribute makes its item TEST-ONLY: `cfg(test)` or
/// `cfg(all(test, …))`. `cfg(not(test))`, `cfg(any(test, …))` and
/// `cfg_attr(test, …)` all leave the item in production builds, so their
/// Walk back from an attribute's `#` over any directly preceding attributes,
/// so `#[path = …]` written before `#[cfg(test)]` is inside the window.
fn attribute_run_start(source: &str, attr_start: usize) -> usize {
    let bytes = source.as_bytes();
    let mut pos = attr_start;
    loop {
        let mut i = pos;
        while i > 0 && bytes[i - 1].is_ascii_whitespace() {
            i -= 1;
        }
        if i == 0 || bytes[i - 1] != b']' {
            return pos;
        }
        let Some(open) = source[..i].rfind("#[") else { return pos };
        pos = open;
    }
}

/// Fold `..` components of a `#[path]` target so the exclusion compares equal
/// to the walker's spelling of the same file.
fn normalize_rel(rel: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in rel.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

/// regions must stay in the scan.
fn is_test_only_cfg(attr_text: &str) -> bool {
    let normalized: String = attr_text.chars().filter(|c| !c.is_whitespace()).collect();
    let Some(inner) = normalized.strip_prefix("cfg(").and_then(|s| s.strip_suffix(")")) else {
        return false;
    };
    predicate_requires_test(inner)
}

/// Whether a cfg predicate can only be true under `test`: the bare word, or an
/// `all(...)` with at least one top-level conjunct that itself requires test.
/// `not(...)`/`any(...)` never require it.
fn predicate_requires_test(pred: &str) -> bool {
    if pred == "test" {
        return true;
    }
    let Some(inner) = pred.strip_prefix("all(").and_then(|s| s.strip_suffix(")")) else {
        return false;
    };
    split_top_level(inner).any(predicate_requires_test)
}

fn split_top_level(s: &str) -> impl Iterator<Item = &str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts.into_iter()
}

/// Is this literal shaped like a conventional name?
///
/// Every check is case-insensitive: the ci-comparison family spells its
/// literals in whatever case it likes (`eq_ignore_ascii_case("objectmodule")`),
/// so an exact-case scan would be blind to precisely the comparisons this gate
/// polices. Unrelated same-spelling words (graph node kinds `form`, `module`)
/// land in the allowlist as out-of-class rows.
fn is_conventional_shape(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if [
        ".bsl", ".xml", ".bin", ".mdo", ".form", ".oform", ".rights", ".distr", ".cmi", ".dcs",
        ".mxlx", ".pmf",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
    {
        return true;
    }
    if matches!(
        lower.as_str(),
        "bsl"
            | "xml"
            | "bin"
            | "mdo"
            | "oform"
            | "rights"
            | "distr"
            | "cmi"
            | "dcs"
            | "mxlx"
            | "pmf"
    ) {
        return true;
    }
    if matches!(lower.as_str(), "ext" | "form" | "forms" | "baseform" | "commands") {
        return true;
    }
    // Bare module stems the way the debugger compares them after
    // `file_stem()`: alphabetic, `…Module` in any ASCII case — a ci comparison
    // spells the literal however it likes; unrelated same-spelling words go to
    // the allowlist as out-of-class rows.
    if lower.ends_with("module") && text.bytes().all(|b| b.is_ascii_alphabetic()) {
        return true;
    }
    false
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap().to_path_buf()
}

fn scanned_files(root: &Path) -> Vec<PathBuf> {
    let crates_dir = root.join("crates");
    let mut files = Vec::new();
    for crate_entry in fs::read_dir(&crates_dir).unwrap().flatten() {
        let crate_dir = crate_entry.path();
        // The dictionary and this gate legitimately spell every conventional
        // name, and the two fixture crates exist only for tests — none of the
        // three is production surface.
        let skip = crate_dir
            .file_name()
            .is_some_and(|n| n == "bsl-conventions" || n == "test-fixture" || n == "test-utils");
        if skip {
            continue;
        }
        for sub in ["src", "examples"] {
            let dir = crate_dir.join(sub);
            if !dir.is_dir() {
                continue;
            }
            for entry in walkdir::WalkDir::new(&dir).into_iter().flatten() {
                if entry.file_type().is_file()
                    && entry.path().extension().is_some_and(|e| e == "rs")
                {
                    files.push(entry.path().to_path_buf());
                }
            }
        }
        // Build scripts are production targets of their crate.
        let build_rs = crate_dir.join("build.rs");
        if build_rs.is_file() {
            files.push(build_rs);
        }
    }
    // So is the workspace's own task runner.
    let xtask_src = root.join("xtask/src");
    if xtask_src.is_dir() {
        for entry in walkdir::WalkDir::new(&xtask_src).into_iter().flatten() {
            if entry.file_type().is_file() && entry.path().extension().is_some_and(|e| e == "rs") {
                files.push(entry.path().to_path_buf());
            }
        }
    }
    files.sort();
    files
}

/// Test code that lives in its own file: the workspace convention names such
/// files `tests.rs` / `*_tests.rs` / `test_support.rs` / `test_utils.rs` or
/// puts them under a `tests/` directory inside `src`. Their `#[cfg(test)]`
/// lives on the DECLARATION (often behind `#[path]`), not in the file, so
/// the region scan cannot see it.
fn is_test_named(file: &Path) -> bool {
    let name_is_test = file.file_stem().and_then(|s| s.to_str()).is_some_and(|s| {
        s == "tests" || s == "test_support" || s == "test_utils" || s.ends_with("_tests")
    });
    name_is_test || file.components().any(|c| c.as_os_str() == "tests")
}

/// Module names declared as `#[cfg(test)] mod name;` inside the given test
/// regions: their bodies live in sibling files that are compiled only under
/// test, so those files must leave the scan entirely.
fn test_module_names(source: &str, masked: &str, regions: &[(usize, usize)]) -> Vec<String> {
    let mut names = Vec::new();
    for &(start, end) in regions {
        let region = &masked[start..end.min(masked.len())];
        if region.contains('{') {
            continue;
        }
        let Some(found) = region.find("mod ") else { continue };
        let rest = &region[found + 4..];
        let name: String =
            rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
        if name.is_empty() || !rest[name.len()..].trim_start().starts_with(';') {
            continue;
        }
        // A `#[path = "…"]` on the declaration points the module at an
        // arbitrary file — then the TARGET is the excluded file, and the module
        // name means nothing on disk. The attribute may precede `#[cfg(test)]`,
        // so the search window extends back over the whole attribute run. The
        // masked text blanks string contents, so the spelling comes from the
        // ORIGINAL source at the same offsets.
        let window_start = attribute_run_start(source, start);
        let region_src = &source[window_start..end.min(source.len())];
        if let Some(p) = region_src.find("path") {
            let after = &region_src[p..];
            if let (Some(q1), Some(_)) = (after.find('"'), after.find('=')) {
                if let Some(q2) = after[q1 + 1..].find('"') {
                    let target = &after[q1 + 1..q1 + 1 + q2];
                    if let Some(stem) = target.strip_suffix(".rs") {
                        names.push(normalize_rel(stem));
                        continue;
                    }
                }
            }
        }
        names.push(name);
    }
    names
}

type Findings = BTreeMap<(String, String), usize>;

fn collect_findings(root: &Path) -> Findings {
    let mut lexed = Vec::new();
    let mut excluded_files: Vec<PathBuf> = Vec::new();
    for file in scanned_files(root) {
        if is_test_named(&file) {
            continue;
        }
        let Ok(source) = fs::read_to_string(&file) else { continue };
        let (literals, masked) = lex(&source);
        let regions = test_regions(&masked);
        // `mod x;` in `foo.rs` resolves into `foo/x.rs`, in `mod.rs`/`lib.rs`/
        // `main.rs` into a sibling; probe both spellings — a miss just adds a
        // path that never matches.
        let dir = file.parent().unwrap();
        let stem_dir = file.file_stem().map(|s| dir.join(s));
        for name in test_module_names(&source, &masked, &regions) {
            excluded_files.push(dir.join(format!("{name}.rs")));
            excluded_files.push(dir.join(&name));
            if let Some(stem_dir) = &stem_dir {
                excluded_files.push(stem_dir.join(format!("{name}.rs")));
                excluded_files.push(stem_dir.join(&name));
            }
        }
        lexed.push((file, literals, regions));
    }

    let mut findings: Findings = BTreeMap::new();
    for (file, literals, regions) in lexed {
        if excluded_files.iter().any(|ex| file == *ex || file.starts_with(ex)) {
            continue;
        }
        let rel = file.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
        for literal in literals {
            if regions.iter().any(|&(s, e)| literal.start >= s && literal.start < e) {
                continue;
            }
            if is_conventional_shape(&literal.text) {
                *findings.entry((rel.clone(), literal.text)).or_default() += 1;
            }
        }
    }
    findings
}

struct AllowRow {
    count: usize,
    cause: String,
}

fn load_allowlist(path: &Path) -> BTreeMap<(String, String), AllowRow> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let mut rows = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split('\t');
        let (Some(file), Some(literal), Some(count), Some(cause)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            panic!("строка allowlist не из четырёх колонок: {line:?}");
        };
        let count: usize = count.parse().unwrap_or_else(|_| panic!("не число: {line:?}"));
        rows.insert(
            (file.to_string(), literal.to_string()),
            AllowRow { count, cause: cause.to_string() },
        );
    }
    rows
}

#[test]
fn no_conventional_name_literal_lives_outside_the_dictionary_unaccounted() {
    let root = workspace_root();
    let findings = collect_findings(&root);
    let allowlist_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/gate_allowlist.tsv");
    let allowlist = load_allowlist(&allowlist_path);

    let mut missing = Vec::new();
    let mut drifted = Vec::new();
    for ((file, literal), &count) in &findings {
        match allowlist.get(&(file.clone(), literal.clone())) {
            None => missing.push(format!("{file}\t{literal}\t{count}\tсравнение")),
            Some(row) if row.count != count => {
                drifted
                    .push(format!("{file}\t{literal}: в allowlist {}, найдено {count}", row.count));
            }
            Some(_) => {}
        }
    }
    // Финал миграции: причина «сравнение» исчерпана — inline-сравнение
    // конвенционного имени возможно только словарём. Новая строка с такой
    // причиной — это возврат класса, а не учёт.
    let comparisons: Vec<String> = allowlist
        .iter()
        .filter(|(_, row)| row.cause.starts_with("сравнение"))
        .map(|((file, literal), _)| format!("{file}\t{literal}"))
        .collect();

    let stale: Vec<String> = allowlist
        .keys()
        .filter(|key| !findings.contains_key(*key))
        .map(|(file, literal)| format!("{file}\t{literal}"))
        .collect();

    assert!(
        missing.is_empty() && drifted.is_empty() && stale.is_empty() && comparisons.is_empty(),
        "гейт словаря разошёлся с кодом.\n\
         \nНе учтено в allowlist (готовые строки, причину назначить осознанно):\n{}\
         \nСчёт разошёлся:\n{}\
         \nПротухшие строки allowlist:\n{}\
         \nНедопустимая причина «сравнение»:\n{}\n",
        missing.join("\n"),
        drifted.join("\n"),
        stale.join("\n"),
        comparisons.join("\n"),
    );
}

/// The gate must be able to fail: a synthetic source with one inline
/// comparison of each structural shape yields findings.
#[test]
fn the_scanner_sees_every_structural_shape() {
    let source = r#"
fn f(p: &std::path::Path) -> bool {
    let a = p.extension().is_some_and(|e| e == "bsl");
    let b = p.ends_with("Ext/Module.bsl");
    let c = p.file_stem().is_some_and(|s| s == "ObjectModule");
    let d = p.file_name().is_some_and(|n| n == "Configuration.xml");
    let e = p.file_name().is_some_and(|n| n == "Ext");
    a || b || c || d || e
}
#[cfg(test)]
mod tests {
    fn hidden() -> &'static str { "SessionModule.bsl" }
}
"#;
    let (literals, masked) = lex(source);
    let excluded = test_regions(&masked);
    let visible: Vec<&str> = literals
        .iter()
        .filter(|l| !excluded.iter().any(|&(s, e)| l.start >= s && l.start < e))
        .filter(|l| is_conventional_shape(&l.text))
        .map(|l| l.text.as_str())
        .collect();
    assert_eq!(
        visible,
        ["bsl", "Ext/Module.bsl", "ObjectModule", "Configuration.xml", "Ext"],
        "все пять форм видимы, а литерал под #[cfg(test)] исключён"
    );
}

/// Production-line budget for any non-test `.rs` file outside the ratchet allowlist.
const DEFAULT_PROD_LINE_BUDGET: usize = 1_000;

/// When an allowlisted file shrinks by more than this many lines below its recorded cap,
/// the gate asks to lower the cap so the ratchet frontier actually moves down.
const FILE_BUDGET_RATCHET_SLACK: usize = 100;

/// Count lines in `source` whose byte span is not completely inside any `#[cfg(test)]`
/// region, so inline unit-test modules never penalize a file's production budget.
fn prod_line_count(source: &str, regions: &[(usize, usize)]) -> usize {
    let mut count = 0;
    let mut offset = 0;
    for chunk in source.split_inclusive('\n') {
        let end = offset + chunk.len();
        let trimmed_end = chunk
            .strip_suffix('\n')
            .and_then(|s| s.strip_suffix('\r').or(Some(s)))
            .map(|s| offset + s.len())
            .unwrap_or(end);
        let in_test = regions.iter().any(|&(rs, re)| offset >= rs && trimmed_end <= re);
        if !in_test {
            count += 1;
        }
        offset = end;
    }
    count
}

fn collect_prod_line_counts(root: &Path) -> BTreeMap<String, usize> {
    let mut lexed = Vec::new();
    let mut excluded_files: Vec<PathBuf> = Vec::new();
    for file in scanned_files(root) {
        if is_test_named(&file) {
            continue;
        }
        let Ok(source) = fs::read_to_string(&file) else { continue };
        let (_, masked) = lex(&source);
        let regions = test_regions(&masked);
        let dir = file.parent().unwrap();
        let stem_dir = file.file_stem().map(|s| dir.join(s));
        for name in test_module_names(&source, &masked, &regions) {
            excluded_files.push(dir.join(format!("{name}.rs")));
            excluded_files.push(dir.join(&name));
            if let Some(stem_dir) = &stem_dir {
                excluded_files.push(stem_dir.join(format!("{name}.rs")));
                excluded_files.push(stem_dir.join(&name));
            }
        }
        let prod_lines = prod_line_count(&source, &regions);
        lexed.push((file, prod_lines));
    }

    let mut counts = BTreeMap::new();
    for (file, prod_lines) in lexed {
        if excluded_files.iter().any(|ex| file == *ex || file.starts_with(ex)) {
            continue;
        }
        let rel = file.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
        counts.insert(rel, prod_lines);
    }
    counts
}

fn load_file_budget_allowlist(path: &Path) -> BTreeMap<String, usize> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let mut rows = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split('\t');
        let (Some(file), Some(cap)) = (parts.next(), parts.next()) else {
            panic!("строка file_budget_allowlist не из двух колонок: {line:?}");
        };
        let cap: usize = cap.parse().unwrap_or_else(|_| panic!("не число: {line:?}"));
        assert!(
            rows.insert(file.to_string(), cap).is_none(),
            "дубль в file_budget_allowlist: {file}"
        );
    }
    rows
}

#[test]
fn production_files_respect_size_budget_ratchet() {
    let root = workspace_root();
    let counts = collect_prod_line_counts(&root);
    let allowlist_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/file_budget_allowlist.tsv");
    let allowlist = load_file_budget_allowlist(&allowlist_path);

    let mut over_default = Vec::new();
    let mut over_cap = Vec::new();
    let mut tighten = Vec::new();
    for (file, &prod_lines) in &counts {
        match allowlist.get(file) {
            None if prod_lines > DEFAULT_PROD_LINE_BUDGET => {
                over_default.push(format!(
                    "{file}: {prod_lines} prod-строк (бюджет {DEFAULT_PROD_LINE_BUDGET}) — разбей на модули или вынеси подсистему"
                ));
            }
            Some(&cap) if prod_lines > cap => {
                over_cap.push(format!(
                    "{file}: {prod_lines} prod-строк > потолка {cap} — монолит нельзя растить дальше"
                ));
            }
            Some(&cap) if prod_lines <= DEFAULT_PROD_LINE_BUDGET => {
                tighten.push(format!(
                    "{file}: {prod_lines} <= {DEFAULT_PROD_LINE_BUDGET} (потолок {cap}) — удали строку из file_budget_allowlist.tsv"
                ));
            }
            Some(&cap) if cap.saturating_sub(prod_lines) > FILE_BUDGET_RATCHET_SLACK => {
                tighten.push(format!(
                    "{file}: {prod_lines} prod-строк (потолок {cap}) — снизь потолок в file_budget_allowlist.tsv до {prod_lines}"
                ));
            }
            _ => {}
        }
    }

    let stale: Vec<String> = allowlist
        .keys()
        .filter(|file| !counts.contains_key(*file))
        .map(|file| format!("{file} — файл удалён или стал тестовым, удали строку из allowlist"))
        .collect();

    assert!(
        over_default.is_empty() && over_cap.is_empty() && tighten.is_empty() && stale.is_empty(),
        "гейт размера prod-файлов (ratchet) нарушен.\n\
         \nНовые файлы сверх бюджета ({DEFAULT_PROD_LINE_BUDGET} prod-строк):\n{}\
         \nРост файлов-монолитов выше потолка:\n{}\
         \nПора затянуть храповик (обнови file_budget_allowlist.tsv):\n{}\
         \nПротухшие строки allowlist:\n{}\n",
        over_default.join("\n"),
        over_cap.join("\n"),
        tighten.join("\n"),
        stale.join("\n"),
    );
}

/// The file-budget gate must count production lines accurately and ignore `#[cfg(test)]`
/// blocks, including inline `mod tests`.
#[test]
fn the_file_budget_scanner_counts_only_production_lines() {
    let source = "pub fn a() {}\npub fn b() {}\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        let x = 1;\n    }\n}\npub fn c() {}\n";
    let (_, masked) = lex(source);
    let regions = test_regions(&masked);
    assert_eq!(prod_line_count(source, &regions), 3);
}

/// Files under `crates/ide-diagnostics/src/` explicitly allowed to invoke `parse_sdbl*` /
/// `lower_sdbl*` directly (bare standalone query validation outside a BSL module).
const SDBL_REPARSE_ALLOWLIST: &[&str] = &["crates/ide-diagnostics/src/standalone_query.rs"];

const CST_CFG_CONTROL_KINDS: &[&str] = &[
    "IF_STMT",
    "WHILE_STMT",
    "FOR_STMT",
    "FOR_EACH_STMT",
    "TRY_STMT",
    "ELSIF_CLAUSE",
    "ELSE_CLAUSE",
    "EXCEPT_CLAUSE",
];

fn prod_masked_code(masked: &str, regions: &[(usize, usize)]) -> String {
    let mut bytes = masked.as_bytes().to_vec();
    for &(start, end) in regions {
        let clamped_end = end.min(bytes.len());
        for b in &mut bytes[start.min(clamped_end)..clamped_end] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn contains_ident_prefix(code: &str, prefix: &str) -> bool {
    let bytes = code.as_bytes();
    let mut search_from = 0;
    while let Some(pos) = code[search_from..].find(prefix) {
        let idx = search_from + pos;
        let prev_ok =
            idx == 0 || !(bytes[idx - 1].is_ascii_alphanumeric() || bytes[idx - 1] == b'_');
        if prev_ok {
            return true;
        }
        search_from = idx + prefix.len();
    }
    false
}

fn contains_whole_ident(code: &str, ident: &str) -> bool {
    let bytes = code.as_bytes();
    let mut search_from = 0;
    while let Some(pos) = code[search_from..].find(ident) {
        let idx = search_from + pos;
        let end = idx + ident.len();
        let prev_ok =
            idx == 0 || !(bytes[idx - 1].is_ascii_alphanumeric() || bytes[idx - 1] == b'_');
        let next_ok =
            end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if prev_ok && next_ok {
            return true;
        }
        search_from = end;
    }
    false
}

#[derive(Debug, Default, PartialEq, Eq)]
struct LayerViolations {
    sdbl_reparse: Vec<String>,
    cst_cfg_walk: Vec<String>,
    dataflow_solver: Vec<String>,
}

fn scan_ide_diagnostics_layer_masked(
    rel: &str,
    masked: &str,
    regions: &[(usize, usize)],
    out: &mut LayerViolations,
) {
    let prod = prod_masked_code(masked, regions);

    if contains_ident_prefix(&prod, "parse_sdbl") || contains_ident_prefix(&prod, "lower_sdbl") {
        out.sdbl_reparse.push(rel.to_string());
    }

    if rel.starts_with("crates/ide-diagnostics/src/handlers/") {
        if contains_whole_ident(&prod, "DataflowSolver") {
            out.dataflow_solver.push(rel.to_string());
        }
        if contains_whole_ident(&prod, "STMT_LIST")
            && CST_CFG_CONTROL_KINDS.iter().any(|kind| contains_whole_ident(&prod, kind))
        {
            out.cst_cfg_walk.push(rel.to_string());
        }
    }
}

fn scan_ide_diagnostics_layer_source(rel: &str, source: &str, out: &mut LayerViolations) {
    let (_, masked) = lex(source);
    let regions = test_regions(&masked);
    scan_ide_diagnostics_layer_masked(rel, &masked, &regions, out);
}

fn collect_ide_diagnostics_layer_violations(root: &Path) -> LayerViolations {
    let dir = root.join("crates/ide-diagnostics/src");
    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(&dir).into_iter().flatten() {
        if entry.file_type().is_file() && entry.path().extension().is_some_and(|e| e == "rs") {
            files.push(entry.path().to_path_buf());
        }
    }
    files.sort();

    let mut lexed = Vec::new();
    let mut excluded_files: Vec<PathBuf> = Vec::new();
    for file in files {
        if is_test_named(&file) {
            continue;
        }
        let Ok(source) = fs::read_to_string(&file) else { continue };
        let (_, masked) = lex(&source);
        let regions = test_regions(&masked);
        let parent = file.parent().unwrap();
        let stem_dir = file.file_stem().map(|s| parent.join(s));
        for name in test_module_names(&source, &masked, &regions) {
            excluded_files.push(parent.join(format!("{name}.rs")));
            excluded_files.push(parent.join(&name));
            if let Some(stem_dir) = &stem_dir {
                excluded_files.push(stem_dir.join(format!("{name}.rs")));
                excluded_files.push(stem_dir.join(&name));
            }
        }
        lexed.push((file, masked, regions));
    }

    let mut violations = LayerViolations::default();
    for (file, masked, regions) in lexed {
        if excluded_files.iter().any(|ex| file == *ex || file.starts_with(ex)) {
            continue;
        }
        let rel = file.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
        scan_ide_diagnostics_layer_masked(&rel, &masked, &regions, &mut violations);
    }
    violations
}

#[test]
fn ide_diagnostics_handlers_respect_layer_boundaries() {
    let root = workspace_root();
    let violations = collect_ide_diagnostics_layer_violations(&root);

    let unexpected_reparse: Vec<&String> = violations
        .sdbl_reparse
        .iter()
        .filter(|rel| !SDBL_REPARSE_ALLOWLIST.contains(&rel.as_str()))
        .collect();
    let stale_allowlist: Vec<&&str> = SDBL_REPARSE_ALLOWLIST
        .iter()
        .filter(|allowed| !violations.sdbl_reparse.iter().any(|rel| rel == *allowed))
        .collect();

    assert!(
        unexpected_reparse.is_empty()
            && stale_allowlist.is_empty()
            && violations.cst_cfg_walk.is_empty()
            && violations.dataflow_solver.is_empty(),
        "нарушена граница слоёв в crates/ide-diagnostics:\n\
         \nПовторный парсинг/lowering SDBL вне allowlist (используй sdbl_hir_in_file / hir-ty):\n{unexpected_reparse:?}\
         \nПротухший SDBL_REPARSE_ALLOWLIST:\n{stale_allowlist:?}\
         \nЛокальный CST-обход потока управления (STMT_LIST + ветки/циклы/Попытка) в handlers (вынеси в hir-ty):\n{:?}\
         \nПрямой DataflowSolver в handlers (вынеси в hir-ty):\n{:?}\n",
        violations.cst_cfg_walk,
        violations.dataflow_solver,
    );
}

#[test]
fn the_layer_boundary_scanner_catches_sdbl_reparsing_and_cst_cfg_walks() {
    let mut violations = LayerViolations::default();
    scan_ide_diagnostics_layer_source(
        "crates/ide-diagnostics/src/handlers/bad_reparse.rs",
        r#"
pub fn check(q: &str) {
    let parsed = parser::parse_sdbl(q);
    let _ = sdbl_hir::lower_sdbl_to_hir(&parsed);
}
"#,
        &mut violations,
    );
    scan_ide_diagnostics_layer_source(
        "crates/ide-diagnostics/src/handlers/bad_cfg_walk.rs",
        r#"
pub fn scan(kind: SyntaxKind) {
    match kind {
        SyntaxKind::STMT_LIST => {}
        SyntaxKind::IF_STMT => {}
        _ => {}
    }
    let _solver = DataflowSolver::new();
}
"#,
        &mut violations,
    );
    scan_ide_diagnostics_layer_source(
        "crates/ide-diagnostics/src/handlers/clean_with_tests.rs",
        r#"
// parse_sdbl and STMT_LIST + IF_STMT in comments or strings do not count.
pub fn check() -> &'static str { "parse_sdbl DataflowSolver STMT_LIST IF_STMT" }
#[cfg(test)]
mod tests {
    fn t() {
        let _ = parser::parse_sdbl("SELECT 1");
        let _ = (SyntaxKind::STMT_LIST, SyntaxKind::IF_STMT);
        let _ = DataflowSolver::new();
    }
}
"#,
        &mut violations,
    );
    assert_eq!(
        violations,
        LayerViolations {
            sdbl_reparse: vec!["crates/ide-diagnostics/src/handlers/bad_reparse.rs".to_string()],
            cst_cfg_walk: vec!["crates/ide-diagnostics/src/handlers/bad_cfg_walk.rs".to_string()],
            dataflow_solver: vec!["crates/ide-diagnostics/src/handlers/bad_cfg_walk.rs".to_string()],
        }
    );
}
