use super::*;
use base_db::{SourceDatabase, SourceRoot, METADATA_SOURCE_ROOT};
use vfs::{file_set::FileSet, FileId, VfsPath};

const CARDS_BY_PATH: [(&str, &str); 4] = [
    ("Subsystem", "Subsystems"),
    ("FunctionalOption", "FunctionalOptions"),
    ("CommonCommand", "CommonCommands"),
    ("CommonPicture", "CommonPictures"),
];

const EDT_ROOT: &str = "Configuration/Configuration.mdo";

fn designer(kind: &str, name: &str, id: u32, properties: &str) -> String {
    format!("<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><{kind} uuid='00000000-0000-0000-0000-{id:012}'><Properties><Name>{name}</Name>{properties}</Properties></{kind}></MetaDataObject>")
}

fn edt(kind: &str, name: &str, id: u32, properties: &str) -> String {
    format!("<mdclass:{kind} xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"00000000-0000-0000-0000-{id:012}\"><name>{name}</name>{properties}</mdclass:{kind}>")
}

/// A base configuration and one extension held in memory: names that differ only by case
/// cannot be laid out on every file system the tests run on.
fn database(files: &[(String, String)]) -> ide::RootDatabaseImpl {
    let mut db = ide::RootDatabaseImpl::new();
    db.set_all_config_paths(
        vec![
            (None, "/name-case/base".into()),
            (Some("Extension".into()), "/name-case/extension".into()),
        ],
        None,
    );
    let mut set = FileSet::new();
    for (index, (path, text)) in files.iter().enumerate() {
        let id = FileId::from_raw(index as u32 + 100);
        set.insert(id, VfsPath::new(std::path::Path::new("/name-case").join(path)));
        db.set_file_source_root(id, METADATA_SOURCE_ROOT);
        db.set_file_text(id, text);
    }
    db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(set));
    db
}

fn card(db: &ide::RootDatabaseImpl, kind: &str, name: &str) -> Value {
    let response = object_from_db(db, kind, name)
        .unwrap_or_else(|error| panic!("{kind}.{name}: {}", error.message));
    json!([response.content[0].as_text().unwrap().text, response.structured_content])
}

fn uuid(card: &Value) -> &str {
    card[1]["object"]["uuid"].as_str().unwrap()
}

#[test]
fn any_letter_case_opens_the_same_card_in_both_layouts() {
    let mut files = vec![
        ("base/Configuration.xml".to_string(), designer("Configuration", "База", 1, "")),
        (format!("extension/{EDT_ROOT}"), edt("Configuration", "Расширение", 2, "")),
    ];
    for (index, (kind, collection)) in CARDS_BY_PATH.into_iter().enumerate() {
        let id = 10 + index as u32 * 10;
        for (offset, name) in ["Учёт", "Goods"].into_iter().enumerate() {
            files.push((
                format!("base/{collection}/{name}.xml"),
                designer(kind, name, id + offset as u32, ""),
            ));
        }
        for (offset, name) in ["Ёлка", "Store"].into_iter().enumerate() {
            files.push((
                format!("extension/{collection}/{name}/{name}.mdo"),
                edt(kind, name, id + 5 + offset as u32, ""),
            ));
        }
    }
    let db = database(&files);
    for (kind, _) in CARDS_BY_PATH {
        for [declared, lower, upper] in [
            ["Учёт", "учёт", "УЧЁТ"],
            ["Goods", "goods", "GOODS"],
            ["Ёлка", "ёлка", "ЁЛКА"],
            ["Store", "store", "STORE"],
        ] {
            let expected = card(&db, kind, declared);
            assert_eq!(expected[1]["object"]["name"], declared, "{kind}");
            assert_eq!(card(&db, kind, lower), expected, "{kind}.{lower}");
            assert_eq!(card(&db, kind, upper), expected, "{kind}.{upper}");
        }
        for other in ["учёты", "учё", "учет", "елка"] {
            assert!(object_from_db(&db, kind, other).is_err(), "{kind}.{other}");
        }
    }
}

#[test]
fn letter_case_is_free_in_every_name_of_a_nested_subsystem() {
    let db = database(&[
        ("base/Configuration.xml".into(), designer("Configuration", "База", 1, "")),
        ("base/Subsystems/Склад.xml".into(), designer("Subsystem", "Склад", 11, "")),
        (
            "base/Subsystems/Склад/Subsystems/Отчёты.xml".into(),
            designer("Subsystem", "Отчёты", 12, ""),
        ),
        ("base/Subsystems/Продажи.xml".into(), designer("Subsystem", "Продажи", 13, "")),
        (
            "base/Subsystems/Продажи/Subsystems/Отчёты.xml".into(),
            designer("Subsystem", "Отчёты", 14, ""),
        ),
        (format!("extension/{EDT_ROOT}"), edt("Configuration", "Расширение", 2, "")),
        ("extension/Subsystems/Кадры/Кадры.mdo".into(), edt("Subsystem", "Кадры", 21, "")),
        (
            "extension/Subsystems/Кадры/Subsystems/Отчёты/Отчёты.mdo".into(),
            edt("Subsystem", "Отчёты", 22, ""),
        ),
    ]);
    for (declared, others, id) in [
        (
            "Склад.Subsystem.Отчёты",
            ["склад.Subsystem.Отчёты", "Склад.Subsystem.отчёты", "СКЛАД.subsystem.ОТЧЁТЫ"],
            12,
        ),
        (
            "Продажи.Subsystem.Отчёты",
            ["продажи.Subsystem.Отчёты", "Продажи.Subsystem.отчёты", "ПРОДАЖИ.subsystem.ОТЧЁТЫ"],
            14,
        ),
        (
            "Кадры.Subsystem.Отчёты",
            ["кадры.Subsystem.Отчёты", "Кадры.Subsystem.отчёты", "КАДРЫ.subsystem.ОТЧЁТЫ"],
            22,
        ),
    ] {
        let expected = card(&db, "Subsystem", declared);
        assert_eq!(uuid(&expected), format!("00000000-0000-0000-0000-{id:012}"));
        for name in others {
            assert_eq!(card(&db, "Subsystem", name), expected, "{name}");
        }
    }
    for name in ["отчёты", "склад.Subsystem.продажи", "отчёты.Subsystem.склад"]
    {
        assert!(object_from_db(&db, "Subsystem", name).is_err(), "{name}");
    }
}

/// A case-sensitive disk can hold both spellings: each opens its own object, and a third
/// spelling opens the same one whatever order the files were enrolled in.
#[test]
fn the_exact_spelling_wins_over_a_case_variant() {
    for (kind, collection) in CARDS_BY_PATH {
        let mut files = vec![
            ("base/Configuration.xml".to_string(), designer("Configuration", "База", 1, "")),
            (format!("base/{collection}/товары.xml"), designer(kind, "товары", 32, "")),
            (format!("base/{collection}/Товары.xml"), designer(kind, "Товары", 31, "")),
        ];
        let forward = database(&files);
        files.reverse();
        let backward = database(&files);
        for db in [&forward, &backward] {
            assert!(uuid(&card(db, kind, "Товары")).ends_with("31"), "{kind}");
            assert!(uuid(&card(db, kind, "товары")).ends_with("32"), "{kind}");
        }
        assert_eq!(card(&forward, kind, "ТОВАРЫ"), card(&backward, kind, "ТОВАРЫ"), "{kind}");
    }
}

/// The lookup keeps an index of the enrolled files; it has to follow the files.
#[test]
fn a_file_enrolled_or_dropped_later_changes_the_answer() {
    for (kind, collection) in CARDS_BY_PATH {
        let mut db = database(&[
            ("base/Configuration.xml".into(), designer("Configuration", "База", 1, "")),
            (format!("base/{collection}/Прежний.xml"), designer(kind, "Прежний", 51, "")),
        ]);
        assert!(object_from_db(&db, kind, "новый").is_err(), "{kind}");
        assert!(uuid(&card(&db, kind, "прежний")).ends_with("51"), "{kind}");

        let mut files = db.source_root_input(METADATA_SOURCE_ROOT).root(&db).file_set().clone();
        let added = FileId::from_raw(500);
        let path = format!("/name-case/base/{collection}/Новый.xml");
        files.insert(added, VfsPath::new(std::path::Path::new(&path)));
        files.remove(FileId::from_raw(101));
        db.set_file_source_root(added, METADATA_SOURCE_ROOT);
        db.set_file_text(added, &designer(kind, "Новый", 52, ""));
        db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(files));

        assert!(uuid(&card(&db, kind, "новый")).ends_with("52"), "{kind}");
        assert!(object_from_db(&db, kind, "прежний").is_err(), "{kind}");
    }
}

#[test]
fn an_adopted_object_merges_with_its_base_under_any_letter_case() {
    let adopted = "<ObjectBelonging>Adopted</ObjectBelonging><ExtendedConfigurationObject>00000000-0000-0000-0000-000000000041</ExtendedConfigurationObject>";
    for (kind, collection) in CARDS_BY_PATH {
        let db = database(&[
            ("base/Configuration.xml".into(), designer("Configuration", "База", 1, "")),
            (format!("base/{collection}/Товары.xml"), designer(kind, "Товары", 41, "")),
            ("extension/Configuration.xml".into(), designer("Configuration", "Расширение", 2, "")),
            (format!("extension/{collection}/Товары.xml"), designer(kind, "Товары", 42, adopted)),
        ]);
        let expected = card(&db, kind, "Товары");
        let origins = if kind == "Subsystem" {
            &expected[1]["object"]["source_roots"]
        } else {
            &expected[1]["source_roots"]
        };
        assert_eq!(origins.as_array().unwrap().len(), 2, "{kind}");
        assert_eq!(card(&db, kind, "товары"), expected, "{kind}");
    }
}

#[test]
fn every_kind_with_its_own_folder_ignores_letter_case() {
    let kinds = [
        ("Catalog", "Catalogs"),
        ("Document", "Documents"),
        ("InformationRegister", "InformationRegisters"),
        ("AccumulationRegister", "AccumulationRegisters"),
        ("AccountingRegister", "AccountingRegisters"),
        ("CalculationRegister", "CalculationRegisters"),
        ("ChartOfCharacteristicTypes", "ChartsOfCharacteristicTypes"),
        ("ChartOfAccounts", "ChartsOfAccounts"),
        ("ChartOfCalculationTypes", "ChartsOfCalculationTypes"),
        ("BusinessProcess", "BusinessProcesses"),
        ("Task", "Tasks"),
        ("Enum", "Enums"),
        ("ExchangePlan", "ExchangePlans"),
        ("Constant", "Constants"),
        ("DataProcessor", "DataProcessors"),
        ("Report", "Reports"),
        ("Queue", "Queues"),
        ("PaletteColor", "PaletteColors"),
        ("EventSubscription", "EventSubscriptions"),
        ("ScheduledJob", "ScheduledJobs"),
        ("HTTPService", "HTTPServices"),
        ("WebService", "WebServices"),
        ("IntegrationService", "IntegrationServices"),
    ];
    let directory = stdx::test_temp::tempdir().unwrap();
    let write = |path: String, body: String| {
        let file = directory.path().join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body).unwrap();
    };
    write("Configuration.xml".into(), designer("Configuration", "База", 1, ""));
    write("Roles/Товары.xml".into(), designer("Role", "Товары", 2, ""));
    for (index, (kind, collection)) in kinds.into_iter().chain(CARDS_BY_PATH).enumerate() {
        write(format!("{collection}/Товары.xml"), designer(kind, "Товары", 100 + index as u32, ""));
    }
    let mut db = ide::RootDatabaseImpl::new();
    db.set_all_config_paths(vec![(None, directory.path().to_path_buf())], None);
    subsystem_contract_tests::pin(&mut db);
    for (kind, _) in kinds.into_iter().chain(CARDS_BY_PATH) {
        let expected = card(&db, kind, "Товары");
        for name in ["товары", "ТОВАРЫ"] {
            assert_eq!(card(&db, kind, name), expected, "{kind}.{name}");
        }
    }
    let role = |name| {
        let response = inspection_cards::role_from_db(&db, None, name).unwrap();
        response.structured_content.unwrap()["object"]["identity"].clone()
    };
    assert_eq!(role("товары"), role("Товары"));
}

#[test]
fn exact_object_name_wins_even_when_extension_or_collection_case_differs() {
    for (kind, collection) in CARDS_BY_PATH {
        let lower_col = collection.to_ascii_lowercase();
        let db = database(&[
            ("base/Configuration.xml".into(), designer("Configuration", "База", 1, "")),
            (format!("base/{collection}/Товары.xml"), designer(kind, "Товары", 31, "")),
            (format!("base/{collection}/товары.XML"), designer(kind, "товары", 32, "")),
            (format!("base/{collection}/Goods.xml"), designer(kind, "Goods", 33, "")),
            (format!("base/{collection}/goods.XML"), designer(kind, "goods", 34, "")),
            (format!("base/{lower_col}/заказ.xml"), designer(kind, "заказ", 35, "")),
            (format!("base/{collection}/Заказ.xml"), designer(kind, "Заказ", 36, "")),
        ]);
        assert!(uuid(&card(&db, kind, "Товары")).ends_with("31"), "{kind}");
        assert!(uuid(&card(&db, kind, "товары")).ends_with("32"), "{kind}");
        assert!(uuid(&card(&db, kind, "Goods")).ends_with("33"), "{kind}");
        assert!(uuid(&card(&db, kind, "goods")).ends_with("34"), "{kind}");
        assert!(uuid(&card(&db, kind, "заказ")).ends_with("35"), "{kind}");
        assert!(uuid(&card(&db, kind, "Заказ")).ends_with("36"), "{kind}");
    }

    let nested = database(&[
        ("base/Configuration.xml".into(), designer("Configuration", "База", 1, "")),
        (
            "base/Subsystems/Склад/Subsystems/Товары.xml".into(),
            designer("Subsystem", "Товары", 41, ""),
        ),
        (
            "base/Subsystems/Склад/subsystems/товары.XML".into(),
            designer("Subsystem", "товары", 42, ""),
        ),
    ]);
    assert!(uuid(&card(&nested, "Subsystem", "Склад.Subsystem.товары")).ends_with("42"));
    assert!(uuid(&card(&nested, "Subsystem", "склад.Subsystem.товары")).ends_with("42"));
    assert!(uuid(&card(&nested, "Subsystem", "Склад.Subsystem.Товары")).ends_with("41"));
    assert!(uuid(&card(&nested, "Subsystem", "склад.Subsystem.Товары")).ends_with("41"));

    let split_root_col = database(&[
        ("base/Configuration.xml".into(), designer("Configuration", "База", 1, "")),
        (
            "base/Subsystems/Склад/Subsystems/Товары.xml".into(),
            designer("Subsystem", "Товары", 43, ""),
        ),
        (
            "base/subsystems/Склад/Subsystems/товары.XML".into(),
            designer("Subsystem", "товары", 44, ""),
        ),
    ]);
    assert!(uuid(&card(&split_root_col, "Subsystem", "Склад.Subsystem.товары")).ends_with("44"));
    assert!(uuid(&card(&split_root_col, "Subsystem", "склад.Subsystem.товары")).ends_with("44"));
    assert!(uuid(&card(&split_root_col, "Subsystem", "Склад.Subsystem.Товары")).ends_with("43"));
    assert!(uuid(&card(&split_root_col, "Subsystem", "склад.Subsystem.Товары")).ends_with("43"));
}

#[test]
fn detached_metadata_files_are_not_resolved() {
    for (kind, collection) in CARDS_BY_PATH {
        let mut db = database(&[
            ("base/Configuration.xml".into(), designer("Configuration", "База", 1, "")),
            (format!("base/{collection}/Товары.xml"), designer(kind, "Товары", 61, "")),
        ]);
        let root = db.source_root_input(METADATA_SOURCE_ROOT).root(&db).clone();
        db.set_source_root(METADATA_SOURCE_ROOT, root.with_detached([FileId::from_raw(101)]));
        assert!(object_from_db(&db, kind, "Товары").is_err(), "{kind} exact");
        assert!(object_from_db(&db, kind, "товары").is_err(), "{kind} lower");
    }
}

#[test]
fn edt_requires_mdo_stem_to_match_parent_directory_exactly() {
    for (kind, collection) in CARDS_BY_PATH {
        let db = database(&[
            (format!("extension/{EDT_ROOT}"), edt("Configuration", "Расширение", 2, "")),
            (format!("extension/{collection}/Отчёты/отчёты.mdo"), edt(kind, "Отчёты", 71, "")),
            (format!("extension/{collection}/Товары/Товары.MDO"), edt(kind, "Товары", 72, "")),
        ]);
        assert!(object_from_db(&db, kind, "Отчёты").is_err(), "{kind} mismatch exact");
        assert!(object_from_db(&db, kind, "отчёты").is_err(), "{kind} mismatch lower");
        assert!(uuid(&card(&db, kind, "товары")).ends_with("72"), "{kind} upper .MDO");
    }

    let nested = database(&[
        (format!("extension/{EDT_ROOT}"), edt("Configuration", "Расширение", 2, "")),
        ("extension/Subsystems/Кадры/Кадры.mdo".into(), edt("Subsystem", "Кадры", 81, "")),
        (
            "extension/Subsystems/Кадры/Subsystems/Отчёты/отчёты.mdo".into(),
            edt("Subsystem", "Отчёты", 82, ""),
        ),
    ]);
    assert!(object_from_db(&nested, "Subsystem", "Кадры.Subsystem.Отчёты").is_err());
    assert!(object_from_db(&nested, "Subsystem", "кадры.Subsystem.отчёты").is_err());
}

#[test]
fn symlink_alias_does_not_rewrite_subsystem_address() {
    let mut db = database(&[
        (format!("extension/{EDT_ROOT}"), edt("Configuration", "Config", 1, "")),
        ("extension/Subsystems/A/A.mdo".into(), edt("Subsystem", "A", 2, "")),
        ("extension/Subsystems/Z/Z.mdo".into(), edt("Subsystem", "Z", 3, "")),
        ("extension/Subsystems/Z/Subsystems/X/X.mdo".into(), edt("Subsystem", "X", 4, "")),
    ]);
    db.set_metadata_symlink_aliases(std::sync::Arc::new(vec![(
        "/name-case/extension/Subsystems/A/Subsystems".into(),
        "/name-case/extension/Subsystems/Z/Subsystems".into(),
    )]));
    assert!(object_from_db(&db, "Subsystem", "A.Subsystem.X").is_err());
    assert_eq!(card(&db, "Subsystem", "Z.Subsystem.X")[1]["object"]["name"], "Z.Subsystem.X");
}
