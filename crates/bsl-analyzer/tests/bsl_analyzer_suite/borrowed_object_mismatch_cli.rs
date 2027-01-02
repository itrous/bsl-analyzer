//! `BorrowedObjectMismatch` end to end: `analyze` over a configuration and an extension that
//! borrows its document. The module of the extension never reads the borrowed attribute.
//! The expectations repeat the verdicts of 8.3.27.2490 on the same pairs.

use std::path::Path;
use std::process::Command;

use serde_json::Value;

const CODE: &str = "BorrowedObjectMismatch";
const OBJECT_MODULE: &str = "ext/Documents/Заявка/Ext/ObjectModule.bsl";
const CODE_TEXT: &str = "Функция Тест() Экспорт\n\tВозврат 1;\nКонецФункции\n";

const OWNER: u32 = 1;
const ATTRIBUTE: u32 = 2;
const SECTION: u32 = 3;
const COLUMN: u32 = 4;

fn uuid(id: u32) -> String {
    format!("00000000-0000-0000-0000-{id:012}")
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// One declaration; `borrows` is the identity of the base declaration it adopts, `Some(None)`
/// an adopted one that does not record it.
fn node(tag: &str, name: &str, id: u32, borrows: Option<Option<u32>>, children: &str) -> String {
    let ownership = borrows.map_or(String::new(), |base| {
        let base = base.map_or(String::new(), |base| {
            format!("<ExtendedConfigurationObject>{}</ExtendedConfigurationObject>", uuid(base))
        });
        format!("<ObjectBelonging>Adopted</ObjectBelonging>{base}")
    });
    format!(
        "<{tag} uuid=\"{}\"><Properties>{ownership}<Name>{name}</Name></Properties>\
         <ChildObjects>{children}</ChildObjects></{tag}>",
        uuid(id)
    )
}

fn descriptor(object: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\" version=\"2.20\">{object}</MetaDataObject>"
    )
}

fn configuration(extension: bool, objects: &str) -> String {
    let purpose = if extension {
        "<ObjectBelonging>Adopted</ObjectBelonging>\
         <ConfigurationExtensionPurpose>Customization</ConfigurationExtensionPurpose>"
    } else {
        ""
    };
    descriptor(&format!(
        "<Configuration uuid=\"{}\"><Properties><Name>Тест</Name>{purpose}</Properties>\
         <ChildObjects>{objects}</ChildObjects></Configuration>",
        uuid(if extension { 901 } else { 900 })
    ))
}

fn attribute(name: &str, id: u32) -> String {
    node("Attribute", name, id, None, "")
}

fn section(children: &str) -> String {
    node("TabularSection", "Товары", SECTION, None, children)
}

/// The project of the issue: the base document with `children`, and an extension that borrows
/// the document, its attribute, its tabular section and the attribute of the section.
fn project(root: &Path, base_id: u32, children: &str) {
    let document = "<Document>Заявка</Document>";
    write(&root.join("src/Configuration.xml"), &configuration(false, document));
    write(
        &root.join("src/Documents/Заявка.xml"),
        &descriptor(&node("Document", "Заявка", base_id, None, children)),
    );
    let column = node("Attribute", "Цена", 104, Some(Some(COLUMN)), "");
    let borrowed = [
        node("Attribute", "Сумма", 102, Some(Some(ATTRIBUTE)), ""),
        node("TabularSection", "Товары", 103, Some(Some(SECTION)), &column),
        node("Attribute", "Е_Свой", 105, None, ""),
    ];
    extension(root, &node("Document", "Заявка", 101, Some(Some(OWNER)), &borrowed.concat()));
    write(&root.join(OBJECT_MODULE), CODE_TEXT);
}

fn extension(root: &Path, document: &str) {
    write(&root.join("ext/Configuration.xml"), &configuration(true, "<Document>Заявка</Document>"));
    write(&root.join("ext/Documents/Заявка.xml"), &descriptor(document));
    write(
        &root.join("bsl-analyzer.toml"),
        "[source]\nroot = \"src\"\n\
         extensions = [{ name = \"Расш\", path = \"ext\", scope = \"InfoBase\" }]\n",
    );
}

fn complete() -> String {
    attribute("Сумма", ATTRIBUTE) + &section(&attribute("Цена", COLUMN))
}

/// `(module, message)` of every finding, and the warnings of the run.
fn analyze(root: &Path) -> (Vec<(String, String)>, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .current_dir(root)
        .args(["analyze", "-s", ".", "--format", "jsonl", "--only-diagnostic", CODE])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .expect("failed to run the analyzer");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{stderr}");
    let mut findings = Vec::new();
    for line in String::from_utf8(output.stdout).unwrap().lines().filter(|l| !l.trim().is_empty()) {
        let event: Value = serde_json::from_str(line).unwrap();
        for finding in event["diagnostics"].as_array().into_iter().flatten() {
            if finding["code"] == CODE {
                let path = event["path"].as_str().unwrap().replace('\\', "/");
                findings.push((path, finding["message"].as_str().unwrap().to_owned()));
            }
        }
    }
    (findings, stderr)
}

/// The one finding, in the object module of the borrowed document.
fn only_message(root: &Path) -> String {
    let (findings, _) = analyze(root);
    let [(path, message)] = findings.as_slice() else {
        panic!("one finding expected: {findings:?}");
    };
    assert!(path.ends_with(OBJECT_MODULE), "{path}");
    message.clone()
}

#[test]
fn a_borrowed_document_that_matches_its_base_is_clean() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, &complete());
    let (findings, stderr) = analyze(dir.path());
    assert!(findings.is_empty(), "{findings:?}");
    assert!(!stderr.contains("borrowed objects"), "{stderr}");
}

#[test]
fn a_changed_base_is_reported_once_with_the_full_name() {
    let with_section = |first: String| first + &section(&attribute("Цена", COLUMN));
    let cases = [
        (OWNER, with_section(String::new()), "нет", "«Документ.Заявка.Реквизит.Сумма»."),
        (OWNER, with_section(attribute("Итог", ATTRIBUTE)), "нет", "переименован в «Итог»"),
        (OWNER, with_section(attribute("Сумма", 77)), "другой объект", "Реквизит.Сумма»"),
        (OWNER, with_section(attribute("СУММА", ATTRIBUTE)), "регистром букв", "«СУММА»"),
        (OWNER, attribute("Сумма", ATTRIBUTE), "нет", "«Документ.Заявка.ТабличнаяЧасть.Товары»."),
        (
            OWNER,
            attribute("Сумма", ATTRIBUTE) + &section(""),
            "нет",
            "«Документ.Заявка.ТабличнаяЧасть.Товары.Реквизит.Цена».",
        ),
        (77, complete(), "другой объект", "«Документ.Заявка»"),
    ];
    for (base_id, children, problem, name) in cases {
        let dir = stdx::test_temp::tempdir().unwrap();
        project(dir.path(), base_id, &children);
        let message = only_message(dir.path());
        assert!(message.contains(problem) && message.contains(name), "{message}");
        assert!(message.ends_with("Documents/Заявка.xml"), "{message}");
    }
}

#[test]
fn a_document_gone_from_the_base_is_reported_unless_the_base_still_lists_it() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, &complete());
    std::fs::remove_file(dir.path().join("src/Documents/Заявка.xml")).unwrap();
    let (findings, stderr) = analyze(dir.path());
    assert!(findings.is_empty(), "{findings:?}");
    assert!(stderr.contains("were not compared") && stderr.contains("Документ.Заявка"), "{stderr}");

    let other = "<Document>Другой</Document>";
    write(&dir.path().join("src/Configuration.xml"), &configuration(false, other));
    assert!(only_message(dir.path()).contains("«Документ.Заявка»."));
}

#[test]
fn an_unreadable_base_descriptor_is_not_taken_for_a_loss() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, "");
    write(&dir.path().join("src/Documents/Заявка.xml"), "<MetaDataObject><Document>");
    let (findings, stderr) = analyze(dir.path());
    assert!(findings.is_empty(), "{findings:?}");
    assert!(stderr.contains("were not compared"), "{stderr}");
}

#[test]
fn a_borrowed_attribute_without_an_identity_is_paired_by_name() {
    let borrowed = node("Attribute", "Сумма", 102, Some(None), "");
    let document = node("Document", "Заявка", 101, Some(Some(OWNER)), &borrowed);
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, &complete());
    extension(dir.path(), &document);
    assert!(analyze(dir.path()).0.is_empty());

    project(dir.path(), OWNER, "");
    extension(dir.path(), &document);
    assert!(only_message(dir.path()).contains("Реквизит.Сумма»"));
}

#[test]
fn the_finding_moves_to_another_module_when_the_document_has_none() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, &section(&attribute("Цена", COLUMN)));
    let manager = "ext/Documents/Заявка/Ext/ManagerModule.bsl";
    write(&dir.path().join(manager), CODE_TEXT);
    only_message(dir.path());

    std::fs::remove_file(dir.path().join(OBJECT_MODULE)).unwrap();
    let common = "ext/CommonModules/Е_Общий/Ext/Module.bsl";
    write(&dir.path().join(common), CODE_TEXT);
    assert!(analyze(dir.path()).0[0].0.ends_with(manager));

    std::fs::remove_file(dir.path().join(manager)).unwrap();
    let (findings, _) = analyze(dir.path());
    assert!(findings.len() == 1 && findings[0].0.ends_with(common), "{findings:?}");

    std::fs::remove_file(dir.path().join(common)).unwrap();
    write(&dir.path().join("src/CommonModules/Общий/Ext/Module.bsl"), CODE_TEXT);
    let (findings, stderr) = analyze(dir.path());
    assert!(findings.is_empty(), "{findings:?}");
    assert!(stderr.contains("no module can carry"), "{stderr}");
}

#[test]
fn an_extension_without_its_base_configuration_is_not_checked() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, "");
    std::fs::remove_file(dir.path().join("bsl-analyzer.toml")).unwrap();
    std::fs::remove_dir_all(dir.path().join("src")).unwrap();
    let (findings, _) = analyze(&dir.path().join("ext"));
    assert!(findings.is_empty(), "{findings:?}");
}

#[test]
fn an_attribute_of_a_dependency_extension_counts_as_declared() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, &section(&attribute("Цена", COLUMN)));
    let document = "<Document>Заявка</Document>";
    write(&dir.path().join("lib/Configuration.xml"), &configuration(true, document));
    let own = attribute("Сумма", ATTRIBUTE);
    write(
        &dir.path().join("lib/Documents/Заявка.xml"),
        &descriptor(&node("Document", "Заявка", 201, Some(Some(OWNER)), &own)),
    );
    write(
        &dir.path().join("bsl-analyzer.toml"),
        "[source]\nroot = \"src\"\nextensions = [\n\
         { name = \"Библ\", path = \"lib\", scope = \"InfoBase\" },\n\
         { name = \"Расш\", path = \"ext\", scope = \"InfoBase\", dependsOn = [\"Библ\"] },\n]\n",
    );
    assert!(analyze(dir.path()).0.is_empty());
}

#[test]
fn register_fields_and_enumeration_values_are_compared() {
    for (kind, folder, tag, full) in [
        (
            "InformationRegister",
            "InformationRegisters",
            "Dimension",
            "РегистрСведений.Имя.Измерение.Поле",
        ),
        (
            "InformationRegister",
            "InformationRegisters",
            "Resource",
            "РегистрСведений.Имя.Ресурс.Поле",
        ),
        ("Enum", "Enums", "EnumValue", "Перечисление.Имя.ЗначениеПеречисления.Поле"),
    ] {
        let dir = stdx::test_temp::tempdir().unwrap();
        project(dir.path(), OWNER, &complete());
        let listed = format!("<Document>Заявка</Document><{kind}>Имя</{kind}>");
        write(&dir.path().join("src/Configuration.xml"), &configuration(false, &listed));
        write(&dir.path().join("ext/Configuration.xml"), &configuration(true, &listed));
        let base = node(kind, "Имя", 50, None, &node(tag, "Другое", 52, None, ""));
        write(&dir.path().join(format!("src/{folder}/Имя.xml")), &descriptor(&base));
        let field = node(tag, "Поле", 151, Some(Some(51)), "");
        let borrowed = node(kind, "Имя", 150, Some(Some(50)), &field);
        write(&dir.path().join(format!("ext/{folder}/Имя.xml")), &descriptor(&borrowed));
        let (findings, _) = analyze(dir.path());
        assert!(findings.len() == 1 && findings[0].1.contains(full), "{findings:?}");
    }
}

#[test]
fn an_edt_pair_is_compared() {
    let mdo = |kind: &str, id: u32, body: &str| {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<mdclass:{kind} \
             xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"{}\">{body}</mdclass:{kind}>",
            uuid(id)
        )
    };
    let listed = "<documents>Document.Заявка</documents>";
    let adopted = |id: u32| {
        format!(
            "<objectBelonging>Adopted</objectBelonging>\
             <extendedConfigurationObject>{}</extendedConfigurationObject>",
            uuid(id)
        )
    };
    for (base_name, expected) in [("Сумма", 0), ("Итог", 1)] {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join("src/Configuration/Configuration.mdo"),
            &mdo("Configuration", 900, &format!("<name>Тест</name>{listed}")),
        );
        let base =
            format!("<attributes uuid=\"{}\"><name>{base_name}</name></attributes>", uuid(2));
        write(
            &root.join("src/Documents/Заявка/Заявка.mdo"),
            &mdo("Document", OWNER, &format!("<name>Заявка</name>{base}")),
        );
        let header = "<name>Расш</name><objectBelonging>Adopted</objectBelonging>\
                      <configurationExtensionPurpose>Customization</configurationExtensionPurpose>";
        write(
            &root.join("ext/Configuration/Configuration.mdo"),
            &mdo("Configuration", 901, &format!("{header}{listed}")),
        );
        let field = format!(
            "<attributes uuid=\"{}\"><name>Сумма</name>{}</attributes>",
            uuid(102),
            adopted(ATTRIBUTE)
        );
        write(
            &root.join("ext/Documents/Заявка/Заявка.mdo"),
            &mdo("Document", 101, &format!("<name>Заявка</name>{}{field}", adopted(OWNER))),
        );
        write(&root.join("ext/Documents/Заявка/ObjectModule.bsl"), CODE_TEXT);
        write(
            &root.join("bsl-analyzer.toml"),
            "[source]\nroot = \"src\"\n\
             extensions = [{ name = \"Расш\", path = \"ext\", scope = \"InfoBase\" }]\n",
        );
        let (findings, stderr) = analyze(root);
        assert_eq!(findings.len(), expected, "{findings:?} {stderr}");
    }
}

#[test]
fn unrelated_same_named_dependency_object_does_not_satisfy_borrowed_children() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, &section(&attribute("Цена", COLUMN)));
    let document = "<Document>Заявка</Document>";
    write(&dir.path().join("lib/Configuration.xml"), &configuration(true, document));
    let own = attribute("Сумма", ATTRIBUTE);
    // Own object with a different UUID, not an Adopted overlay of OWNER.
    write(
        &dir.path().join("lib/Documents/Заявка.xml"),
        &descriptor(&node("Document", "Заявка", 201, None, &own)),
    );
    write(
        &dir.path().join("bsl-analyzer.toml"),
        "[source]\nroot = \"src\"\nextensions = [\n\
         { name = \"Библ\", path = \"lib\", scope = \"InfoBase\" },\n\
         { name = \"Расш\", path = \"ext\", scope = \"InfoBase\", dependsOn = [\"Библ\"] },\n]\n",
    );
    assert!(only_message(dir.path()).contains("Реквизит.Сумма"));
}

#[test]
fn missing_dependency_descriptor_warns_instead_of_false_mismatch() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, &section(&attribute("Цена", COLUMN)));
    let document = "<Document>Заявка</Document>";
    write(&dir.path().join("lib/Configuration.xml"), &configuration(true, document));
    write(
        &dir.path().join("bsl-analyzer.toml"),
        "[source]\nroot = \"src\"\nextensions = [\n\
         { name = \"Библ\", path = \"lib\", scope = \"InfoBase\" },\n\
         { name = \"Расш\", path = \"ext\", scope = \"InfoBase\", dependsOn = [\"Библ\"] },\n]\n",
    );
    let (findings, stderr) = analyze(dir.path());
    assert!(findings.is_empty(), "{findings:?}");
    assert!(stderr.contains("were not compared") && stderr.contains("Документ.Заявка"), "{stderr}");
}

#[test]
fn missing_extension_descriptor_listed_in_header_is_warned() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, &complete());
    std::fs::remove_file(dir.path().join("ext/Documents/Заявка.xml")).unwrap();
    let (findings, stderr) = analyze(dir.path());
    assert!(findings.is_empty(), "{findings:?}");
    assert!(stderr.contains("were not compared") && stderr.contains("Документ.Заявка"), "{stderr}");
}

#[test]
fn nested_extension_module_is_not_chosen_as_carrier_for_outer_extension() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, "");
    std::fs::remove_file(dir.path().join(OBJECT_MODULE)).unwrap();
    write(&dir.path().join("ext/inner/Configuration.xml"), &configuration(true, ""));
    write(&dir.path().join("ext/inner/Module.bsl"), CODE_TEXT);
    write(
        &dir.path().join("bsl-analyzer.toml"),
        "[source]\nroot = \"src\"\nextensions = [\n\
         { name = \"Расш\", path = \"ext\", scope = \"InfoBase\" },\n\
         { name = \"Внутр\", path = \"ext/inner\", scope = \"InfoBase\" },\n]\n",
    );
    let (findings, stderr) = analyze(dir.path());
    assert!(findings.is_empty(), "{findings:?}");
    assert!(stderr.contains("no module can carry"), "{stderr}");
}

#[test]
fn xml_name_rename_without_file_rename_is_reported_as_missing_not_letter_case() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, &complete());
    write(
        &dir.path().join("src/Documents/Заявка.xml"),
        &descriptor(&node("Document", "Заказ", OWNER, None, &complete())),
    );
    let msg = only_message(dir.path());
    assert!(msg.contains("нет") && msg.contains("переименован в «Заказ»"), "{msg}");
    assert!(!msg.contains("регистром букв"), "{msg}");
}

#[test]
fn independent_own_targets_without_extends_uuid_do_not_merge_children() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, &section(&attribute("Цена", COLUMN)));
    let document = "<Document>Заявка</Document>";
    write(&dir.path().join("lib/Configuration.xml"), &configuration(true, document));
    let own = node("TabularSection", "Товары", 203, None, &attribute("Сумма", ATTRIBUTE));
    write(
        &dir.path().join("lib/Documents/Заявка.xml"),
        &descriptor(&node("Document", "Заявка", 201, Some(Some(OWNER)), &own)),
    );
    let cols = node("Attribute", "Цена", 104, Some(Some(COLUMN)), "")
        + &node("Attribute", "Сумма", 105, Some(Some(ATTRIBUTE)), "");
    let ts = node("TabularSection", "Товары", 103, Some(None), &cols);
    extension(dir.path(), &node("Document", "Заявка", 101, Some(Some(OWNER)), &ts));
    write(
        &dir.path().join("bsl-analyzer.toml"),
        "[source]\nroot = \"src\"\nextensions = [\n\
         { name = \"Библ\", path = \"lib\", scope = \"InfoBase\" },\n\
         { name = \"Расш\", path = \"ext\", scope = \"InfoBase\", dependsOn = [\"Библ\"] },\n]\n",
    );
    let (findings, _) = analyze(dir.path());
    assert_eq!(findings.len(), 1, "{findings:?}");
}

#[test]
fn one_extension_xml_does_not_account_for_two_header_entries() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, &complete());
    write(
        &dir.path().join("ext/Configuration.xml"),
        &configuration(true, "<Document>Заявка</Document><Document>Заказ</Document>"),
    );
    write(
        &dir.path().join("ext/Documents/Заявка.xml"),
        &descriptor(&node("Document", "Заказ", 201, None, "")),
    );
    let (findings, stderr) = analyze(dir.path());
    assert!(findings.is_empty(), "{findings:?}");
    assert!(stderr.contains("were not compared") && stderr.contains("Документ.Заявка"), "{stderr}");
}

#[test]
fn unknown_object_belonging_warns_instead_of_reporting_missing() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, &complete());
    let xml = node("Document", "Заявка", OWNER, None, &complete()).replacen(
        "<Properties>",
        "<Properties><ObjectBelonging/>",
        1,
    );
    write(&dir.path().join("src/Documents/Заявка.xml"), &descriptor(&xml));
    let (findings, stderr) = analyze(dir.path());
    assert!(findings.is_empty(), "{findings:?}");
    assert!(stderr.contains("were not compared") && stderr.contains("Документ.Заявка"), "{stderr}");
    assert!(!stderr.contains("their sources are missing"), "{stderr}");
}

#[test]
fn colliding_case_files_in_one_layer_preserve_exact_match() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, &complete());
    let lower = dir.path().join("src/Documents/заявка.xml");
    // Skip on case-insensitive file systems (e.g. default macOS APFS / Windows NTFS) where
    // `заявка.xml` aliases `Заявка.xml` instead of creating a colliding sibling.
    if lower.exists() {
        return;
    }
    write(&lower, &descriptor(&node("Document", "заявка", 77, None, &complete())));
    let (findings, stderr) = analyze(dir.path());
    assert!(findings.is_empty(), "{findings:?} {stderr}");
}

#[test]
fn nameless_overlay_resolves_within_its_own_visibility() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, &section(&attribute("Цена", COLUMN)));
    let document = "<Document>Заявка</Document>";
    write(&dir.path().join("lib/Configuration.xml"), &configuration(true, document));
    let own = node("TabularSection", "Товары", 203, None, "");
    write(
        &dir.path().join("lib/Documents/Заявка.xml"),
        &descriptor(&node("Document", "Заявка", 201, Some(Some(OWNER)), &own)),
    );
    write(&dir.path().join("a/Configuration.xml"), &configuration(true, document));
    let added = node("TabularSection", "Товары", 303, Some(None), &attribute("Сумма", ATTRIBUTE));
    write(
        &dir.path().join("a/Documents/Заявка.xml"),
        &descriptor(&node("Document", "Заявка", 301, Some(Some(OWNER)), &added)),
    );
    let cols = node("Attribute", "Цена", 104, Some(Some(COLUMN)), "")
        + &node("Attribute", "Сумма", 105, Some(Some(ATTRIBUTE)), "");
    let ts = node("TabularSection", "Товары", 103, Some(None), &cols);
    extension(dir.path(), &node("Document", "Заявка", 101, Some(Some(OWNER)), &ts));
    write(
        &dir.path().join("bsl-analyzer.toml"),
        "[source]\nroot = \"src\"\nextensions = [\n\
         { name = \"Библ\", path = \"lib\", scope = \"InfoBase\" },\n\
         { name = \"A\", path = \"a\", scope = \"InfoBase\" },\n\
         { name = \"Расш\", path = \"ext\", scope = \"InfoBase\", dependsOn = [\"Библ\", \"A\"] },\n]\n",
    );
    let (findings, stderr) = analyze(dir.path());
    assert!(findings.is_empty() && !stderr.contains("were not compared"), "{findings:?} {stderr}");

    // Even when `A` also sees `Библ`'s independent `ТОВАРЫ` (different letter case, no `Цена`),
    // `A`'s nameless overlay uniquely matches the base `Товары` (by case and borrowed `Цена`)
    // and contributes `Сумма` to `Расш`.
    let disambig = stdx::test_temp::tempdir().unwrap();
    project(disambig.path(), OWNER, &section(&attribute("Цена", COLUMN)));
    write(&disambig.path().join("lib/Configuration.xml"), &configuration(true, document));
    let other_case = node("TabularSection", "ТОВАРЫ", 203, None, "");
    write(
        &disambig.path().join("lib/Documents/Заявка.xml"),
        &descriptor(&node("Document", "Заявка", 201, Some(Some(OWNER)), &other_case)),
    );
    write(&disambig.path().join("a/Configuration.xml"), &configuration(true, document));
    let disambig_overlay = node(
        "TabularSection",
        "Товары",
        303,
        Some(None),
        &(node("Attribute", "Цена", 304, Some(Some(COLUMN)), "") + &attribute("Сумма", ATTRIBUTE)),
    );
    write(
        &disambig.path().join("a/Documents/Заявка.xml"),
        &descriptor(&node("Document", "Заявка", 301, Some(Some(OWNER)), &disambig_overlay)),
    );
    let ts_explicit = node("TabularSection", "Товары", 103, Some(Some(SECTION)), &cols);
    extension(disambig.path(), &node("Document", "Заявка", 101, Some(Some(OWNER)), &ts_explicit));
    write(
        &disambig.path().join("bsl-analyzer.toml"),
        "[source]\nroot = \"src\"\nextensions = [\n\
         { name = \"Библ\", path = \"lib\", scope = \"InfoBase\" },\n\
         { name = \"A\", path = \"a\", scope = \"InfoBase\", dependsOn = [\"Библ\"] },\n\
         { name = \"Расш\", path = \"ext\", scope = \"InfoBase\", dependsOn = [\"A\"] },\n]\n",
    );
    let (findings, stderr) = analyze(disambig.path());
    assert!(findings.is_empty() && !stderr.contains("were not compared"), "{findings:?} {stderr}");

    // Two same-UUID parent documents (base without `Цена`, lib with `Цена`) sharing `A`'s explicit
    // parent overlay and nameless child overlay: evaluating the base parent first must not poison
    // child overlay resolution when evaluating the lib parent.
    let same_parent_uuid = stdx::test_temp::tempdir().unwrap();
    project(same_parent_uuid.path(), OWNER, &section(""));
    write(&same_parent_uuid.path().join("lib/Configuration.xml"), &configuration(true, document));
    write(
        &same_parent_uuid.path().join("lib/Documents/Заявка.xml"),
        &descriptor(&node("Document", "Заявка", OWNER, None, &section(&attribute("Цена", COLUMN)))),
    );
    write(&same_parent_uuid.path().join("a/Configuration.xml"), &configuration(true, document));
    write(
        &same_parent_uuid.path().join("a/Documents/Заявка.xml"),
        &descriptor(&node("Document", "Заявка", 301, Some(Some(OWNER)), &disambig_overlay)),
    );
    extension(
        same_parent_uuid.path(),
        &node("Document", "Заявка", 101, Some(Some(OWNER)), &ts_explicit),
    );
    write(
        &same_parent_uuid.path().join("bsl-analyzer.toml"),
        "[source]\nroot = \"src\"\nextensions = [\n\
         { name = \"Библ\", path = \"lib\", scope = \"InfoBase\" },\n\
         { name = \"A\", path = \"a\", scope = \"InfoBase\", dependsOn = [\"Библ\"] },\n\
         { name = \"Расш\", path = \"ext\", scope = \"InfoBase\", dependsOn = [\"A\"] },\n]\n",
    );
    let (findings, stderr) = analyze(same_parent_uuid.path());
    assert!(findings.is_empty() && !stderr.contains("were not compared"), "{findings:?} {stderr}");

    // When `A` sees two equally matching `Товары` (genuinely ambiguous nameless overlay) and
    // declares `Сумма`, report unchecked rather than a false `Missing` for `Сумма`.
    let ambig = stdx::test_temp::tempdir().unwrap();
    project(ambig.path(), OWNER, &section(&attribute("Цена", COLUMN)));
    write(&ambig.path().join("lib/Configuration.xml"), &configuration(true, document));
    write(
        &ambig.path().join("lib/Documents/Заявка.xml"),
        &descriptor(&node("Document", "Заявка", 201, Some(Some(OWNER)), &own)),
    );
    write(&ambig.path().join("a/Configuration.xml"), &configuration(true, document));
    write(
        &ambig.path().join("a/Documents/Заявка.xml"),
        &descriptor(&node("Document", "Заявка", 301, Some(Some(OWNER)), &added)),
    );
    extension(ambig.path(), &node("Document", "Заявка", 101, Some(Some(OWNER)), &ts_explicit));
    write(
        &ambig.path().join("bsl-analyzer.toml"),
        "[source]\nroot = \"src\"\nextensions = [\n\
         { name = \"Библ\", path = \"lib\", scope = \"InfoBase\" },\n\
         { name = \"A\", path = \"a\", scope = \"InfoBase\", dependsOn = [\"Библ\"] },\n\
         { name = \"Расш\", path = \"ext\", scope = \"InfoBase\", dependsOn = [\"A\"] },\n]\n",
    );
    let (findings, stderr) = analyze(ambig.path());
    assert!(findings.is_empty(), "{findings:?} {stderr}");
    assert!(stderr.contains("were not compared") && stderr.contains("Документ.Заявка"), "{stderr}");

    // If that same ambiguous overlay only adds an unrelated attribute (`Вес`), `Сумма` is still
    // reported as missing instead of being masked by `unchecked`.
    let unrelated = node("TabularSection", "Товары", 303, Some(None), &attribute("Вес", 305));
    write(
        &ambig.path().join("a/Documents/Заявка.xml"),
        &descriptor(&node("Document", "Заявка", 301, Some(Some(OWNER)), &unrelated)),
    );
    let (findings, stderr) = analyze(ambig.path());
    assert_eq!(findings.len(), 1, "{findings:?} {stderr}");
    assert!(findings[0].1.contains("ТабличнаяЧасть.Товары.Реквизит.Сумма"), "{findings:?}");
    assert!(!stderr.contains("were not compared"), "{stderr}");

    // Same at the document level: an ambiguous document overlay borrowing `Товары` and adding only
    // `Вес` must not mask the missing nested attribute `Сумма`.
    write(
        &ambig.path().join("lib/Documents/Заявка.xml"),
        &descriptor(&node("Document", "Заявка", 201, None, &own)),
    );
    write(
        &ambig.path().join("a/Documents/Заявка.xml"),
        &descriptor(&node("Document", "Заявка", 301, Some(None), &unrelated)),
    );
    let (findings, stderr) = analyze(ambig.path());
    assert_eq!(findings.len(), 1, "{findings:?} {stderr}");
    assert!(findings[0].1.contains("ТабличнаяЧасть.Товары.Реквизит.Сумма"), "{findings:?}");
    assert!(!stderr.contains("were not compared"), "{stderr}");
}

#[test]
fn targeted_extension_without_modules_and_colliding_legacy_names_still_warn() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, &section(&attribute("Цена", COLUMN)));
    std::fs::remove_file(dir.path().join(OBJECT_MODULE)).unwrap();
    write(&dir.path().join("src/CommonModules/Общий/Ext/Module.bsl"), CODE_TEXT);

    let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .current_dir(dir.path())
        .args([
            "analyze",
            "-s",
            ".",
            "--target",
            "ext",
            "--format",
            "jsonl",
            "--only-diagnostic",
            CODE,
        ])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .expect("failed to run the analyzer");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("no module can carry a finding")
            && stderr.contains("Документ.Заявка.Реквизит.Сумма"),
        "{stderr}"
    );

    // Targeting a nested extension under an enclosing symlinked extension must not pull in
    // warnings from the enclosing root — whether the nested extension has modules or not.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("ext", dir.path().join("alias")).unwrap();
        write(&dir.path().join("ext/inner/Configuration.xml"), &configuration(true, ""));
        write(
            &dir.path().join("bsl-analyzer.toml"),
            "[source]\nroot = \"src\"\nextensions = [\n\
             { name = \"Outer\", path = \"alias\", scope = \"InfoBase\" },\n\
             { name = \"Inner\", path = \"ext/inner\", scope = \"InfoBase\" },\n]\n",
        );
        for with_inner_module in [false, true] {
            if with_inner_module {
                write(&dir.path().join("ext/inner/Module.bsl"), CODE_TEXT);
                // Full analysis must not assign `alias/inner/Module.bsl` as a carrier for `Outer`:
                // `Outer` has no own modules and must report its mismatch via the CLI warning.
                let (findings, stderr) = analyze(dir.path());
                assert!(
                    findings.is_empty()
                        && stderr.contains("borrowed objects of extension 'Outer'")
                        && stderr.contains("no module can carry a finding")
                        && stderr.contains("Документ.Заявка.Реквизит.Сумма"),
                    "{findings:?} {stderr}"
                );
                std::fs::remove_file(dir.path().join("ext/Documents/Заявка.xml")).unwrap();
            }
            let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
                .current_dir(dir.path())
                .args([
                    "analyze",
                    "-s",
                    ".",
                    "--target",
                    "ext/inner",
                    "--format",
                    "jsonl",
                    "--only-diagnostic",
                    CODE,
                ])
                .env("BSL_LOG", "error")
                .env_remove("ONEC_CONFIGURATIONS_ROOT")
                .output()
                .expect("failed to run the analyzer");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{stderr}");
            assert!(
                !stderr.contains("borrowed objects of extension 'Outer'"),
                "enclosing symlinked root should not be warned for nested target \
                 (with_inner_module={with_inner_module}): {stderr}"
            );
        }

        // File-scoped run without `--target` when the nested module is walked through the
        // enclosing root symlink (`alias/inner/Module.bsl`) must still resolve ownership to
        // `Inner` rather than warning about `Outer`.
        let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
            .current_dir(dir.path())
            .args([
                "analyze",
                "-s",
                ".",
                "--incremental",
                "--changed-files",
                "alias/inner/Module.bsl",
                "--format",
                "jsonl",
                "--only-diagnostic",
                CODE,
            ])
            .env("BSL_LOG", "error")
            .env_remove("ONEC_CONFIGURATIONS_ROOT")
            .output()
            .expect("failed to run the analyzer");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(
            !stderr.contains("borrowed objects of extension 'Outer'"),
            "root-symlinked path to nested module should not warn about Outer: {stderr}"
        );

        // A file-scoped run (`--changed-files`) where the nested module is itself a symlink to a
        // file inside the enclosing extension must still keep ownership on `Inner` rather than
        // warning about `Outer`.
        std::fs::remove_file(dir.path().join("ext/inner/Module.bsl")).unwrap();
        write(&dir.path().join("ext/Shared.bsl"), CODE_TEXT);
        std::os::unix::fs::symlink("../Shared.bsl", dir.path().join("ext/inner/Module.bsl"))
            .unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
            .current_dir(dir.path())
            .args([
                "analyze",
                "-s",
                ".",
                "--target",
                "ext/inner",
                "--incremental",
                "--changed-files",
                "ext/inner/Module.bsl",
                "--format",
                "jsonl",
                "--only-diagnostic",
                CODE,
            ])
            .env("BSL_LOG", "error")
            .env_remove("ONEC_CONFIGURATIONS_ROOT")
            .output()
            .expect("failed to run the analyzer");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(
            !stderr.contains("borrowed objects of extension 'Outer'"),
            "symlinked nested module should not pull enclosing root into warnings: {stderr}"
        );
    }

    // Colliding legacy extension directory basenames (A/Fix vs B/Fix): targeting the second
    // extension (`B/Fix`, graph qualifier `Fix~1`) must still resolve its own warnings without
    // picking up `A/Fix`.
    let legacy = stdx::test_temp::tempdir().unwrap();
    project(legacy.path(), OWNER, &complete());
    std::fs::create_dir_all(legacy.path().join("A")).unwrap();
    std::fs::create_dir_all(legacy.path().join("B")).unwrap();
    write(
        &legacy.path().join("A/Fix/Configuration.xml"),
        &configuration(true, "<Document>Прочий</Document>"),
    );
    std::fs::rename(legacy.path().join("ext"), legacy.path().join("B/Fix")).unwrap();
    std::fs::remove_file(legacy.path().join("B/Fix/Documents/Заявка.xml")).unwrap();
    write(
        &legacy.path().join("bsl-analyzer.toml"),
        "[source]\nroot = \"src\"\nextensions = [\"A/Fix\", \"B/Fix\"]\n",
    );
    let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .current_dir(legacy.path())
        .args([
            "analyze",
            "-s",
            ".",
            "--target",
            "B/Fix",
            "--format",
            "jsonl",
            "--only-diagnostic",
            CODE,
        ])
        .env("BSL_LOG", "error")
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .expect("failed to run the analyzer");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("were not compared")
            && stderr.contains("Документ.Заявка")
            && !stderr.contains("Документ.Прочий"),
        "{stderr}"
    );
}

#[test]
fn common_module_unicode_case_mismatch_matches_configuration_header_key() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path(), OWNER, &complete());
    write(
        &dir.path().join("src/Configuration.xml"),
        &configuration(false, "<Document>Заявка</Document><CommonModule>AΣ</CommonModule>"),
    );
    write(
        &dir.path().join("src/CommonModules/AΣ.xml"),
        &descriptor(&node("CommonModule", "AΣ", 50, None, "")),
    );
    write(
        &dir.path().join("ext/Configuration.xml"),
        &configuration(true, "<Document>Заявка</Document><CommonModule>Aσ</CommonModule>"),
    );
    write(
        &dir.path().join("ext/CommonModules/Aσ.xml"),
        &descriptor(&node("CommonModule", "Aσ", 150, Some(Some(50)), "")),
    );
    let (findings, stderr) = analyze(dir.path());
    assert_eq!(findings.len(), 1, "{findings:?} {stderr}");
    assert!(findings[0].1.contains("регистром букв"), "{findings:?}");
}
