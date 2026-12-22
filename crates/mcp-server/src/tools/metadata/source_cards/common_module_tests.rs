use super::*;
use base_db::{SourceDatabase, METADATA_SOURCE_ROOT};

struct TestVfs(std::cell::RefCell<vfs::Vfs>);
impl ide_host_core::VfsWrite for TestVfs {
    fn with_write<R>(&self, f: impl FnOnce(&mut vfs::Vfs) -> R) -> R {
        f(&mut self.0.borrow_mut())
    }
}

const ADOPTS_SHARED: &str = "<ObjectBelonging>Adopted</ObjectBelonging><ExtendedConfigurationObject>00000000-0000-0000-0000-000000000011</ExtendedConfigurationObject>";

fn xml(kind: &str, name: &str, id: u32, properties: &str) -> String {
    format!("<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><{kind} uuid='00000000-0000-0000-0000-{id:012}'><Properties><Name>{name}</Name>{properties}</Properties></{kind}></MetaDataObject>")
}

fn flags(server: bool, server_call: bool, reuse: &str) -> String {
    format!("<Global>false</Global><ClientManagedApplication>false</ClientManagedApplication><Server>{server}</Server><ExternalConnection>true</ExternalConnection><ClientOrdinaryApplication>true</ClientOrdinaryApplication><ServerCall>{server_call}</ServerCall><Privileged>false</Privileged><ReturnValuesReuse>{reuse}</ReturnValuesReuse>")
}

fn resident() -> (ide::RootDatabaseImpl, tempfile::TempDir) {
    let directory = stdx::test_temp::tempdir().unwrap();
    let base = directory.path().join("base");
    let extension = directory.path().join("extension");
    for (root, path, body) in [
        (&base, "Configuration.xml", xml("Configuration", "Base", 1, "")),
        (&extension, "Configuration.xml", xml("Configuration", "Extension", 2, "")),
        (
            &base,
            "CommonModules/Общий.xml",
            xml("CommonModule", "Общий", 11, &flags(true, false, "DuringSession")),
        ),
        (
            &extension,
            "CommonModules/Общий.xml",
            xml(
                "CommonModule",
                "Общий",
                21,
                &format!("{ADOPTS_SHARED}<ServerCall>true</ServerCall>"),
            ),
        ),
        (
            &extension,
            "CommonModules/Свой.xml",
            xml("CommonModule", "Свой", 22, &flags(true, true, "DontUse")),
        ),
        (
            &base,
            "CommonModules/Неполный.xml",
            xml("CommonModule", "Неполный", 12, "<Server>true</Server>"),
        ),
        (
            &base,
            "DefinedTypes/Сумма.xml",
            xml("DefinedType", "Сумма", 13, "<Type><Type>boolean</Type></Type>"),
        ),
        (&base, "ExternalDataSources/Склад.xml", xml("ExternalDataSource", "Склад", 14, "")),
        (&base, "ExternalDataSources/Склад/Tables/Остатки.xml", xml("Table", "Остатки", 15, "")),
    ] {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body).unwrap();
    }
    let mut db = ide::RootDatabaseImpl::new();
    db.set_all_config_paths(vec![(None, base), (Some("Extension".into()), extension)], None);
    let vfs = TestVfs(std::cell::RefCell::new(vfs::Vfs::default()));
    ide_host_core::bootstrap_metadata_substrate(&mut db, &vfs);
    let source = db.source_root_input(METADATA_SOURCE_ROOT).root(&db);
    let files = source
        .iter()
        .map(|id| (id, source.file_set().path_for_file(&id).unwrap().as_path().to_path_buf()))
        .collect::<Vec<_>>();
    for (id, path) in files {
        db.set_file_text(id, &std::fs::read_to_string(path).unwrap());
    }
    (db, directory)
}

fn text(response: &CallToolResult) -> &str {
    &response.content[0].as_text().unwrap().text
}

#[test]
fn common_module_card_reports_every_flag_and_the_reuse_mode() {
    let (db, _files) = resident();
    for (kind, name) in [("ОбщийМодуль", "Свой"), ("общиймодуль", "СВОЙ"), ("CommonModule", "свой")]
    {
        let card = object_from_db(&db, kind, name).unwrap();
        assert_eq!(
            text(&card),
            "# ОбщийМодуль.Свой\n\n\
             - Server: true\n\
             - ServerCall: true\n\
             - ClientManagedApplication: false\n\
             - ClientOrdinaryApplication: true\n\
             - ExternalConnection: true\n\
             - Global: false\n\
             - Privileged: false\n\
             - ReturnValuesReuse: DontUse\n",
            "{kind}.{name}"
        );
        let body = card.structured_content.unwrap();
        assert_eq!(
            body["object"],
            json!({
                "name": "Свой",
                "mdo_type": "CommonModule",
                "server": true,
                "server_call": true,
                "client_managed_application": false,
                "client_ordinary_application": true,
                "external_connection": true,
                "global": false,
                "privileged": false,
                "return_values_reuse": "DontUse",
            })
        );
        assert_eq!(body["completeness"], json!({"status": "complete", "reasons": []}));
    }
}

#[test]
fn common_module_card_composes_the_base_with_an_adopting_extension() {
    let (db, _files) = resident();
    let body = object_from_db(&db, "ОбщийМодуль", "Общий").unwrap().structured_content.unwrap();
    assert_eq!(body["object"]["server_call"], true, "the extension overrides the flag");
    assert_eq!(body["object"]["server"], true, "an omitted flag is inherited");
    assert_eq!(body["object"]["return_values_reuse"], "DuringSession");
    assert_eq!(body["completeness"]["status"], "complete");
}

#[test]
fn common_module_card_does_not_pass_an_undeclared_flag_for_a_false_one() {
    let (db, _files) = resident();
    let card = object_from_db(&db, "ОбщийМодуль", "Неполный").unwrap();
    assert!(text(&card).contains("- Server: true\n"), "{}", text(&card));
    assert!(text(&card).contains("- Privileged: unknown\n"), "{}", text(&card));
    assert!(text(&card).contains("- ReturnValuesReuse: unknown\n"), "{}", text(&card));
    let body = card.structured_content.unwrap();
    assert_eq!(body["object"]["privileged"], Value::Null);
    assert_eq!(body["completeness"]["status"], "partial");
    let reasons = body["completeness"]["reasons"].as_array().unwrap();
    assert_eq!(reasons.len(), 7, "{reasons:?}");
    assert!(reasons.contains(&json!({
        "code": "property_unavailable",
        "path": "/object/return_values_reuse",
    })));
}

#[test]
fn a_missing_common_module_is_still_not_found() {
    let (db, _files) = resident();
    let error = object_from_db(&db, "ОбщийМодуль", "НетТакого").unwrap_err();
    assert_eq!(error.message, "Объект ОбщийМодуль.НетТакого не найден в конфигурации");
    assert!(is_resolvable_object_type("ОбщийМодуль"));
}

#[test]
fn a_kind_the_tree_lists_without_a_card_is_refused_by_kind_not_by_name() {
    let (db, _files) = resident();
    let (config, extensions) = configs_from_db(&db);
    for (kind, spellings, name) in [
        ("ОпределяемыйТип", ["ОпределяемыйТип", "definedtype", "DefinedTypes"], "Сумма"),
        (
            "ВнешнийИсточникДанных",
            ["ВнешнийИсточникДанных", "ExternalDataSource", "externaldatasource"],
            "Склад",
        ),
    ] {
        let listing =
            get_metadata_tree(&db, &config, &extensions, Some(kind.into()), 6000).unwrap();
        assert!(text(&listing).contains(name), "the tree must list the object: {}", text(&listing));
        for spelling in spellings {
            for name in [name, "НетТакого"] {
                let error = object_from_db(&db, spelling, name).unwrap_err();
                assert!(
                    error.message.starts_with(&format!("Карточка вида {kind} не поддерживается.")),
                    "{spelling}.{name}: {}",
                    error.message
                );
                assert!(error.message.contains("ОбщийМодуль"), "{}", error.message);
            }
            assert!(!is_resolvable_object_type(spelling), "{spelling}: a re-scan adds no card");
        }
    }
    let unknown = object_from_db(&db, "НеизвестныйТип", "Сумма").unwrap_err();
    assert_eq!(unknown.message, "Unknown MDO type: НеизвестныйТип");
}

#[test]
fn every_advertised_card_kind_is_accepted_by_the_object_action() {
    let kinds = kinds_with_card();
    for kind in &kinds {
        assert!(is_resolvable_object_type(kind), "{kind}");
    }
    let unique = kinds.iter().collect::<std::collections::BTreeSet<_>>();
    assert_eq!(unique.len(), kinds.len(), "{kinds:?}");
}
