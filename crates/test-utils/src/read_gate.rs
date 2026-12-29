//! Test-only static checker and pause-wait harness for [`stdx::read_gate`].
//!
//! Kept in `test-utils` (dev-dependency only) so production crates and binaries do not
//! compile the Rust source scanner or Linux `inotify` test observer.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use stdx::read_gate::{pause, register_gate, resume, unregister, PauseGate};

/// Marker that exempts a raw read from [`unmarked_raw_reads`]: put it, with the reason, on the
/// line of the read or on one of the four lines above it.
pub const EXEMPT_MARKER: &str = "gate-exempt:";

/// The raw content reads (`fs::read(`, `fs::read_to_string(`, `File::open(`) in the production
/// code under `src_dir` that neither go through this module nor carry [`EXEMPT_MARKER`].
///
/// This is the rule that makes the gate checkable: a crate that reads configuration sources
/// calls it from a test, and a new raw read fails that test instead of leaking silently.
/// Production code is everything outside `#[cfg(test)] mod … {` blocks (at any nesting), files
/// and directories named for tests, and modules declared `#[cfg(test)] mod name;`; `skip_dirs`
/// names directories (relative to `src_dir`) whose reads are not source reads at all, each of
/// which the caller has to defend.
pub fn unmarked_raw_reads(src_dir: &Path, skip_dirs: &[&str]) -> Vec<String> {
    scan_tree(src_dir, skip_dirs).0
}

/// The exemptions under `src_dir` that do not hold up: a [`EXEMPT_MARKER`] with no reason (fewer
/// than [`MIN_REASON_WORDS`] words) or one that covers no raw read. A marker covers exactly ONE
/// read, the first raw read on its line or within four lines below it, so a reason written for
/// one read cannot silently shelter its neighbour; a marker left behind when the read under it
/// was gated or removed is reported rather than kept as a standing excuse.
pub fn exemption_defects(src_dir: &Path, skip_dirs: &[&str]) -> Vec<String> {
    scan_tree(src_dir, skip_dirs).1
}

/// Fewest words a `gate-exempt:` reason may have.
pub const MIN_REASON_WORDS: usize = 3;

#[derive(Default, Clone)]
struct GlobalImports {
    fs_aliases: HashSet<String>,
    read_aliases: HashSet<String>,
    file_aliases: HashSet<String>,
    module_fs: HashMap<String, HashSet<String>>,
    module_read: HashMap<String, HashSet<String>>,
    module_file: HashMap<String, HashSet<String>>,
}

fn module_name_of(src_dir: &Path, path: &Path) -> Vec<String> {
    let Ok(relative) = path.strip_prefix(src_dir) else { return Vec::new() };
    let components: Vec<String> =
        relative.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    let Some(file) = components.last() else { return Vec::new() };
    let stem = file.strip_suffix(".rs").unwrap_or(file);
    let mut modules: Vec<String> = components[..components.len() - 1].to_vec();
    if !matches!(stem, "lib" | "main" | "mod") {
        modules.push(stem.to_owned());
    }
    let mut keys = Vec::new();
    if !modules.is_empty() {
        keys.push(modules.join("::"));
        if let Some(last) = modules.last() {
            keys.push(last.clone());
        }
    }
    keys
}

fn collect_production_files(
    root: &Path,
    dir: &Path,
    skip_dirs: &[&str],
    test_only: &HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let relative =
            path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
        if path.is_dir() {
            if skip_dirs.contains(&relative.as_str()) {
                continue;
            }
            collect_production_files(root, &path, skip_dirs, test_only, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") && !test_only.contains(&path) {
            out.push(path);
        }
    }
}

fn file_tokens(text: &str) -> (String, Vec<usize>) {
    let text = text.replace("\r\n", "\n");
    let lines: Vec<&str> = text.lines().collect();
    let mut line_offsets = Vec::with_capacity(lines.len());
    let mut offset = 0usize;
    for line in &lines {
        line_offsets.push(offset);
        offset += line.len() + 1;
    }
    let masked = mask_source(&text, &line_offsets, lines.len()).masked;
    (masked, line_offsets)
}

fn inline_module_blocks_from(tokens: &[Token<'_>]) -> Vec<(String, usize, usize)> {
    let mut blocks = Vec::new();
    let mut index = 0usize;
    while index + 2 < tokens.len() {
        if tokens[index].text == "mod"
            && tokens[index + 1].text.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_')
            && tokens[index + 2].text == "{"
        {
            let name = tokens[index + 1].text.to_owned();
            let mut depth = 1usize;
            let mut end = index + 3;
            while end < tokens.len() && depth > 0 {
                match tokens[end].text {
                    "{" => depth += 1,
                    "}" => depth -= 1,
                    _ => {}
                }
                end += 1;
            }
            if depth == 0 {
                let end = end - 1;
                blocks.push((name, index + 3, end));
            }
        }
        index += 1;
    }
    blocks
}

fn collect_type_aliases(
    tokens: &[Token<'_>],
    file_aliases: &mut HashSet<String>,
    global: &GlobalImports,
) {
    let mut index = 0usize;
    while index + 2 < tokens.len() {
        if tokens[index].text != "type" {
            index += 1;
            continue;
        }
        let Some(name) = tokens
            .get(index + 1)
            .map(|token| token.text)
            .filter(|name| name.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_'))
        else {
            index += 1;
            continue;
        };
        let mut cursor = index + 2;
        while cursor < tokens.len() && tokens[cursor].text != "=" && tokens[cursor].text != ";" {
            cursor += 1;
        }
        if tokens.get(cursor).is_none_or(|token| token.text != "=") {
            index += 1;
            continue;
        }
        cursor += 1;
        let mut last_field = None;
        while cursor < tokens.len() && tokens[cursor].text != ";" {
            let text = tokens[cursor].text;
            if text.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_') {
                last_field = Some(text);
            }
            cursor += 1;
        }
        if let Some(field) = last_field {
            if field == "File"
                || file_aliases.contains(field)
                || global.file_aliases.contains(field)
            {
                file_aliases.insert(name.to_owned());
            }
        }
        index = cursor.saturating_add(1);
    }
}

fn qualified_file_open(tokens: &[Token<'_>], at: usize, global: &GlobalImports) -> bool {
    if at < 4 || tokens[at - 1].text != "::" || tokens[at - 2].text != ">" {
        return false;
    }
    let mut depth = 1usize;
    let mut cursor = at - 3;
    let mut last_field = None;
    loop {
        match tokens[cursor].text {
            ">" => depth += 1,
            "<" => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            text if last_field.is_none()
                && text.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_') =>
            {
                last_field = Some(text);
            }
            _ => {}
        }
        if cursor == 0 {
            break;
        }
        cursor -= 1;
    }
    last_field.is_some_and(|field| field == "File" || global.file_aliases.contains(field))
}

fn collect_global_imports(src_dir: &Path, files: &[PathBuf]) -> GlobalImports {
    let mut global = GlobalImports::default();
    let mut parsed = Vec::new();
    for path in files {
        let Ok(text) = std::fs::read_to_string(path) else { continue };
        let (masked, line_offsets) = file_tokens(&text);
        parsed.push((module_name_of(src_dir, path), masked, line_offsets));
    }
    // Re-exports and `use super::*` can move an alias through several files, so grow the
    // crate-wide alias set until a pass finds nothing new.
    let module_map_len = |global: &GlobalImports| {
        global.module_fs.values().map(HashSet::len).sum::<usize>()
            + global.module_read.values().map(HashSet::len).sum::<usize>()
            + global.module_file.values().map(HashSet::len).sum::<usize>()
    };
    for _ in 0..16 {
        let before = (
            global.fs_aliases.len(),
            global.read_aliases.len(),
            global.file_aliases.len(),
            module_map_len(&global),
        );
        for (modules, masked, line_offsets) in &parsed {
            let tokens = tokenize(masked, line_offsets);
            let mut fs_aliases = HashSet::new();
            let mut read_aliases = HashSet::new();
            let mut file_aliases = HashSet::new();
            collect_imports(
                &tokens,
                &mut fs_aliases,
                &mut read_aliases,
                &mut file_aliases,
                &global,
            );
            collect_type_aliases(&tokens, &mut file_aliases, &global);
            for (inline_name, inline_start, inline_end) in inline_module_blocks_from(&tokens) {
                let mut inline_fs = HashSet::new();
                let mut inline_read = HashSet::new();
                let mut inline_file = HashSet::new();
                collect_imports(
                    &tokens[inline_start..inline_end],
                    &mut inline_fs,
                    &mut inline_read,
                    &mut inline_file,
                    &global,
                );
                global.module_fs.entry(inline_name.clone()).or_default().extend(inline_fs);
                global.module_read.entry(inline_name.clone()).or_default().extend(inline_read);
                global.module_file.entry(inline_name).or_default().extend(inline_file);
            }
            for module in modules {
                global
                    .module_fs
                    .entry(module.clone())
                    .or_default()
                    .extend(fs_aliases.iter().cloned());
                global
                    .module_read
                    .entry(module.clone())
                    .or_default()
                    .extend(read_aliases.iter().cloned());
                global
                    .module_file
                    .entry(module.clone())
                    .or_default()
                    .extend(file_aliases.iter().cloned());
            }
            global.fs_aliases.extend(fs_aliases);
            global.read_aliases.extend(read_aliases);
            global.file_aliases.extend(file_aliases);
        }
        let after = (
            global.fs_aliases.len(),
            global.read_aliases.len(),
            global.file_aliases.len(),
            module_map_len(&global),
        );
        if after == before {
            break;
        }
    }
    global
}

fn scan_tree(src_dir: &Path, skip_dirs: &[&str]) -> (Vec<String>, Vec<String>) {
    let mut found = Vec::new();
    let mut defects = Vec::new();
    let test_only = declared_test_files(src_dir);
    let mut files = Vec::new();
    collect_production_files(src_dir, src_dir, skip_dirs, &test_only, &mut files);
    let global = collect_global_imports(src_dir, &files);
    for path in files {
        let relative =
            path.strip_prefix(src_dir).unwrap_or(&path).to_string_lossy().replace('\\', "/");
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        scan_text_full_with_globals(&relative, &text, &global, &mut found, &mut defects);
    }
    found.sort();
    defects.sort();
    (found, defects)
}

/// `#[cfg(test)]`, or `#[cfg(all(test, ...))]` (test code that is also platform-specific).
fn is_test_cfg(line: &str) -> bool {
    line == "#[cfg(test)]" || line.starts_with("#[cfg(all(test,")
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn child_module_paths(base: &Path, name: &str) -> Vec<PathBuf> {
    vec![base.join(format!("{name}.rs")), base.join(name).join("mod.rs")]
}

fn module_base(file: &Path) -> Option<PathBuf> {
    let parent = file.parent()?;
    let file_name = file.file_name().and_then(|name| name.to_str())?;
    if matches!(file_name, "lib.rs" | "main.rs" | "mod.rs") {
        Some(parent.to_path_buf())
    } else {
        Some(parent.join(file.file_stem()?))
    }
}

/// Whether the attribute tokens `[ ... ]` (starting at the `#`'s `[`) are a test gate like
/// `#[cfg(test)]` or `#[cfg(all(test, ...))]`.
fn attribute_is_test_cfg(tokens: &[Token<'_>]) -> bool {
    let texts: Vec<&str> = tokens.iter().map(|token| token.text).collect();
    if texts.first() != Some(&"cfg") || texts.get(1) != Some(&"(") {
        return false;
    }
    if texts.get(2) == Some(&"test") {
        return true;
    }
    texts.get(2) == Some(&"all") && texts.get(3) == Some(&"(") && texts.get(4) == Some(&"test")
}

struct ModuleFrame {
    base: PathBuf,
    test: bool,
}

/// Walk one file's `mod` items with the inline-module nesting intact, marking the files behind
/// external test-only declarations. `force_test` applies to files already known to be pulled
/// in only by tests: every module they declare is test code too.
fn mark_test_module_files(
    path: &Path,
    force_test: bool,
    all_set: &HashSet<PathBuf>,
    test_only: &mut HashSet<PathBuf>,
    queue: &mut VecDeque<PathBuf>,
) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let text = text.replace("\r\n", "\n");
    let lines: Vec<&str> = text.lines().collect();
    let mut line_offsets = Vec::with_capacity(lines.len());
    let mut offset = 0usize;
    for line in &lines {
        line_offsets.push(offset);
        offset += line.len() + 1;
    }
    let masked = mask_source(&text, &line_offsets, lines.len()).masked;
    let tokens = tokenize(&masked, &line_offsets);
    let Some(root_base) = module_base(path) else { return };
    let root = ModuleFrame { base: root_base, test: force_test };
    let mut stack: Vec<Option<ModuleFrame>> = Vec::new();
    let mut pending_test = false;
    let mut index = 0usize;
    while index < tokens.len() {
        let text = tokens[index].text;
        if text == "#" && tokens.get(index + 1).is_some_and(|token| token.text == "[") {
            let mut depth = 0i32;
            let mut close = index + 1;
            while close < tokens.len() {
                match tokens[close].text {
                    "[" => depth += 1,
                    "]" => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                close += 1;
            }
            if attribute_is_test_cfg(&tokens[(index + 2).min(close)..close.min(tokens.len())]) {
                pending_test = true;
            }
            index = close.saturating_add(1);
            continue;
        }
        if text == "{" {
            stack.push(None);
            pending_test = false;
            index += 1;
            continue;
        }
        if text == "}" {
            stack.pop();
            index += 1;
            continue;
        }
        if text == "mod" {
            let Some(name) = tokens
                .get(index + 1)
                .map(|token| token.text)
                .filter(|name| name.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_'))
            else {
                pending_test = false;
                index += 1;
                continue;
            };
            let current = stack.iter().rev().find_map(|frame| frame.as_ref());
            let base = current.map_or(&root.base, |frame| &frame.base);
            let is_test = pending_test || current.is_some_and(|frame| frame.test) || root.test;
            match tokens.get(index + 2).map(|token| token.text) {
                Some(";") => {
                    if is_test {
                        for candidate in child_module_paths(base, name) {
                            if all_set.contains(&candidate) && test_only.insert(candidate.clone()) {
                                queue.push_back(candidate);
                            }
                        }
                    }
                    index += 3;
                }
                Some("{") => {
                    stack.push(Some(ModuleFrame { base: base.join(name), test: is_test }));
                    index += 3;
                }
                _ => index += 2,
            }
            pending_test = false;
            continue;
        }
        if matches!(
            text,
            "fn" | "struct"
                | "enum"
                | "impl"
                | "trait"
                | "const"
                | "static"
                | "type"
                | "use"
                | "extern"
                | "macro_rules"
        ) {
            pending_test = false;
        }
        index += 1;
    }
}

/// Files the crate declares under `#[cfg(test)] mod name;` (at any module path), plus the
/// files their own non-test `mod` declarations pull in. A name alone is not enough: another
/// module of the same name elsewhere in the crate stays production code.
fn declared_test_files(root: &Path) -> HashSet<PathBuf> {
    let mut all = Vec::new();
    collect_rs_files(root, &mut all);
    let all_set: HashSet<PathBuf> = all.iter().cloned().collect();
    let mut test_only = HashSet::new();
    let mut queue = VecDeque::new();
    for path in &all {
        mark_test_module_files(path, false, &all_set, &mut test_only, &mut queue);
    }
    while let Some(path) = queue.pop_front() {
        mark_test_module_files(&path, true, &all_set, &mut test_only, &mut queue);
    }
    test_only
}

#[cfg(test)]
fn scan_text(file: &str, text: &str, found: &mut Vec<String>) {
    scan_text_full_with_globals(file, text, &GlobalImports::default(), found, &mut Vec::new());
}

/// A `gate-exempt:` comment seen by the scan, and whether a raw read has claimed it.
struct Marker {
    line: usize,
    reason_words: usize,
    claimed: bool,
}

fn next_char_len(text: &str, index: usize) -> usize {
    text[index..].chars().next().map_or(1, char::len_utf8)
}

/// `(quote index, hash count)` when a Rust raw string (`r"..."`, `r#"..."#`, `br#"..."#`)
/// starts at `index`.
fn raw_string_at(text: &str, index: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut at = index;
    if matches!(bytes.get(at), Some(b'b' | b'c')) {
        at += 1;
    }
    if bytes.get(at) != Some(&b'r') {
        return None;
    }
    at += 1;
    let mut hashes = 0;
    while bytes.get(at) == Some(&b'#') {
        hashes += 1;
        at += 1;
    }
    (bytes.get(at) == Some(&b'"')).then_some((at, hashes))
}

fn skip_raw_string(text: &str, quote: usize, hashes: usize) -> usize {
    let bytes = text.as_bytes();
    let mut index = quote + 1;
    while index < text.len() {
        if bytes[index] == b'"' {
            let mut closing = index + 1;
            let mut seen = 0;
            while seen < hashes && bytes.get(closing) == Some(&b'#') {
                seen += 1;
                closing += 1;
            }
            if seen == hashes {
                return closing;
            }
        }
        index += next_char_len(text, index);
    }
    text.len()
}

fn skip_string(text: &str, quote: usize) -> usize {
    let bytes = text.as_bytes();
    let mut index = quote + 1;
    while index < text.len() {
        match bytes[index] {
            b'\\' => {
                index += 1;
                if index < text.len() {
                    index += next_char_len(text, index);
                }
            }
            b'"' => return index + 1,
            _ => index += next_char_len(text, index),
        }
    }
    text.len()
}

fn skip_char_literal(text: &str, quote: usize) -> Option<usize> {
    let mut index = quote + 1;
    let first = text[index..].chars().next()?;
    if first == '\\' {
        index += 1;
        let escape = text[index..].chars().next()?;
        index += escape.len_utf8();
        if escape == 'u' && text[index..].starts_with('{') {
            let close = text[index..].find('}')?;
            index += close + 1;
        } else if escape == 'x' {
            index += 2.min(text.len().saturating_sub(index));
        }
        return text[index..].starts_with('\'').then_some(index + 1);
    }
    index += first.len_utf8();
    text[index..].starts_with('\'').then_some(index + 1)
}

fn skip_block_comment(text: &str, start: usize) -> usize {
    let mut depth = 1usize;
    let mut index = start + 2;
    while index < text.len() {
        if text[index..].starts_with("/*") {
            depth += 1;
            index += 2;
        } else if text[index..].starts_with("*/") {
            depth -= 1;
            index += 2;
            if depth == 0 {
                return index;
            }
        } else {
            index += next_char_len(text, index);
        }
    }
    text.len()
}

fn blank_range(out: &mut [u8], start: usize, end: usize) {
    for byte in &mut out[start..end] {
        if *byte != b'\n' {
            *byte = b' ';
        }
    }
}

struct MaskedSource {
    masked: String,
    line_comments: Vec<Option<usize>>,
}

/// A same-length copy of `text` with comments and string/char literals blanked to spaces
/// (newlines preserved), plus where each line's `//` comment starts. All scanning of actual
/// calls works on this view, so a mention inside a literal or comment is never a call.
fn mask_source(text: &str, line_offsets: &[usize], line_count: usize) -> MaskedSource {
    let bytes = text.as_bytes();
    let mut out = bytes.to_vec();
    let mut line_comments = vec![None; line_count];
    let mut index = 0usize;
    while index < text.len() {
        if text[index..].starts_with("//") {
            let end = text[index..].find('\n').map_or(text.len(), |offset| index + offset);
            let line = line_offsets.partition_point(|&start| start <= index).saturating_sub(1);
            if let Some(slot) = line_comments.get_mut(line) {
                *slot = Some(index - line_offsets[line]);
            }
            blank_range(&mut out, index, end);
            index = end;
            continue;
        }
        if text[index..].starts_with("/*") {
            let end = skip_block_comment(text, index);
            blank_range(&mut out, index, end);
            index = end;
            continue;
        }
        if let Some((quote, hashes)) = raw_string_at(text, index) {
            let end = skip_raw_string(text, quote, hashes);
            blank_range(&mut out, index, end);
            index = end;
            continue;
        }
        match bytes[index] {
            b'"' => {
                let end = skip_string(text, index);
                blank_range(&mut out, index, end);
                index = end;
            }
            b'\'' => match skip_char_literal(text, index) {
                Some(end) => {
                    blank_range(&mut out, index, end);
                    index = end;
                }
                None => index += 1,
            },
            _ => index += next_char_len(text, index),
        }
    }
    let masked = String::from_utf8(out).expect("blanking kept the source UTF-8 valid");
    MaskedSource { masked, line_comments }
}

fn line_of(line_offsets: &[usize], position: usize) -> usize {
    line_offsets.partition_point(|&start| start <= position).saturating_sub(1)
}

fn matching_brace(masked: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (index, byte) in masked.iter().enumerate().skip(open) {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
    }
    None
}

#[derive(Clone, Copy)]
struct Token<'a> {
    text: &'a str,
    position: usize,
    line: usize,
}

fn tokenize<'a>(masked: &'a str, line_offsets: &[usize]) -> Vec<Token<'a>> {
    let mut tokens = Vec::new();
    let mut index = 0usize;
    while index < masked.len() {
        let byte = masked.as_bytes()[index];
        if byte.is_ascii_whitespace() {
            index += 1;
            continue;
        }
        if masked[index..].starts_with("::") {
            tokens.push(Token { text: "::", position: index, line: line_of(line_offsets, index) });
            index += 2;
            continue;
        }
        let ch = masked[index..].chars().next().expect("index is at a character");
        if ch.is_alphabetic() || ch == '_' {
            let start = index;
            index += ch.len_utf8();
            while index < masked.len() {
                let next = masked[index..].chars().next().expect("index is at a character");
                if next.is_alphanumeric() || next == '_' {
                    index += next.len_utf8();
                } else {
                    break;
                }
            }
            tokens.push(Token {
                text: &masked[start..index],
                position: start,
                line: line_of(line_offsets, start),
            });
        } else {
            let start = index;
            index += ch.len_utf8();
            tokens.push(Token {
                text: &masked[start..index],
                position: start,
                line: line_of(line_offsets, start),
            });
        }
    }
    tokens
}

fn parse_use_tree(
    tokens: &[Token<'_>],
    at: &mut usize,
    prefix: &mut Vec<String>,
    out: &mut Vec<(Vec<String>, Option<String>)>,
) {
    let initial_len = prefix.len();
    loop {
        if *at >= tokens.len() {
            prefix.truncate(initial_len);
            return;
        }
        match tokens[*at].text {
            ";" | "," | "}" => {
                prefix.truncate(initial_len);
                return;
            }
            "{" => {
                *at += 1;
                while *at < tokens.len() && tokens[*at].text != "}" {
                    if tokens[*at].text == "," || tokens[*at].text == ";" {
                        *at += 1;
                        continue;
                    }
                    let before = *at;
                    parse_use_tree(tokens, at, prefix, out);
                    if *at == before {
                        *at += 1;
                    }
                }
                if *at < tokens.len() && tokens[*at].text == "}" {
                    *at += 1;
                }
                prefix.truncate(initial_len);
                return;
            }
            "::" => {
                *at += 1;
                continue;
            }
            "*" => {
                let mut path = prefix.clone();
                path.push("*".to_owned());
                out.push((path, None));
                *at += 1;
                prefix.truncate(initial_len);
                return;
            }
            "as" => {
                let alias = tokens.get(*at + 1).map(|token| token.text.to_owned());
                out.push((prefix.clone(), alias));
                *at += 2;
                prefix.truncate(initial_len);
                return;
            }
            "self" if tokens.get(*at + 1).is_some_and(|token| token.text == "::") => {
                prefix.push("self".to_owned());
                *at += 2;
                continue;
            }
            "self" => {
                *at += 1;
                let alias = if tokens.get(*at).is_some_and(|token| token.text == "as") {
                    let alias = tokens.get(*at + 1).map(|token| token.text.to_owned());
                    *at += 2;
                    alias
                } else {
                    None
                };
                out.push((prefix.clone(), alias));
                prefix.truncate(initial_len);
                return;
            }
            name => {
                if !name.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_') {
                    *at += 1;
                    prefix.truncate(initial_len);
                    return;
                }
                prefix.push(name.to_owned());
                *at += 1;
                if *at < tokens.len() && tokens[*at].text == "::" {
                    *at += 1;
                    continue;
                }
                if *at < tokens.len() && tokens[*at].text == "as" {
                    let alias = tokens.get(*at + 1).map(|token| token.text.to_owned());
                    out.push((prefix.clone(), alias));
                    *at += 2;
                    prefix.truncate(initial_len);
                    return;
                }
                out.push((prefix.clone(), None));
                prefix.truncate(initial_len);
                return;
            }
        }
    }
}

fn collect_imports(
    tokens: &[Token<'_>],
    fs_aliases: &mut HashSet<String>,
    read_aliases: &mut HashSet<String>,
    file_aliases: &mut HashSet<String>,
    global: &GlobalImports,
) -> Vec<bool> {
    fs_aliases.insert("fs".to_owned());
    file_aliases.insert("File".to_owned());
    let mut in_use = vec![false; tokens.len()];
    let mut leaves: Vec<(Vec<String>, Option<String>)> = Vec::new();
    let mut index = 0usize;
    while index < tokens.len() {
        if tokens[index].text != "use"
            || tokens.get(index + 1).is_some_and(|token| token.text == "<")
        {
            index += 1;
            continue;
        }
        let start = index;
        let mut end = index + 1;
        while end < tokens.len() && tokens[end].text != ";" {
            end += 1;
        }
        for flag in &mut in_use[start..=end.min(tokens.len().saturating_sub(1))] {
            *flag = true;
        }
        let mut at = index + 1;
        loop {
            let before = at;
            let mut prefix = Vec::new();
            parse_use_tree(tokens, &mut at, &mut prefix, &mut leaves);
            if tokens.get(at).is_some_and(|token| token.text == ",") && at > before {
                at += 1;
                continue;
            }
            break;
        }
        index = end.saturating_add(1);
    }
    // Aliases can be declared in any order (`use disk::read as load; use std::fs as disk;`),
    // so resolve the collected leaves to a fixed point instead of trusting source order.
    // A local module can re-export an alias (`mod io; pub use std::fs::read as load;`), and
    // the importer may omit `crate::`/`self::`; consult the per-module export maps as well as
    // the crate-wide fallback.
    let module_candidates = |path: &[String]| -> Vec<String> {
        let mut parts = path;
        while parts
            .first()
            .is_some_and(|first| matches!(first.as_str(), "super" | "crate" | "self"))
        {
            parts = &parts[1..];
        }
        if parts.len() < 2 {
            return Vec::new();
        }
        let module = &parts[..parts.len() - 1];
        let mut out = Vec::new();
        if !module.is_empty() {
            out.push(module.join("::"));
            if let Some(last) = module.last() {
                out.push(last.clone());
            }
        }
        out
    };
    let lookup = |map: &HashMap<String, HashSet<String>>,
                  candidates: &[String]|
     -> Option<HashSet<String>> {
        candidates.iter().find_map(|candidate| map.get(candidate).cloned())
    };
    loop {
        let mut changed = false;
        for (path, alias) in &leaves {
            let qualified_module = path
                .first()
                .is_some_and(|first| matches!(first.as_str(), "super" | "crate" | "self"));
            let last = path.last().map(String::as_str).unwrap_or("");
            let candidates = module_candidates(path);
            if last == "*" && path.len() >= 2 {
                let mut matched_module = false;
                if let Some(set) = lookup(&global.module_read, &candidates) {
                    matched_module = true;
                    for name in set {
                        changed |= read_aliases.insert(name);
                    }
                }
                if let Some(set) = lookup(&global.module_file, &candidates) {
                    matched_module = true;
                    for name in set {
                        changed |= file_aliases.insert(name);
                    }
                }
                if let Some(set) = lookup(&global.module_fs, &candidates) {
                    matched_module = true;
                    for name in set {
                        changed |= fs_aliases.insert(name);
                    }
                }
                if !matched_module && qualified_module {
                    for alias in &global.read_aliases {
                        changed |= read_aliases.insert(alias.clone());
                    }
                    for alias in &global.file_aliases {
                        changed |= file_aliases.insert(alias.clone());
                    }
                    for alias in &global.fs_aliases {
                        changed |= fs_aliases.insert(alias.clone());
                    }
                }
                if matched_module || qualified_module {
                    continue;
                }
            }
            if last != "*" && !candidates.is_empty() {
                if lookup(&global.module_read, &candidates).is_some_and(|set| set.contains(last)) {
                    changed |=
                        read_aliases.insert(alias.clone().unwrap_or_else(|| last.to_owned()));
                    continue;
                }
                if lookup(&global.module_file, &candidates).is_some_and(|set| set.contains(last)) {
                    changed |=
                        file_aliases.insert(alias.clone().unwrap_or_else(|| last.to_owned()));
                    continue;
                }
                if lookup(&global.module_fs, &candidates).is_some_and(|set| set.contains(last)) {
                    if let Some(alias) = alias {
                        changed |= fs_aliases.insert(alias.clone());
                    }
                    continue;
                }
            }
            if qualified_module {
                if last == "*" {
                    for alias in &global.read_aliases {
                        changed |= read_aliases.insert(alias.clone());
                    }
                    for alias in &global.file_aliases {
                        changed |= file_aliases.insert(alias.clone());
                    }
                    for alias in &global.fs_aliases {
                        changed |= fs_aliases.insert(alias.clone());
                    }
                    continue;
                }
                if global.read_aliases.contains(last) {
                    changed |=
                        read_aliases.insert(alias.clone().unwrap_or_else(|| last.to_owned()));
                    continue;
                }
                if global.file_aliases.contains(last) {
                    changed |=
                        file_aliases.insert(alias.clone().unwrap_or_else(|| last.to_owned()));
                    continue;
                }
                if global.fs_aliases.contains(last) {
                    if let Some(alias) = alias {
                        changed |= fs_aliases.insert(alias.clone());
                    }
                }
            }
            let rest: &[String] = if path.len() >= 2 && path[0] == "std" && path[1] == "fs" {
                &path[2..]
            } else if path.first().is_some_and(|first| fs_aliases.contains(first.as_str())) {
                &path[1..]
            } else {
                continue;
            };
            if rest.is_empty() {
                if let Some(alias) = alias {
                    changed |= fs_aliases.insert(alias.clone());
                }
                continue;
            }
            if rest.len() == 1 {
                match rest[0].as_str() {
                    "read" | "read_to_string" => {
                        changed |=
                            read_aliases.insert(alias.clone().unwrap_or_else(|| rest[0].clone()));
                    }
                    "File" => {
                        changed |=
                            file_aliases.insert(alias.clone().unwrap_or_else(|| "File".to_owned()));
                    }
                    "*" => {
                        changed |= read_aliases.insert("read".to_owned());
                        changed |= read_aliases.insert("read_to_string".to_owned());
                    }
                    _ => {}
                }
            }
        }
        if !changed {
            break;
        }
    }
    in_use
}

/// Every raw content read call or function reference in masked production code, as
/// `(position, line)`: the path forms, calls and values through names imported from
/// `std::fs`, including grouped/nested `use` trees and turbofish calls.
fn path_has_capture_root(tokens: &[Token<'_>], at: usize) -> bool {
    let mut cursor = at;
    while cursor >= 2 && tokens[cursor - 1].text == "::" {
        let segment = tokens[cursor - 2].text;
        if matches!(segment, "super" | "crate" | "self") {
            return true;
        }
        if !segment.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_') {
            return false;
        }
        cursor -= 2;
    }
    false
}

fn read_calls(masked: &str, line_offsets: &[usize], global: &GlobalImports) -> Vec<(usize, usize)> {
    let tokens = tokenize(masked, line_offsets);
    let mut fs_aliases = HashSet::new();
    let mut read_aliases = HashSet::new();
    let mut file_aliases = HashSet::new();
    let in_use =
        collect_imports(&tokens, &mut fs_aliases, &mut read_aliases, &mut file_aliases, global);
    let mut calls = Vec::new();
    for at in 0..tokens.len() {
        if in_use[at] {
            continue;
        }
        let token = tokens[at];
        let qualified_path = at >= 2 && tokens[at - 1].text == "::";
        let path_match = qualified_path
            && ((matches!(token.text, "read" | "read_to_string")
                && fs_aliases.contains(tokens[at - 2].text))
                || (token.text == "open" && file_aliases.contains(tokens[at - 2].text)));
        let previous_segment = (at >= 2).then(|| tokens[at - 2].text).filter(|_| qualified_path);
        let module_exported_read = previous_segment.is_some_and(|module| {
            global.module_read.get(module).is_some_and(|set| set.contains(token.text))
        });
        let module_exported_open = token.text == "open"
            && previous_segment.is_some_and(|module| {
                global.module_file.get(module).is_some_and(|set| set.contains(token.text))
            });
        let alias_module_fs = matches!(token.text, "read" | "read_to_string")
            && previous_segment.is_some_and(|s| {
                global.fs_aliases.contains(s)
                    || global.module_fs.values().any(|set| set.contains(s))
            });
        let alias_module_file = token.text == "open"
            && (previous_segment.is_some_and(|s| global.file_aliases.contains(s))
                || qualified_file_open(&tokens, at, global));
        let captured_read = qualified_path
            && path_has_capture_root(&tokens, at)
            && (read_aliases.contains(token.text) || global.read_aliases.contains(token.text));
        let cross_module_match = captured_read
            || module_exported_read
            || module_exported_open
            || (qualified_path && (alias_module_fs || alias_module_file));
        let imported_match = !path_match
            && read_aliases.contains(token.text)
            && tokens
                .get(at.wrapping_sub(1))
                .is_none_or(|previous| !matches!(previous.text, "." | "::" | "fn"));
        if path_match || cross_module_match || imported_match {
            calls.push((token.position, token.line));
        }
    }
    calls
}

#[cfg(test)]
fn scan_text_full(file: &str, text: &str, found: &mut Vec<String>, defects: &mut Vec<String>) {
    scan_text_full_with_globals(file, text, &GlobalImports::default(), found, defects);
}

fn scan_text_full_with_globals(
    file: &str,
    text: &str,
    global: &GlobalImports,
    found: &mut Vec<String>,
    defects: &mut Vec<String>,
) {
    let text = text.replace("\r\n", "\n");
    let lines: Vec<&str> = text.lines().collect();
    let mut line_offsets = Vec::with_capacity(lines.len());
    let mut offset = 0usize;
    for line in &lines {
        line_offsets.push(offset);
        offset += line.len() + 1;
    }
    let MaskedSource { masked, line_comments } = mask_source(&text, &line_offsets, lines.len());
    let mut masked_bytes = masked.into_bytes();
    let mut markers: Vec<Marker> = Vec::new();
    let mut index = 0usize;
    while index < lines.len() {
        let raw_line = lines[index];
        let code = raw_line.trim_start();
        // A `#[cfg(test)] mod name {` is skipped to its closing brace (blanked from the code
        // view); production code after it is still scanned.
        if is_test_cfg(code) {
            // Other attributes may sit between the cfg and the module they apply to.
            let mut at = index + 1;
            while lines.get(at).is_some_and(|next| next.trim_start().starts_with("#[")) {
                at += 1;
            }
            let masked_line = lines.get(at).and_then(|raw| {
                let start = line_offsets[at];
                std::str::from_utf8(&masked_bytes[start..start + raw.len()]).ok()
            });
            let opens_module = masked_line.is_some_and(|next| {
                let next = next.trim_start();
                let is_mod = if let Some(after_pub) = next.strip_prefix("pub(") {
                    after_pub.find(')').is_some_and(|close| {
                        after_pub[close + 1..].trim_start().starts_with("mod ")
                    })
                } else if let Some(after_pub) = next.strip_prefix("pub ") {
                    after_pub.trim_start().starts_with("mod ")
                } else {
                    next.starts_with("mod ")
                };
                is_mod && next.trim_end().ends_with('{')
            });
            if opens_module {
                if let Some(brace) = masked_line.and_then(|line| line.rfind('{')) {
                    let brace_pos = line_offsets[at] + brace;
                    if let Some(end) = matching_brace(&masked_bytes, brace_pos) {
                        blank_range(&mut masked_bytes, brace_pos, end);
                        index = line_offsets.partition_point(|&start| start < end);
                        continue;
                    }
                }
                break;
            }
        }
        if let Some(column) = line_comments[index] {
            let comment = &raw_line[column..];
            if let Some(marker) = comment.find(EXEMPT_MARKER) {
                let reason_words =
                    comment[marker + EXEMPT_MARKER.len()..].split_whitespace().count();
                markers.push(Marker { line: index, reason_words, claimed: false });
            }
        }
        index += 1;
    }
    let masked = String::from_utf8(masked_bytes).expect("blanking kept the source UTF-8 valid");
    for (_, line) in read_calls(&masked, &line_offsets, global) {
        let claimed = markers
            .iter_mut()
            .rev()
            .find(|marker| !marker.claimed && marker.line + 4 >= line && marker.line <= line);
        match claimed {
            Some(marker) => marker.claimed = true,
            None => found.push(format!("{file}:{}: {}", line + 1, lines[line].trim_end())),
        }
    }
    for marker in &markers {
        if !marker.claimed {
            defects
                .push(format!("{file}:{}: `{EXEMPT_MARKER}` covers no raw read", marker.line + 1));
        }
        if marker.reason_words < MIN_REASON_WORDS {
            defects.push(format!(
                "{file}:{}: `{EXEMPT_MARKER}` needs a reason of at least {MIN_REASON_WORDS} words",
                marker.line + 1
            ));
        }
    }
}

/// For the tests of a reader that goes through this module: with a pause in force over `root`,
/// `reader` (run on its own thread) must still be waiting after a while, and must complete with
/// its real result once the pause is lifted. Returns that result.
///
/// Removes the helper's pause and gate even when a check panics before the normal cleanup.
struct PauseCleanup {
    root: PathBuf,
    active: bool,
}

impl PauseCleanup {
    fn new(root: &Path) -> Self {
        Self { root: root.to_path_buf(), active: true }
    }

    fn disarm(mut self) {
        self.active = false;
    }
}

impl Drop for PauseCleanup {
    fn drop(&mut self) {
        if self.active {
            let _ = resume(&self.root);
            unregister(&self.root);
        }
    }
}

/// The wait is the proof that a read going through the gate did not pass it: such a read would
/// have finished (or failed on a sharing violation) at once, not blocked. The helper checks both
/// that the reader was still running and that this very thread was counted as waiting on the
/// pause. On Linux an access observer additionally catches a raw read made before the gated
/// operation; outside Linux there is no observer, and only the wait remains.
pub fn assert_waits_for_pause<T: Send + 'static>(
    root: &Path,
    reader: impl FnOnce() -> T + Send + 'static,
) -> T {
    pause(root, Duration::from_secs(300)).expect("write the pause signal");
    let gate = register_gate(PauseGate::with_ttl(root, Duration::ZERO));
    let cleanup = PauseCleanup::new(root);
    let watcher = AccessWatch::watch(root)
        .expect("a file-access observer is required to prove a paused reader touched nothing");
    let worker = std::thread::spawn(reader);
    let worker_id = worker.thread().id();
    std::thread::sleep(Duration::from_millis(400));
    let still_waiting = !worker.is_finished();
    let mut awaited = gate.is_awaited_by(worker_id);
    while !awaited && !worker.is_finished() {
        std::thread::sleep(Duration::from_millis(10));
        awaited = gate.is_awaited_by(worker_id);
    }
    let touched = watcher.touched();
    drop(watcher);
    resume(root).expect("lift the pause");
    let result = worker.join().expect("the reader does not panic");
    unregister(root);
    cleanup.disarm();
    assert!(still_waiting, "the reader finished while a pause covered {}", root.display());
    assert!(awaited, "the reader never waited on the pause covering {}", root.display());
    assert!(!touched, "the reader touched files while a pause covered {}", root.display());
    result
}

/// Watches the covered tree for file accesses while a reader is supposed to be waiting, so a
/// pre-gated raw read cannot pass merely because a second gated read keeps the thread alive.
#[cfg(target_os = "linux")]
struct AccessWatch {
    fd: libc::c_int,
}

#[cfg(target_os = "linux")]
impl AccessWatch {
    fn watch(root: &Path) -> Option<Self> {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let watch = Self { fd };
        if !watch.add_tree(root, root) {
            return None;
        }
        // Drain events raised while the watches themselves were placed.
        watch.drain();
        Some(watch)
    }

    fn add_tree(&self, root: &Path, dir: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt;
        if dir != root && dir.file_name().is_some_and(|name| name == ".bsl-analyzer") {
            return true;
        }
        let Some(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok() else {
            return false;
        };
        let mask = libc::IN_ACCESS
            | libc::IN_OPEN
            | libc::IN_MODIFY
            | libc::IN_ATTRIB
            | libc::IN_CLOSE_NOWRITE;
        if unsafe { libc::inotify_add_watch(self.fd, path.as_ptr(), mask) } < 0 {
            return false;
        }
        let Ok(entries) = std::fs::read_dir(dir) else { return true };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                let child = entry.path();
                if child.file_name().is_some_and(|name| name == ".bsl-analyzer") {
                    continue;
                }
                if !self.add_tree(root, &child) {
                    return false;
                }
            }
        }
        true
    }

    fn read_events(&self, mut on_event: impl FnMut(u32, &[u8])) {
        let mut buffer = [0u8; 8192];
        loop {
            let count = unsafe { libc::read(self.fd, buffer.as_mut_ptr().cast(), buffer.len()) };
            if count <= 0 {
                break;
            }
            let count = count as usize;
            let mut offset = 0usize;
            while offset + 16 <= count {
                let mask = u32::from_ne_bytes(buffer[offset + 4..offset + 8].try_into().unwrap());
                let len = u32::from_ne_bytes(buffer[offset + 12..offset + 16].try_into().unwrap())
                    as usize;
                if offset + 16 + len > count {
                    break;
                }
                let name = &buffer[offset + 16..offset + 16 + len];
                let name = name.split(|byte| *byte == 0).next().unwrap_or(&[]);
                on_event(mask, name);
                offset += 16 + len;
            }
        }
    }

    fn drain(&self) {
        self.read_events(|_, _| {});
    }

    fn touched(&self) -> bool {
        let mut touched = false;
        self.read_events(|mask, name| {
            let directory = mask & libc::IN_ISDIR != 0;
            let reason = mask
                & (libc::IN_ACCESS
                    | libc::IN_OPEN
                    | libc::IN_MODIFY
                    | libc::IN_ATTRIB
                    | libc::IN_CLOSE_NOWRITE)
                != 0;
            if !directory && name != b".bsl-analyzer" && reason {
                touched = true;
            }
        });
        touched
    }
}

#[cfg(target_os = "linux")]
impl Drop for AccessWatch {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

#[cfg(not(target_os = "linux"))]
struct AccessWatch;

#[cfg(not(target_os = "linux"))]
impl AccessWatch {
    /// No file-access observer exists outside Linux, so this stand-in observes nothing: there
    /// the proof that a paused reader touched no file is the wait itself, checked through the
    /// gates' waiter set by `assert_waits_for_pause`. It still answers `Some`, so the Linux
    /// caller stays strict about a real observer it failed to place.
    fn watch(_root: &Path) -> Option<Self> {
        Some(Self)
    }

    fn touched(&self) -> bool {
        false
    }
}

#[cfg(not(target_os = "linux"))]
impl Drop for AccessWatch {
    fn drop(&mut self) {}
}

/// The control of [`assert_waits_for_pause`]: with no pause the same reader returns at once.
pub fn assert_reads_unpaused<T: Send + 'static>(
    root: &Path,
    reader: impl FnOnce() -> T + Send + 'static,
) -> T {
    register_gate(PauseGate::with_ttl(root, Duration::ZERO));
    let started = Instant::now();
    let result = reader();
    unregister(root);
    if cfg!(timing_contract) {
        assert!(started.elapsed() < Duration::from_secs(2), "an unpaused read must not wait");
    }
    result
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use stdx::read_gate::{
        gates_for, is_paused, open_unless_paused, read, register_owned, release_owned, signal_path,
        staging_seq, wait_until_open, wait_until_open_tree, Wait,
    };

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            Self(stdx::test_temp::unique_dir(name))
        }
    }

    #[test]
    fn production_code_after_a_test_module_is_still_scanned() {
        let mut found = Vec::new();
        scan_text(
            "x.rs",
            "#[cfg(test)]\nmod tests {\n    fn t() { let _ = std::fs::read(p); }\n}\n\
             fn prod(p: &str) { let _ = std::fs::read(p); }\n",
            &mut found,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("x.rs:5:"), "{found:?}");
    }

    #[test]
    fn every_raw_read_on_a_line_is_judged_separately() {
        let mut found = Vec::new();
        scan_text(
            "x.rs",
            "let a = (stdx::read_gate::read(p), std::fs::read(q));\n\
             // gate-exempt: our cache file\n\
             let b = (std::fs::read(c), std::fs::read(r));\n",
            &mut found,
        );
        assert_eq!(found.len(), 2, "{found:?}");
    }

    #[test]
    fn a_trailing_comment_on_the_test_module_header_does_not_hide_tests() {
        let dir = Dir::new("gate-mod-header-comment");
        std::fs::write(
            dir.0.join("x.rs"),
            "fn prod() {}\n#[cfg(test)]\nmod tests { // tests {\n    fn t() { std::fs::read(p); }\n}\n",
        )
        .unwrap();
        let found = unmarked_raw_reads(&dir.0, &[]);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_read_after_a_block_comment_or_through_an_import_is_found() {
        let mut found = Vec::new();
        scan_text(
            "x.rs",
            "fn f(p: &str) { let _ = /* payload */ std::fs::read(p); }\n\
             use std::fs::read;\n\
             fn g(p: &str) { let _ = read(p); }\n\
             use std::fs::read_to_string as slurp;\n\
             fn h(p: &str) { let _ = slurp(p); }\n",
            &mut found,
        );
        assert_eq!(found.len(), 3, "{found:?}");
    }

    #[test]
    fn grouped_imports_turbofish_and_function_values_are_found() {
        let mut found = Vec::new();
        scan_text(
            "x.rs",
            "use std::{fs::read, path::Path};\n\
             pub fn load(p: &Path) { let _ = read(p); }\n\
             use std::fs::{read_to_string as slurp, File as F};\n\
             fn other(p: &str) { let _ = std::fs::read::<&str>(p); }\n\
             fn value(p: Option<&str>) { let _ = p.map(std::fs::read); }\n\
             fn alias(p: &str) { let _ = slurp(p); }\n\
             use std::{fs::{read_to_string as load, File as F}, path::Path};\n\
             fn nested(p: &str) { let _ = F::open(p); let _ = load(p); }\n",
            &mut found,
        );
        assert_eq!(found.len(), 6, "{found:?}");
    }

    #[test]
    fn chained_fs_imports_are_found() {
        let mut found = Vec::new();
        scan_text(
            "x.rs",
            "use std::fs;\nuse fs::read_to_string as load;\n\
             pub fn f(p: &str) { let _ = load(p); }\n\
             use std::fs as disk;\nuse disk::read;\n\
             pub fn g(p: &str) { let _ = read(p); }\n",
            &mut found,
        );
        assert_eq!(found.len(), 2, "{found:?}");
    }

    #[test]
    fn chained_fs_imports_are_found_regardless_of_declaration_order() {
        let mut found = Vec::new();
        scan_text(
            "x.rs",
            "use disk::read_to_string as load;\nuse std::fs as disk;\n\
             pub fn f(p: &str) { let _ = load(p); }\n",
            &mut found,
        );
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn a_gated_call_through_the_gate_module_is_not_shadowed_by_a_local_import() {
        let mut found = Vec::new();
        scan_text(
            "x.rs",
            "fn a(p:&str){ use std::fs::read;\n// gate-exempt: our private cache file\nlet _=read(p); }\nfn b(p:&str){let _=stdx::read_gate::read(p);}\n",
            &mut found,
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn an_imported_read_is_found_through_a_module_path() {
        let mut found = Vec::new();
        scan_text(
            "lib.rs",
            "use std::fs::read as load;\nmod child { pub fn f(p: &str) { let _ = super::load(p); } }\n",
            &mut found,
        );
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn precise_capture_use_is_not_an_import_and_macro_use_terminates() {
        let mut found = Vec::new();
        scan_text(
            "x.rs",
            "fn reader() -> impl Fn() + use<> { || { let _ = std::fs::read(\"x\"); } }\n",
            &mut found,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        let mut empty = Vec::new();
        scan_text("x.rs", "macro_rules! m { (use { a; b }) => {}; }\n", &mut empty);
        assert!(empty.is_empty(), "{empty:?}");
    }

    #[test]
    fn a_read_signature_inside_a_string_is_not_a_read() {
        let (mut found, mut defects) = (Vec::new(), Vec::new());
        scan_text_full(
            "x.rs",
            r#"fn f() { println!("std::fs::read(path) failed"); }"#,
            &mut found,
            &mut defects,
        );
        assert!(found.is_empty() && defects.is_empty(), "{found:?} {defects:?}");
        let two = "// gate-exempt: our own cache file\n\
                   fn f() { println!(\"std::fs::read(path) failed\"); }\n";
        let (mut found, mut defects) = (Vec::new(), Vec::new());
        scan_text_full("x.rs", two, &mut found, &mut defects);
        assert!(found.is_empty(), "{found:?}");
        assert_eq!(defects.len(), 1, "{defects:?}");
    }

    fn panic_message(payload: &(dyn std::any::Any + Send)) -> &str {
        payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied())
            .unwrap_or("")
    }

    #[test]
    fn assert_waits_for_pause_rejects_a_reader_that_never_waits_on_the_pause() {
        let dir = Dir::new("gate-slow-reader");
        let outcome = std::panic::catch_unwind(|| {
            assert_waits_for_pause(&dir.0, || std::thread::sleep(Duration::from_millis(600)));
        });
        let payload = outcome.expect_err("work that never waits on the pause must fail the helper");
        assert!(
            panic_message(payload.as_ref()).contains("never waited on the pause"),
            "unexpected panic: {}",
            panic_message(payload.as_ref())
        );
        assert!(!is_paused(&dir.0), "the failed helper leaves no pause behind");
    }

    #[test]
    fn assert_waits_for_pause_accepts_a_gated_reader_with_a_slow_start() {
        let dir = Dir::new("gate-late-reader");
        let file = dir.0.join("a.txt");
        std::fs::write(&file, "x").unwrap();
        let outcome = std::panic::catch_unwind(|| {
            assert_waits_for_pause(&dir.0, move || {
                std::thread::sleep(Duration::from_millis(2500));
                read(&file).unwrap()
            });
        });
        assert!(outcome.is_ok(), "a gated reader that starts late must pass the helper");
    }

    #[test]
    fn assert_waits_for_pause_keeps_the_gate_until_the_reader_finishes() {
        let dir = Dir::new("gate-second-pause");
        let root = dir.0.clone();
        std::fs::write(root.join("a"), b"x").unwrap();
        let refused = assert_waits_for_pause(&dir.0, move || {
            wait_until_open_tree(&root, &|| false);
            std::thread::sleep(Duration::from_millis(50));
            pause(&root, Duration::from_secs(30)).unwrap();
            let refused = open_unless_paused(root.join("a")).unwrap().is_none();
            resume(&root).unwrap();
            refused
        });
        assert!(refused, "the gate stays registered while the reader finishes");
    }

    #[test]
    fn assert_waits_for_pause_failure_to_pause_keeps_existing_signal_and_registration() {
        let dir = Dir::new("gate-failed-stage");
        let existing = register_owned("watcher", &dir.0);
        pause(&dir.0, Duration::from_secs(60)).unwrap();
        let signal = signal_path(&dir.0);
        let first = staging_seq();
        let mut staged = Vec::new();
        for offset in 0..64 {
            let path =
                signal.with_extension(format!("{}.{}.tmp", std::process::id(), first + offset));
            std::fs::create_dir(&path).unwrap();
            staged.push(path);
        }
        let outcome = std::panic::catch_unwind(|| assert_waits_for_pause(&dir.0, || ()));
        assert!(outcome.is_err(), "the failed pause must fail the helper");
        assert!(signal.exists(), "a failed pause leaves the previous signal in place");
        assert!(
            gates_for(&dir.0).iter().any(|gate| Arc::ptr_eq(gate, &existing)),
            "a failed pause leaves the existing registration in place"
        );
        for path in staged {
            let _ = std::fs::remove_dir(path);
        }
        resume(&dir.0).unwrap();
        release_owned("watcher", &dir.0);
    }

    #[test]
    fn assert_waits_for_pause_rejects_a_reader_while_another_thread_waits() {
        let dir = Dir::new("gate-foreign-waiter");
        let root = dir.0.clone();
        let other = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !is_paused(&root) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if is_paused(&root) {
                wait_until_open(&root, &|| false)
            } else {
                Wait::Open
            }
        });
        let other_id = other.thread().id();
        let helper_root = dir.0.clone();
        let helper = std::thread::spawn(move || {
            std::panic::catch_unwind(|| {
                assert_waits_for_pause(&helper_root, || {
                    std::thread::sleep(Duration::from_millis(600));
                });
            })
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !gates_for(&dir.0).iter().any(|gate| gate.is_awaited_by(other_id))
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let outcome = helper.join().expect("helper thread");
        let payload = outcome.expect_err("a foreign waiter must not vouch for the reader");
        assert!(
            panic_message(payload.as_ref()).contains("never waited on the pause"),
            "unexpected panic: {}",
            panic_message(payload.as_ref())
        );
        other.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn assert_waits_for_pause_rejects_a_read_before_the_gated_operation() {
        let dir = Dir::new("gate-raw-read");
        let file = dir.0.join("a.txt");
        std::fs::write(&file, "before").unwrap();
        let outcome = std::panic::catch_unwind(|| {
            assert_waits_for_pause(&dir.0, move || {
                let first = std::fs::read(&file).unwrap();
                let _ = read(&file).unwrap();
                first
            })
        });
        assert!(outcome.is_err(), "a raw read under the pause must fail the helper");
    }

    #[test]
    fn a_test_module_name_elsewhere_does_not_hide_production_files() {
        let dir = Dir::new("gate-module-paths");
        std::fs::create_dir_all(dir.0.join("a")).unwrap();
        std::fs::create_dir_all(dir.0.join("b")).unwrap();
        std::fs::write(
            dir.0.join("latest.rs"),
            "pub fn load(p: &str) { let _ = std::fs::read(p); }\n",
        )
        .unwrap();
        std::fs::write(dir.0.join("a/mod.rs"), "#[cfg(test)]\nmod helper;\n").unwrap();
        std::fs::write(dir.0.join("a/helper.rs"), "").unwrap();
        std::fs::write(
            dir.0.join("b/helper.rs"),
            "pub fn load(p: &str) { let _ = std::fs::read(p); }\n",
        )
        .unwrap();
        let found = unmarked_raw_reads(&dir.0, &[]);
        assert_eq!(found.len(), 2, "{found:?}");
    }

    #[test]
    fn an_imported_read_is_found_through_a_module_boundary() {
        let dir = Dir::new("gate-cross-module-import");
        std::fs::write(dir.0.join("lib.rs"), "use std::fs::read as load;\nmod child;\n").unwrap();
        std::fs::write(dir.0.join("child.rs"), "pub fn f(p: &str) { let _ = super::load(p); }\n")
            .unwrap();
        let found = unmarked_raw_reads(&dir.0, &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("child.rs:"), "{found:?}");
    }

    #[test]
    fn a_read_reexported_by_a_plain_module_path_is_detected() {
        let dir = Dir::new("gate-reexport");
        std::fs::write(dir.0.join("io.rs"), "pub use std::fs::read as load;\n").unwrap();
        std::fs::write(dir.0.join("lib.rs"), "mod io; pub fn f(p:&str){let _=io::load(p);}\n")
            .unwrap();
        let found = unmarked_raw_reads(&dir.0, &[]);
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn a_local_module_reexport_imported_without_prefix_is_detected() {
        let dir = Dir::new("gate-local-use");
        std::fs::write(dir.0.join("io.rs"), "pub use std::fs::read as load;\n").unwrap();
        std::fs::write(
            dir.0.join("lib.rs"),
            "mod io; use io::load; pub fn f(p:&str){let _=load(p);}\n",
        )
        .unwrap();
        assert_eq!(unmarked_raw_reads(&dir.0, &[]).len(), 1);
        let dir2 = Dir::new("gate-local-glob");
        std::fs::write(dir2.0.join("io.rs"), "pub use std::fs::read as load;\n").unwrap();
        std::fs::write(
            dir2.0.join("lib.rs"),
            "mod io; use io::*; pub fn f(p:&str){let _=load(p);}\n",
        )
        .unwrap();
        assert_eq!(unmarked_raw_reads(&dir2.0, &[]).len(), 1);
        let dir3 = Dir::new("gate-self-use");
        std::fs::write(dir3.0.join("io.rs"), "pub use std::fs::read as load;\n").unwrap();
        std::fs::write(
            dir3.0.join("lib.rs"),
            "mod io; use self::io::load as fetch; pub fn f(p:&str){let _=fetch(p);}\n",
        )
        .unwrap();
        assert_eq!(unmarked_raw_reads(&dir3.0, &[]).len(), 1);
        let dir4 = Dir::new("gate-inline-export");
        std::fs::write(
            dir4.0.join("lib.rs"),
            "mod io { pub use std::fs::read as load; }\npub fn f(p:&str){let _=io::load(p);}\n",
        )
        .unwrap();
        assert_eq!(unmarked_raw_reads(&dir4.0, &[]).len(), 1);
        let dir5 = Dir::new("gate-type-alias");
        std::fs::write(
            dir5.0.join("lib.rs"),
            "type Input = std::fs::File;\npub fn load(p: &str) -> std::io::Result<Input> { Input::open(p) }\n",
        )
        .unwrap();
        assert_eq!(unmarked_raw_reads(&dir5.0, &[]).len(), 1);
        let dir6 = Dir::new("gate-read-gate-alias");
        std::fs::write(
            dir6.0.join("lib.rs"),
            "fn a(p:&str){ use std::fs::read;\n// gate-exempt: our private cache file\nlet _=read(p); }\nfn b(p:&str){let _=stdx::read_gate::read(p);}\n",
        )
        .unwrap();
        assert_eq!(unmarked_raw_reads(&dir6.0, &[]), Vec::<String>::new());
    }

    #[test]
    fn a_glob_import_from_the_parent_brings_the_read_alias_into_the_child() {
        let dir = Dir::new("gate-glob-child");
        std::fs::write(dir.0.join("lib.rs"), "use std::fs::read as load; mod child;\n").unwrap();
        std::fs::write(dir.0.join("child.rs"), "use super::*;\npub fn f(p:&str){let _=load(p);}\n")
            .unwrap();
        let found = unmarked_raw_reads(&dir.0, &[]);
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn cross_file_renamed_file_and_fs_aliases_are_detected() {
        let dir = Dir::new("gate-cross-file-alias");
        std::fs::write(dir.0.join("lib.rs"), "use std::fs::File as Raw; mod child;\n").unwrap();
        std::fs::write(
            dir.0.join("child.rs"),
            "pub fn f(p: &str) { let _ = super::Raw::open(p); }\n",
        )
        .unwrap();
        let found = unmarked_raw_reads(&dir.0, &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        let dir2 = Dir::new("gate-cross-file-fs");
        std::fs::write(dir2.0.join("lib.rs"), "use std::fs as disk; mod child;\n").unwrap();
        std::fs::write(
            dir2.0.join("child.rs"),
            "pub fn f(p: &str) { let _ = super::disk::read(p); }\n",
        )
        .unwrap();
        let found2 = unmarked_raw_reads(&dir2.0, &[]);
        assert_eq!(found2.len(), 1, "{found2:?}");
    }

    #[test]
    fn nested_inline_test_modules_do_not_hide_a_production_module_of_the_same_name() {
        let dir = Dir::new("gate-inline-modules");
        std::fs::create_dir_all(dir.0.join("tests")).unwrap();
        std::fs::write(
            dir.0.join("lib.rs"),
            "mod io;\n#[cfg(test)]\nmod tests {\n    #[cfg(test)]\n    mod io;\n}\n",
        )
        .unwrap();
        std::fs::write(dir.0.join("io.rs"), "pub fn f(p: &str) { let _ = std::fs::read(p); }\n")
            .unwrap();
        std::fs::write(dir.0.join("tests/io.rs"), "").unwrap();
        let found = unmarked_raw_reads(&dir.0, &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("io.rs:"), "{found:?}");
    }

    #[test]
    fn the_scan_finds_raw_reads_unless_marked_or_gated_or_in_tests() {
        let mut found = Vec::new();
        let text = "fn a() { std::fs::read_to_string(p); }\n\
                    // gate-exempt: a cache file\nfn b() { std::fs::read(p); }\n\
                    fn c() { stdx::read_gate::read(p); }\n\
                    // fs::read( in a comment\n\
                    fn f1() {}\nfn f2() {}\nfn f3() {}\nfn f4() {}\n\
                    fn d() { let f = File::open(p); }\n\
                    #[cfg(test)]\nmod tests {\n    fn t() { std::fs::read(p); }\n}\n";
        scan_text("x.rs", text, &mut found);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].starts_with("x.rs:1:") && found[1].starts_with("x.rs:10:"), "{found:?}");
    }

    #[test]
    fn an_exemption_covers_one_read_has_a_reason_and_is_not_left_behind() {
        let (mut found, mut defects) = (Vec::new(), Vec::new());
        let text = "// gate-exempt: our own cache file\n\
                    fn a() { std::fs::read(p); }\n\
                    fn a2() { std::fs::read_to_string(q); }\n\
                    fn b() {\n\
                    // gate-exempt: cache\n\
                    std::fs::read(r);\n\
                    // gate-exempt: this one reads nothing at all\n\
                    }\n";
        scan_text_full("x.rs", text, &mut found, &mut defects);
        // The marker shelters the first read below it and only that: the second read is
        // unmarked, though both are within four lines of the comment.
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("x.rs:3:"), "{found:?}");
        defects.sort();
        assert_eq!(defects.len(), 2, "{defects:?}");
        assert!(defects[0].contains("x.rs:5") && defects[0].contains("at least 3 words"));
        assert!(defects[1].contains("x.rs:7") && defects[1].contains("covers no raw read"));
    }

    #[test]
    fn a_platform_specific_test_module_is_test_code_too() {
        let mut found = Vec::new();
        let text = "fn prod() { std::fs::read(p); }\n\
                    #[cfg(all(test, unix))]\nmod tests {\n    fn t() { std::fs::read(p); }\n}\n";
        scan_text("x.rs", text, &mut found);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("x.rs:1:"), "{found:?}");
    }

    #[test]
    fn control_a_marked_read_with_a_real_reason_is_clean() {
        let (mut found, mut defects) = (Vec::new(), Vec::new());
        let text = "fn a() {\n    // gate-exempt: the lease file this tool writes\n    std::fs::read(p);\n}\n\
                    fn b() { std::fs::read(p); // gate-exempt: the lease file this tool writes\n}\n";
        scan_text_full("x.rs", text, &mut found, &mut defects);
        assert!(found.is_empty() && defects.is_empty(), "{found:?} {defects:?}");
    }
}
