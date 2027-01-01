//! `Имя(...)` that resolves nowhere, and the surfaces that must be cleared first.
//!
//! The implicit receiver is the one the bare cascade never consults on its own:
//! inside an object or record-set module `ЭтоНовый()` / `Загрузить()` are
//! `ЭтотОбъект.<метод>()` with the receiver left out, and on a real configuration
//! that class outnumbered every true finding 110 to 7.

use hir::{
    BareNameOrigin, DefDatabase, DefWithBodyId, Expr, ExprId, HirDatabase, IdConversion,
    InferenceDiagnostic, ModuleId,
};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use std::path::PathBuf;
use vfs::{FileId, VfsPath};

fn designer_fixture_path() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer"))
}

/// Every body that enters the GLOBAL context of the designer fixture. Without them
/// in the VFS the global surface is unread, the miss is `Indeterminate`, and the
/// rule says nothing — which is the certainty model working, not the stand.
const GLOBAL_SURFACE: &[&str] = &[
    "CommonModules/ГлобальныйСерверныйМодуль/Ext/Module.bsl",
    "Ext/ManagedApplicationModule.bsl",
    "Ext/ExternalConnectionModule.bsl",
    "Ext/SessionModule.bsl",
];

fn setup_at(relative: &str, text: &str) -> (RootDatabaseImpl, FileId) {
    setup_at_with(relative, text, &[])
}

/// Like [`setup_at`], with more fixture files in the workspace under the given text.
fn setup_at_with(
    relative: &str,
    text: &str,
    siblings: &[(&str, &str)],
) -> (RootDatabaseImpl, FileId) {
    let path = designer_fixture_path().join(relative);
    let file_id = FileId::from_raw(1);
    let mut db = RootDatabaseImpl::new();
    let mut file_set = vfs::FileSet::default();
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

const COMMON_MODULE: &str = "CommonModules/ПервыйОбщийМодуль/Ext/Module.bsl";
const CLIENT_COMMON_MODULE: &str = "CommonModules/КлиентскийОбщийМодуль/Ext/Module.bsl";
const CATALOG_OBJECT_MODULE: &str = "Catalogs/Справочник1/Ext/ObjectModule.bsl";
const CATALOG_MANAGER_MODULE: &str = "Catalogs/Справочник1/Ext/ManagerModule.bsl";
const REGISTER_RECORD_SET_MODULE: &str =
    "InformationRegisters/РегистрСведений1/Ext/RecordSetModule.bsl";
const DATA_PROCESSOR_FORM_MODULE: &str =
    "DataProcessors/ТестоваяОбработка/Forms/Форма/Ext/Form/Module.bsl";

#[test]
fn a_name_owned_by_nothing_is_reported_in_a_common_module() {
    let text = "Процедура Тест()\n    СовсемНеизвестныйВызов();\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(COMMON_MODULE, text);
    assert_eq!(absent_bare_calls(&db, file_id), vec!["СовсемНеизвестныйВызов".to_string()]);
}

#[test]
fn a_platform_global_and_a_sibling_method_are_silent() {
    let text = "Процедура Сосед()\nКонецПроцедуры\n\n\
                Процедура Тест()\n    Сосед();\n    Результат = СтрДлина(\"x\");\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(COMMON_MODULE, text);
    assert!(absent_bare_calls(&db, file_id).is_empty(), "resolved bare calls must stay silent");
}

/// A variable does not own a call name: `Имя(...)` with only a parameter, a `Перем` or
/// a module `Перем` of that name in scope does not compile — "Процедура или функция с
/// указанным именем не определена" (checked live on 8.3.17 and 8.3.27).
#[test]
fn a_name_only_a_variable_holds_is_still_absent() {
    let text = "Перем МодульнаяПеременная;\n\n\
                Процедура ЧерезПараметр(ТолькоПараметр)\n    ТолькоПараметр();\nКонецПроцедуры\n\n\
                Процедура ЧерезПерем()\n    Перем ТолькоПерем;\n    ТолькоПерем = 1;\n    \
                Результат = ТолькоПерем();\nКонецПроцедуры\n\n\
                Процедура ЧерезМодульную()\n    МодульнаяПеременная();\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(COMMON_MODULE, text);
    assert_eq!(
        absent_bare_calls(&db, file_id),
        vec![
            "ТолькоПараметр".to_string(),
            "ТолькоПерем".to_string(),
            "МодульнаяПеременная".to_string()
        ]
    );
}

/// The other half of the same fact: a variable named like a sibling, a global export or
/// a platform function leaves the call to that method, which resolves.
#[test]
fn a_variable_named_like_a_method_leaves_the_call_resolved() {
    let text = "Перем СтрДлина;\n\n\
                Процедура Сосед()\nКонецПроцедуры\n\n\
                Процедура Тест(Сосед, Формат)\n    Перем ГлобальнаяСервернаяПроцедура;\n    \
                Сосед();\n    ГлобальнаяСервернаяПроцедура();\n    \
                Результат = Формат(1, \"ЧГ=0\") + СтрДлина(\"x\");\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(COMMON_MODULE, text);
    assert!(
        absent_bare_calls(&db, file_id).is_empty(),
        "calls owned by methods must stay silent: {:?}",
        absent_bare_calls(&db, file_id)
    );
}

/// `ЭтоНовый()` / `Записать()` in an object module are `ЭтотОбъект.<метод>()`
/// with the receiver left out — the platform surface behind the implicit
/// receiver has to be cleared before a name is called absent.
#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn implicit_object_methods_are_not_absent() {
    let text = "Процедура Тест()\n    Если ЭтоНовый() Тогда\n        Записать();\n    \
                КонецЕсли;\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(CATALOG_OBJECT_MODULE, text);
    assert!(
        absent_bare_calls(&db, file_id).is_empty(),
        "implicit ЭтотОбъект methods must resolve: {:?}",
        absent_bare_calls(&db, file_id)
    );
}

/// The receiver of an object module is `ЭтотОбъект`, and the kind's method surface is
/// attested, so a bare call of a name neither the platform type nor the module owns is a
/// proven miss. While that surface could not be completed, this asserted silence: a guess
/// there is a false finding per call.
#[test]
fn an_object_module_claims_absence_once_its_receiver_surface_is_attested() {
    let text = "Процедура Тест()\n    СовсемНеизвестныйВызов();\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(CATALOG_OBJECT_MODULE, text);
    assert_eq!(
        absent_bare_calls(&db, file_id),
        vec!["СовсемНеизвестныйВызов".to_string()],
        "the name nothing owns is reported once the receiver's method surface is attested"
    );
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn implicit_record_set_methods_are_not_absent() {
    let text = "Процедура Тест()\n    Загрузить(Неопределено);\n    Записать();\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(REGISTER_RECORD_SET_MODULE, text);
    assert!(
        absent_bare_calls(&db, file_id).is_empty(),
        "implicit record-set methods must resolve: {:?}",
        absent_bare_calls(&db, file_id)
    );
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn implicit_manager_methods_are_not_absent() {
    let text = "Процедура Тест()\n    Результат = СоздатьЭлемент();\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(CATALOG_MANAGER_MODULE, text);
    assert!(
        absent_bare_calls(&db, file_id).is_empty(),
        "implicit manager methods must resolve: {:?}",
        absent_bare_calls(&db, file_id)
    );
}

const DOCUMENT_FORM_MODULE: &str = "Documents/Документ1/Forms/ФормаДокумента/Ext/Form/Module.bsl";
const CATALOG_LIST_FORM_MODULE: &str = "Catalogs/Справочник1/Forms/ФормаСписка/Ext/Form/Module.bsl";
const RECORD_FORM_MODULE: &str =
    "InformationRegisters/РегистрСведений1/Forms/ФормаЗаписи/Ext/Form/Module.bsl";
const ORDINARY_FORM_MODULE: &str = "Catalogs/Справочник1/Forms/ФормаОбычная/Ext/Form/Module.bsl";
const CONSTANT_VALUE_MANAGER_MODULE: &str = "Constants/СтрокаКонст/Ext/ValueManagerModule.bsl";

#[test]
fn a_common_module_reports_a_name_owned_by_nothing() {
    let text = "Процедура Тест()\n    СовсемНеизвестныйВызов();\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(COMMON_MODULE, text);
    assert_eq!(absent_bare_calls(&db, file_id), vec!["СовсемНеизвестныйВызов".to_string()]);
}

/// The managed form is the implicit receiver: its own platform methods are written
/// without `ЭтаФорма`, next to the module's methods and the global context. Sibling
/// and global calls are positive controls; the incomplete form surface is not used
/// to claim that any other candidate name is absent.
#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn managed_form_methods_siblings_and_globals_are_silent() {
    let text = "&НаКлиенте\nПроцедура Сосед()\nКонецПроцедуры\n\n\
                &НаКлиенте\nПроцедура Тест()\n    Сосед();\n    Закрыть();\n    \
                ОбновитьОтображениеДанных();\n    \
                ПодключитьОбработчикОжидания(\"Сосед\", 1, Истина);\n    \
                Close();\n    Результат = СтрДлина(\"x\");\n    ПоказатьПредупреждение(, \"x\");\n\
                КонецПроцедуры\n\n\
                &НаСервере\nПроцедура НаСервере()\n    \
                Значение = РеквизитФормыВЗначение(\"Объект\");\n    \
                ЗначениеВРеквизитФормы(Значение, \"Объект\");\n\
                КонецПроцедуры\n";
    let (db, file_id) = setup_at(DATA_PROCESSOR_FORM_MODULE, text);
    assert!(
        absent_bare_calls(&db, file_id).is_empty(),
        "form, sibling and global calls must resolve: {:?}",
        absent_bare_calls(&db, file_id)
    );
}

/// A local reset by an untyped write, a local that holds a form method's name and a
/// local that holds a sibling function's name leave the form surface as it was. The
/// form surface is not complete enough to report a missing method, so this test checks
/// only calls that have positive owners.
#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn form_methods_stay_silent_past_reset_and_same_named_locals() {
    let text = "&НаКлиенте
Функция Сосед()
    Возврат 1;
КонецФункции

&НаКлиенте
Процедура Тест(Параметр)
    Результат = 1;
    Результат = Параметр.Что;
    Закрыть(Результат);
    ОбновитьОтображениеДанных = Истина;
    ОбновитьОтображениеДанных();
    Сосед = Сосед();
    Сосед = Сосед() + 1;
КонецПроцедуры
";
    let (db, file_id) = setup_at(DATA_PROCESSOR_FORM_MODULE, text);
    assert!(
        absent_bare_calls(&db, file_id).is_empty(),
        "calls with known owners must remain resolved: {:?}",
        absent_bare_calls(&db, file_id)
    );
}

/// A document form with a main attribute provides positive object-extension
/// call controls. The test does not infer that other extension methods are absent
/// from a form whose member surface is incomplete.
#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn the_main_attribute_extension_is_part_of_the_receiver() {
    let text = "&НаКлиенте\nПроцедура Тест()\n    Записать();\n    Прочитать();\n    \
                Ссылка = ПолучитьНавигационнуюСсылкуОбъекта();\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(DOCUMENT_FORM_MODULE, text);
    assert!(
        absent_bare_calls(&db, file_id).is_empty(),
        "the document-form extension must resolve: {:?}",
        absent_bare_calls(&db, file_id)
    );
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn a_list_form_keeps_its_supported_extension_call_control() {
    let text = "&НаКлиенте\nПроцедура Тест()\n    \
                Ссылка = ПолучитьНавигационнуюСсылкуСписка();\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(CATALOG_LIST_FORM_MODULE, text);
    assert!(
        absent_bare_calls(&db, file_id).is_empty(),
        "the supported list-extension method remains a positive resolution control: {:?}",
        absent_bare_calls(&db, file_id)
    );
}

/// A record form's `Запись` is an information register record manager, and its type
/// names the form's extension. Under the versionless corpus profile the completeness
/// gate is shut by contract, so this test checks the positive extension controls only.
#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn a_record_form_keeps_its_supported_extension_call_controls() {
    let text = "&НаКлиенте\nПроцедура Тест()\n    Записать();\n    Прочитать();\n    \
                Ссылка = ПолучитьНавигационнуюСсылкуЗаписи();\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(RECORD_FORM_MODULE, text);
    assert!(
        absent_bare_calls(&db, file_id).is_empty(),
        "the record-form extension methods must resolve: {:?}",
        absent_bare_calls(&db, file_id)
    );
}

#[test]
#[cfg_attr(
    corpus_contract,
    ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
)]
fn managed_forms_managers_record_sets_and_value_managers_report_absent_bare_calls_and_reads() {
    // 1. Managed forms (document, data processor, list): bare unknown call is reported by both
    // UnresolvedBareCall and UnresolvedName, while bare unknown value read stays silent (form
    // properties remain open).
    let form_code = "&НаСервере\nПроцедура Тест()\n    НетТакойПроцедуры(1);\n    А = НеизвестноеИмя;\nКонецПроцедуры\n";
    for form in [DOCUMENT_FORM_MODULE, DATA_PROCESSOR_FORM_MODULE, CATALOG_LIST_FORM_MODULE] {
        let (db, file_id) = setup_at(form, form_code);
        assert_eq!(
            absent_bare_calls(&db, file_id),
            vec!["НетТакойПроцедуры".to_string()],
            "{form}: bare unknown call must be reported"
        );
        assert_eq!(
            absent_names(&db, file_id),
            vec!["НетТакойПроцедуры".to_string()],
            "{form}: only the bare call is reported; bare read stays conservative while form fields are open"
        );
    }

    // 1b. A record form resolves its own extension methods while reporting unrelated
    // extension methods and unknown calls.
    let record_form_code = "&НаКлиенте\nПроцедура Тест()\n    Записать();\n    Прочитать();\n    \
                Ссылка = ПолучитьНавигационнуюСсылкуЗаписи();\n    \
                Ссылка = ПолучитьНавигационнуюСсылкуОбъекта();\n    \
                Ссылка = ПолучитьНавигационнуюСсылкуСписка();\n    \
                СовсемНеизвестныйВызов();\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(RECORD_FORM_MODULE, record_form_code);
    assert_eq!(
        absent_bare_calls(&db, file_id),
        vec![
            "ПолучитьНавигационнуюСсылкуОбъекта".to_string(),
            "ПолучитьНавигационнуюСсылкуСписка".to_string(),
            "СовсемНеизвестныйВызов".to_string(),
        ],
        "record form resolves its own extension methods and reports unrelated extension methods"
    );

    // 1c. Undocumented legacy platform globals stay silent in BOTH UnresolvedBareCall and
    // UnresolvedName once managed-form methods are attested.
    let legacy_global_code =
        "&НаСервере\nПроцедура Тест()\n    Код = КодЛокализации();\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(DOCUMENT_FORM_MODULE, legacy_global_code);
    assert!(
        absent_bare_calls(&db, file_id).is_empty(),
        "undocumented platform global must stay silent in UnresolvedBareCall"
    );
    assert!(
        absent_names(&db, file_id).is_empty(),
        "undocumented platform global must stay silent in UnresolvedName"
    );

    // 2. Manager modules (catalog, data processor): both bare unknown call and bare unknown
    // read are reported, while implicit manager methods and self-names stay resolved.
    let manager_code = "Процедура Тест()\n    ПолучитьМакет(\"М\");\n    НетТакойПроцедуры(1);\n    А = НеизвестноеИмя;\n    Б = ЭтотОбъект;\nКонецПроцедуры\n";
    for manager in [CATALOG_MANAGER_MODULE, DATA_PROCESSOR_MANAGER_MODULE] {
        let (db, file_id) = setup_at(manager, manager_code);
        assert_eq!(
            absent_bare_calls(&db, file_id),
            vec!["НетТакойПроцедуры".to_string()],
            "{manager}: bare unknown call must be reported"
        );
        assert_eq!(
            absent_names(&db, file_id),
            vec!["НетТакойПроцедуры".to_string(), "НеизвестноеИмя".to_string()],
            "{manager}: bare unknown call and bare unknown read must both be reported"
        );
    }

    // 3. Record-set and constant value-manager modules: both bare unknown call and bare
    // unknown read are reported, while their own platform methods and properties stay silent.
    let rs_code = "Процедура Тест()\n    Прочитать();\n    А = Отбор;\n    НетТакойПроцедуры(1);\n    Б = НеизвестноеИмя;\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(REGISTER_RECORD_SET_MODULE, rs_code);
    assert_eq!(absent_bare_calls(&db, file_id), vec!["НетТакойПроцедуры".to_string()]);
    assert_eq!(
        absent_names(&db, file_id),
        vec!["НетТакойПроцедуры".to_string(), "НеизвестноеИмя".to_string()]
    );

    let vm_code = "Процедура Тест()\n    Прочитать();\n    А = Значение;\n    НетТакойПроцедуры(1);\n    Б = НеизвестноеИмя;\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(CONSTANT_VALUE_MANAGER_MODULE, vm_code);
    assert_eq!(absent_bare_calls(&db, file_id), vec!["НетТакойПроцедуры".to_string()]);
    assert_eq!(
        absent_names(&db, file_id),
        vec!["НетТакойПроцедуры".to_string(), "НеизвестноеИмя".to_string()]
    );

    // 4. Data processor object module: both bare unknown call and bare unknown read are reported.
    let dp_code = "Процедура Тест()\n    ПолучитьМакет(\"М\");\n    НетТакойПроцедуры(1);\n    А = НеизвестноеИмя;\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(DATA_PROCESSOR_OBJECT_MODULE, dp_code);
    assert_eq!(absent_bare_calls(&db, file_id), vec!["НетТакойПроцедуры".to_string()]);
    assert_eq!(
        absent_names(&db, file_id),
        vec!["НетТакойПроцедуры".to_string(), "НеизвестноеИмя".to_string()]
    );
}

#[test]
fn a_global_common_module_export_is_silent_in_a_form_module() {
    let text =
        "&НаСервере\nПроцедура Тест()\n    ГлобальнаяСервернаяПроцедура();\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(DATA_PROCESSOR_FORM_MODULE, text);
    assert!(
        absent_bare_calls(&db, file_id).is_empty(),
        "a global export is callable bare from a form: {:?}",
        absent_bare_calls(&db, file_id)
    );
}

/// A client-only common module compiles its client branches and excludes server
/// branches. Using a common module keeps this environment test independent of
/// incomplete form-member surfaces.
#[test]
fn a_client_only_module_compiles_only_client_branches() {
    let text = "Функция НаСервере()\n    #Если Сервер Тогда\n        НетНаСервере();\n    \
                #КонецЕсли\n    Возврат 1;\nКонецФункции\n\n\
                &НаКлиенте\nПроцедура НаКлиенте()\n    #Если Клиент Тогда\n        \
                ЕстьНаКлиенте();\n    #КонецЕсли\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(CLIENT_COMMON_MODULE, text);
    assert_eq!(absent_bare_calls(&db, file_id), vec!["ЕстьНаКлиенте".to_string()]);
}

/// The bare calls an ordinary form module reaches: the form type (`Закрыть`,
/// `Обновить`), its extensions (`ЗаписатьВФорме`), the platform type of the object its
/// MAIN ATTRIBUTE holds (`ПолучитьМакет`) and the exports of that object's module. The
/// object kinds' method surface is attested, so the one name none of those owns is
/// reported and the other five stay resolved; the attested absence verdicts of the form
/// types themselves are pinned in `platform_help_ordinary_form_attested`.
const ORDINARY_FORM_CALLS: &str = "Процедура Тест()
    СовсемНеизвестныйВызов();
        Закрыть();
    Обновить();
    ЗаписатьВФорме();
    ПолучитьМакет();
        ЭкспортнаяПроцедураОбъекта();
КонецПроцедуры
";

const DATA_PROCESSOR_OBJECT_MODULE: &str = "DataProcessors/ТестоваяОбработка/Ext/ObjectModule.bsl";
/// Both forms live under `Справочник1`; the sidecar of the first one names the data
/// processor as the main attribute's type, the second one's is identical without the
/// `type` and `main` keys.
const TYPED_ORDINARY_FORM_MODULE: &str =
    "Catalogs/Справочник1/Forms/ФормаОбычнаяСТипом/Ext/Form/Module.bsl";
const UNTYPED_ORDINARY_FORM_MODULE: &str =
    "Catalogs/Справочник1/Forms/ФормаОбычнаяБезТипа/Ext/Form/Module.bsl";

const DATA_PROCESSOR_EXPORT: &str = "Перем ЭкспортнаяПеременнаяОбъекта Экспорт;

Процедура ЭкспортнаяПроцедураОбъекта() Экспорт
КонецПроцедуры
";

#[test]
fn an_ordinary_form_is_judged_against_its_main_attributes_object() {
    let (db, file_id) = setup_at_with(
        TYPED_ORDINARY_FORM_MODULE,
        ORDINARY_FORM_CALLS,
        &[(DATA_PROCESSOR_OBJECT_MODULE, DATA_PROCESSOR_EXPORT)],
    );
    assert_eq!(
        absent_bare_calls(&db, file_id),
        vec!["СовсемНеизвестныйВызов".to_string()],
        "only the name neither the form, its extensions, the main attribute's object nor \
         that object's module owns is reported: {:?}",
        absent_bare_calls(&db, file_id)
    );
}

/// The same form without `type`/`main` in its sidecar: nothing is known about the
/// owner, so nothing is reported - a guess here is a false finding per call.
#[test]
fn an_ordinary_form_without_a_typed_main_attribute_stays_silent() {
    let (db, file_id) = setup_at_with(
        UNTYPED_ORDINARY_FORM_MODULE,
        ORDINARY_FORM_CALLS,
        &[(DATA_PROCESSOR_OBJECT_MODULE, DATA_PROCESSOR_EXPORT)],
    );
    assert!(
        absent_bare_calls(&db, file_id).is_empty(),
        "unknown owner must keep the silence: {:?}",
        absent_bare_calls(&db, file_id)
    );
}

/// The export lives in the module of the path owner, not of the main attribute's
/// object: the path owner's module must not resolve a bare read on the form's surface.
#[test]
fn the_path_owner_is_not_the_form_owner() {
    let text = "Процедура Тест()
    А = ЭкспортПутевогоВладельца;
    ЭкспортПутевогоВладельца();
КонецПроцедуры
";
    let (db, file_id) = setup_at_with(
        TYPED_ORDINARY_FORM_MODULE,
        text,
        &[(
            CATALOG_OBJECT_MODULE,
            "Процедура ЭкспортПутевогоВладельца() Экспорт
КонецПроцедуры
",
        )],
    );
    let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
    assert!(form_members.is_empty(), "path owner export must not resolve: {form_members:?}");
    // The read and the call are decided by different surfaces. The main attribute holds a
    // data processor, whose PROPERTY surface is the configuration's own and stays
    // unattested, so the read keeps its indeterminate verdict; its METHOD surface is
    // attested, so the call of a name the form's surface does not own is a proven miss.
    assert_eq!(indeterminate, vec!["ЭкспортПутевогоВладельца".to_string()]);
    assert_eq!(
        absent_bare_calls(&db, file_id),
        vec!["ЭкспортПутевогоВладельца".to_string()],
        "an export of the path owner's object module is not reachable by a bare call here"
    );
}

/// A form with no sidecar at all keeps its silence as well.
#[test]
fn an_ordinary_form_without_a_sidecar_stays_silent() {
    let (db, file_id) = setup_at(ORDINARY_FORM_MODULE, ORDINARY_FORM_CALLS);
    assert!(absent_bare_calls(&db, file_id).is_empty());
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

/// Partitions bare-name value reads in the first method of `file_id` into names resolved
/// as `BareNameOrigin::FormMember` and names left indeterminate (in source order).
fn bare_rhs_read_partition(db: &RootDatabaseImpl, file_id: FileId) -> (Vec<String>, Vec<String>) {
    let bodies = db.module_bodies(ModuleId::new(file_id));
    let (method_id, body) = bodies.iter_bodies().next().expect("test method body");
    let inference = hir::infer_owner(db, file_id, DefWithBodyId::Method(method_id));
    let mut form_members = Vec::new();
    let mut indeterminate = Vec::new();
    for (expr_id, expr) in body.exprs_iter() {
        let Expr::Path(name) = expr else { continue };
        if inference.bare_name_read_origin(expr_id) == Some(BareNameOrigin::FormMember) {
            assert!(
                !inference.bare_name_read_is_indeterminate(expr_id),
                "resolved read {name} must not also be indeterminate"
            );
            form_members.push(name.as_str().to_string());
        } else if inference.bare_name_read_is_indeterminate(expr_id) {
            indeterminate.push(name.as_str().to_string());
        }
    }
    (form_members, indeterminate)
}

const DATA_PROCESSOR_MANAGER_MODULE: &str =
    "DataProcessors/ТестоваяОбработка/Ext/ManagerModule.bsl";
const TYPED_READ_FORM_MODULE: &str =
    "Catalogs/Справочник1/Forms/ФормаОбычнаяЧтениеСТипом/Ext/Form/Module.bsl";
const UNTYPED_READ_FORM_MODULE: &str =
    "Catalogs/Справочник1/Forms/ФормаОбычнаяЧтениеБезТипа/Ext/Form/Module.bsl";

/// One read per surface, each owned by exactly one of them, plus names nothing
/// owns as a value: a form attribute, an attribute, tabular section and exported
/// variable of the main attribute's object, platform properties of the form type
/// and of a form extension, and (negative controls) exported procedures of the
/// object/manager modules read as values alongside unknown names.
const ORDINARY_FORM_READS: &str = "Процедура Тест()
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

const DATA_PROCESSOR_MANAGER_EXPORT: &str = "Процедура ЭкспортМенеджера() Экспорт
КонецПроцедуры
";

fn ordinary_read_siblings() -> [(&'static str, &'static str); 2] {
    [
        (DATA_PROCESSOR_OBJECT_MODULE, DATA_PROCESSOR_EXPORT),
        (DATA_PROCESSOR_MANAGER_MODULE, DATA_PROCESSOR_MANAGER_EXPORT),
    ]
}

#[test]
fn an_ordinary_form_read_resolves_the_names_its_surface_owns() {
    let (db, file_id) =
        setup_at_with(TYPED_READ_FORM_MODULE, ORDINARY_FORM_READS, &ordinary_read_siblings());
    let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
    assert_eq!(
        form_members,
        [
            "РеквизитФормы",
            "АдресСайта",
            "НастройкиЭксель",
            "ЭкспортнаяПеременнаяОбъекта",
            "Модифицированность",
            "ЭтаФорма",
            "ПараметрОснование",
        ]
        .map(String::from)
        .to_vec()
    );
    assert_eq!(
        indeterminate,
        [
            "СовсемНеизвестноеИмя",
            "ЭкспортнаяПроцедураОбъекта",
            "ЭкспортМенеджера",
            "ЕщёОдноНеизвестноеИмя",
        ]
        .map(String::from)
        .to_vec()
    );
    assert!(absent_names(&db, file_id).is_empty(), "{:?}", absent_names(&db, file_id));
}

/// The sidecar without `type` and `main`: the form's own attributes and the
/// properties of the form types are known whatever the main attribute is, so they
/// resolve. What hangs off the main attribute's object (an attribute, a tabular
/// section, exported variables and methods of its object and manager modules) is not
/// known and stays unresolved (indeterminate until platform help is attested).
#[test]
fn an_ordinary_form_read_without_a_typed_main_attribute_resolves_only_what_needs_no_owner() {
    let (db, file_id) =
        setup_at_with(UNTYPED_READ_FORM_MODULE, ORDINARY_FORM_READS, &ordinary_read_siblings());
    let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
    assert_eq!(
        form_members,
        ["РеквизитФормы", "Модифицированность", "ЭтаФорма", "ПараметрОснование"]
            .map(String::from)
            .to_vec()
    );
    assert_eq!(
        indeterminate,
        [
            "СовсемНеизвестноеИмя",
            "АдресСайта",
            "НастройкиЭксель",
            "ЭкспортнаяПеременнаяОбъекта",
            "ЭкспортнаяПроцедураОбъекта",
            "ЭкспортМенеджера",
            "ЕщёОдноНеизвестноеИмя",
        ]
    );
    assert!(absent_names(&db, file_id).is_empty(), "{:?}", absent_names(&db, file_id));
}

/// The control of the test above: the same text and workspace in a form with NO
/// sidecar. Nothing is known, so every name stays indeterminate.
#[test]
fn an_ordinary_form_read_without_a_sidecar_is_judged_as_before() {
    let (db, file_id) =
        setup_at_with(ORDINARY_FORM_MODULE, ORDINARY_FORM_READS, &ordinary_read_siblings());
    let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
    assert!(form_members.is_empty(), "{form_members:?}");
    assert_eq!(
        indeterminate,
        [
            "СовсемНеизвестноеИмя",
            "РеквизитФормы",
            "АдресСайта",
            "НастройкиЭксель",
            "ЭкспортнаяПеременнаяОбъекта",
            "ЭкспортнаяПроцедураОбъекта",
            "ЭкспортМенеджера",
            "Модифицированность",
            "ЭтаФорма",
            "ПараметрОснование",
            "ЕщёОдноНеизвестноеИмя",
        ]
    );
    assert!(absent_names(&db, file_id).is_empty(), "{:?}", absent_names(&db, file_id));
}

/// An unread `ObjectModule` of the main attribute's owner must remain an incomplete
/// surface (`Indeterminate`) rather than claiming ownership of arbitrary bare names
/// and silencing qualified common-module calls.
#[test]
fn an_unread_object_module_does_not_swallow_common_module_calls() {
    let text = "Процедура Тест()
    А = АдресСайта;
    Б = НеизвестноеИмя;
    ПервыйОбщийМодуль.НетТакогоМетода();
КонецПроцедуры
";
    let (mut db, file_id) = setup_at_with(
        TYPED_READ_FORM_MODULE,
        text,
        &[
            (DATA_PROCESSOR_OBJECT_MODULE, DATA_PROCESSOR_EXPORT),
            (COMMON_MODULE, "Процедура СуществующийМетод() Экспорт\nКонецПроцедуры\n"),
        ],
    );
    db.set_file_unreadable(FileId::from_raw(200));
    assert_eq!(
        unresolved_method_calls(&db, file_id),
        vec!["ПервыйОбщийМодуль.НетТакогоМетода".to_string()]
    );
    let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
    assert_eq!(form_members, vec!["АдресСайта".to_string()]);
    assert_eq!(indeterminate, vec!["НеизвестноеИмя".to_string()]);
}

/// The read surface must not move a call verdict: a bare CALL of a manager export must
/// not resolve its callee through the read surface. With the object kind's method surface
/// attested the callee is decided absent - a manager module's export is not reachable by a
/// bare call from the form - while its read origin stays `None`.
#[test]
fn a_bare_call_of_a_manager_export_is_still_reported() {
    let text = "Процедура Тест()
    ЭкспортМенеджера();
КонецПроцедуры
";
    let (db, file_id) = setup_at_with(TYPED_READ_FORM_MODULE, text, &ordinary_read_siblings());
    let bodies = db.module_bodies(ModuleId::new(file_id));
    let (method_id, body) = bodies.iter_bodies().next().expect("test method body");
    let callee = body
        .exprs_iter()
        .find_map(|(_, expr)| match expr {
            Expr::Call { callee, .. } => Some(ExprId::from_idx(*callee)),
            _ => None,
        })
        .expect("call expression");
    let inference = hir::infer_owner(&db, file_id, DefWithBodyId::Method(method_id));
    assert_eq!(
        inference.bare_name_read_origin(callee),
        None,
        "a bare call callee must not resolve to a manager export via the read surface"
    );
    assert!(!inference.bare_name_read_is_indeterminate(callee));
    assert_eq!(
        absent_bare_calls(&db, file_id),
        vec!["ЭкспортМенеджера".to_string()],
        "the attested method surface reports a manager export called bare"
    );
}

/// The standard attributes of the main attribute's object are read bare too; the
/// neighbouring name nothing owns stays unresolved (indeterminate until attested).
#[test]
fn an_ordinary_form_read_resolves_the_standard_attributes_of_its_object() {
    let text = "Процедура Тест()
    А = Ссылка;
    Б = Код;
    В = Наименование;
    Г = ПометкаУдаления;
    Д = СовсемНеизвестноеИмя;
КонецПроцедуры
";
    let (db, file_id) = setup_at(
        "Catalogs/Справочник1/Forms/ФормаОбычнаяЧтениеСправочника/Ext/Form/Module.bsl",
        text,
    );
    let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
    assert_eq!(
        form_members,
        ["Ссылка", "Код", "Наименование", "ПометкаУдаления"].map(String::from).to_vec()
    );
    assert_eq!(indeterminate, vec!["СовсемНеизвестноеИмя".to_string()]);
    assert!(absent_names(&db, file_id).is_empty(), "{:?}", absent_names(&db, file_id));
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

const COLLISION_FORM_MODULE: &str =
    "Catalogs/Справочник1/Forms/ФормаОбычнаяКоллизия/Ext/Form/Module.bsl";

/// A tabular section named like a global metadata collection is that section inside an
/// ordinary form module, so a member called on it is not judged against the collection
/// manager (which has no `НайтиСтроки`).
const COLLISION_CALLS: &str = "Процедура Тест()
    А = Документы.НайтиСтроки(Новый Структура(\"Значение\", 1));
    Б = Справочники.НайтиСтроки(Новый Структура(\"Значение\", 1));
    В = Отчеты.Количество();
    Г = Документы;
КонецПроцедуры
";

#[test]
fn a_tabular_section_named_like_a_collection_wins_over_the_collection() {
    let (db, file_id) = setup_at(COLLISION_FORM_MODULE, COLLISION_CALLS);
    assert_eq!(unresolved_method_calls(&db, file_id), Vec::<String>::new());
    assert!(absent_names(&db, file_id).is_empty(), "{:?}", absent_names(&db, file_id));
    let (form_members, _) = bare_rhs_read_partition(&db, file_id);
    assert_eq!(
        form_members,
        ["Документы", "Справочники", "Отчеты", "Документы"].map(String::from).to_vec()
    );
}

/// Control: the same module over a form whose sidecar has no `type`/`main`. The owner is
/// unknown, so the names keep resolving to the global collections and nothing changes.
#[test]
fn a_collection_named_member_without_a_typed_main_attribute_is_judged_as_before() {
    let (db, file_id) = setup_at(UNTYPED_READ_FORM_MODULE, COLLISION_CALLS);
    assert_eq!(unresolved_method_calls(&db, file_id), Vec::<String>::new());
    assert!(absent_names(&db, file_id).is_empty());
    let (form_members, _) = bare_rhs_read_partition(&db, file_id);
    assert!(form_members.is_empty(), "untyped form must keep global collection: {form_members:?}");
}

/// A constant's value-manager module hangs off `КонстантаМенеджерЗначения`:
/// `Записать()` / `Прочитать()` are its methods written without the receiver.
#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn a_constant_value_manager_module_resolves_its_receiver() {
    let text = "Процедура Тест()\n    Прочитать();\n    Записать();\n    \
                СовсемНеизвестныйВызов();\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(CONSTANT_VALUE_MANAGER_MODULE, text);
    assert_eq!(absent_bare_calls(&db, file_id), vec!["СовсемНеизвестныйВызов".to_string()]);
}

const FORMS: &str = "Catalogs/Справочник1/Forms";

fn form_module(form: &str) -> String {
    format!("{FORMS}/{form}/Ext/Form/Module.bsl")
}

/// One read per surface of a LIST form. Owned by the list type the catalog files
/// under the main attribute's type (`Отбор`, `Порядок`, `Колонки`), by the form type
/// (`Модифицированность`, `ЭтаФорма`, `ВладелецФормы`), by a form extension
/// (`ПараметрОтборПоРегистратору`) and by the form's own attributes. Not owned: an
/// unknown name, a name the platform lists for no form or list type
/// (`ТекущаяСтрока`), and `Наименование` - an attribute of the listed catalog,
/// which a list is not.
const LIST_FORM_READS: &str = "Процедура Тест()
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
КонецПроцедуры
";

fn reported(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

const ALL_LIST_READS: [&str; 11] = [
    "СовсемНеизвестноеИмя",
    "РеквизитФормы",
    "Отбор",
    "Порядок",
    "Колонки",
    "Модифицированность",
    "ЭтаФорма",
    "ВладелецФормы",
    "ПараметрОтборПоРегистратору",
    "Наименование",
    "ТекущаяСтрока",
];

const RESOLVED_LIST_READS: [&str; 8] = [
    "РеквизитФормы",
    "Отбор",
    "Порядок",
    "Колонки",
    "Модифицированность",
    "ЭтаФорма",
    "ВладелецФормы",
    "ПараметрОтборПоРегистратору",
];

#[test]
fn a_list_form_read_resolves_the_list_and_form_surface_and_not_the_listed_object() {
    let (db, file_id) = setup_at(&form_module("ФормаСпискаСТипом"), LIST_FORM_READS);
    let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
    assert_eq!(form_members, reported(&RESOLVED_LIST_READS));
    assert_eq!(indeterminate, reported(&["СовсемНеизвестноеИмя", "Наименование", "ТекущаяСтрока"]));
    assert!(absent_names(&db, file_id).is_empty(), "{:?}", absent_names(&db, file_id));
}

/// The English spelling of a list type, in a notation the object spellings of the
/// same sidecar reader never use.
#[test]
fn a_list_form_with_an_english_list_type_resolves_the_same_surface() {
    let (db, file_id) = setup_at(&form_module("ФормаСпискаАнглийская"), LIST_FORM_READS);
    let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
    assert_eq!(form_members, reported(&RESOLVED_LIST_READS));
    assert_eq!(indeterminate, reported(&["СовсемНеизвестноеИмя", "Наименование", "ТекущаяСтрока"]));
    assert!(absent_names(&db, file_id).is_empty(), "{:?}", absent_names(&db, file_id));
}

/// The sidecar that differs from the list one only in the missing `type` and `main`
/// keys: the list's own properties (`Отбор`, `Порядок`, `Колонки`) are not known, but
/// the form's own attribute and the properties of the form types are.
const OWN_SURFACE_LIST_RESOLVED: [&str; 5] = [
    "РеквизитФормы",
    "Модифицированность",
    "ЭтаФорма",
    "ВладелецФормы",
    "ПараметрОтборПоРегистратору",
];
const OWN_SURFACE_LIST_UNRESOLVED: [&str; 6] =
    ["СовсемНеизвестноеИмя", "Отбор", "Порядок", "Колонки", "Наименование", "ТекущаяСтрока"];

#[test]
fn a_list_form_without_a_main_attribute_resolves_only_its_own_surface() {
    let (db, file_id) = setup_at(&form_module("ФормаСпискаБезТипа"), LIST_FORM_READS);
    let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
    assert_eq!(form_members, reported(&OWN_SURFACE_LIST_RESOLVED));
    assert_eq!(indeterminate, reported(&OWN_SURFACE_LIST_UNRESOLVED));
    assert!(absent_names(&db, file_id).is_empty(), "{:?}", absent_names(&db, file_id));
}

/// A plain value as the main attribute names no list: the same own surface.
#[test]
fn a_list_form_whose_main_attribute_is_a_plain_string_resolves_only_its_own_surface() {
    let (db, file_id) = setup_at(&form_module("ФормаСпискаСтрока"), LIST_FORM_READS);
    let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
    assert_eq!(form_members, reported(&OWN_SURFACE_LIST_RESOLVED));
    assert_eq!(indeterminate, reported(&OWN_SURFACE_LIST_UNRESOLVED));
    assert!(absent_names(&db, file_id).is_empty(), "{:?}", absent_names(&db, file_id));
}

/// The control of the two tests above: the same text in a form with NO sidecar. Every
/// name stays indeterminate.
#[test]
fn a_list_module_text_without_a_sidecar_is_judged_as_before() {
    let (db, file_id) = setup_at(ORDINARY_FORM_MODULE, LIST_FORM_READS);
    let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
    assert!(form_members.is_empty(), "{form_members:?}");
    assert_eq!(indeterminate, reported(&ALL_LIST_READS));
    assert!(absent_names(&db, file_id).is_empty(), "{:?}", absent_names(&db, file_id));
}

/// A bare CALL keeps its earlier verdict on a list form: silent, as for an unreadable
/// surface. The surface built for reads must not start judging calls.
#[test]
fn a_bare_call_in_a_list_form_stays_silent() {
    let text = "Процедура Тест()
    СовсемНеизвестныйВызов();
КонецПроцедуры
";
    let (db, file_id) = setup_at(&form_module("ФормаСпискаСТипом"), text);
    assert!(absent_bare_calls(&db, file_id).is_empty());
    let (db, file_id) = setup_at(&form_module("ФормаСпискаБезТипа"), text);
    assert!(absent_bare_calls(&db, file_id).is_empty());
    let (db, file_id) = setup_at(&form_module("ФормаСпискаСтрока"), text);
    assert!(absent_bare_calls(&db, file_id).is_empty());
}

/// A list form's own attribute named like a global metadata collection is that
/// attribute: a member called on it is not judged against the collection manager
/// (which has no `НайтиСтроки`).
const LIST_COLLISION_CALLS: &str = "Процедура Тест()
    А = Справочники.НайтиСтроки(Новый Структура(\"Значение\", 1));
    Б = Отчеты.Количество();
    В = Справочники;
    Г = СовсемНеизвестноеИмя;
КонецПроцедуры
";

#[test]
fn a_list_form_attribute_named_like_a_global_collection_wins_as_a_call_receiver() {
    let (db, file_id) = setup_at(&form_module("ФормаСпискаКоллизия"), LIST_COLLISION_CALLS);
    assert_eq!(unresolved_method_calls(&db, file_id), Vec::<String>::new());
    let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
    assert_eq!(form_members, reported(&["Справочники", "Отчеты", "Справочники"]));
    assert_eq!(indeterminate, reported(&["СовсемНеизвестноеИмя"]));
    assert!(absent_names(&db, file_id).is_empty(), "{:?}", absent_names(&db, file_id));
}

/// The control of the collision test: the same module and the same typed main
/// attribute over a sidecar WITHOUT the two attributes named like collections. The
/// surface owns neither name, so both resolve to the global collections as before and
/// the unknown name stays unresolved.
#[test]
fn a_collection_name_the_list_surface_does_not_own_is_still_the_collection() {
    let (db, file_id) = setup_at(&form_module("ФормаСпискаСТипом"), LIST_COLLISION_CALLS);
    assert_eq!(unresolved_method_calls(&db, file_id), Vec::<String>::new());
    let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
    assert!(form_members.is_empty(), "list form must keep global collections: {form_members:?}");
    assert_eq!(indeterminate, reported(&["СовсемНеизвестноеИмя"]));
    assert!(absent_names(&db, file_id).is_empty(), "{:?}", absent_names(&db, file_id));
}

/// Reads of a register form. The register of the fixture is not periodic, so `Период`
/// is owned by nothing; its dimension `Справочник1` is a field of the register, and
/// `Отбор` is a property the platform lists for a record SET but not for a record
/// manager.
const REGISTER_FORM_READS: &str = "Процедура Тест()
    А = СовсемНеизвестноеИмя;
    Б = РеквизитФормы;
    В = Справочник1;
    Г = Период;
    Д = Отбор;
    Е = Модифицированность;
КонецПроцедуры
";

#[test]
fn a_record_manager_form_read_resolves_the_registers_fields() {
    let (db, file_id) = setup_at(&form_module("ФормаЗаписиРегистра"), REGISTER_FORM_READS);
    let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
    assert_eq!(form_members, reported(&["РеквизитФормы", "Справочник1", "Модифицированность"]));
    assert_eq!(indeterminate, reported(&["СовсемНеизвестноеИмя", "Период", "Отбор"]));
    assert!(absent_names(&db, file_id).is_empty(), "{:?}", absent_names(&db, file_id));
}

#[test]
fn a_record_set_form_read_resolves_the_registers_fields_in_both_notations() {
    for form in ["ФормаНабораРегистра", "ФормаНабораАнглийская"]
    {
        let (db, file_id) = setup_at(&form_module(form), REGISTER_FORM_READS);
        let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
        assert_eq!(
            form_members,
            reported(&["РеквизитФормы", "Справочник1", "Отбор", "Модифицированность"]),
            "{form}"
        );
        assert_eq!(indeterminate, reported(&["СовсемНеизвестноеИмя", "Период"]), "{form}");
        assert!(absent_names(&db, file_id).is_empty(), "{form}: {:?}", absent_names(&db, file_id));
    }
}

/// The same module over the sidecar without `type` and `main`: the register's fields
/// and its set's `Отбор` hang off the main attribute and are not known; the form's own
/// attribute and the form types' properties are.
#[test]
fn a_register_module_text_without_a_main_attribute_resolves_only_its_own_surface() {
    let (db, file_id) = setup_at(&form_module("ФормаСпискаБезТипа"), REGISTER_FORM_READS);
    let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
    assert_eq!(form_members, reported(&["РеквизитФормы", "Модифицированность"]));
    assert_eq!(
        indeterminate,
        reported(&["СовсемНеизвестноеИмя", "Справочник1", "Период", "Отбор"])
    );
    assert!(absent_names(&db, file_id).is_empty(), "{:?}", absent_names(&db, file_id));
}

/// The control: the same text in a form with NO sidecar leaves every name indeterminate.
#[test]
fn a_register_module_text_without_a_sidecar_is_judged_as_before() {
    let (db, file_id) = setup_at(ORDINARY_FORM_MODULE, REGISTER_FORM_READS);
    let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
    assert!(form_members.is_empty(), "{form_members:?}");
    assert_eq!(
        indeterminate,
        reported(&[
            "СовсемНеизвестноеИмя",
            "РеквизитФормы",
            "Справочник1",
            "Период",
            "Отбор",
            "Модифицированность"
        ])
    );
    assert!(absent_names(&db, file_id).is_empty(), "{:?}", absent_names(&db, file_id));
}

const OWN_ONLY_COLLISION_FORM: &str =
    "Catalogs/Справочник1/Forms/ФормаОбычнаяБезГлавногоКоллизия/Ext/Form/Module.bsl";

/// A sidecar-only form (no main attribute at all) whose own attributes are named like
/// global metadata collections: a member called on such an attribute is not judged
/// against the collection manager. The unknown name stays unresolved.
const OWN_ONLY_COLLISION_CALLS: &str = "Процедура Тест()
    А = Справочники.НайтиСтроки(Новый Структура(\"Значение\", 1));
    Б = Отчеты.Количество();
    В = Справочники;
    Г = РеквизитФормы;
    Д = СовсемНеизвестноеИмя;
КонецПроцедуры
";

#[test]
fn an_own_attribute_of_a_sidecar_only_form_named_like_a_collection_wins_as_a_call_receiver() {
    let (db, file_id) = setup_at(OWN_ONLY_COLLISION_FORM, OWN_ONLY_COLLISION_CALLS);
    assert_eq!(unresolved_method_calls(&db, file_id), Vec::<String>::new());
    let (form_members, indeterminate) = bare_rhs_read_partition(&db, file_id);
    assert_eq!(form_members, reported(&["Справочники", "Отчеты", "Справочники", "РеквизитФормы"]));
    assert_eq!(indeterminate, reported(&["СовсемНеизвестноеИмя"]));
    assert!(absent_names(&db, file_id).is_empty(), "{:?}", absent_names(&db, file_id));
}

/// A bare CALL to a name nothing owns stays silent in a sidecar-only form, and a name
/// the form owns is not a call finding either.
#[test]
fn a_bare_call_in_a_sidecar_only_form_stays_silent() {
    let text = "Процедура Тест()
    СовсемНеизвестныйВызов();
    РеквизитФормы();
КонецПроцедуры
";
    for form in [
        "Catalogs/Справочник1/Forms/ФормаОбычнаяБезТипа/Ext/Form/Module.bsl",
        OWN_ONLY_COLLISION_FORM,
    ] {
        let (db, file_id) = setup_at(form, text);
        assert!(absent_bare_calls(&db, file_id).is_empty(), "{form}");
    }
}

#[test]
fn a_module_method_shadowing_a_builtin_emits_no_unresolved_name() {
    let (db, id) = setup_at(
        COMMON_MODULE,
        "Функция СтрДлина(Знач П)\n    Возврат 1;\nКонецФункции\nПроцедура Тест()\n    Р = СтрДлина(\"abc\");\nКонецПроцедуры\n",
    );
    assert_eq!(
        absent_names(&db, id),
        Vec::<String>::new(),
        "a call to a same-module method shadowing a platform built-in must not emit UnresolvedName"
    );
}

#[test]
fn disjoint_preprocessor_compile_envs_do_not_cancel_checked_receiver() {
    use hir::HirDatabase;

    let (db, id) = setup_at(
        CLIENT_COMMON_MODULE,
        "Процедура Сменить(П)\n\
         \tП = 1;\n\
         КонецПроцедуры\n\
         Процедура Тест(Х) Экспорт\n\
         \tЕсли ТипЗнч(Х) = Тип(\"Структура\") Тогда\n\
         #Если ТонкийКлиент Тогда\n\
         \t\tСменить(Х);\n\
         #КонецЕсли\n\
         #Если ВебКлиент Тогда\n\
         \t\tХ.НесуществующийМетод();\n\
         #КонецЕсли\n\
         \tКонецЕсли;\n\
         КонецПроцедуры\n",
    );
    assert!(
        db.infer(id).diagnostics.iter().any(|(_, d)| matches!(
            d,
            hir::InferenceDiagnostic::UnresolvedMethodCall {
                method_name,
                receiver_name,
                ..
            } if method_name.as_str() == "НесуществующийМетод"
                && receiver_name.as_str() == "Структура"
        )),
        "a write in #Если ТонкийКлиент must not cancel checked-receiver narrowing in #Если ВебКлиент"
    );
}

#[test]
fn disjoint_preprocessor_compile_envs_do_not_cancel_cfg_narrowing() {
    use ide_db::base_db::RootQueryDb;

    let text = "Процедура Сменить(П)\n\
                \tП = 1;\n\
                КонецПроцедуры\n\
                Процедура Тест(Х) Экспорт\n\
                \tЕсли ТипЗнч(Х) = Тип(\"Структура\") Тогда\n\
                #Если ТонкийКлиент Тогда\n\
                \t\tСменить(Х);\n\
                #КонецЕсли\n\
                #Если ВебКлиент Тогда\n\
                \t\tА = Х;\n\
                #КонецЕсли\n\
                \tКонецЕсли;\n\
                КонецПроцедуры\n";
    let (db, id) = setup_at(CLIENT_COMMON_MODULE, text);
    let marker = "А = Х;";
    let start = text.find(marker).expect("marker") + "А = ".len();
    let node = db
        .parse(id)
        .syntax_node()
        .descendants()
        .find(|n| {
            n.kind() == syntax::SyntaxKind::EXPR
                && n.text() == "Х"
                && usize::from(n.text_range().start()) == start
        })
        .expect("Х expression");
    let ty = hir::Semantics::new(&db).type_of_expr(id, &node);
    assert!(
        matches!(hir::Type::from_id(&db, id, ty).kind(), hir::TypeKind::Structure(_)),
        "a write in #Если ТонкийКлиент must not cancel CFG narrowing in #Если ВебКлиент"
    );
}

#[test]
fn ordinary_form_object_export_shadows_platform_type_ctor_call() {
    let (db, id) = setup_at_with(
        TYPED_ORDINARY_FORM_MODULE,
        "Процедура Тест()\nА = Тип(\"УправляемаяФорма\");\nКонецПроцедуры",
        &[(DATA_PROCESSOR_OBJECT_MODULE, "Функция Тип(Имя) Экспорт\nВозврат Имя;\nКонецФункции")],
    );
    let bodies = db.module_bodies(ModuleId::new(id));
    let (key, body) = bodies.iter_bodies().next().expect("method body");
    let r = hir::infer_owner(&db, id, DefWithBodyId::Method(key));
    let call = body.exprs_iter().find(|(_, e)| matches!(e, Expr::Call { .. })).unwrap().0;
    assert!(
        !r.is_platform_type_ctor_call(call),
        "ordinary form object export Тип must shadow platform Тип() fact"
    );

    for cond in ["ВнешнееСоединение", "ВебКлиент"] {
        let (db2, id2) = setup_at_with(
            TYPED_ORDINARY_FORM_MODULE,
            "Процедура Тест()\nА = Тип(\"УправляемаяФорма\");\nКонецПроцедуры",
            &[(
                DATA_PROCESSOR_OBJECT_MODULE,
                &format!(
                    "#Если {cond} Тогда\nФункция Тип(Имя) Экспорт\nВозврат Имя;\nКонецФункции\n#КонецЕсли"
                ),
            )],
        );
        let bodies2 = db2.module_bodies(ModuleId::new(id2));
        let (key2, body2) = bodies2.iter_bodies().next().expect("method body");
        let r2 = hir::infer_owner(&db2, id2, DefWithBodyId::Method(key2));
        let call2 = body2.exprs_iter().find(|(_, e)| matches!(e, Expr::Call { .. })).unwrap().0;
        assert!(
            r2.is_platform_type_ctor_call(call2),
            "object export under #Если {cond} does not run in ordinary form and must not shadow Тип()"
        );
    }

    for form_path in [form_module("ФормаСпискаСТипом"), UNTYPED_ORDINARY_FORM_MODULE.to_string()]
    {
        let (db3, id3) =
            setup_at(&form_path, "Процедура Тест()\nП = Новый(Тип(\"Почта\"));\nКонецПроцедуры");
        let bodies3 = db3.module_bodies(ModuleId::new(id3));
        let (key3, body3) = bodies3.iter_bodies().next().expect("method body");
        let r3 = hir::infer_owner(&db3, id3, DefWithBodyId::Method(key3));
        let call3 = body3.exprs_iter().find(|(_, e)| matches!(e, Expr::Call { .. })).unwrap().0;
        assert!(
            r3.is_platform_type_ctor_call(call3),
            "ordinary form {form_path} without shadowing export must still prove platform Тип()"
        );
    }

    let (db4, id4) = setup_at_with(
        &form_module("ФормаНабораРегистра"),
        "Процедура Тест()\nА = Тип(\"УправляемаяФорма\");\nКонецПроцедуры",
        &[(REGISTER_RECORD_SET_MODULE, "Функция Тип(Имя) Экспорт\nВозврат Имя;\nКонецФункции")],
    );
    let bodies4 = db4.module_bodies(ModuleId::new(id4));
    let (key4, body4) = bodies4.iter_bodies().next().expect("method body");
    let r4 = hir::infer_owner(&db4, id4, DefWithBodyId::Method(key4));
    let call4 = body4.exprs_iter().find(|(_, e)| matches!(e, Expr::Call { .. })).unwrap().0;
    assert!(
        !r4.is_platform_type_ctor_call(call4),
        "record-set export Тип on ordinary register form must shadow platform Тип()"
    );
}
