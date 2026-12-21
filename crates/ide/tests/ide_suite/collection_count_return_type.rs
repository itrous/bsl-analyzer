//! A collection's `Количество` is a number even where the extracted record
//! carries no return type, so it fits a numeric parameter.
//!
//! Checked on 8.3.17.1549 and 8.3.27.2214: `ТипЗнч(ПолучитьОкна().Количество())`
//! is `Число`.

use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use ide_diagnostics::{DiagnosticCode, DiagnosticsConfig};
use vfs::{FileId, FileSet, VfsPath};

fn setup(code: &str) -> (RootDatabaseImpl, FileId) {
    let mut db = RootDatabaseImpl::new();
    let file_id = FileId(0);
    let mut file_set = FileSet::default();
    file_set.insert(file_id, VfsPath::new("/test.bsl"));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(file_id, SourceRootId(0));
    db.set_file_text(file_id, code);
    (db, file_id)
}

/// `(line, message)` of every `TypeMismatch`, lines 0-based.
fn type_mismatch_findings(code: &str) -> Vec<(usize, String)> {
    let (db, file_id) = setup(code);
    let mut found: Vec<(usize, String)> =
        ide_diagnostics::file_diagnostics(&db, file_id, &DiagnosticsConfig::all_enabled())
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::TypeMismatch)
            .map(|d| (code[..usize::from(d.range.start())].matches('\n').count(), d.message))
            .collect();
    found.sort();
    found
}

#[test]
fn window_count_fits_a_numeric_parameter() {
    let code = "\
Процедура Тест()
    Окна = ПолучитьОкна();
    Сколько = Окна.Количество();
    Текст = Лев(\"абвгде\", Сколько);
КонецПроцедуры
";
    assert_eq!(type_mismatch_findings(code), Vec::<(usize, String)>::new());
}

#[test]
fn the_collection_itself_is_still_not_a_number() {
    // Control: a real mismatch is still reported.
    let code = "\
Процедура Тест()
    Окна = ПолучитьОкна();
    Сколько = Окна.Количество();
    Текст = Лев(\"абвгде\", Окна);
КонецПроцедуры
";
    let findings = type_mismatch_findings(code);
    assert!(!findings.is_empty(), "{findings:?}");
}

#[test]
fn array_count_fits_a_numeric_parameter() {
    // Control: the same shape over a collection the corpus already types is clean.
    let code = "\
Процедура Тест()
    Значения = Новый Массив;
    Сколько = Значения.Количество();
    Текст = Лев(\"абвгде\", Сколько);
КонецПроцедуры
";
    assert_eq!(type_mismatch_findings(code), Vec::<(usize, String)>::new());
}
