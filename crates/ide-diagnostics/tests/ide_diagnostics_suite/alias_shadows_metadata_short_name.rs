//! A declared source alias shadows the short name of an unaliased metadata table.
//!
//! `Справочник.Элемент1` and `РегистрСведений.Элемент1` share the short name `Элемент1`. A
//! subquery aliased `КАК Элемент1` and the register joined without an alias therefore compete
//! for `Элемент1.Ссылка`: the platform binds it to the alias, and the register (which has only
//! dimensions, no `Ссылка`) must not take it over. The configuration is synthetic and staged on
//! disk, so no installed platform is needed. The scope control (an alias of a subquery does not
//! reach the outer query) lives next to the scope itself, in `sdbl-hir`: the checker stays silent
//! on an unknown qualifier when a source is a subquery, so no diagnostic could tell a leaked alias
//! from a missing one.

use std::path::Path;

use ide_diagnostics::{DiagnosticCode, DiagnosticsConfig};

const HEADER: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:cfg="http://v8.1c.ru/8.1/data/enterprise/current-config" version="2.20">"#;

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().expect("fixture file has a parent"))
        .expect("create fixture directory");
    std::fs::write(path, text).expect("write fixture file");
}

fn stage(root: &Path) {
    write(
        root,
        "Configuration.xml",
        &format!(
            r#"{HEADER}
    <Configuration uuid="88100000-0000-0000-0000-000000000001">
        <Properties><Name>Синтетика</Name></Properties>
        <ChildObjects>
            <Catalog>Элемент1</Catalog>
            <InformationRegister>Элемент1</InformationRegister>
        </ChildObjects>
    </Configuration>
</MetaDataObject>"#
        ),
    );
    write(
        root,
        "Catalogs/Элемент1.xml",
        &format!(
            r#"{HEADER}
    <Catalog uuid="88101000-0000-0000-0000-000000000001">
        <Properties><Name>Элемент1</Name></Properties>
    </Catalog>
</MetaDataObject>"#
        ),
    );
    write(
        root,
        "InformationRegisters/Элемент1.xml",
        &format!(
            r#"{HEADER}
    <InformationRegister uuid="88102000-0000-0000-0000-000000000001">
        <Properties>
            <Name>Элемент1</Name>
            <InformationRegisterPeriodicity>Nonperiodical</InformationRegisterPeriodicity>
            <WriteMode>Independent</WriteMode>
        </Properties>
        <ChildObjects>
            <Dimension uuid="88102000-0000-0000-0000-000000000002"><Properties><Name>Объект</Name><Type><v8:Type>cfg:CatalogRef.Элемент1</v8:Type></Type></Properties></Dimension>
        </ChildObjects>
    </InformationRegister>
</MetaDataObject>"#
        ),
    );
}

/// The measured shape: a subquery alias, a register joined without an alias, and the alias's
/// fields read in the select list and in `УПОРЯДОЧИТЬ ПО`. `{ALIAS}` is the only moving part.
fn query(alias: &str) -> String {
    format!(
        "ВЫБРАТЬ
	{alias}.ПометкаУдаления КАК ПометкаУдаления,
	{alias}.Ссылка КАК Элемент,
	         ВЫБОР КОГДА РегистрСведений.Элемент1.Объект ЕСТЬ НЕ NULL ТОГДА Истина ИНАЧЕ Ложь КОНЕЦ КАК Признак
         ИЗ
	(ВЫБРАТЬ Справочник.Элемент1.Ссылка КАК Ссылка, Справочник.Элемент1.ПометкаУдаления КАК ПометкаУдаления
	         ИЗ Справочник.Элемент1) КАК {alias}
         ЛЕВОЕ СОЕДИНЕНИЕ РегистрСведений.Элемент1
         ПО {alias}.Ссылка = РегистрСведений.Элемент1.Объект
         УПОРЯДОЧИТЬ ПО {alias}.Ссылка"
    )
}

fn all_findings(text: &str) -> Vec<(String, String)> {
    let dir = stdx::test_temp::tempdir().expect("temp dir");
    stage(dir.path());
    let configuration = bsl_metadata::load_from_directory(dir.path()).expect("the fixture loads");
    ide_diagnostics::validate_query_text(
        &DiagnosticsConfig::all_enabled(),
        Some(&configuration),
        text,
    )
    .into_iter()
    .map(|d| (d.code.as_str().to_string(), d.message))
    .collect()
}

fn unknown_fields(text: &str) -> Vec<String> {
    let dir = stdx::test_temp::tempdir().expect("temp dir");
    stage(dir.path());
    let configuration = bsl_metadata::load_from_directory(dir.path()).expect("the fixture loads");
    ide_diagnostics::validate_query_text(
        &DiagnosticsConfig::all_enabled(),
        Some(&configuration),
        text,
    )
    .into_iter()
    .filter(|d| d.code == DiagnosticCode::UnknownFieldInQuery)
    .map(|d| d.message)
    .collect()
}

#[test]
fn a_subquery_alias_equal_to_a_joined_register_short_name_is_not_replaced_by_it() {
    let found = all_findings(&query("Элемент1"));
    assert!(
        !found.iter().any(|(code, _)| code == DiagnosticCode::UnknownFieldInQuery.as_str()
            || code == DiagnosticCode::DuplicateAliasInQuery.as_str()),
        "the alias owns the name and nothing is duplicated, got {found:?}"
    );
}

#[test]
fn the_same_query_with_the_alias_renamed_is_clean_too() {
    let found = all_findings(&query("Выборка"));
    assert!(
        !found.iter().any(|(code, _)| code == DiagnosticCode::UnknownFieldInQuery.as_str()
            || code == DiagnosticCode::DuplicateAliasInQuery.as_str()),
        "no collision at all, got {found:?}"
    );
}

#[test]
fn a_field_the_aliased_source_lacks_is_still_reported() {
    // Same alias collision, but the alias now names the catalog itself: `НетТакого` is on
    // neither the catalog nor the register, so it must be reported against the alias.
    let text = "ВЫБРАТЬ Элемент1.НетТакого КАК Поле                 ИЗ Справочник.Элемент1 КАК Элемент1                 ЛЕВОЕ СОЕДИНЕНИЕ РегистрСведений.Элемент1 ПО Элемент1.Ссылка = РегистрСведений.Элемент1.Объект";
    let found = unknown_fields(text);
    assert!(
        found.iter().any(|m| m.contains("НетТакого")),
        "the rule must still bite on the alias, got {found:?}"
    );
}
