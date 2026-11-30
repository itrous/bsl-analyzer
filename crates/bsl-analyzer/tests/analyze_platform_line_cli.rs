//! `analyze --format jsonl` carries `start_line_platform` for a finding below a lone `\r`:
//! the line the 1C platform compiler reports, which does not count a lone `\r` as a break.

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
    let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .arg("analyze")
        .arg("-s")
        .arg(root)
        .args(["--format", "jsonl", "--only-diagnostic", "QueryParseError"])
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
fn lone_crs_above_a_finding_lower_its_platform_line() {
    // LSP lines (0-based): 0 `Функция`, 1 `А = 1;`, 2 `Б = 2;`, 3 `В = 3;`, 4 the query.
    // The three `\r` of the gap are lone; the platform breaks only at the CRLF after
    // `Функция`, so `А = 1;` through the query are its line 1.
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path(), &module("\r\tБ = 2;\r\tВ = 3;\r"));
    let events = analyze(dir.path());
    let finding = finding(&events);
    assert_eq!(finding["start_line"], 4, "{finding}");
    assert_eq!(finding["start_line_platform"], 1, "{finding}");
}

#[test]
fn crlf_only_file_carries_no_platform_line() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path(), &module("\r\n"));
    let events = analyze(dir.path());
    let finding = finding(&events);
    assert_eq!(finding["start_line"], 2, "{finding}");
    assert!(finding.get("start_line_platform").is_none(), "{finding}");
}
