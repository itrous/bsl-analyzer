//! `analyze` with no `-c` finds the project config above `--source-dir`: the source
//! directory is the configuration root (`<project>/src/cf`) while the config lives at
//! the project root, and a lookup in the source directory alone ran on defaults
//! without saying so.

use std::path::Path;
use std::process::Command;

use serde_json::Value;

const CODE: &str = "CommonModuleInvalidType";

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// An ordinary-application configuration under `project/src/cf` whose only common
/// module (`Сервер` + `ВнешнееСоединение`) is a `CommonModuleInvalidType` finding.
fn fixture(project: &Path) {
    fixture_at(&project.join("src/cf"));
}

fn fixture_at(cf: &Path) {
    write(
        &cf.join("Configuration.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core">
	<Configuration uuid="11111111-0000-0000-0000-000000000001">
		<Properties><Name>Тест</Name><Synonym/><Comment/><DefaultRunMode>OrdinaryApplication</DefaultRunMode><CompatibilityMode>Version8_3_17</CompatibilityMode></Properties>
		<ChildObjects><CommonModule>СерверныйМодуль</CommonModule></ChildObjects>
	</Configuration>
</MetaDataObject>"#,
    );
    write(
        &cf.join("CommonModules/СерверныйМодуль.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core">
	<CommonModule uuid="22222222-0000-0000-0000-000000000002">
		<Properties><Name>СерверныйМодуль</Name><Synonym/><Comment/><Global>false</Global><ClientManagedApplication>false</ClientManagedApplication><Server>true</Server><ExternalConnection>true</ExternalConnection><ClientOrdinaryApplication>false</ClientOrdinaryApplication><ServerCall>false</ServerCall><Privileged>false</Privileged><ReturnValuesReuse>DontUse</ReturnValuesReuse></Properties>
	</CommonModule>
</MetaDataObject>"#,
    );
    write(
        &cf.join("CommonModules/СерверныйМодуль/Ext/Module.bsl"),
        "Процедура Проверить() Экспорт\nКонецПроцедуры\n",
    );
}

/// How many [`CODE`] findings `analyze --source-dir <project>/src/cf` reports with no
/// `-c`. Not narrowed with `--only-diagnostic`: that flag overrides the config's switches.
fn findings(project: &Path) -> usize {
    findings_in(&project.join("src/cf"))
}

fn findings_in(source_dir: &Path) -> usize {
    findings_with(source_dir, &[])
}

fn findings_with(source_dir: &Path, flags: &[&str]) -> usize {
    let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .arg("analyze")
        .arg("-s")
        .arg(source_dir)
        .args(flags)
        .args(["--format", "jsonl"])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .expect("failed to run the analyzer");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8(output.stdout).unwrap();
    let event = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|e| {
            e["type"] == "file"
                && e["path"].as_str().is_some_and(|p| {
                    Path::new(p).ends_with("CommonModules/СерверныйМодуль/Ext/Module.bsl")
                })
        })
        .unwrap_or_else(|| panic!("the common module was not analyzed: {stdout}"));
    event["diagnostics"].as_array().unwrap().iter().filter(|d| d["code"] == CODE).count()
}

#[test]
fn a_config_at_the_project_root_applies_to_the_source_dir_below_it() {
    let dir = stdx::test_temp::tempdir().unwrap();
    fixture(dir.path());
    write(
        &dir.path().join("bsl-analyzer.toml"),
        &format!("[diagnostics.parameters]\n{CODE} = false\n"),
    );
    assert_eq!(findings(dir.path()), 0);
}

#[test]
fn without_a_config_the_rule_still_reports() {
    let dir = stdx::test_temp::tempdir().unwrap();
    fixture(dir.path());
    assert_eq!(findings(dir.path()), 1);
}

#[test]
fn a_discovered_configs_relative_paths_resolve_against_its_own_directory() {
    let dir = stdx::test_temp::tempdir().unwrap();
    fixture(dir.path());
    write(
        &dir.path().join("ext/E/Configuration.xml"),
        "<Properties><ConfigurationExtensionPurpose>Customization</ConfigurationExtensionPurpose></Properties>",
    );
    write(
        &dir.path().join("bsl-analyzer.toml"),
        "[source]\nextensions = [{ name = \"E\", path = \"ext/E\", dependsOn = [], scope = \"InfoBase\" }]\n",
    );
    // Against `-s` the path would be `src/cf/ext/E`, which does not exist, and the run would fail.
    assert_eq!(findings(dir.path()), 1);
}

#[test]
fn extension_flags_stay_relative_to_the_source_dir_under_a_discovered_config() {
    let dir = stdx::test_temp::tempdir().unwrap();
    fixture(dir.path());
    // A config above `-s` makes the project root differ from it; the flags are typed from `-s`.
    write(&dir.path().join("bsl-analyzer.toml"), "");
    let manifest = "<Properties><ConfigurationExtensionPurpose>Customization</ConfigurationExtensionPurpose></Properties>";
    for name in ["F", "G"] {
        write(&dir.path().join(format!("src/cf/ext/{name}/Configuration.xml")), manifest);
    }
    let source_dir = dir.path().join("src/cf");
    assert_eq!(findings_with(&source_dir, &["--extension", "F=ext/F"]), 1);
    assert_eq!(
        findings_with(&source_dir, &["--extension", "ext/*"]),
        1,
        "a glob must survive the rebase"
    );
}

#[test]
fn a_directory_without_a_configuration_is_not_replaced_by_one_above_it() {
    let dir = stdx::test_temp::tempdir().unwrap();
    fixture(dir.path());
    write(&dir.path().join("bsl-analyzer.toml"), "");
    let loose = dir.path().join("loose");
    write(&loose.join("Module.bsl"), "Процедура Проверить() Экспорт\nКонецПроцедуры\n");

    let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .arg("analyze")
        .arg("-s")
        .arg(&loose)
        .args(["--format", "jsonl"])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .expect("failed to run the analyzer");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stdout.contains("Module.bsl"),
        "the directory named by -s was not analyzed: {stdout}\n{stderr}"
    );
    assert!(
        !stdout.contains("СерверныйМодуль"),
        "a configuration found above -s replaced it: {stdout}"
    );
}

#[test]
fn a_configuration_nested_under_the_source_dir_stays_the_subject() {
    let dir = stdx::test_temp::tempdir().unwrap();
    fixture(dir.path());
    write(&dir.path().join("bsl-analyzer.toml"), "");
    write(&dir.path().join("src/old/Module.bsl"), "Процедура Старая() Экспорт\nКонецПроцедуры\n");

    let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .arg("analyze")
        .arg("-s")
        .arg(dir.path().join("src"))
        .args(["--format", "jsonl"])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .expect("failed to run the analyzer");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stdout.contains("СерверныйМодуль"),
        "the configuration under -s was not analyzed: {stdout}\n{stderr}"
    );
    assert!(
        !stdout.contains("old/Module.bsl") && !stdout.contains("old\\Module.bsl"),
        "the walk widened from the configuration to all of -s: {stdout}"
    );
}

#[test]
fn an_extension_nested_under_the_source_dir_is_still_called_out() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let ext = dir.path().join("src/cfe/Ext");
    write(
        &ext.join("Configuration.xml"),
        "<Properties><ConfigurationExtensionPurpose>Customization</ConfigurationExtensionPurpose></Properties>",
    );
    write(&ext.join("Module.bsl"), "Процедура П() Экспорт\nКонецПроцедуры\n");
    write(&dir.path().join("bsl-analyzer.toml"), "");

    let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .arg("analyze")
        .arg("-s")
        .arg(dir.path().join("src"))
        .args(["--format", "jsonl"])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .expect("failed to run the analyzer");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("is a configuration extension analyzed without its main configuration"),
        "{stderr}"
    );
}

#[test]
fn an_extension_named_by_the_source_dir_does_not_own_external_objects() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let ext = dir.path().join("src/cfe/Ext");
    write(
        &ext.join("Configuration.xml"),
        "<Properties><ConfigurationExtensionPurpose>Customization</ConfigurationExtensionPurpose></Properties>",
    );
    write(
        &dir.path().join("src/epf/E/E.xml"),
        r#"<MetaDataObject><ExternalDataProcessor uuid="3696c164-ad14-4a0d-b659-10e3bf6d6ad2"><Properties><Name>E</Name></Properties></ExternalDataProcessor></MetaDataObject>"#,
    );
    write(&dir.path().join("src/epf/E/E/Ext/ObjectModule.bsl"), "");
    write(&dir.path().join("bsl-analyzer.toml"), "");

    let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .arg("analyze")
        .arg("-s")
        .arg(&ext)
        .args(["--format", "jsonl"])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .expect("failed to run the analyzer");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("is a configuration extension analyzed without its main configuration"),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "external data processors/reports [E] are analyzed without an owning configuration"
        ),
        "{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn a_source_dir_whose_name_is_not_utf8_is_not_swapped_for_its_lossy_spelling() {
    use std::os::unix::ffi::OsStringExt;

    let dir = stdx::test_temp::tempdir().unwrap();
    let requested = dir.path().join(std::ffi::OsString::from_vec(b"cf-\xff".to_vec()));
    fixture_at(&requested);
    // The spelling `to_string_lossy` gives the requested directory.
    let lossy = dir.path().join("cf-\u{FFFD}");
    write(&lossy.join("Configuration.xml"), "<Configuration/>");
    write(&lossy.join("Replacement.bsl"), "Процедура П() Экспорт\nКонецПроцедуры\n");
    write(&dir.path().join("bsl-analyzer.toml"), "");

    // `-s .`: the binary takes no non-UTF-8 argument, but a working directory can be one.
    let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .args(["analyze", "-s", ".", "--format", "jsonl"])
        .current_dir(&requested)
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .expect("failed to run the analyzer");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(stdout.contains("СерверныйМодуль"), "-s was not analyzed: {stdout}");
    assert!(!stdout.contains("Replacement.bsl"), "its lossy spelling was analyzed: {stdout}");
}

fn write_common_module(cf: &Path, name: &str, body: &str) {
    write(
        &cf.join(format!("CommonModules/{name}.xml")),
        &format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core">
	<CommonModule uuid="22222222-0000-0000-0000-000000000002">
		<Properties><Name>{name}</Name><Synonym/><Comment/><Global>false</Global><ClientManagedApplication>false</ClientManagedApplication><Server>true</Server><ExternalConnection>false</ExternalConnection><ClientOrdinaryApplication>false</ClientOrdinaryApplication><ServerCall>false</ServerCall><Privileged>false</Privileged><ReturnValuesReuse>DontUse</ReturnValuesReuse></Properties>
	</CommonModule>
</MetaDataObject>"#
        ),
    );
    write(&cf.join(format!("CommonModules/{name}/Ext/Module.bsl")), body);
}

fn write_configuration_with_modules(cf: &Path, modules: &[(&str, &str)]) {
    let decls: String =
        modules.iter().map(|(name, _)| format!("<CommonModule>{name}</CommonModule>")).collect();
    write(
        &cf.join("Configuration.xml"),
        &format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core">
	<Configuration uuid="11111111-0000-0000-0000-000000000001">
		<Properties><Name>ОсновнаяКонфигурация</Name><Synonym/><Comment/><DefaultRunMode>ManagedApplication</DefaultRunMode><CompatibilityMode>Version8_3_27</CompatibilityMode></Properties>
		<ChildObjects>{decls}</ChildObjects>
	</Configuration>
</MetaDataObject>"#
        ),
    );
    for (name, body) in modules {
        write_common_module(cf, name, body);
    }
}

fn write_external_processor(dir: &Path, name: &str, body: &str) {
    write(
        &dir.join(format!("{name}.xml")),
        &format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core">
	<ExternalDataProcessor uuid="33333333-0000-0000-0000-000000000003">
		<Properties><Name>{name}</Name><Synonym/><Comment/></Properties>
		<ChildObjects/>
	</ExternalDataProcessor>
</MetaDataObject>"#
        ),
    );
    write(&dir.join(format!("{name}/Ext/ObjectModule.bsl")), body);
}

fn run_jsonl(source_dir: &Path, flags: &[&str]) -> (Value, Vec<Value>, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .arg("analyze")
        .arg("-s")
        .arg(source_dir)
        .args(flags)
        .args(["--format", "jsonl"])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .expect("failed to run the analyzer");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "analyze failed:\n{stderr}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let events: Vec<Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let start = events.iter().find(|e| e["type"] == "start").cloned().expect("start event");
    let files = events.into_iter().filter(|e| e["type"] == "file").collect();
    (start, files, stderr)
}

fn unresolved_modules(file_event: &Value) -> Vec<String> {
    let mut names: Vec<String> = file_event["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == "UnresolvedMethodCall")
        .filter_map(|d| d["message"].as_str())
        .filter_map(|msg| msg.split('\'').nth(1))
        .filter_map(|call| call.split('.').next())
        .map(str::to_owned)
        .collect();
    names.sort();
    names.dedup();
    names
}

#[test]
fn source_dir_subdir_scopes_analysis_to_epf_while_keeping_main_configuration_metadata() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("bsl-analyzer.toml"), "[source]\nroot = \"src/cf\"\n");
    write_configuration_with_modules(
        &root.join("src/cf"),
        &[
            ("БазовыйМодуль", "Функция Экспортируемая() Экспорт\n\tВозврат 1;\nКонецФункции\n"),
            ("ДругойМодуль", "Процедура Шум()\n\tНетТакогоМодуля.Метод();\nКонецПроцедуры\n"),
        ],
    );
    let epf_dir = root.join("src/epf/ПроверкаПослеМиграции");
    write_external_processor(
        &epf_dir,
        "ПроверкаПослеМиграции",
        "Процедура Проверить() Экспорт\n\tБазовыйМодуль.Экспортируемая();\n\tЗаведомоНетТакого.Метод();\nКонецПроцедуры\n",
    );

    let (start, files, stderr) = run_jsonl(&epf_dir, &[]);
    assert_eq!(start["total_files"], 1, "only the EPF module must be analyzed: {files:?}");
    assert_eq!(files.len(), 1);
    assert!(files[0]["path"].as_str().unwrap().contains("ПроверкаПослеМиграции"), "{files:?}");
    assert_eq!(
        unresolved_modules(&files[0]),
        vec!["ЗаведомоНетТакого".to_string()],
        "main configuration's БазовыйМодуль must resolve while unknown call stays flagged"
    );
    assert!(
        !stderr.contains("without an owning configuration"),
        "owning configuration from parent bsl-analyzer.toml must stay attached: {stderr}"
    );
}

#[test]
fn source_dir_auto_attaches_undeclared_epf_outside_configured_source_roots() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    // `externals = []` disables auto-discovery; nested `managed/` wouldn't be auto-discovered anyway.
    write(&root.join("bsl-analyzer.toml"), "[source]\nroot = \"src/cf\"\nexternals = []\n");
    write_configuration_with_modules(
        &root.join("src/cf"),
        &[("БазовыйМодуль", "Функция Экспортируемая() Экспорт\n\tВозврат 1;\nКонецФункции\n")],
    );
    let epf_dir = root.join("src/epf/managed/ПроверкаПослеМиграции");
    write_external_processor(
        &epf_dir,
        "ПроверкаПослеМиграции",
        "Процедура Проверить() Экспорт\n\tБазовыйМодуль.Экспортируемая();\n\tЗаведомоНетТакого.Метод();\nКонецПроцедуры\n",
    );

    let (start, files, stderr) = run_jsonl(&epf_dir, &[]);
    assert_eq!(start["total_files"], 1, "{files:?}");
    assert_eq!(unresolved_modules(&files[0]), vec!["ЗаведомоНетТакого".to_string()]);
    assert!(!stderr.contains("without an owning configuration"), "{stderr}");

    // Explicit `--no-externals` must refuse auto-attaching the EPF.
    let refused = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .arg("analyze")
        .arg("-s")
        .arg(&epf_dir)
        .args(["--no-externals", "--format", "jsonl"])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let refused_err = String::from_utf8_lossy(&refused.stderr);
    assert!(refused_err.contains("--no-externals"), "{refused_err}");
}

#[test]
fn source_dir_subdir_inside_configured_root_analyzes_only_that_subdir() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("bsl-analyzer.toml"), "[source]\nroot = \"src/cf\"\n");
    write_configuration_with_modules(
        &root.join("src/cf"),
        &[
            (
                "ЦелевойМодуль",
                "Процедура Проверить()\n\tБазовыйМодуль.Экспортируемая();\n\tЗаведомоНетТакого.Метод();\nКонецПроцедуры\n",
            ),
            (
                "БазовыйМодуль",
                "Функция Экспортируемая() Экспорт\n\tВозврат 1;\nКонецФункции\n",
            ),
        ],
    );

    let subdir = root.join("src/cf/CommonModules/ЦелевойМодуль");
    let (start, files, _) = run_jsonl(&subdir, &[]);
    assert_eq!(start["total_files"], 1, "{files:?}");
    assert!(files[0]["path"].as_str().unwrap().contains("ЦелевойМодуль"), "{files:?}");
    assert_eq!(
        unresolved_modules(&files[0]),
        vec!["ЗаведомоНетТакого".to_string()],
        "cross-module calls to БазовыйМодуль must still resolve"
    );
}

#[test]
fn source_dir_outside_configured_root_fails_with_conflict_or_exclusion_error() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    write(
        &root.join("bsl-analyzer.toml"),
        "[source]\nroot = \"src/cf\"\nexclude = [\"src/epf/Исключенная\"]\n",
    );
    write_configuration_with_modules(
        &root.join("src/cf"),
        &[("БазовыйМодуль", "Процедура П()\nКонецПроцедуры\n")],
    );
    let unrelated = root.join("scripts");
    write(&unrelated.join("Loose.bsl"), "Процедура П()\nКонецПроцедуры\n");
    let excluded_epf = root.join("src/epf/Исключенная");
    write_external_processor(&excluded_epf, "Исключенная", "Процедура П()\nКонецПроцедуры\n");

    let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .arg("analyze")
        .arg("-s")
        .arg(&unrelated)
        .args(["--format", "jsonl"])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .unwrap();
    assert!(!output.status.success(), "unrelated subdir must not silently scan src/cf");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("outside the source roots configured in")
            && stderr.contains("[source].root = \"src/cf\""),
        "{stderr}"
    );

    let excluded = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .arg("analyze")
        .arg("-s")
        .arg(&excluded_epf)
        .args(["--format", "jsonl"])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .unwrap();
    assert!(!excluded.status.success(), "excluded EPF must not bypass [source].exclude");
    let excluded_err = String::from_utf8_lossy(&excluded.stderr);
    assert!(excluded_err.contains("[source].exclude"), "{excluded_err}");
}

#[test]
fn target_flag_restricts_analysis_to_external_and_selected_paths_without_scanning_main_config() {
    let project_dir = stdx::test_temp::tempdir().unwrap();
    let ext_dir = stdx::test_temp::tempdir().unwrap();
    let root = project_dir.path();
    write_configuration_with_modules(
        &root.join("src/cf"),
        &[
            (
                "БазовыйМодуль",
                "Функция Экспортируемая() Экспорт\n\tВозврат 1;\nКонецФункции\n",
            ),
            (
                "ВторойМодуль",
                "Процедура П()\n\tБазовыйМодуль.Экспортируемая();\n\tЗаведомоНетТакого.Метод();\nКонецПроцедуры\n",
            ),
        ],
    );
    write_external_processor(
        ext_dir.path(),
        "ПроверкаПослеМиграции",
        "Процедура Проверить() Экспорт\n\tБазовыйМодуль.Экспортируемая();\n\tЗаведомоНетТакого.Метод();\nКонецПроцедуры\n",
    );
    let external_arg = format!("ПроверкаПослеМиграции={}", ext_dir.path().display());
    let ext_target = ext_dir.path().to_str().unwrap();

    // Control without `--target`: analyzes both `src/cf` modules + external.
    let (all_start, _, _) = run_jsonl(
        root,
        &["--configuration-root", "src/cf", "--no-extensions", "--external", &external_arg],
    );
    assert_eq!(all_start["total_files"], 3);

    // With `--target <ext_dir>`: analyzes ONLY the external processor in main config's metadata context.
    let (ext_start, ext_files, stderr) = run_jsonl(
        root,
        &[
            "--configuration-root",
            "src/cf",
            "--no-extensions",
            "--external",
            &external_arg,
            "--target",
            ext_target,
        ],
    );
    assert_eq!(ext_start["total_files"], 1, "{ext_files:?}");
    assert!(ext_files[0]["path"].as_str().unwrap().contains("ПроверкаПослеМиграции"));
    assert_eq!(unresolved_modules(&ext_files[0]), vec!["ЗаведомоНетТакого".to_string()]);
    assert!(!stderr.contains("without an owning configuration"), "{stderr}");

    // Repeatable `--target` with both a single BSL file and an external directory.
    let (multi_start, multi_files, _) = run_jsonl(
        root,
        &[
            "--configuration-root",
            "src/cf",
            "--no-extensions",
            "--external",
            &external_arg,
            "--target",
            "src/cf/CommonModules/ВторойМодуль/Ext/Module.bsl",
            "--target",
            ext_target,
        ],
    );
    assert_eq!(multi_start["total_files"], 2, "{multi_files:?}");
    assert!(multi_files.iter().any(|f| f["path"].as_str().unwrap().contains("ВторойМодуль")));
    assert!(multi_files
        .iter()
        .any(|f| f["path"].as_str().unwrap().contains("ПроверкаПослеМиграции")));

    // Invalid `--target` values fail loudly.
    for (bad_target, expected) in [
        ("no/such/path", "--target no/such/path"),
        ("src/cf/Configuration.xml", "expected a directory or BSL source file"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
            .arg("analyze")
            .arg("-s")
            .arg(root)
            .args([
                "--configuration-root",
                "src/cf",
                "--no-extensions",
                "--target",
                bad_target,
                "--format",
                "jsonl",
            ])
            .env_remove("ONEC_CONFIGURATIONS_ROOT")
            .output()
            .unwrap();
        assert!(!output.status.success(), "--target {bad_target} must fail");
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(err.contains(expected), "stderr for {bad_target}: {err}");
    }

    // Existing directory outside project source roots fails loudly.
    let outside = stdx::test_temp::tempdir().unwrap();
    let out_err = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .arg("analyze")
        .arg("-s")
        .arg(root)
        .args([
            "--configuration-root",
            "src/cf",
            "--no-extensions",
            "--target",
            outside.path().to_str().unwrap(),
            "--format",
            "jsonl",
        ])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .unwrap();
    assert!(!out_err.status.success());
    let err = String::from_utf8_lossy(&out_err.stderr);
    assert!(err.contains("outside the project's source roots"), "{err}");
}

#[test]
fn diagnostics_baseline_refuses_partial_subdir_source_dir() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    write(
        &root.join("bsl-analyzer.toml"),
        "[source]\nroot = \"src/cf\"\n\n[diagnostics.baseline]\npath = \"baseline.json\"\n",
    );
    write_configuration_with_modules(
        &root.join("src/cf"),
        &[
            ("МодульА", "Процедура П()\nКонецПроцедуры\n"),
            ("МодульБ", "Процедура П()\nКонецПроцедуры\n"),
        ],
    );

    let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .args(["diagnostics", "baseline", "create", "-s"])
        .arg(root.join("src/cf/CommonModules/МодульА"))
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .unwrap();
    assert!(!output.status.success(), "partial -s subdir must not create a full project baseline");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("full diagnostics coverage required"), "{stderr}");
}

#[test]
fn target_flag_intersects_with_changed_files_and_container_source_dir_selects_nested_roots() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("bsl-analyzer.toml"), "[source]\nroot = \"src/cf\"\n");
    write_configuration_with_modules(
        &root.join("src/cf"),
        &[
            ("МодульА", "Процедура П()\nКонецПроцедуры\n"),
            ("МодульБ", "Процедура П()\nКонецПроцедуры\n"),
        ],
    );
    write_external_processor(
        &root.join("src/epf/ОбработкаА"),
        "ОбработкаА",
        "Процедура П()\nКонецПроцедуры\n",
    );
    write_external_processor(
        &root.join("src/epf/ОбработкаБ"),
        "ОбработкаБ",
        "Процедура П()\nКонецПроцедуры\n",
    );

    // Container `-s src/epf` selects both auto-discovered EPFs and skips `src/cf`.
    let (epf_start, epf_files, _) = run_jsonl(&root.join("src/epf"), &[]);
    assert_eq!(epf_start["total_files"], 2, "{epf_files:?}");
    assert!(epf_files.iter().all(|f| f["path"].as_str().unwrap().contains("epf")));

    // `--target` intersects with `--incremental --changed-files`.
    let (inter_start, inter_files, _) = run_jsonl(
        root,
        &[
            "--target",
            "src/cf",
            "--incremental",
            "--changed-files",
            "src/cf/CommonModules/МодульА/Ext/Module.bsl,src/epf/ОбработкаА/ОбработкаА/Ext/ObjectModule.bsl",
        ],
    );
    assert_eq!(inter_start["total_files"], 1, "{inter_files:?}");
    assert!(inter_files[0]["path"].as_str().unwrap().contains("МодульА"));
}

#[test]
fn excluded_subdir_inside_configured_root_fails_instead_of_reporting_zero_files() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    write(
        &root.join("bsl-analyzer.toml"),
        "[source]\nroot = \"src/cf\"\nexclude = [\"src/cf/CommonModules/МодульА\"]\n",
    );
    write_configuration_with_modules(
        &root.join("src/cf"),
        &[
            ("МодульА", "Процедура П()\nКонецПроцедуры\n"),
            ("МодульБ", "Процедура П()\nКонецПроцедуры\n"),
        ],
    );

    let out = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .arg("analyze")
        .arg("-s")
        .arg(root.join("src/cf/CommonModules/МодульА"))
        .args(["--format", "jsonl"])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "excluded -s subdir inside root must fail loudly: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("[source].exclude"));
}

#[test]
fn auto_attaching_undeclared_epf_preserves_auto_discovered_externals_for_explicit_targets() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("bsl-analyzer.toml"), "[source]\nroot = \"src/cf\"\n");
    write_configuration_with_modules(
        &root.join("src/cf"),
        &[("БазовыйМодуль", "Функция Ф() Экспорт\n\tВозврат 1;\nКонецФункции\n")],
    );
    write_external_processor(&root.join("src/epf/A"), "A", "Процедура П()\nКонецПроцедуры\n");
    let nested = root.join("src/epf/managed/B");
    write_external_processor(&nested, "B", "Процедура П()\nКонецПроцедуры\n");

    let (start, files, _) = run_jsonl(&nested, &["--target", ".", "--target", "../../A"]);
    assert_eq!(start["total_files"], 2, "{files:?}");
}

#[test]
fn target_and_root_paths_with_dotdot_do_not_falsely_match_siblings() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let project_dir = dir.path().join("P");
    write_configuration_with_modules(
        &project_dir.join("src/cf"),
        &[("БазовыйМодуль", "Процедура П()\nКонецПроцедуры\n")],
    );
    write_external_processor(&dir.path().join("E"), "E", "Процедура П()\nКонецПроцедуры\n");

    let (start, files, _) = run_jsonl(
        &project_dir,
        &["--configuration-root", "src/cf", "--external", "E=../E", "--target", "."],
    );
    assert_eq!(start["total_files"], 1, "sibling ../E must not match --target .: {files:?}");
    assert!(files[0]["path"].as_str().unwrap().contains("БазовыйМодуль"));
}

#[test]
fn cli_configuration_root_under_empty_parent_config_does_not_narrow_away_cli_externals() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("bsl-analyzer.toml"), "");
    write_configuration_with_modules(
        &root.join("src/cf"),
        &[("БазовыйМодуль", "Процедура П()\nКонецПроцедуры\n")],
    );
    let ext = stdx::test_temp::tempdir().unwrap();
    write_external_processor(ext.path(), "E", "Процедура П()\nКонецПроцедуры\n");
    let ext_arg = format!("E={}", ext.path().display());

    let (start, files, _) =
        run_jsonl(&root.join("src/cf"), &["--configuration-root", ".", "--external", &ext_arg]);
    assert_eq!(start["total_files"], 2, "both base and CLI --external must run: {files:?}");
}

#[cfg(unix)]
#[test]
fn target_checks_walked_symlink_exclusions_and_rejects_special_files() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    write_configuration_with_modules(
        &root.join("real"),
        &[("БазовыйМодуль", "Процедура П()\nКонецПроцедуры\n")],
    );
    std::os::unix::fs::symlink(root.join("real"), root.join("cf")).unwrap();
    write(&root.join("real/skip/X.bsl"), "Процедура П()\nКонецПроцедуры\n");
    write(
        &root.join("bsl-analyzer.toml"),
        "[source]\nroot = \"cf\"\nexclude_globs = [\"cf/skip\"]\n",
    );

    let excluded = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .arg("analyze")
        .arg("-s")
        .arg(root)
        .args(["--target", "real/skip/X.bsl", "--format", "jsonl"])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .unwrap();
    assert!(!excluded.status.success(), "excluded symlink alias target must fail loudly");
    assert!(String::from_utf8_lossy(&excluded.stderr).contains("[source].exclude"));

    let fifo = root.join("real/pipe.bsl");
    let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0, "mkfifo failed");
    let special = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .arg("analyze")
        .arg("-s")
        .arg(root)
        .args(["--target", "cf/pipe.bsl", "--format", "jsonl"])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .unwrap();
    assert!(!special.status.success(), "FIFO special file must be rejected as --target");
    assert!(String::from_utf8_lossy(&special.stderr)
        .contains("expected a directory or BSL source file"));
}

#[test]
fn target_matching_isolates_roots_even_when_sibling_root_starts_with_selected_prefix() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let project_dir = dir.path().join("P");
    write_configuration_with_modules(
        &project_dir.join("src/cf"),
        &[("БазовыйМодуль", "Процедура П()\nКонецПроцедуры\n")],
    );
    write_external_processor(&dir.path().join("E"), "E", "Процедура П()\nКонецПроцедуры\n");

    let (start, files, _) = run_jsonl(
        &project_dir,
        &["--configuration-root", "src/cf", "--external", "E=src/cf/../../../E", "--target", "."],
    );
    assert_eq!(
        start["total_files"], 1,
        "root escaping selected prefix via .. must not match: {files:?}"
    );
    assert!(files[0]["path"].as_str().unwrap().contains("БазовыйМодуль"));
}

#[test]
fn auto_attaching_undeclared_epf_keeps_exclusions_and_non_utf8_discovered_externals() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    write(
        &root.join("bsl-analyzer.toml"),
        "[source]\nroot = \"src/cf\"\nexclude_globs = [\"src/epf/A/stale.xml\"]\n",
    );
    write_configuration_with_modules(
        &root.join("src/cf"),
        &[("БазовыйМодуль", "Процедура П()\nКонецПроцедуры\n")],
    );
    write_external_processor(&root.join("src/epf/A"), "A", "Процедура П()\nКонецПроцедуры\n");
    write(&root.join("src/epf/A/stale.xml"), "<old/>");
    let nested = root.join("src/epf/managed/B");
    write_external_processor(&nested, "B", "Процедура П()\nКонецПроцедуры\n");

    let (start, files, _) = run_jsonl(&nested, &["--target", ".", "--target", "../../A"]);
    assert_eq!(start["total_files"], 2, "excluded stale.xml must stay excluded: {files:?}");

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let non_utf8 = root.join("src/epf").join(std::ffi::OsStr::from_bytes(b"C\xff"));
        write_external_processor(&non_utf8, "C", "Процедура П()\nКонецПроцедуры\n");
        let (all_epf_start, all_epf_files, _) = run_jsonl(&nested, &["--target", "../.."]);
        assert_eq!(
            all_epf_start["total_files"], 3,
            "non-UTF-8 discovered external must survive -s auto-attach: {all_epf_files:?}"
        );
    }
}

#[test]
fn excluded_source_dir_fails_even_when_root_comes_from_cli_flag() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("bsl-analyzer.toml"), "[source]\nexclude = [\"src/epf/Б\"]\n");
    write_configuration_with_modules(
        &root.join("src/cf"),
        &[("МодульБ", "Процедура П()\nКонецПроцедуры\n")],
    );
    let excluded_epf = root.join("src/epf/Б");
    write_external_processor(&excluded_epf, "Б", "Процедура П()\nКонецПроцедуры\n");

    let out = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .arg("analyze")
        .arg("-s")
        .arg(&excluded_epf)
        .args(["--configuration-root", "../../cf", "--format", "jsonl"])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .unwrap();
    assert!(!out.status.success(), "excluded -s must fail even with --configuration-root");
    assert!(String::from_utf8_lossy(&out.stderr).contains("[source].exclude"));
}

#[cfg(unix)]
#[test]
fn target_through_in_root_symlink_does_not_analyze_same_file_twice() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("bsl-analyzer.toml"), "[source]\nroot = \"src/cf\"\n");
    write_configuration_with_modules(
        &root.join("src/cf"),
        &[("МодульА", "Процедура П()\nКонецПроцедуры\n")],
    );
    write(&root.join("src/cf/Real/M.bsl"), "Процедура П()\nКонецПроцедуры\n");
    std::os::unix::fs::symlink("Real", root.join("src/cf/Alias")).unwrap();

    let (start, files, _) = run_jsonl(root, &["--target", "src/cf/Alias/M.bsl"]);
    assert_eq!(start["total_files"], 1, "symlink target must not duplicate Real/M.bsl: {files:?}");
    assert!(files[0]["path"].as_str().unwrap().contains("Real/M.bsl"), "{files:?}");
}
