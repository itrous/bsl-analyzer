//! Incremental index behaviour of the common-module notification handler protection:
//! a metadata-bearing workspace where the registrator and the owner are separate
//! common-module files, so the lexical fold, the registrator query and the owner query
//! all run through Salsa.

use hir::MethodKey;
use ide_db::base_db::{FileIdInput, SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use ide_diagnostics::{DiagnosticCode, DiagnosticsConfig};
use vfs::{FileId, FileSet, VfsPath};

const A_SOURCE: &str = r#"&НаКлиенте
Процедура Зарегистрировать()
    О = Новый ОписаниеОповещения("H", M);
    M.Вызов();
КонецПроцедуры
"#;

const M_SOURCE: &str = r#"&НаКлиенте
Процедура H(КонтекстH) Экспорт
    Сообщить(1);
КонецПроцедуры

&НаКлиенте
Процедура K(КонтекстK) Экспорт
    Сообщить(1);
КонецПроцедуры
"#;

const FILLER: &str = r#"Процедура Прочая() Экспорт
    Сообщить(1);
КонецПроцедуры
"#;

fn module_xml(name: &str, uuid_tail: u32) -> String {
    format!(
        r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10"><CommonModule uuid="00000000-0000-0000-0000-{uuid_tail:012}"><Properties><Name>{name}</Name><Global>false</Global><ClientManagedApplication>true</ClientManagedApplication><ClientOrdinaryApplication>false</ClientOrdinaryApplication><Server>true</Server><ExternalConnection>false</ExternalConnection><ServerCall>false</ServerCall><Privileged>false</Privileged><ReturnValuesReuse>DontUse</ReturnValuesReuse></Properties></CommonModule></MetaDataObject>"#
    )
}

fn stand() -> (RootDatabaseImpl, tempfile::TempDir) {
    let root = stdx::test_temp::tempdir().expect("temp root");
    std::fs::write(
        root.path().join("Configuration.xml"),
        r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10"><Configuration uuid="00000000-0000-0000-0000-000000000000"><Properties><Name>TestConfiguration</Name></Properties></Configuration></MetaDataObject>"#,
    )
    .unwrap();
    for (name, uuid_tail, source) in
        [("A", 1u32, A_SOURCE), ("M", 2u32, M_SOURCE), ("B", 3u32, FILLER)]
    {
        let dir = root.path().join(format!("CommonModules/{name}/Ext"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Module.bsl"), source).unwrap();
        std::fs::write(
            root.path().join(format!("CommonModules/{name}.xml")),
            module_xml(name, uuid_tail),
        )
        .unwrap();
    }

    let mut db = RootDatabaseImpl::new_with_salsa_events();
    db.set_all_config_paths(vec![(None, root.path().to_path_buf())], None);
    let mut files = FileSet::default();
    let sources = [("A", A_SOURCE), ("M", M_SOURCE), ("B", FILLER)];
    for (index, (name, source)) in sources.iter().enumerate() {
        let file_id = FileId(index as u32);
        files.insert(
            file_id,
            VfsPath::new(
                root.path()
                    .join(format!("CommonModules/{name}/Ext/Module.bsl"))
                    .to_string_lossy()
                    .into_owned(),
            ),
        );
        db.set_file_source_root(file_id, SourceRootId(0));
        db.set_file_text(file_id, source);
    }
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(files));
    (db, root)
}

fn unused(db: &RootDatabaseImpl, file_id: FileId, config: &DiagnosticsConfig) -> Vec<String> {
    ide_diagnostics::file_diagnostics(db, file_id, config)
        .into_iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::UnusedParameters)
        .map(|diagnostic| diagnostic.message)
        .collect()
}

fn executions(db: &RootDatabaseImpl, family: &str) -> u64 {
    db.salsa_family_churn(family).expect("the stand counts salsa events").0
}

fn is_protected(db: &RootDatabaseImpl, key: &str) -> bool {
    ide_db::notify_foreign_protected_methods_query(db, FileIdInput::new(db, FileId(1)))
        .contains(MethodKey::first(key))
}

#[test]
fn foreign_protected_query_follows_edits_without_relexing_the_root() {
    let (mut db, _root) = stand();
    let config = DiagnosticsConfig { quick_fixes: false, ..DiagnosticsConfig::all_enabled() };

    let initial = unused(&db, FileId(1), &config);
    assert!(is_protected(&db, "H"));
    assert!(!is_protected(&db, "K"));
    assert!(!initial.iter().any(|m| m.contains("КонтекстH")), "{initial:?}");
    assert!(initial.iter().any(|m| m.contains("КонтекстK")), "{initial:?}");

    assert!(db.salsa_events_reset());
    assert!(is_protected(&db, "H"));
    assert_eq!(executions(&db, "notify_foreign_protected_methods_query"), 0);
    assert_eq!(executions(&db, "notify_foreign_methods_query"), 0);

    // Only the callback name changes; the module token M stays, so the lexical list is
    // unchanged and only the registrator and owner queries rerun.
    let renamed = A_SOURCE.replace("\"H\"", "\"K\"");
    assert_ne!(renamed, A_SOURCE);
    db.set_file_text(FileId(0), &renamed);
    assert!(db.salsa_events_reset());
    assert!(!is_protected(&db, "H"));
    assert!(is_protected(&db, "K"));
    assert_eq!(executions(&db, "file_notify_module_names_query"), 1);
    assert_eq!(executions(&db, "notify_module_name_index_query"), 0);
    assert_eq!(executions(&db, "notify_foreign_methods_query"), 1);
    let renamed_unused = unused(&db, FileId(1), &config);
    assert!(renamed_unused.iter().any(|m| m.contains("КонтекстH")), "{renamed_unused:?}");
    assert!(!renamed_unused.iter().any(|m| m.contains("КонтекстK")), "{renamed_unused:?}");

    // Changing the module token invalidates the lexical fold and drops the pair.
    let other_module =
        A_SOURCE.replace("ОписаниеОповещения(\"H\", M)", "ОписаниеОповещения(\"H\", N)");
    db.set_file_text(FileId(0), &other_module);
    assert!(!is_protected(&db, "H"));
    let other_unused = unused(&db, FileId(1), &config);
    assert!(other_unused.iter().any(|m| m.contains("КонтекстH")), "{other_unused:?}");

    // Removing the registration returns the finding; restoring it removes it again.
    let without = A_SOURCE
        .replace("    О = Новый ОписаниеОповещения(\"H\", M);\n", "    О = Неопределено;\n");
    db.set_file_text(FileId(0), &without);
    assert!(!is_protected(&db, "H"));
    let removed = unused(&db, FileId(1), &config);
    assert!(removed.iter().any(|m| m.contains("КонтекстH")), "{removed:?}");
    db.set_file_text(FileId(0), A_SOURCE);
    assert!(is_protected(&db, "H"));
    let restored = unused(&db, FileId(1), &config);
    assert_eq!(restored, initial);

    // Dropping Export on the target procedure removes protection and brings back the finding;
    // restoring Export protects it again.
    let m_non_export = M_SOURCE.replace("Процедура H(КонтекстH) Экспорт", "Процедура H(КонтекстH)");
    assert_ne!(m_non_export, M_SOURCE);
    db.set_file_text(FileId(1), &m_non_export);
    assert!(!is_protected(&db, "H"));
    let non_export_unused = unused(&db, FileId(1), &config);
    assert!(non_export_unused.iter().any(|m| m.contains("КонтекстH")), "{non_export_unused:?}");
    db.set_file_text(FileId(1), M_SOURCE);
    assert!(is_protected(&db, "H"));

    // Lexical index pre-filter equivalence: mixed-case bare reference + qualified M.Вызов()
    // produces the exact same protected keys as scanning every file directly without filtering.
    let mixed = A_SOURCE.replace("ОписаниеОповещения(\"H\", M)", "ОписаниеОповещения(\"h\", (m))");
    db.set_file_text(FileId(0), &mixed);
    let via_index =
        ide_db::notify_foreign_protected_methods_query(&db, FileIdInput::new(&db, FileId(1)));
    let mut brute = Vec::new();
    for fid in [FileId(0), FileId(1), FileId(2)] {
        let m = ide_db::notify_foreign_methods_query(&db, FileIdInput::new(&db, fid));
        brute.extend_from_slice(m.keys_for_target(FileId(1)));
    }
    brute.sort_by(|l, r| (l.name.as_str(), l.ordinal).cmp(&(r.name.as_str(), r.ordinal)));
    brute.dedup();
    assert_eq!(via_index.len(), brute.len());
    for key in brute {
        assert!(via_index.contains(key), "index missed {key:?}");
    }
    assert!(via_index.contains(MethodKey::first("H")));
}

#[test]
fn prewarming_the_index_matches_the_cold_answer_and_runs_no_semantic_queries() {
    let config = DiagnosticsConfig { quick_fixes: false, ..DiagnosticsConfig::all_enabled() };
    let (cold, _cold_root) = stand();
    let cold_findings = unused(&cold, FileId(1), &config);

    let (primed, _primed_root) = stand();
    assert!(primed.salsa_events_reset());
    primed.prime_notify_module_names(SourceRootId(0));
    assert_eq!(executions(&primed, "notify_module_name_index_query"), 1);
    assert_eq!(executions(&primed, "file_notify_module_names_query"), 3);
    assert_eq!(executions(&primed, "file_text_query"), 0, "texts are not retained");
    assert_eq!(executions(&primed, "notify_foreign_methods_query"), 0);
    assert_eq!(executions(&primed, "notify_foreign_protected_methods_query"), 0);

    assert!(primed.salsa_events_reset());
    let primed_findings = unused(&primed, FileId(1), &config);
    assert_eq!(primed_findings, cold_findings);
    assert_eq!(executions(&primed, "notify_module_name_index_query"), 0);

    // Turning the one reader off leaves the owner query unread.
    let mut disabled = config.clone();
    disabled.disabled.push(DiagnosticCode::UnusedParameters);
    assert!(primed.salsa_events_reset());
    assert!(unused(&primed, FileId(1), &disabled).is_empty());
    assert_eq!(executions(&primed, "notify_foreign_protected_methods_query"), 0);

    // A warm-up stopped after the first file leaves the rest to the cold reader.
    let (cancelled, _cancelled_root) = stand();
    let asked = std::sync::atomic::AtomicUsize::new(0);
    cancelled.prime_notify_module_names_while(SourceRootId(0), || {
        asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2
    });
    assert_eq!(unused(&cancelled, FileId(1), &config), cold_findings);

    // Adding an ordinary (non-common-module) file invalidates the source-root fold,
    // but the spelling table backdates and existing lexical shares are not re-lexed.
    let (changed, changed_root) = stand();
    changed.prime_notify_module_names(SourceRootId(0));
    let mut files = FileSet::default();
    let sources = [("A", A_SOURCE), ("M", M_SOURCE), ("B", FILLER)];
    for (index, (name, _)) in sources.iter().enumerate() {
        files.insert(
            FileId(index as u32),
            VfsPath::new(
                changed_root
                    .path()
                    .join(format!("CommonModules/{name}/Ext/Module.bsl"))
                    .to_string_lossy()
                    .into_owned(),
            ),
        );
    }
    let ordinary_dir = changed_root.path().join("Documents/Заказ/Ext");
    std::fs::create_dir_all(&ordinary_dir).unwrap();
    let ordinary_path = ordinary_dir.join("ObjectModule.bsl");
    std::fs::write(&ordinary_path, FILLER).unwrap();
    files.insert(FileId(3), VfsPath::new(ordinary_path.to_string_lossy().into_owned()));
    let mut db_changed = changed;
    db_changed.set_file_text(FileId(3), FILLER);
    db_changed.set_file_source_root(FileId(3), SourceRootId(0));
    db_changed.set_source_root(SourceRootId(0), SourceRoot::new_local(files));
    assert!(db_changed.salsa_events_reset());
    let _ = hir::notify_module_name_index_query(
        &db_changed,
        db_changed.source_root_input(SourceRootId(0)),
    );
    assert_eq!(
        executions(&db_changed, "file_notify_module_names_query"),
        1,
        "only the new ordinary file is lexed; existing shares stay memoised"
    );
}
