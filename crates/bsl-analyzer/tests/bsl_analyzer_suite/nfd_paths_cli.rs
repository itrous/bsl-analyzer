//! macOS APFS preserves NFD filenames (`й` = `и` U+0438 + U+0306) while 1C metadata XML
//! and BSL source code use NFC (`й` = U+0439). All combinations of NFC/NFD for a metadata
//! object's XML descriptor and companion directory must resolve cleanly without false
//! `UnresolvedField` / `UnresolvedMethodCall` / `UnresolvedName` findings, while keeping
//! the on-disk spelling when reading files.

use std::path::Path;
use std::process::{Command, Output};

const DOC_NFC: &str = "КассовыйОрдер";
const DOC_NFD: &str = "Кассовыи\u{0306}Ордер";

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn build_fixture(root: &Path, xml_name: &str, dir_name: &str) {
    write(&root.join("bsl-analyzer.toml"), "[diagnostics.parameters]\nUnresolvedName = true\n");
    write(
        &root.join("Configuration.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core">
	<Configuration uuid="11111111-0000-0000-0000-000000000001">
		<Properties>
			<Name>Тест</Name>
			<Synonym/>
			<Comment/>
			<DefaultRunMode>ManagedApplication</DefaultRunMode>
			<CompatibilityMode>Version8_3_17</CompatibilityMode>
		</Properties>
		<ChildObjects>
			<CommonModule>Проверка</CommonModule>
			<Document>КассовыйОрдер</Document>
		</ChildObjects>
	</Configuration>
</MetaDataObject>"#,
    );

    write(
        &root.join("CommonModules/Проверка.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses">
	<CommonModule uuid="11111111-0000-0000-0000-000000000002">
		<Properties>
			<Name>Проверка</Name>
			<Server>true</Server>
		</Properties>
	</CommonModule>
</MetaDataObject>"#,
    );
    write(
        &root.join("CommonModules/Проверка/Ext/Module.bsl"),
        "Процедура Тест() Экспорт\n\tДокументы.КассовыйОрдер.Метод();\nКонецПроцедуры\n",
    );

    write(
        &root.join(format!("Documents/{xml_name}.xml")),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core">
	<Document uuid="11111111-0000-0000-0000-000000000003">
		<Properties>
			<Name>КассовыйОрдер</Name>
		</Properties>
		<ChildObjects>
			<TabularSection uuid="11111111-0000-0000-0000-000000000004">
				<Properties>
					<Name>Товары</Name>
				</Properties>
				<ChildObjects>
					<Attribute uuid="11111111-0000-0000-0000-000000000005">
						<Properties>
							<Name>Количество</Name>
							<Type>
								<v8:Type>xs:decimal</v8:Type>
							</Type>
						</Properties>
					</Attribute>
				</ChildObjects>
			</TabularSection>
		</ChildObjects>
	</Document>
</MetaDataObject>"#,
    );

    write(
        &root.join(format!("Documents/{dir_name}/Ext/ManagerModule.bsl")),
        "Процедура Метод() Экспорт\n\tСообщить(\"1\");\nКонецПроцедуры\n",
    );
    write(
        &root.join(format!("Documents/{dir_name}/Ext/ObjectModule.bsl")),
        "Процедура Заполнить() Экспорт\n\tСтрока = Товары.Добавить();\n\tСтрока.Количество = 1;\nКонецПроцедуры\n",
    );
}

fn analyze(root: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .arg("analyze")
        .arg("-s")
        .arg(root)
        .args(["--format", "jsonl", "--workers", "1"])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .expect("failed to run analyzer")
}

fn unresolved_diagnostics(stdout: &str) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    for line in stdout.lines() {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if val.get("type").and_then(|v| v.as_str()) != Some("file") {
            continue;
        }
        let file = val.get("path").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        if let Some(diags) = val.get("diagnostics").and_then(|v| v.as_array()) {
            for diag in diags {
                let code = diag.get("code").and_then(|v| v.as_str()).unwrap_or_default();
                if matches!(code, "UnresolvedField" | "UnresolvedMethodCall" | "UnresolvedName") {
                    let msg = diag.get("message").and_then(|v| v.as_str()).unwrap_or_default();
                    found.push((file.clone(), code.to_string(), msg.to_string()));
                }
            }
        }
    }
    found
}

#[test]
fn nfd_xml_and_directory_resolve_identically_to_nfc() {
    let cases = [
        ("nfc_nfc", DOC_NFC, DOC_NFC, false),
        ("nfc_nfd", DOC_NFC, DOC_NFD, true),
        ("nfd_nfc", DOC_NFD, DOC_NFC, true),
        ("nfd_nfd", DOC_NFD, DOC_NFD, true),
    ];

    for (label, xml_name, dir_name, expect_warning) in cases {
        let dir = stdx::test_temp::tempdir().unwrap();
        build_fixture(dir.path(), xml_name, dir_name);
        let output = analyze(dir.path());
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{label}: analyze failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );

        let unresolved = unresolved_diagnostics(&stdout);
        assert!(
            unresolved.is_empty(),
            "{label}: unexpected unresolved diagnostics: {unresolved:?}\nstdout:\n{stdout}"
        );

        let has_warning = stderr.contains("non-NFC Unicode");
        assert_eq!(
            has_warning, expect_warning,
            "{label}: unexpected NFD warning state in stderr:\n{stderr}"
        );
    }
}
