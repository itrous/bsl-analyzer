//! Ordinary-form bare-call and bare-read verdicts when the ordinary form, its
//! extensions and its owner object types carry complete member-surface attestations.

use std::path::PathBuf;

use bsl_platform::{
    install_platform_help, AttestedSurfaces, MemberSurfaceAttestation, PlatformHelp,
    PlatformHelpRequest, PlatformType,
};
use hir::{
    BareNameOrigin, BareNameResolution, DefDatabase, DefWithBodyId, ExprId, HirDatabase,
    IdConversion, InferenceDiagnostic, ModuleId, Stmt,
};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use smol_str::SmolStr;
use vfs::{FileId, FileSet, VfsPath};

fn designer_fixture_path() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer"))
}

const GLOBAL_SURFACE: &[&str] = &[
    "CommonModules/ГлобальныйСерверныйМодуль/Ext/Module.bsl",
    "Ext/ManagedApplicationModule.bsl",
    "Ext/ExternalConnectionModule.bsl",
    "Ext/SessionModule.bsl",
];

fn setup_at_with(
    relative: &str,
    text: &str,
    siblings: &[(&str, &str)],
) -> (RootDatabaseImpl, FileId) {
    let path = designer_fixture_path().join(relative);
    let file_id = FileId::from_raw(1);
    let mut db = RootDatabaseImpl::new();
    let mut file_set = FileSet::default();
    file_set.insert(file_id, VfsPath::new(path.to_string_lossy().to_string()));

    let mut extra = Vec::new();
    for (index, global) in GLOBAL_SURFACE.iter().enumerate() {
        if *global == relative {
            continue;
        }
        let global_path = designer_fixture_path().join(global);
        let Ok(text) = std::fs::read_to_string(&global_path) else { continue };
        let global_id = FileId::from_raw(100 + index as u32);
        file_set.insert(global_id, VfsPath::new(global_path.to_string_lossy().to_string()));
        extra.push((global_id, text));
    }

    for (index, (sibling, sibling_text)) in siblings.iter().enumerate() {
        let sibling_path = designer_fixture_path().join(sibling);
        let sibling_id = FileId::from_raw(200 + index as u32);
        file_set.insert(sibling_id, VfsPath::new(sibling_path.to_string_lossy().to_string()));
        extra.push((sibling_id, (*sibling_text).to_string()));
    }

    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(file_id, SourceRootId(0));
    db.set_file_text(file_id, text);
    for (global_id, global_text) in extra {
        db.set_file_source_root(global_id, SourceRootId(0));
        db.set_file_text(global_id, &global_text);
    }
    db.set_all_config_paths(vec![(None, designer_fixture_path())], None);
    (db, file_id)
}

fn absent_bare_calls(db: &RootDatabaseImpl, file_id: FileId) -> Vec<String> {
    db.infer(file_id)
        .diagnostics
        .iter()
        .filter_map(|(_, diag)| match diag {
            InferenceDiagnostic::UnresolvedBareCall { name, .. } => Some(name.as_str().to_string()),
            _ => None,
        })
        .collect()
}

fn absent_names(db: &RootDatabaseImpl, file_id: FileId) -> Vec<String> {
    db.infer(file_id)
        .diagnostics
        .iter()
        .filter_map(|(_, diag)| match diag {
            InferenceDiagnostic::UnresolvedName { name, .. } => Some(name.as_str().to_string()),
            _ => None,
        })
        .collect()
}

fn unresolved_method_calls(db: &RootDatabaseImpl, file_id: FileId) -> Vec<String> {
    db.infer(file_id)
        .diagnostics
        .iter()
        .filter_map(|(_, diag)| match diag {
            InferenceDiagnostic::UnresolvedMethodCall { receiver_name, method_name, .. } => {
                Some(format!("{}.{}", receiver_name.as_str(), method_name.as_str()))
            }
            _ => None,
        })
        .collect()
}

fn install_attested_ordinary_form_help() {
    let mut help = PlatformHelp::bundled(PlatformHelpRequest::Bundled, None);
    let version = help
        .origin
        .as_ref()
        .and_then(|origin| origin.platform_version.clone())
        .expect("bundled platform help carries a version");

    // Prefix-keyed metadata object types carry `<Object name>` placeholders in the
    // bundled extract; register bare prefix types here so the test can attest them
    // through the same member-surface gate production uses.
    for (ru, en) in [
        ("ОбработкаОбъект", "DataProcessorObject"),
        ("СправочникОбъект", "CatalogObject"),
        ("СправочникСписок", "CatalogList"),
        ("ЖурналДокументовСписок", "DocumentJournalList"),
        ("РегистрСведенийНаборЗаписей", "InformationRegisterRecordSet"),
        ("РегистрСведенийМенеджерЗаписи", "InformationRegisterRecordManager"),
    ] {
        for ty in &mut help.snapshot.types {
            if ty.xdto_name.as_deref().is_some_and(|xdto| xdto.eq_ignore_ascii_case(en)) {
                ty.xdto_name = None;
            }
        }
        if !help.snapshot.types.iter().any(|ty| ty.english_name == en) {
            help.snapshot.types.push(PlatformType {
                name: SmolStr::new(ru),
                english_name: SmolStr::new(en),
                min_version: None,
                removed_in: None,
                context: None,
                iter_element_types: Vec::new(),
                xdto_name: None,
            });
        }
    }

    let attested_names: Vec<String> = help
        .snapshot
        .types
        .iter()
        .filter(|ty| {
            ty.name == "Форма"
                || (ty.name.starts_with("Расширение формы ")
                    && !ty.name.contains("клиентского приложения")
                    && !ty.name.contains("тестируем"))
                || matches!(
                    ty.english_name.as_str(),
                    "DataProcessorObject"
                        | "CatalogObject"
                        | "CatalogList"
                        | "DocumentJournalList"
                        | "InformationRegisterRecordSet"
                        | "InformationRegisterRecordManager"
                )
        })
        .map(|ty| ty.english_name.to_string())
        .collect();

    for type_name in attested_names {
        help.snapshot.member_surface_attestations.push(MemberSurfaceAttestation {
            type_name,
            verified_against_version: version.clone(),
            surfaces: AttestedSurfaces::BOTH,
            // These entries name their types exactly, so there is no bare kind name to
            // index beside them.
            bare_aliases: Vec::new(),
        });
    }

    install_platform_help(help).expect("fresh process owns the platform snapshot");
    let data = bsl_platform::PlatformData::instance();
    assert!(
        data.platform_type_member_surface_verified(
            "CatalogObject",
            bsl_platform::MemberSurface::Methods
        ),
        "CatalogObject must be attested in test snapshot"
    );
}

const COMMON_MODULE: &str = "CommonModules/ПервыйОбщийМодуль/Ext/Module.bsl";
const CATALOG_OBJECT_MODULE: &str = "Catalogs/Справочник1/Ext/ObjectModule.bsl";
const DATA_PROCESSOR_OBJECT_MODULE: &str = "DataProcessors/ТестоваяОбработка/Ext/ObjectModule.bsl";
const DATA_PROCESSOR_MANAGER_MODULE: &str =
    "DataProcessors/ТестоваяОбработка/Ext/ManagerModule.bsl";
const ORDINARY_FORM_MODULE: &str = "Catalogs/Справочник1/Forms/ФормаОбычная/Ext/Form/Module.bsl";
const TYPED_ORDINARY_FORM_MODULE: &str =
    "Catalogs/Справочник1/Forms/ФормаОбычнаяСТипом/Ext/Form/Module.bsl";
const UNTYPED_ORDINARY_FORM_MODULE: &str =
    "Catalogs/Справочник1/Forms/ФормаОбычнаяБезТипа/Ext/Form/Module.bsl";
const COLLISION_FORM_MODULE: &str =
    "Catalogs/Справочник1/Forms/ФормаОбычнаяКоллизия/Ext/Form/Module.bsl";
const TYPED_READ_FORM_MODULE: &str =
    "Catalogs/Справочник1/Forms/ФормаОбычнаяЧтениеСТипом/Ext/Form/Module.bsl";
const UNTYPED_READ_FORM_MODULE: &str =
    "Catalogs/Справочник1/Forms/ФормаОбычнаяЧтениеБезТипа/Ext/Form/Module.bsl";

const DATA_PROCESSOR_OBJECT_BODY: &str = "\
Перем ЭкспортнаяПеременнаяОбъекта Экспорт;

Процедура ЭкспортнаяПроцедураОбъекта() Экспорт
КонецПроцедуры

Процедура НеэкспортнаяПроцедураОбъекта()
КонецПроцедуры
";

const DATA_PROCESSOR_MANAGER_EXPORT: &str = "\
Процедура ЭкспортМенеджера() Экспорт
КонецПроцедуры
";

#[test]
fn attested_ordinary_form_surfaces_judge_calls_and_reads_against_main_attribute_owner() {
    install_attested_ordinary_form_help();

    // 1. Bare calls: form, extension, owner platform type and owner exports stay silent;
    //    unknown names and non-export object-module procedures are absent.
    let calls = "\
Процедура Тест()
    СовсемНеизвестныйВызов();
    Закрыть();
    Обновить();
    ЗаписатьВФорме();
    ПолучитьМакет();
    ЭкспортнаяПроцедураОбъекта();
    НеэкспортнаяПроцедураОбъекта();
КонецПроцедуры
";
    let (db, file_id) = setup_at_with(
        TYPED_ORDINARY_FORM_MODULE,
        calls,
        &[(DATA_PROCESSOR_OBJECT_MODULE, DATA_PROCESSOR_OBJECT_BODY)],
    );
    assert_eq!(
        absent_bare_calls(&db, file_id),
        vec!["СовсемНеизвестныйВызов".to_string(), "НеэкспортнаяПроцедураОбъекта".to_string()]
    );

    // 2. The path owner's object module is NOT consulted when the main attribute names another object.
    let path_owner_call = "\
Процедура Тест()
    ЭкспортПутевогоВладельца();
КонецПроцедуры
";
    let (db, file_id) = setup_at_with(
        TYPED_ORDINARY_FORM_MODULE,
        path_owner_call,
        &[(
            CATALOG_OBJECT_MODULE,
            "Процедура ЭкспортПутевогоВладельца() Экспорт\nКонецПроцедуры\n",
        )],
    );
    assert_eq!(absent_bare_calls(&db, file_id), vec!["ЭкспортПутевогоВладельца".to_string()]);

    // 3. A bare call of a manager export stays reported by the call channel.
    let manager_call = "Процедура Тест()\n    ЭкспортМенеджера();\nКонецПроцедуры\n";
    let siblings = [
        (DATA_PROCESSOR_OBJECT_MODULE, DATA_PROCESSOR_OBJECT_BODY),
        (DATA_PROCESSOR_MANAGER_MODULE, DATA_PROCESSOR_MANAGER_EXPORT),
    ];
    let (db, file_id) = setup_at_with(TYPED_READ_FORM_MODULE, manager_call, &siblings);
    assert_eq!(absent_bare_calls(&db, file_id), vec!["ЭкспортМенеджера".to_string()]);

    // 4. Bare reads resolve fields, exported variables of ObjectModule and form platform
    //    properties; procedures read as bare values and unknown names are reported.
    let reads = "\
Процедура Тест()
    А = СовсемНеизвестноеИмя;
    Б = РеквизитФормы;
    В = АдресСайта;
    Г = НастройкиЭксель;
    Д = ЭкспортнаяПеременнаяОбъекта;
    Е = ЭкспортнаяПроцедураОбъекта;
    Ё = ЭкспортМенеджера;
    Ж = Модифицированность;
    З = ЭтаФорма;
    И = ПараметрОснование;
    К = ЕщёОдноНеизвестноеИмя;
КонецПроцедуры
";
    let (db, file_id) = setup_at_with(TYPED_READ_FORM_MODULE, reads, &siblings);
    assert_eq!(
        absent_names(&db, file_id),
        [
            "СовсемНеизвестноеИмя",
            "ЭкспортнаяПроцедураОбъекта",
            "ЭкспортМенеджера",
            "ЕщёОдноНеизвестноеИмя",
        ]
        .map(String::from)
        .to_vec()
    );

    // 5. Standard attributes of a catalog main attribute resolve; unknown neighbours are reported.
    let std_reads = "\
Процедура Тест()
    А = Ссылка;
    Б = Код;
    В = Наименование;
    Г = ПометкаУдаления;
    Д = СовсемНеизвестноеИмя;
КонецПроцедуры
";
    let (db, file_id) = setup_at_with(
        "Catalogs/Справочник1/Forms/ФормаОбычнаяЧтениеСправочника/Ext/Form/Module.bsl",
        std_reads,
        &[],
    );
    assert_eq!(absent_names(&db, file_id), vec!["СовсемНеизвестноеИмя".to_string()]);

    // 6. Without a sidecar, the surface stays Unreadable and reports neither calls nor reads
    //    even when platform types are attested. With a schema-14 sidecar that has no main
    //    attribute, bare calls stay silent, own attributes and form-type properties resolve,
    //    and owner-dependent or unknown reads are reported.
    let (db, file_id) = setup_at_with(ORDINARY_FORM_MODULE, calls, &siblings);
    assert!(absent_bare_calls(&db, file_id).is_empty(), "{ORDINARY_FORM_MODULE}");
    let (db, file_id) = setup_at_with(ORDINARY_FORM_MODULE, reads, &siblings);
    assert!(absent_names(&db, file_id).is_empty(), "{ORDINARY_FORM_MODULE}");

    for form_module in [UNTYPED_ORDINARY_FORM_MODULE, UNTYPED_READ_FORM_MODULE] {
        let (db, file_id) = setup_at_with(form_module, calls, &siblings);
        assert!(absent_bare_calls(&db, file_id).is_empty(), "{form_module}");
    }
    let (db, file_id) = setup_at_with(UNTYPED_READ_FORM_MODULE, reads, &siblings);
    assert_eq!(
        absent_names(&db, file_id),
        [
            "СовсемНеизвестноеИмя",
            "АдресСайта",
            "НастройкиЭксель",
            "ЭкспортнаяПеременнаяОбъекта",
            "ЭкспортнаяПроцедураОбъекта",
            "ЭкспортМенеджера",
            "ЕщёОдноНеизвестноеИмя",
        ]
        .map(String::from)
        .to_vec()
    );

    // 7. An unread ObjectModule makes bare misses Indeterminate (silent even when platform
    //    types are attested) without swallowing qualified calls to common modules.
    let unread_code = "\
Процедура Тест()
    А = НеизвестноеИмя;
    НеизвестныйВызов();
    ПервыйОбщийМодуль.НетТакогоМетода();
КонецПроцедуры
";
    let (mut db, file_id) = setup_at_with(
        TYPED_READ_FORM_MODULE,
        unread_code,
        &[
            (DATA_PROCESSOR_OBJECT_MODULE, DATA_PROCESSOR_OBJECT_BODY),
            (COMMON_MODULE, "Процедура СуществующийМетод() Экспорт\nКонецПроцедуры\n"),
        ],
    );
    db.set_file_unreadable(FileId::from_raw(200));
    assert!(absent_names(&db, file_id).is_empty());
    assert!(absent_bare_calls(&db, file_id).is_empty());
    assert_eq!(
        unresolved_method_calls(&db, file_id),
        vec!["ПервыйОбщийМодуль.НетТакогоМетода".to_string()]
    );

    // 8. Assigning to an attribute of the main attribute's object resolves to FormMember
    //    (not FlowLocal) even when the surface is attested complete.
    let assign_code =
        "Процедура Тест()\n    АдресСайта = \"https://example.com\";\nКонецПроцедуры\n";
    let (db, file_id) = setup_at_with(TYPED_READ_FORM_MODULE, assign_code, &siblings);
    let bodies = db.module_bodies(ModuleId::new(file_id));
    let (method_id, body) = bodies.iter_bodies().next().expect("assign method body");
    let target = body
        .stmts_iter()
        .find_map(|(_, stmt)| {
            let Stmt::Assign { target, .. } = stmt else { return None };
            Some(ExprId::from_idx(*target))
        })
        .expect("assignment target");
    let inference = hir::infer_owner(&db, file_id, DefWithBodyId::Method(method_id));
    assert!(
        matches!(
            inference.assignment_target_resolution(target),
            Some(BareNameResolution::Resolved { origin: BareNameOrigin::FormMember, .. })
        ),
        "assigning an object attribute on an attested ordinary form must stay FormMember: {:?}",
        inference.assignment_target_resolution(target)
    );

    // 9. Assigning to a tabular section named like a global metadata collection must not
    //    emit GlobalPropertyNotWritable.
    let collision_assign = "Процедура Тест()\n    Документы = Неопределено;\nКонецПроцедуры\n";
    let (db, file_id) = setup_at_with(COLLISION_FORM_MODULE, collision_assign, &[]);
    assert!(
        db.infer(file_id)
            .diagnostics
            .iter()
            .all(|(_, d)| !matches!(d, InferenceDiagnostic::GlobalPropertyNotWritable { .. })),
        "tabular section shadowing Документы must not trigger GlobalPropertyNotWritable: {:?}",
        db.infer(file_id).diagnostics
    );

    // 10. `unshadowed_platform_global_calls` respects OrdinaryForm shadowing and unread ObjectModule.
    let global_call_code = "Процедура Тест()\n    НачатьТранзакцию();\nКонецПроцедуры\n";
    // (a) Readable ObjectModule without shadow proves the global call.
    let (db, file_id) = setup_at_with(
        TYPED_READ_FORM_MODULE,
        global_call_code,
        &[(DATA_PROCESSOR_OBJECT_MODULE, DATA_PROCESSOR_OBJECT_BODY)],
    );
    let bodies = db.module_bodies(ModuleId::new(file_id));
    let (method_id, _) = bodies.iter_bodies().next().expect("global call method");
    assert!(
        !hir::unshadowed_platform_global_calls(
            &db,
            file_id,
            DefWithBodyId::Method(method_id),
            None,
            None,
        )
        .is_empty(),
        "readable ObjectModule without a colliding export proves НачатьТранзакцию()"
    );
    // (b) ObjectModule exporting НачатьТранзакцию shadows the global call.
    let (db, file_id) = setup_at_with(
        TYPED_READ_FORM_MODULE,
        global_call_code,
        &[(DATA_PROCESSOR_OBJECT_MODULE, "Процедура НачатьТранзакцию() Экспорт\nКонецПроцедуры\n")],
    );
    let bodies = db.module_bodies(ModuleId::new(file_id));
    let (method_id, _) = bodies.iter_bodies().next().expect("shadowed call method");
    assert!(
        hir::unshadowed_platform_global_calls(
            &db,
            file_id,
            DefWithBodyId::Method(method_id),
            None,
            None,
        )
        .is_empty(),
        "ObjectModule export shadowing НачатьТранзакцию must block global call proof"
    );
    // (c) Unread ObjectModule blocks proving any bare platform global call.
    let (mut db, file_id) = setup_at_with(
        TYPED_READ_FORM_MODULE,
        global_call_code,
        &[(DATA_PROCESSOR_OBJECT_MODULE, DATA_PROCESSOR_OBJECT_BODY)],
    );
    db.set_file_unreadable(FileId::from_raw(200));
    let bodies = db.module_bodies(ModuleId::new(file_id));
    let (method_id, _) = bodies.iter_bodies().next().expect("unread call method");
    assert!(
        hir::unshadowed_platform_global_calls(
            &db,
            file_id,
            DefWithBodyId::Method(method_id),
            None,
            None,
        )
        .is_empty(),
        "unread ObjectModule must block global call proof"
    );

    // 11. Attested list forms (both Russian and English list type spellings) resolve list
    //     and form properties, report absent names and the listed object's attributes,
    //     and keep bare calls silent.
    let list_reads = "\
Процедура Тест()
    А = СовсемНеизвестноеИмя;
    Б = РеквизитФормы;
    В = Отбор;
    Г = Порядок;
    Д = Колонки;
    Е = Модифицированность;
    Ж = ЭтаФорма;
    З = ВладелецФормы;
    И = ПараметрОтборПоРегистратору;
    К = Наименование;
    Л = ТекущаяСтрока;
    СовсемНеизвестныйВызов();
КонецПроцедуры
";
    for form in ["ФормаСпискаСТипом", "ФормаСпискаАнглийская"]
    {
        let path = format!("Catalogs/Справочник1/Forms/{form}/Ext/Form/Module.bsl");
        let (db, file_id) = setup_at_with(&path, list_reads, &[]);
        assert_eq!(
            absent_names(&db, file_id),
            ["СовсемНеизвестноеИмя", "Наименование", "ТекущаяСтрока"].map(String::from).to_vec(),
            "{form}"
        );
        assert!(
            absent_bare_calls(&db, file_id).is_empty(),
            "{form}: bare calls on a list form must stay silent even when attested"
        );
    }

    // 12. Attested register forms resolve dimensions/fields and `Отбор` (for record sets
    //     only), report missing names, and keep bare calls silent.
    let register_reads = "\
Процедура Тест()
    А = СовсемНеизвестноеИмя;
    Б = РеквизитФормы;
    В = Справочник1;
    Г = Период;
    Д = Отбор;
    Е = Модифицированность;
    СовсемНеизвестныйВызов();
КонецПроцедуры
";
    let (db, file_id) = setup_at_with(
        "Catalogs/Справочник1/Forms/ФормаЗаписиРегистра/Ext/Form/Module.bsl",
        register_reads,
        &[],
    );
    assert_eq!(
        absent_names(&db, file_id),
        ["СовсемНеизвестноеИмя", "Период", "Отбор"].map(String::from).to_vec()
    );
    assert!(absent_bare_calls(&db, file_id).is_empty());

    for form in ["ФормаНабораРегистра", "ФормаНабораАнглийская"]
    {
        let path = format!("Catalogs/Справочник1/Forms/{form}/Ext/Form/Module.bsl");
        let (db, file_id) = setup_at_with(&path, register_reads, &[]);
        assert_eq!(
            absent_names(&db, file_id),
            ["СовсемНеизвестноеИмя", "Период"].map(String::from).to_vec(),
            "{form}"
        );
        assert!(absent_bare_calls(&db, file_id).is_empty(), "{form}");
    }

    // 13. Sidecar-only forms (no main attribute or a plain scalar main attribute) resolve
    //     their own attributes and form-type properties, report list/owner/unknown names,
    //     and keep bare calls silent.
    let own_surface_list_absent: Vec<String> =
        ["СовсемНеизвестноеИмя", "Отбор", "Порядок", "Колонки", "Наименование", "ТекущаяСтрока"]
            .map(String::from)
            .to_vec();
    for form in ["ФормаСпискаБезТипа", "ФормаСпискаСтрока"] {
        let path = format!("Catalogs/Справочник1/Forms/{form}/Ext/Form/Module.bsl");
        let (db, file_id) = setup_at_with(&path, list_reads, &[]);
        assert_eq!(absent_names(&db, file_id), own_surface_list_absent, "{form}");
        assert!(absent_bare_calls(&db, file_id).is_empty(), "{form}");
    }
    let (db, file_id) = setup_at_with(ORDINARY_FORM_MODULE, list_reads, &[]);
    assert!(absent_names(&db, file_id).is_empty(), "no-sidecar form must stay Unreadable");
    assert!(absent_bare_calls(&db, file_id).is_empty());

    // 14. Assigning to a register dimension on an attested record-manager form resolves
    //     to FormMember, and `unshadowed_platform_global_calls` stays blocked on list/register
    //     forms whose call surface is unread.
    let reg_assign = "Процедура Тест()\n    Справочник1 = Неопределено;\n    НачатьТранзакцию();\nКонецПроцедуры\n";
    let (db, file_id) = setup_at_with(
        "Catalogs/Справочник1/Forms/ФормаЗаписиРегистра/Ext/Form/Module.bsl",
        reg_assign,
        &[],
    );
    let bodies = db.module_bodies(ModuleId::new(file_id));
    let (method_id, body) = bodies.iter_bodies().next().expect("register assign method");
    let target = body
        .stmts_iter()
        .find_map(|(_, stmt)| {
            let Stmt::Assign { target, .. } = stmt else { return None };
            Some(ExprId::from_idx(*target))
        })
        .expect("register assignment target");
    let inference = hir::infer_owner(&db, file_id, DefWithBodyId::Method(method_id));
    assert!(
        matches!(
            inference.assignment_target_resolution(target),
            Some(BareNameResolution::Resolved { origin: BareNameOrigin::FormMember, .. })
        ),
        "assigning a register dimension on an attested ordinary form must stay FormMember: {:?}",
        inference.assignment_target_resolution(target)
    );
    assert!(
        hir::unshadowed_platform_global_calls(
            &db,
            file_id,
            DefWithBodyId::Method(method_id),
            None,
            None,
        )
        .is_empty(),
        "list/register ordinary forms must block global call proof"
    );

    // 15. A register record-set form respects RecordSetModule completeness:
    //     - readable RecordSetModule without exported variables keeps absent verdicts;
    //     - readable RecordSetModule with an exported variable stays silent (Indeterminate);
    //     - unread RecordSetModule stays silent (Indeterminate).
    let record_set_module = "InformationRegisters/РегистрСведений1/Ext/RecordSetModule.bsl";
    let record_set_form = "Catalogs/Справочник1/Forms/ФормаНабораРегистра/Ext/Form/Module.bsl";
    let (db, file_id) = setup_at_with(
        record_set_form,
        register_reads,
        &[(record_set_module, "Процедура ПередЗаписью(Отказ, Замещение)\nКонецПроцедуры\n")],
    );
    assert_eq!(
        absent_names(&db, file_id),
        ["СовсемНеизвестноеИмя", "Период"].map(String::from).to_vec(),
        "readable RecordSetModule without exported vars keeps attested absent verdicts"
    );

    let (db, file_id) = setup_at_with(
        record_set_form,
        register_reads,
        &[(record_set_module, "Перем ЭкспортнаяПеременнаяНабора Экспорт;\n")],
    );
    assert!(
        absent_names(&db, file_id).is_empty(),
        "RecordSetModule with exported vars must withhold absent verdicts: {:?}",
        absent_names(&db, file_id)
    );

    let (mut db, file_id) = setup_at_with(
        record_set_form,
        register_reads,
        &[(record_set_module, "Процедура ПередЗаписью(Отказ, Замещение)\nКонецПроцедуры\n")],
    );
    db.set_file_unreadable(FileId::from_raw(200));
    assert!(
        absent_names(&db, file_id).is_empty(),
        "unread RecordSetModule must withhold absent verdicts: {:?}",
        absent_names(&db, file_id)
    );

    // 16. Qualified calls on an ordinary record-set form's main attribute use the
    //     RecordSet surface (e.g. `НаборЗаписей.Прочитать()` resolves without error).
    let (db, file_id) = setup_at_with(
        record_set_form,
        "Процедура Тест()\n    НаборЗаписей.Прочитать();\n    Ф = НаборЗаписей.Отбор;\nКонецПроцедуры\n",
        &[],
    );
    assert!(
        unresolved_method_calls(&db, file_id).is_empty(),
        "record-set main attribute must resolve Прочитать(): {:?}",
        unresolved_method_calls(&db, file_id)
    );
    assert!(
        absent_names(&db, file_id).is_empty(),
        "record-set main attribute reads must resolve: {:?}",
        absent_names(&db, file_id)
    );

    // 17. Sidecar-only own surface:
    //     - own attributes named like global collections win as call receivers and unknown
    //       names are reported when the sidecar confirms no main attribute (schema 14+);
    //     - a pre-schema-14 sidecar (`ФормаОбычнаяСОписанием`, schema 2) still resolves own
    //       attributes and form-type properties, while withholding `UnresolvedName` because
    //       it cannot prove the absence of a main attribute;
    //     - assigning to an ordinary form platform property resolves to FormMember, and
    //       `unshadowed_platform_global_calls` stays blocked on the unread call surface.
    let own_only_collision =
        "Catalogs/Справочник1/Forms/ФормаОбычнаяБезГлавногоКоллизия/Ext/Form/Module.bsl";
    let collision_code = "\
Процедура Тест()
    А = Справочники.НайтиСтроки(Новый Структура(\"Значение\", 1));
    Б = Отчеты.Количество();
    В = Справочники;
    Г = РеквизитФормы;
    Д = СовсемНеизвестноеИмя;
    СовсемНеизвестныйВызов();
КонецПроцедуры
";
    let (db, file_id) = setup_at_with(own_only_collision, collision_code, &[]);
    assert!(unresolved_method_calls(&db, file_id).is_empty());
    assert_eq!(absent_names(&db, file_id), vec!["СовсемНеизвестноеИмя".to_string()]);
    assert!(absent_bare_calls(&db, file_id).is_empty());

    let schema2_form = "Catalogs/Справочник1/Forms/ФормаОбычнаяСОписанием/Ext/Form/Module.bsl";
    let schema2_code = "\
Процедура Тест()
    А = Реквизит1;
    Б = Модифицированность;
    В = СовсемНеизвестноеИмя;
КонецПроцедуры
";
    let (db, file_id) = setup_at_with(schema2_form, schema2_code, &[]);
    assert!(
        absent_names(&db, file_id).is_empty(),
        "schema < 14 sidecar must withhold UnresolvedName: {:?}",
        absent_names(&db, file_id)
    );
    let bodies = db.module_bodies(ModuleId::new(file_id));
    let (method_id, body) = bodies.iter_bodies().next().expect("schema2 method");
    let inference = hir::infer_owner(&db, file_id, DefWithBodyId::Method(method_id));
    let mut resolved_schema2 = Vec::new();
    for (_, stmt) in body.stmts_iter() {
        let Stmt::Assign { value, .. } = stmt else { continue };
        let value_id = ExprId::from_idx(*value);
        if let hir::Expr::Path(name) = body.expr_idx(*value) {
            if inference.bare_name_read_origin(value_id) == Some(BareNameOrigin::FormMember) {
                resolved_schema2.push(name.as_str().to_string());
            }
        }
    }
    assert_eq!(
        resolved_schema2,
        vec!["Реквизит1".to_string(), "Модифицированность".to_string()],
        "schema < 14 sidecar still resolves own attributes and form properties"
    );

    let own_assign = "Процедура Тест()\n    Модифицированность = Ложь;\n    НачатьТранзакцию();\nКонецПроцедуры\n";
    let (db, file_id) = setup_at_with(own_only_collision, own_assign, &[]);
    let bodies = db.module_bodies(ModuleId::new(file_id));
    let (method_id, body) = bodies.iter_bodies().next().expect("own assign method");
    let target = body
        .stmts_iter()
        .find_map(|(_, stmt)| {
            let Stmt::Assign { target, .. } = stmt else { return None };
            Some(ExprId::from_idx(*target))
        })
        .expect("own assignment target");
    let inference = hir::infer_owner(&db, file_id, DefWithBodyId::Method(method_id));
    assert!(
        matches!(
            inference.assignment_target_resolution(target),
            Some(BareNameResolution::Resolved { origin: BareNameOrigin::FormMember, .. })
        ),
        "assigning Модифицированность on a sidecar-only form must resolve to FormMember: {:?}",
        inference.assignment_target_resolution(target)
    );
    assert!(
        hir::unshadowed_platform_global_calls(
            &db,
            file_id,
            DefWithBodyId::Method(method_id),
            None,
            None,
        )
        .is_empty(),
        "sidecar-only ordinary form must block global call proof"
    );

    // 18. `replacement_applicability` judges a bare global target on an ordinary form
    //     surface through `bare_receiver_shadows_global_call`. (a) and (b) differ in
    //     one detail only: what the owner's object module declares, pinning the shadow
    //     check itself. (c) keeps the readable comparison of (a) but declares the
    //     owner's object module unread, pinning that an unread owner withholds the
    //     recommendation instead of answering `Applicable`.
    //     Note: `setup_at_with` sets no `file_compilation_context`, so the
    //     `file_context.is_some()` surface-gap bailout (`Unknown`) is not exercised
    //     here.
    let replacement_body = "Процедура Тест()
    А = 1;
КонецПроцедуры
";
    let applicability = |db: &RootDatabaseImpl, file_id: FileId, target: &str| {
        let bodies = db.module_bodies(ModuleId::new(file_id));
        let (method_id, _) = bodies.iter_bodies().next().expect("replacement method");
        hir::replacement_applicability(
            db,
            file_id,
            DefWithBodyId::Method(method_id),
            target,
            None,
            None,
        )
    };
    // (a) Baseline: a readable owner module that does not export the target name leaves
    //     the bare global replacement applicable.
    let (db, file_id) = setup_at_with(
        TYPED_READ_FORM_MODULE,
        replacement_body,
        &[(DATA_PROCESSOR_OBJECT_MODULE, DATA_PROCESSOR_OBJECT_BODY)],
    );
    assert_eq!(
        applicability(&db, file_id, "НачатьТранзакцию"),
        hir::ReplacementApplicability::Applicable,
        "an ordinary form whose owner module does not export the name must allow the bare global replacement"
    );
    // (b) The owner module exports the same name, so the replacement would resolve to it
    //     instead of the platform global. Only the OrdinaryForm branch of
    //     `bare_receiver_shadows_global_call` sees this: `bare_receiver_global_method`
    //     answers None for every surface but `Receiver`.
    let (db, file_id) = setup_at_with(
        TYPED_READ_FORM_MODULE,
        replacement_body,
        &[(
            DATA_PROCESSOR_OBJECT_MODULE,
            "Процедура НачатьТранзакцию() Экспорт
КонецПроцедуры
",
        )],
    );
    assert_eq!(
        applicability(&db, file_id, "НачатьТранзакцию"),
        hir::ReplacementApplicability::Unavailable,
        "an owner-module export must make the bare global replacement unavailable"
    );
    // (c) The owner module body was never read, so it could still export the name.
    //     Without a file compilation context the recommendation must not be `Applicable`.
    let (mut db, file_id) = setup_at_with(
        TYPED_READ_FORM_MODULE,
        replacement_body,
        &[(DATA_PROCESSOR_OBJECT_MODULE, DATA_PROCESSOR_OBJECT_BODY)],
    );
    db.set_file_unreadable(FileId::from_raw(200));
    assert_eq!(
        applicability(&db, file_id, "НачатьТранзакцию"),
        hir::ReplacementApplicability::Unknown,
        "an unread owner object module must withhold the bare global replacement"
    );

    // 19. An ordinary form's owner module exporting `ТипЗнч` shadows the platform built-in in
    //     narrowing guards as well.
    let (db, file_id) = setup_at_with(
        TYPED_READ_FORM_MODULE,
        "Процедура Тест(Х)\n    Если ТипЗнч(Х) = Тип(\"Структура\") Тогда\n        Х.НесуществующийМетод();\n    КонецЕсли;\nКонецПроцедуры\n",
        &[(
            DATA_PROCESSOR_OBJECT_MODULE,
            "Функция ТипЗнч(Знач П) Экспорт\n    Возврат Тип(\"Структура\");\nКонецФункции\n",
        )],
    );
    assert!(
        unresolved_method_calls(&db, file_id).is_empty(),
        "an owner-module export named ТипЗнч must not be treated as the platform type check"
    );

    // 20. An ordinary form whose owner object module is unreadable cannot prove that `ТипЗнч`
    //     is the platform built-in rather than an owner-module export.
    let (mut db, file_id) = setup_at_with(
        TYPED_READ_FORM_MODULE,
        "Процедура Тест(Х)\n    Если ТипЗнч(Х) = Тип(\"Структура\") Тогда\n        Х.НесуществующийМетод();\n    КонецЕсли;\nКонецПроцедуры\n",
        &[(
            DATA_PROCESSOR_OBJECT_MODULE,
            "Функция ТипЗнч(Знач П) Экспорт\n    Возврат Тип(\"Структура\");\nКонецФункции\n",
        )],
    );
    db.set_file_unreadable(FileId::from_raw(200));
    assert!(
        unresolved_method_calls(&db, file_id).is_empty(),
        "an unreadable owner object module must withhold platform guard proof"
    );
}
