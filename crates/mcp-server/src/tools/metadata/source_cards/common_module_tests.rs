use super::*;
use base_db::{SourceDatabase, METADATA_SOURCE_ROOT};

struct TestVfs(std::cell::RefCell<vfs::Vfs>);
impl ide_host_core::VfsWrite for TestVfs {
    fn with_write<R>(&self, f: impl FnOnce(&mut vfs::Vfs) -> R) -> R {
        f(&mut self.0.borrow_mut())
    }
}

const ROOTS: [&str; 3] = ["base", "extension", "second"];

fn xml(kind: &str, name: &str, id: u32, properties: &str) -> String {
    format!("<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><{kind} uuid='00000000-0000-0000-0000-{id:012}'><Properties><Name>{name}</Name>{properties}</Properties></{kind}></MetaDataObject>")
}

fn adopts(id: u32) -> String {
    format!("<ObjectBelonging>Adopted</ObjectBelonging><ExtendedConfigurationObject>00000000-0000-0000-0000-{id:012}</ExtendedConfigurationObject>")
}

fn flags(server: bool, server_call: bool, reuse: &str) -> String {
    format!("<Global>false</Global><ClientManagedApplication>false</ClientManagedApplication><Server>{server}</Server><ExternalConnection>true</ExternalConnection><ClientOrdinaryApplication>true</ClientOrdinaryApplication><ServerCall>{server_call}</ServerCall><Privileged>false</Privileged><ReturnValuesReuse>{reuse}</ReturnValuesReuse>")
}

/// A base with two extensions; `files` are `(root, path, body)`.
fn workspace(files: &[(&str, &str, String)]) -> (ide::RootDatabaseImpl, tempfile::TempDir) {
    let directory = stdx::test_temp::tempdir().unwrap();
    for (root, path, body) in files {
        let file = directory.path().join(root).join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body).unwrap();
    }
    let mut db = ide::RootDatabaseImpl::new();
    db.set_all_config_paths(
        ROOTS
            .iter()
            .map(|root| ((*root != "base").then(|| root.to_string()), directory.path().join(root)))
            .collect(),
        None,
    );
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

fn designer(files: &[(&str, &str, String)]) -> (ide::RootDatabaseImpl, tempfile::TempDir) {
    let mut all = files.to_vec();
    all.extend(ROOTS.map(|root| (root, "Configuration.xml", xml("Configuration", root, 1, ""))));
    workspace(&all)
}

fn resident() -> (ide::RootDatabaseImpl, tempfile::TempDir) {
    designer(&[
        (
            "base",
            "CommonModules/Общий.xml",
            xml("CommonModule", "Общий", 11, &flags(true, false, "DuringSession")),
        ),
        (
            "extension",
            "CommonModules/Общий.xml",
            xml(
                "CommonModule",
                "Общий",
                21,
                &format!("{}<ServerCall>true</ServerCall>", adopts(11)),
            ),
        ),
        (
            "extension",
            "CommonModules/Свой.xml",
            xml("CommonModule", "Свой", 22, &flags(true, true, "DontUse")),
        ),
        (
            "base",
            "CommonModules/Неполный.xml",
            xml("CommonModule", "Неполный", 12, "<Server>true</Server>"),
        ),
        (
            "base",
            "DefinedTypes/Сумма.xml",
            xml("DefinedType", "Сумма", 13, "<Type><Type>boolean</Type></Type>"),
        ),
        ("base", "ExternalDataSources/Склад.xml", xml("ExternalDataSource", "Склад", 14, "")),
        ("base", "ExternalDataSources/Склад/Tables/Остатки.xml", xml("Table", "Остатки", 15, "")),
    ])
}

fn roots_of(directory: &tempfile::TempDir, names: &[&str]) -> Value {
    json!(names.iter().map(|name| directory.path().join(name)).collect::<Vec<_>>())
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
                "extended_configuration_object": null,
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
fn common_module_card_maps_each_property_to_its_own_flag() {
    let properties = [
        ("Server", "server"),
        ("ServerCall", "server_call"),
        ("ClientManagedApplication", "client_managed_application"),
        ("ClientOrdinaryApplication", "client_ordinary_application"),
        ("ExternalConnection", "external_connection"),
        ("Global", "global"),
        ("Privileged", "privileged"),
    ];
    for (enabled, _) in properties {
        let declared =
            properties.map(|(tag, _)| format!("<{tag}>{}</{tag}>", tag == enabled)).concat();
        let (db, _files) = designer(&[(
            "base",
            "CommonModules/Общий.xml",
            xml("CommonModule", "Общий", 11, &declared),
        )]);
        let card = object_from_db(&db, "ОбщийМодуль", "Общий").unwrap();
        for (tag, field) in properties {
            let line = format!("- {tag}: {}\n", tag == enabled);
            assert!(text(&card).contains(&line), "{enabled}: {}", text(&card));
            assert_eq!(
                card.structured_content.as_ref().unwrap()["object"][field],
                tag == enabled,
                "{field} with only {enabled} set"
            );
        }
    }
}

#[test]
fn common_module_card_composes_the_base_with_an_adopting_extension() {
    let (db, files) = resident();
    let body = object_from_db(&db, "ОбщийМодуль", "Общий").unwrap().structured_content.unwrap();
    assert_eq!(body["object"]["server_call"], true, "the extension overrides the flag");
    assert_eq!(body["object"]["server"], true, "an omitted flag is inherited");
    assert_eq!(body["object"]["return_values_reuse"], "DuringSession");
    assert_eq!(
        body["object"]["extended_configuration_object"],
        "00000000-0000-0000-0000-000000000011"
    );
    assert_eq!(body["completeness"], json!({"status": "complete", "reasons": []}));
    assert_eq!(body["source_roots"], roots_of(&files, &["base", "extension"]));
}

#[test]
fn common_module_card_claims_completeness_only_for_a_proven_composition() {
    let own = String::new;
    let conflict = json!({"code": "source_resolution_incomplete", "path": "/source_roots"});
    let adoption = json!({
        "code": "unresolved_adoption",
        "path": "/object/extended_configuration_object",
    });
    // Every module declares all the properties, so nothing but the composition can make
    // the card partial. The modules get the ids 11, 12, 13 in the order listed.
    for (case, modules, reasons) in [
        (
            "base and extension namesakes",
            vec![("base", own()), ("extension", own())],
            vec![&conflict],
        ),
        (
            "namesakes of two extensions",
            vec![("extension", own()), ("second", own())],
            vec![&conflict],
        ),
        (
            "adoption without the base module",
            vec![("extension", adopts(99))],
            vec![&conflict, &adoption],
        ),
        (
            "adoption of another module",
            vec![("base", own()), ("extension", adopts(99))],
            vec![&conflict, &adoption],
        ),
        (
            "a later adoption does not hide the namesakes",
            vec![("base", own()), ("extension", own()), ("second", adopts(12))],
            vec![&conflict],
        ),
        (
            "a later adoption does not prove an unresolved one",
            vec![("base", own()), ("extension", adopts(99)), ("second", adopts(99))],
            vec![&conflict, &adoption],
        ),
        (
            "both extensions adopt the base module",
            vec![("base", own()), ("extension", adopts(11)), ("second", adopts(11))],
            vec![],
        ),
        (
            "an extension adopts a module of another extension",
            vec![("extension", own()), ("second", adopts(11))],
            vec![],
        ),
    ] {
        let files = modules
            .iter()
            .zip(11..)
            .map(|((root, ownership), id)| {
                let properties = format!("{ownership}{}", flags(true, false, "DontUse"));
                (*root, "CommonModules/Общий.xml", xml("CommonModule", "Общий", id, &properties))
            })
            .collect::<Vec<_>>();
        let (db, directory) = designer(&files);
        for (kind, name) in [("ОбщийМодуль", "Общий"), ("CommonModule", "ОБЩИЙ")]
        {
            let card = object_from_db(&db, kind, name).unwrap();
            assert_eq!(text(&card).contains("(partial)"), !reasons.is_empty(), "{case}");
            let body = card.structured_content.unwrap();
            let status = if reasons.is_empty() { "complete" } else { "partial" };
            assert_eq!(
                body["completeness"],
                json!({"status": status, "reasons": reasons}),
                "{case}"
            );
            let declaring = modules.iter().map(|(root, _)| *root).collect::<Vec<_>>();
            assert_eq!(body["source_roots"], roots_of(&directory, &declaring), "{case}");
        }
    }
}

#[test]
fn common_module_card_resolves_an_edt_adoption_recorded_as_a_root_attribute() {
    let mdo = |kind: &str, name: &str, id: u32, attributes: &str, body: &str| {
        format!("<mdclass:{kind} xmlns:mdclass='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='00000000-0000-0000-0000-{id:012}' {attributes}><name>{name}</name>{body}</mdclass:{kind}>")
    };
    for (target, status) in [(11, "complete"), (99, "partial")] {
        let mut files = Vec::from(ROOTS.map(|root| {
            (root, "Configuration/Configuration.mdo", mdo("Configuration", root, 1, "", ""))
        }));
        files.push((
            "base",
            "CommonModules/Общий/Общий.mdo",
            mdo(
                "CommonModule",
                "Общий",
                11,
                "",
                "<server>true</server><privileged>true</privileged>",
            ),
        ));
        files.push((
            "extension",
            "CommonModules/Общий/Общий.mdo",
            mdo(
                "CommonModule",
                "Общий",
                21,
                &format!("extendedConfigurationObject='00000000-0000-0000-0000-{target:012}'"),
                "<objectBelonging>Adopted</objectBelonging><extension><serverCall>Checked</serverCall><privileged>Checked</privileged></extension><serverCall>true</serverCall>",
            ),
        ));
        let (db, _directory) = workspace(&files);
        let body = object_from_db(&db, "ОбщийМодуль", "Общий").unwrap().structured_content.unwrap();
        assert_eq!(body["completeness"]["status"], status, "{body:#}");
        assert_eq!(body["object"]["server_call"], true);
        assert_eq!(body["object"]["privileged"], false, "a checked omitted flag is the default");
        let reasons = body["completeness"]["reasons"].as_array().unwrap();
        assert_eq!(
            reasons.iter().any(|reason| reason["code"] == "unresolved_adoption"),
            target == 99,
            "{body:#}"
        );
        if target == 11 {
            assert_eq!(body["object"]["server"], true, "an unstated flag is inherited");
            assert_eq!(body["object"]["return_values_reuse"], "DontUse");
        } else {
            assert_eq!(body["object"]["server"], Value::Null, "the base is not mixed in");
        }
    }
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
        ("ОпределяемыйТип", ["ОпределяемыйТип", "definedtype", "DefinedTypes"].as_slice(), "Сумма"),
        (
            "ВнешнийИсточникДанных",
            [
                "ВнешнийИсточникДанных",
                "ExternalDataSource",
                "externaldatasource",
                "ExternalDataSources",
            ]
            .as_slice(),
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

#[test]
fn common_module_card_excludes_extension_module_when_its_directory_is_excluded() {
    let directory = stdx::test_temp::tempdir().unwrap();
    let files = [
        ("base", "Configuration.xml", xml("Configuration", "base", 1, "")),
        ("extension", "Configuration.xml", xml("Configuration", "extension", 1, "")),
        (
            "base",
            "CommonModules/Общий.xml",
            xml("CommonModule", "Общий", 11, &flags(true, false, "DuringSession")),
        ),
        (
            "extension",
            "CommonModules/Общий.xml",
            xml(
                "CommonModule",
                "Общий",
                21,
                &format!("{}<ServerCall>true</ServerCall>", adopts(11)),
            ),
        ),
    ];
    for (root, path, body) in files {
        let file = directory.path().join(root).join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body).unwrap();
    }
    let mut db = ide::RootDatabaseImpl::new();
    db.set_all_config_paths(
        vec![
            (None, directory.path().join("base")),
            (Some("extension".to_string()), directory.path().join("extension")),
        ],
        None,
    );
    let mut snapshot = db.workspace_configs_snapshot().as_ref().clone();
    snapshot.source_exclusions =
        project_model::ExcludedPaths::new([directory.path().join("extension/CommonModules/Общий")]);
    db.set_workspace_configs_snapshot(snapshot);
    let vfs = TestVfs(std::cell::RefCell::new(vfs::Vfs::default()));
    ide_host_core::bootstrap_metadata_substrate(&mut db, &vfs);
    let source = db.source_root_input(METADATA_SOURCE_ROOT).root(&db);
    let loaded = source
        .iter()
        .map(|id| (id, source.file_set().path_for_file(&id).unwrap().as_path().to_path_buf()))
        .collect::<Vec<_>>();
    for (id, path) in loaded {
        db.set_file_text(id, &std::fs::read_to_string(path).unwrap());
    }

    let body = object_from_db(&db, "CommonModule", "Общий").unwrap().structured_content.unwrap();
    assert_eq!(body["source_roots"], roots_of(&directory, &["base"]));
    assert_eq!(body["object"]["server_call"], false);
    assert_eq!(body["completeness"], json!({"status": "complete", "reasons": []}));
}

#[test]
fn common_module_card_handles_composition_edge_cases() {
    // A nil UUID never proves adoption.
    let (db, _dir) = designer(&[
        (
            "base",
            "CommonModules/M.xml",
            xml("CommonModule", "M", 0, &flags(true, false, "DontUse")),
        ),
        (
            "extension",
            "CommonModules/M.xml",
            xml("CommonModule", "M", 21, &format!("{}<ServerCall>true</ServerCall>", adopts(0))),
        ),
    ]);
    let body = object_from_db(&db, "CommonModule", "M").unwrap().structured_content.unwrap();
    assert_eq!(body["object"]["server"], Value::Null);
    assert_eq!(body["completeness"]["status"], "partial");
    assert!(body["completeness"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["code"] == "unresolved_adoption"));

    // Unknown ObjectBelonging is never treated as a proven own module.
    let (db, _dir) = designer(&[(
        "extension",
        "CommonModules/M.xml",
        xml(
            "CommonModule",
            "M",
            21,
            &format!("<ObjectBelonging/>{}", flags(true, false, "DontUse")),
        ),
    )]);
    let body = object_from_db(&db, "CommonModule", "M").unwrap().structured_content.unwrap();
    assert_eq!(body["completeness"]["status"], "partial");

    // An unparseable namesake in another root prevents claiming completeness.
    let broken =
        xml("CommonModule", "M", 21, &format!("{}<ServerCall>true</ServerCall>", adopts(11)))
            .replace("00000000-0000-0000-0000-000000000021", "invalid");
    let (db, _dir) = designer(&[
        (
            "base",
            "CommonModules/M.xml",
            xml("CommonModule", "M", 11, &flags(true, false, "DontUse")),
        ),
        ("extension", "CommonModules/M.xml", broken),
    ]);
    let body = object_from_db(&db, "CommonModule", "M").unwrap().structured_content.unwrap();
    assert_eq!(body["completeness"]["status"], "partial");

    // An adoption whose target was displaced by an intervening namesake still inherits from its base.
    let (db, _dir) = designer(&[
        (
            "base",
            "CommonModules/Общий.xml",
            xml("CommonModule", "Общий", 11, &flags(true, false, "DuringSession")),
        ),
        (
            "extension",
            "CommonModules/Общий.xml",
            xml("CommonModule", "Общий", 12, &flags(false, false, "DontUse")),
        ),
        (
            "second",
            "CommonModules/Общий.xml",
            xml(
                "CommonModule",
                "Общий",
                22,
                &format!("{}<ServerCall>true</ServerCall>", adopts(11)),
            ),
        ),
    ]);
    let body = object_from_db(&db, "ОбщийМодуль", "Общий").unwrap().structured_content.unwrap();
    assert_eq!(body["object"]["server"], true);
    assert_eq!(body["object"]["server_call"], true);
    assert_eq!(body["object"]["return_values_reuse"], "DuringSession");
    assert_eq!(
        body["completeness"]["reasons"],
        json!([{"code": "source_resolution_incomplete", "path": "/source_roots"}])
    );

    // A file whose XML <Name> diverges from its stem is not returned as a card for the stem.
    let (db, _dir) = designer(&[(
        "base",
        "CommonModules/Old.xml",
        xml("CommonModule", "New", 11, &flags(true, false, "DontUse")),
    )]);
    assert!(object_from_db(&db, "CommonModule", "Old").is_err());
}

#[cfg(unix)]
#[test]
fn common_module_card_marks_same_root_case_collision_partial() {
    let (db, _dir) = designer(&[
        (
            "base",
            "CommonModules/M.xml",
            xml("CommonModule", "M", 11, &flags(true, false, "DontUse")),
        ),
        (
            "base",
            "CommonModules/m.xml",
            xml("CommonModule", "m", 12, &flags(false, false, "DontUse")),
        ),
    ]);
    let body = object_from_db(&db, "CommonModule", "M").unwrap().structured_content.unwrap();
    assert_eq!(body["completeness"]["status"], "partial");

    // Same-root case collisions are never composed as extension layers.
    let (db, _dir) = designer(&[
        (
            "extension",
            "CommonModules/M.xml",
            xml("CommonModule", "M", 11, &flags(true, false, "DontUse")),
        ),
        (
            "extension",
            "CommonModules/m.xml",
            xml("CommonModule", "m", 21, &format!("{}<ServerCall>true</ServerCall>", adopts(11))),
        ),
    ]);
    let (composed, _) = db.resolve_common_module_across_roots("m").unwrap();
    assert!(composed.resolution_incomplete);
    assert!(composed.unresolved_adoption);
    assert_eq!(composed.module.declared_flags().server, None);

    // An extension in a later root can still adopt a distinct UUID from an earlier colliding root.
    let (db, _dir) = designer(&[
        (
            "base",
            "CommonModules/M.xml",
            xml("CommonModule", "M", 11, &flags(true, false, "DontUse")),
        ),
        (
            "base",
            "CommonModules/m.xml",
            xml("CommonModule", "m", 12, &flags(false, false, "DontUse")),
        ),
        (
            "extension",
            "CommonModules/M.xml",
            xml("CommonModule", "M", 21, &format!("{}<ServerCall>true</ServerCall>", adopts(11))),
        ),
    ]);
    let (composed, _) = db.resolve_common_module_across_roots("M").unwrap();
    assert!(composed.resolution_incomplete);
    assert!(!composed.unresolved_adoption);
    assert_eq!(composed.module.declared_flags().server, Some(true));
    assert_eq!(composed.module.declared_flags().server_call, Some(true));

    // Multiple colliding adoptions in the same root each inherit from the prior root's base.
    let (db, _dir) = designer(&[
        (
            "base",
            "CommonModules/M.xml",
            xml("CommonModule", "M", 11, &flags(true, false, "DontUse")),
        ),
        ("extension", "CommonModules/M.xml", xml("CommonModule", "M", 21, &adopts(11))),
        ("extension", "CommonModules/m.xml", xml("CommonModule", "m", 22, &adopts(11))),
    ]);
    let (composed, _) = db.resolve_common_module_across_roots("M").unwrap();
    assert!(composed.resolution_incomplete);
    assert!(!composed.unresolved_adoption);
    assert_eq!(composed.module.declared_flags().server, Some(true));
}
