//! A page of the installed help that shows a call as `()` must not make the analyzer reject the
//! arguments the platform accepts.

#[path = "support/partial_platform_help.rs"]
mod partial_platform_help;

use bsl_platform::{install_platform_help, InstallOutcome};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::{RootDatabaseImpl, SalsaProvider};
use ide_diagnostics::{DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};
use vfs::{FileId, FileSet, VfsPath};

fn argument_count_messages(arguments: &str) -> Vec<String> {
    let source = format!(
        "Функция ПроверитьXML() Экспорт\n    \
         Возврат ОбработкаСтрокиXML.НайтиНедопустимыеСимволыXML({arguments});\nКонецФункции\n"
    );
    let mut db = RootDatabaseImpl::new();
    let file_id = FileId::from_raw(0);
    let mut files = FileSet::default();
    files.insert(file_id, VfsPath::new("/test.bsl".to_string()));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(files));
    db.set_file_source_root(file_id, SourceRootId(0));
    db.set_file_text(file_id, &source);

    let provider = SalsaProvider::new(&db, None);
    let config = DiagnosticsConfig::default();
    let ctx = DiagnosticsContext::new(&config, file_id, &provider);
    ide_diagnostics::diagnostics(&ctx)
        .into_iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::MismatchedArgCount)
        .map(|diagnostic| diagnostic.message)
        .collect()
}

#[test]
fn a_call_shown_without_parameters_takes_the_arguments_of_the_function_of_its_name() {
    assert_eq!(
        install_platform_help(partial_platform_help::empty_xml_character_search_signature()),
        Ok(InstallOutcome::Installed)
    );

    assert_eq!(argument_count_messages("\"ABC\""), Vec::<String>::new());
    assert_eq!(argument_count_messages("\"ABC\", 1"), Vec::<String>::new());
    assert_eq!(argument_count_messages("").len(), 1, "the string is required");
}
