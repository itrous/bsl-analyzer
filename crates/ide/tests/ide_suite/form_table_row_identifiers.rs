//! `CurrentRow` and `SelectedRows` of a form table bound to a tabular section
//! are row identifiers: passing them to `НайтиПоИдентификатору` and assigning
//! `ПолучитьИдентификатор()` to the current row is correct code.

use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use ide_diagnostics::{Diagnostic, DiagnosticCode, DiagnosticsConfig};
use vfs::{FileId, FileSet, VfsPath};

const NS: &str = r#"xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:cfg="http://v8.1c.ru/8.1/data/enterprise/current-config" version="2.10""#;

const FORM_MODULE: &str = "Catalogs/Справочник1/Forms/Форма/Ext/Form/Module.bsl";

/// All diagnostics reported for a form module with `body`.
fn diagnostics(body: &str) -> Vec<Diagnostic> {
    let temp = stdx::test_temp::tempdir().expect("tempdir");
    let write = |rel: &str, text: &str| {
        let path = temp.path().join(rel);
        std::fs::create_dir_all(path.parent().expect("parent directory"))
            .expect("create fixture directory");
        std::fs::write(path, text).expect("write fixture file");
    };
    write(
        "Configuration.xml",
        &format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject {NS}>
    <Configuration uuid="11111111-1111-1111-1111-111111111111">
        <Properties><Name>Конфигурация1</Name></Properties>
        <ChildObjects><Catalog>Справочник1</Catalog></ChildObjects>
    </Configuration>
</MetaDataObject>"#
        ),
    );
    write(
        "Catalogs/Справочник1.xml",
        &format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject {NS}>
    <Catalog uuid="22222222-2222-2222-2222-222222222222">
        <Properties><Name>Справочник1</Name></Properties>
        <ChildObjects>
            <TabularSection uuid="33333333-3333-3333-3333-333333333333">
                <Properties><Name>Товары</Name></Properties>
                <ChildObjects/>
            </TabularSection>
            <Form>Форма</Form>
        </ChildObjects>
    </Catalog>
</MetaDataObject>"#
        ),
    );
    write(
        "Catalogs/Справочник1/Forms/Форма/Ext/Form.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:cfg="http://v8.1c.ru/8.1/data/enterprise/current-config" version="2.10">
    <ChildItems>
        <Table name="Товары" id="1">
            <DataPath>Объект.Товары</DataPath>
        </Table>
    </ChildItems>
    <Attributes>
        <Attribute name="Объект" id="1">
            <Type><v8:Type>cfg:CatalogObject.Справочник1</v8:Type></Type>
            <MainAttribute>true</MainAttribute>
        </Attribute>
    </Attributes>
</Form>"#,
    );
    let text = format!("&НаКлиенте\nПроцедура Тест()\n{body}КонецПроцедуры\n");
    write(FORM_MODULE, &text);

    let mut db = RootDatabaseImpl::new();
    let file_id = FileId(0);
    let mut file_set = FileSet::default();
    let module = temp.path().join(FORM_MODULE);
    file_set.insert(file_id, VfsPath::new(module.to_string_lossy().as_ref()));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(file_id, SourceRootId(0));
    db.set_file_text(file_id, &text);
    db.set_all_config_paths(vec![(None, temp.path().to_path_buf())], None);

    ide_diagnostics::file_diagnostics(&db, file_id, &DiagnosticsConfig::default())
}

fn by_code(diags: &[Diagnostic], code: DiagnosticCode) -> Vec<&str> {
    diags.iter().filter(|d| d.code == code).map(|d| d.message.as_str()).collect()
}

#[test]
fn row_identifiers_of_a_bound_table_are_not_reported() {
    let diags = diagnostics(
        "    СтрокаТЧ = Объект.Товары.Добавить();
    Элементы.Товары.ТекущаяСтрока = СтрокаТЧ.ПолучитьИдентификатор();
    Для Каждого Идентификатор Из Элементы.Товары.ВыделенныеСтроки Цикл
        СтрокаТЧ = Объект.Товары.НайтиПоИдентификатору(Идентификатор);
    КонецЦикла;
    СтрокаТЧ = Объект.Товары.НайтиПоИдентификатору(Элементы.Товары.ТекущаяСтрока);
    СтрокаТЧ = Объект.Товары.НайтиПоИдентификатору(Items.Товары.CurrentRow);
    Элементы.Товары.ТекущаяСтрока = Неопределено;
",
    );
    assert_eq!(by_code(&diags, DiagnosticCode::TypeMismatch), Vec::<&str>::new());
    // Unguarded `CurrentRow` may be `Undefined` when no row is selected, so the
    // two direct `НайтиПоИдентификатору` calls emit only the weak hint.
    assert_eq!(by_code(&diags, DiagnosticCode::PossiblyUndefinedValue).len(), 2);
}

#[test]
fn guarded_current_row_local_has_no_possibly_undefined_hint() {
    let diags = diagnostics(
        "    Идентификатор = Элементы.Товары.ТекущаяСтрока;
    Если Идентификатор <> Неопределено Тогда
        СтрокаТЧ = Объект.Товары.НайтиПоИдентификатору(Идентификатор);
    КонецЕсли;
",
    );
    assert_eq!(by_code(&diags, DiagnosticCode::TypeMismatch), Vec::<&str>::new());
    assert_eq!(by_code(&diags, DiagnosticCode::PossiblyUndefinedValue), Vec::<&str>::new());
}

#[test]
fn incompatible_assignment_to_current_row_reports_type_mismatch() {
    let diags = diagnostics(
        "    СтрокаТЧ = Объект.Товары.Добавить();
    Элементы.Товары.ТекущаяСтрока = СтрокаТЧ;
    Элементы.Товары.ТекущаяСтрока = \"не идентификатор\";
",
    );
    assert_eq!(by_code(&diags, DiagnosticCode::TypeMismatch).len(), 2);
}
