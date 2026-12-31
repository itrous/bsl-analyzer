//! `analyze --format jsonl` carries `start_line_platform` for a finding below a `\r\r\n`:
//! the line the 1C platform compiler reports, which reads that sequence as one line break
//! where an LSP client reads two. A lone `\r` is a break for both, so it shifts nothing.

use std::path::Path;
use std::process::Command;

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn fixture(root: &Path, module: &str) {
    write(
        &root.join("Configuration.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core">
	<Configuration uuid="11111111-0000-0000-0000-000000000001">
		<Properties><Name>Тест</Name><Synonym/><Comment/><DefaultRunMode>ManagedApplication</DefaultRunMode><CompatibilityMode>Version8_3_17</CompatibilityMode></Properties>
		<ChildObjects><CommonModule>Модуль</CommonModule></ChildObjects>
	</Configuration>
</MetaDataObject>"#,
    );
    write(&root.join("CommonModules/Модуль/Ext/Module.bsl"), module);
}

fn analyze(root: &Path) -> Vec<serde_json::Value> {
    analyze_as(root, "jsonl")
}

fn analyze_as(root: &Path, format: &str) -> Vec<serde_json::Value> {
    let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .arg("analyze")
        .arg("-s")
        .arg(root)
        .args(["--format", format, "--only-diagnostic", "QueryParseError"])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .expect("failed to run the analyzer");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.is_empty(), "{}", String::from_utf8_lossy(&output.stderr));
    stdout.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

fn finding(events: &[serde_json::Value]) -> &serde_json::Value {
    let findings: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "file")
        .flat_map(|event| event["diagnostics"].as_array().unwrap())
        .collect();
    assert_eq!(findings.len(), 1, "{events:#?}");
    findings[0]
}

/// The query error sits on the statement after `gap`.
fn module(gap: &str) -> String {
    format!(
        "Функция Тест() Экспорт\r\n\tА = 1;{gap}\tЗапрос = Новый Запрос(\"ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Справочник.Валюты КАК В\");\r\nКонецФункции\r\n"
    )
}

#[test]
fn cr_crlf_above_a_finding_lowers_its_platform_line() {
    // LSP lines (0-based): 0 `Функция`, 1 `А = 1;`, 2 the empty line between the `\r` and the
    // `\r\n`, 3 `Б = 2;`, 4 the query. The platform reads `\r\r\n` as one break, so the query
    // is its line 3.
    let dir = stdx::test_temp::tempdir().unwrap();
    fixture(dir.path(), &module("\r\r\n\tБ = 2;\r\n"));
    let events = analyze(dir.path());
    let finding = finding(&events);
    assert_eq!(finding["start_line"], 4, "{finding}");
    assert_eq!(finding["start_line_platform"], 3, "{finding}");
}

#[test]
fn lone_crs_above_a_finding_keep_its_platform_line() {
    // The same shape with lone `\r` instead of `\r\r\n`: both counts see three breaks above
    // the query, so the field is absent.
    let dir = stdx::test_temp::tempdir().unwrap();
    fixture(dir.path(), &module("\r\tБ = 2;\r"));
    let events = analyze(dir.path());
    let finding = finding(&events);
    assert_eq!(finding["start_line"], 3, "{finding}");
    assert!(finding.get("start_line_platform").is_none(), "{finding}");
}

#[test]
fn crlf_only_file_carries_no_platform_line() {
    let dir = stdx::test_temp::tempdir().unwrap();
    fixture(dir.path(), &module("\r\n"));
    let events = analyze(dir.path());
    let finding = finding(&events);
    assert_eq!(finding["start_line"], 2, "{finding}");
    assert!(finding.get("start_line_platform").is_none(), "{finding}");
}

#[test]
fn json_names_the_same_event_stream_as_jsonl() {
    let dir = stdx::test_temp::tempdir().unwrap();
    fixture(dir.path(), &module("\r\n"));
    let types = |events: &[serde_json::Value]| -> Vec<String> {
        events.iter().map(|event| event["type"].as_str().unwrap().to_string()).collect()
    };
    let jsonl = analyze(dir.path());
    let json = analyze_as(dir.path(), "json");
    assert_eq!(types(&json), types(&jsonl));
    assert_eq!(finding(&json), finding(&jsonl));
}
