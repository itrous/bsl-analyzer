//! `глПеременная.Метод()`, where `глПеременная` is an exported variable of the
//! managed application module.
//!
//! Such a variable is a global of every client module of the configuration, and its
//! value is untyped, so a method called through it is not something inference can
//! judge. Server code does not see it: there the read itself is reported as unavailable.

use hir::{HirDatabase, InferenceDiagnostic};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use std::path::PathBuf;
use vfs::{FileId, VfsPath};

fn designer_fixture_path() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer"))
}

const APPLICATION_MODULE: &str = "Ext/ManagedApplicationModule.bsl";
const APPLICATION_MODULE_TEXT: &str = "Перем глМояПеременная Экспорт;\n\
                                       Перем глНастройки Экспорт;\n\n\
                                       Процедура ПроцедураПриложения() Экспорт\n\
                                       КонецПроцедуры\n";

/// Every body that enters the global context of the designer fixture, so the user
/// global surface is complete and a miss is a proven absence. The application
/// module is given the exported variables under test.
const GLOBAL_SURFACE: &[&str] = &[
    "CommonModules/ГлобальныйСерверныйМодуль/Ext/Module.bsl",
    APPLICATION_MODULE,
    "Ext/ExternalConnectionModule.bsl",
    "Ext/SessionModule.bsl",
];

const CLIENT_COMMON_MODULE: &str = "CommonModules/КлиентскийОбщийМодуль/Ext/Module.bsl";
const SERVER_COMMON_MODULE: &str = "CommonModules/ПервыйОбщийМодуль/Ext/Module.bsl";
const FORM_MODULE: &str = "DataProcessors/ТестоваяОбработка/Forms/Форма/Ext/Form/Module.bsl";

fn setup_at(relative: &str, text: &str) -> (RootDatabaseImpl, FileId) {
    let path = designer_fixture_path().join(relative);
    let file_id = FileId::from_raw(1);
    let mut db = RootDatabaseImpl::new();
    let mut file_set = vfs::FileSet::default();
    file_set.insert(file_id, VfsPath::new(path.to_string_lossy().to_string()));

    let mut extra = Vec::new();
    for (index, global) in GLOBAL_SURFACE.iter().enumerate() {
        let global_path = designer_fixture_path().join(global);
        let text = if *global == APPLICATION_MODULE {
            APPLICATION_MODULE_TEXT.to_string()
        } else {
            std::fs::read_to_string(&global_path).expect("read global-surface fixture body")
        };
        let global_id = FileId::from_raw(100 + index as u32);
        file_set.insert(global_id, VfsPath::new(global_path.to_string_lossy().to_string()));
        extra.push((global_id, text));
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

/// `receiver.method` of every unresolved method call, in source order.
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

fn unavailable_names(db: &RootDatabaseImpl, file_id: FileId) -> Vec<String> {
    db.infer(file_id)
        .diagnostics
        .iter()
        .filter_map(|(_, diag)| match diag {
            InferenceDiagnostic::UnavailableInEnvironment { name, .. } => {
                Some(name.as_str().to_string())
            }
            _ => None,
        })
        .collect()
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

const CALLS_THROUGH_VARIABLES: &str = "Процедура Тест() Экспорт\n    \
                                       глМояПеременная.Метод();\n    \
                                       глНастройки.Вставить(\"Ключ\", 1);\n    \
                                       Значение = глНастройки.Получить(\"Ключ\");\n\
                                       КонецПроцедуры\n";

#[test]
fn a_call_through_an_application_variable_is_silent_in_a_client_common_module() {
    let (db, file_id) = setup_at(CLIENT_COMMON_MODULE, CALLS_THROUGH_VARIABLES);
    assert!(
        unresolved_method_calls(&db, file_id).is_empty(),
        "an exported application-module variable is a client global: {:?}",
        unresolved_method_calls(&db, file_id)
    );
    assert!(unavailable_names(&db, file_id).is_empty(), "{:?}", unavailable_names(&db, file_id));
}

#[test]
fn a_call_through_an_application_variable_is_silent_in_a_client_form_procedure() {
    let text = "&НаКлиенте\nПроцедура Тест()\n    глМояПеременная.Метод();\n    \
                глНастройки.Вставить(\"Ключ\", 1);\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(FORM_MODULE, text);
    assert!(
        unresolved_method_calls(&db, file_id).is_empty(),
        "an exported application-module variable is a client global: {:?}",
        unresolved_method_calls(&db, file_id)
    );
}

/// Server code does not see the variable. The call is not reported as an unresolved
/// receiver; the read of the variable is reported as unavailable on the server.
#[test]
fn an_application_variable_is_unavailable_in_a_server_common_module() {
    let (db, file_id) = setup_at(SERVER_COMMON_MODULE, CALLS_THROUGH_VARIABLES);
    assert!(
        unresolved_method_calls(&db, file_id).is_empty(),
        "{:?}",
        unresolved_method_calls(&db, file_id)
    );
    assert_eq!(
        unavailable_names(&db, file_id),
        vec!["глМояПеременная".to_string(), "глНастройки".to_string(), "глНастройки".to_string()]
    );
}

/// A misspelled variable is not an application export and is still reported, and
/// so is a bare call to a name the application module does not export.
#[test]
fn a_misspelled_receiver_and_an_undeclared_bare_call_are_still_reported() {
    let text = "Процедура Тест() Экспорт\n    глМояПеремення.Метод();\n    \
                ПроцедураПриложения();\n    ПроцедураПрилжения();\nКонецПроцедуры\n";
    let (db, file_id) = setup_at(CLIENT_COMMON_MODULE, text);
    assert_eq!(unresolved_method_calls(&db, file_id), vec!["глМояПеремення.Метод".to_string()]);
    assert_eq!(absent_bare_calls(&db, file_id), vec!["ПроцедураПрилжения".to_string()]);
}

#[test]
fn an_argumentless_call_cancels_narrowing_of_an_application_module_variable() {
    use ide_db::base_db::RootQueryDb;

    let text = "Процедура Тест() Экспорт\n\
                \tЕсли ТипЗнч(глНастройки) = Тип(\"Структура\") Тогда\n\
                \t\tПроцедураПриложения();\n\
                \t\tА = глНастройки.ВГраница();\n\
                \t\tБ = глНастройки;\n\
                \tКонецЕсли;\n\
                КонецПроцедуры\n";
    let (db, file_id) = setup_at(CLIENT_COMMON_MODULE, text);
    assert!(
        unresolved_method_calls(&db, file_id).is_empty(),
        "an argumentless call can overwrite an exported application-module variable: {:?}",
        unresolved_method_calls(&db, file_id)
    );
    let marker = "Б = глНастройки;";
    let start = text.find(marker).expect("marker") + "Б = ".len();
    let node = db
        .parse(file_id)
        .syntax_node()
        .descendants()
        .find(|n| {
            n.kind() == syntax::SyntaxKind::EXPR
                && n.text() == "глНастройки"
                && usize::from(n.text_range().start()) == start
        })
        .expect("глНастройки expression");
    let ty = hir::Semantics::new(&db).type_of_expr(file_id, &node);
    assert!(
        !matches!(hir::Type::from_id(&db, file_id, ty).kind(), hir::TypeKind::Structure(_)),
        "CFG narrowing must drop Структура on an application-module variable after a call"
    );
}

#[test]
fn assigned_application_module_export_stays_global_variable_in_completion() {
    let prefix = "Процедура Тест()\nглМояПеременная = 1;\nСообщить(глМоя";
    let (db, id) = setup_at(CLIENT_COMMON_MODULE, &format!("{prefix});\nКонецПроцедуры\n"));
    let items = ide::Analysis::from_database(db).completions(
        id,
        prefix.len() as u32,
        None,
        ide::Locale::Ru,
    );
    let item = items
        .iter()
        .find(|i| i.label == "глМояПеременная")
        .expect("exported application variable must be offered");
    assert_eq!(item.kind, ide::CompletionItemKind::Variable);
    assert_eq!(item.detail.as_deref(), Some("Глобальная переменная приложения"));
}

#[test]
fn assigned_application_module_export_in_managed_form_stays_global_variable() {
    let prefix = "&НаКлиенте\nПроцедура Тест()\nглМояПеременная = 1;\nСообщить(глМоя";
    let (db, id) = setup_at(FORM_MODULE, &format!("{prefix});\nКонецПроцедуры\n"));
    let items = ide::Analysis::from_database(db).completions(
        id,
        prefix.len() as u32,
        None,
        ide::Locale::Ru,
    );
    let item = items
        .iter()
        .find(|i| i.label == "глМояПеременная")
        .expect("exported application variable must be offered in managed form");
    assert_eq!(item.kind, ide::CompletionItemKind::Variable);
    assert_eq!(item.detail.as_deref(), Some("Глобальная переменная приложения"));
}

#[test]
fn application_module_export_stays_non_local_despite_loop_var_in_other_preproc_branch() {
    let (db, id) = setup_at(
        "DataProcessors/ТестоваяОбработка/Forms/БезМетаданных/Ext/Form/Module.bsl",
        "#Если ТонкийКлиент Тогда\nглНастройки = 1;\nСообщить(глНастройки);\n#Иначе\nДля глНастройки = 1 По 2 Цикл\nКонецЦикла;\n#КонецЕсли\n",
    );
    let routed = hir::infer_owner(&db, id, hir::DefWithBodyId::ModuleCode);
    let target = routed.implicit_locals()["глнастройки"].first_assignment;
    assert!(!hir::is_implicit_local_write(&routed, target));
}

#[test]
fn application_module_export_rebound_by_call_skips_readonly_diagnostic() {
    let (db, id) = setup_at(
        CLIENT_COMMON_MODULE,
        "Функция ПолучитьОбъектДляТеста()\n\
         \tВозврат Справочники.Справочник1.СоздатьЭлемент();\n\
         КонецФункции\n\
         Процедура ПодменитьНастройки()\n\
         \tглНастройки = Новый Структура(\"Ссылка\");\n\
         КонецПроцедуры\n\
         Процедура Тест() Экспорт\n\
         \tглНастройки = ПолучитьОбъектДляТеста();\n\
         \tПодменитьНастройки();\n\
         \tглНастройки.Ссылка = \"А\";\n\
         КонецПроцедуры\n",
    );
    assert_eq!(
        db.infer(id)
            .diagnostics
            .iter()
            .filter(|(_, d)| matches!(d, InferenceDiagnostic::ReadOnlyPropertyAssignment { .. }))
            .count(),
        0
    );
}
