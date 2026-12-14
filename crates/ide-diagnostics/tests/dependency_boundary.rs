//! The product build of `ide-diagnostics` gets platform facts through `hir`:
//! no non-dev dependency table declares `bsl-platform`
//! (docs/architecture/TYPE_SYSTEM.md:39-40).

use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Product,
    Dev,
}

struct Table<'a> {
    header: &'a str,
    kind: Kind,
    /// Package name from a `[<kind>.<pkg>]` / `[target.<cfg>.<kind>.<pkg>]` header.
    package: Option<&'a str>,
    body: Vec<&'a str>,
}

#[test]
fn the_product_graph_has_no_bsl_platform_edge() {
    let manifest =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
            .expect("crates/ide-diagnostics/Cargo.toml is readable");
    let found = violations(&manifest);
    assert!(
        found.is_empty(),
        "ide-diagnostics must not depend on bsl-platform outside [dev-dependencies]: \
         platform facts come through hir (docs/architecture/TYPE_SYSTEM.md:39-40): {found:?}"
    );
    // Parser control on the real manifest: product tables are found and non-empty.
    // It is not tied to any package name.
    let product_lines: usize =
        tables(&manifest).iter().filter(|t| t.kind == Kind::Product).map(|t| t.body.len()).sum();
    assert!(
        product_lines > 0,
        "no product dependency table parsed: {:#?}",
        table_headers(&manifest)
    );
}

#[test]
fn the_parser_catches_every_non_dev_shape() {
    // Every shape is a valid manifest declaring a product dependency on bsl-platform.
    for manifest in [
        "[dependencies]\nbsl-platform.workspace = true\n",
        "[dependencies]\n\"bsl-platform\" = \"1\"\n",
        "[dependencies]\n\"bsl-platform\".workspace = true\n",
        "[dependencies]\nplatform = { package = \"bsl-platform\", workspace = true }\n",
        "[dependencies]\nplatform = { features = [\n  \"std\",\n], package = \"bsl-platform\" }\n",
        "[dependencies.bsl-platform]\nversion = \"1\"\n",
        "[dependencies.\"bsl-platform\"]\nversion = \"1\"\n",
        "[dependencies.platform]\npackage = \"bsl-platform\"\nversion = \"1\"\n",
        "[dependencies]\nplatform.package = \"bsl-platform\"\n",
        "[dependencies]\nplatform.\"package\" = \"bsl-platform\"\n",
        "[dependencies]\nplatform . package = \"bsl-platform\"\n",
        "[target.'cfg(unix)'.dependencies]\nbsl-platform.workspace = true\n",
        "[target.\"cfg(windows)\".dependencies.bsl-platform]\nversion = \"1\"\n",
        "[build-dependencies]\nbsl-platform = \"1\"\n",
        "[target.'cfg(unix)'.build-dependencies]\nbsl-platform = \"1\"\n",
        "[dependencies] # core\nbsl-platform.workspace = true\n",
        "[dependencies]# core\nbsl-platform.workspace = true\n",
        "[target.'cfg(feature = \"a # b\")'.dependencies]\nbsl-platform.workspace = true\n",
        "[target.'cfg(config_flag = \"a.b\")'.dependencies]\nbsl-platform = \"1\"\n",
        "[target.'cfg(config_flag = \"a.b\")'.dependencies.bsl-platform]\nversion = \"1\"\n",
        "[dependencies ]\nbsl-platform.workspace = true\n",
    ] {
        assert_eq!(violations(manifest).len(), 1, "not caught: {manifest}");
    }
}

#[test]
fn the_parser_rejects_a_quoted_package_key_in_an_inline_product_dependency() {
    let manifest = r#"
[dependencies]
platform = { "package" = "bsl-platform", path = "../bsl-platform" }
"#;
    assert_eq!(violations(manifest).len(), 1, "not caught: {manifest}");
}

#[test]
fn the_parser_keeps_dev_tables_and_other_names_clean() {
    for manifest in [
        "[dev-dependencies]\nbsl-platform.workspace = true\n",
        "[dev-dependencies]\nplatform = { package = \"bsl-platform\", workspace = true }\n",
        "[target.'cfg(unix)'.dev-dependencies]\nbsl-platform = \"1\"\n",
        "[target.'cfg(config_flag = \"a.b\")'.dev-dependencies]\nbsl-platform = \"1\"\n",
        "[dependencies]\nserde = \"1\"\n\n[dev-dependencies] # tests\nbsl-platform.workspace = true\n",
        "[dependencies]\nbsl-platform-extra = \"1\"\nbsl-platform-policy = \"1\"\n",
        "[dependencies]\nmy-package = \"1\"\n",
        "[dependencies]\n# bsl-platform = \"1\"\nserde = \"1\"\n",
        "[dependencies]\nserde = \"1\" # package = \"bsl-platform\"\n",
        "[dependencies]\nserde = \"a # b\"\n",
        "[dependencies]\nserde = \"1\"\n\n[dev-dependencies]# tests\nbsl-platform.workspace = true\n",
        "[dependencies]\nserde = \"1\"\n\n[features]\nbsl-platform = []\n",
        "[package]\nname = \"ide-diagnostics\"\n",
    ] {
        assert!(violations(manifest).is_empty(), "false positive: {manifest}");
    }
}

/// Violations in product tables: a subtable named `bsl-platform`, a line declaring
/// that package as its key, or a rename through `package = "bsl-platform"`.
fn violations(manifest: &str) -> Vec<String> {
    let mut found = Vec::new();
    for table in tables(manifest) {
        if table.kind == Kind::Dev {
            continue;
        }
        if table.package == Some("bsl-platform") {
            found.push(format!("[{}]", table.header));
            continue;
        }
        let body: Vec<&str> = table.body.iter().map(|line| strip_comment(line)).collect();
        match body.iter().find(|line| declares_platform_key(line)) {
            Some(line) => found.push(format!("[{}] {}", table.header, line.trim())),
            None if body_renames_to_platform(&body.join("\n")) => {
                found.push(format!("[{}] package = \"bsl-platform\"", table.header));
            }
            None => {}
        }
    }
    found
}

/// Dependency tables of a manifest: `<kind>`, `<kind>.<pkg>`, `target.<cfg>.<kind>`
/// and `target.<cfg>.<kind>.<pkg>`. Every other header is not a dependency table,
/// and its body never belongs to the previous one.
fn tables(manifest: &str) -> Vec<Table<'_>> {
    let mut tables = Vec::new();
    let mut current: Option<usize> = None;
    for line in manifest.lines() {
        let uncommented = strip_comment(line);
        let trimmed = uncommented.trim();
        if let Some(header) = trimmed.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            current = classify_header(header).map(|(kind, package)| {
                tables.push(Table { header, kind, package, body: Vec::new() });
                tables.len() - 1
            });
            continue;
        }
        if let Some(index) = current {
            if !trimmed.is_empty() {
                tables[index].body.push(line);
            }
        }
    }
    tables
}

fn table_headers(manifest: &str) -> Vec<&str> {
    tables(manifest).into_iter().map(|table| table.header).collect()
}

fn classify_header(header: &str) -> Option<(Kind, Option<&str>)> {
    let segments: Vec<&str> = header_segments(header).into_iter().map(unquote).collect();
    let (kind, package) = match segments.as_slice() {
        [kind] => (kind_of(kind)?, None),
        [kind, package] => (kind_of(kind)?, Some(*package)),
        ["target", _cfg, kind] => (kind_of(kind)?, None),
        ["target", _cfg, kind, package] => (kind_of(kind)?, Some(*package)),
        _ => return None,
    };
    Some((kind, package))
}

/// Splits a table header on `.` outside quoted strings: a cfg value may itself
/// contain a dot.
fn header_segments(header: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut start = 0;
    for (idx, ch) in header.char_indices() {
        match quote {
            Some(q) => {
                if escaped {
                    escaped = false;
                } else if ch == '\\' && q == '"' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                '"' | '\'' => quote = Some(ch),
                '.' => {
                    segments.push(&header[start..idx]);
                    start = idx + 1;
                }
                _ => {}
            },
        }
    }
    segments.push(&header[start..]);
    segments
}

fn kind_of(table_kind: &str) -> Option<Kind> {
    match table_kind {
        "dependencies" | "build-dependencies" => Some(Kind::Product),
        "dev-dependencies" => Some(Kind::Dev),
        _ => None,
    }
}

/// A line declares `bsl-platform` when its key names that package, or when it
/// renames an alias through `package = "bsl-platform"` (quoted segments and
/// whitespace around the dots are valid TOML).
fn declares_platform_key(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Some((key, value)) = trimmed.split_once('=') else {
        return false;
    };
    let segments: Vec<&str> = key.trim().split('.').map(unquote).collect();
    let first = segments.first().copied().unwrap_or_default();
    let last = segments.last().copied().unwrap_or_default();
    first == "bsl-platform" || (last == "package" && unquote(value) == "bsl-platform")
}

/// Whether a dependency table body carries `package = "bsl-platform"`, including
/// inline tables whose value spans several lines.
fn body_renames_to_platform(body: &str) -> bool {
    let mut rest = body;
    while let Some(pos) = rest.find("package") {
        let starts_a_word = !rest[..pos]
            .chars()
            .next_back()
            .is_some_and(|ch| ch.is_alphanumeric() || ch == '-' || ch == '_');
        let after_keyword = &rest[pos + "package".len()..];
        // The keyword may be quoted; its closing quote sits right after it.
        let after_key = match after_keyword.chars().next() {
            Some('"' | '\'') => &after_keyword[1..],
            _ => after_keyword,
        };
        if starts_a_word {
            if let Some(after_eq) = after_key.trim_start().strip_prefix('=') {
                let value = after_eq.trim_start();
                let end = value.find([',', '}']).unwrap_or(value.len());
                if unquote(&value[..end]) == "bsl-platform" {
                    return true;
                }
            }
        }
        rest = after_keyword;
    }
    false
}

/// The part of a line before a `#` that starts a TOML comment: outside any quoted
/// string, `#` always starts a comment; inside one it is literal.
fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        match quote {
            Some(q) => {
                if escaped {
                    escaped = false;
                } else if ch == '\\' && q == '"' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                '"' | '\'' => quote = Some(ch),
                '#' => return &line[..idx],
                _ => {}
            },
        }
    }
    line
}

fn unquote(segment: &str) -> &str {
    let segment = segment.trim();
    segment
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .or_else(|| segment.strip_prefix('\'').and_then(|inner| inner.strip_suffix('\'')))
        .unwrap_or(segment)
}
