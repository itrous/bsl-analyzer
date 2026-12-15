//! Silent gaps of the static query check: a reference walked through a temporary-table column,
//! a `ЗНАЧЕНИЕ` argument naming a missing value, and a missing tabular section as a source.
//! Each rule has a legal near-twin that has to stay silent.

use std::sync::Arc;

use bsl_metadata::metadata_object::{EnumValue, PredefinedItem};
use bsl_metadata::tabular_section::{TabularSection, TabularSectionAttribute};
use bsl_metadata::{Attribute, AttributeType, Configuration, MdoType, MetadataObject};

use crate::diagnostics::SdblDiagnostic;
use crate::lower::lower_sdbl_to_hir;

fn config() -> Configuration {
    let mut config = Configuration::new("TestConfig");

    let mut projects = MetadataObject::new(MdoType::Catalog, "Проекты");
    projects.add_attribute(Attribute {
        name: "Статус".to_string(),
        name_en: None,
        attr_type: AttributeType::String { length: Some(20) },
    });
    projects.predefined_read = true;
    projects.predefined_items =
        vec![PredefinedItem {
            name: "Основной".to_string(), name_en: None, uuid: "1".to_string()
        }];
    config.add_metadata_object(projects);

    let mut tasks = MetadataObject::new(MdoType::Catalog, "Задачи");
    tasks.add_attribute(Attribute {
        name: "Проект".to_string(),
        name_en: None,
        attr_type: AttributeType::Ref {
            mdo_type: MdoType::Catalog, name: "Проекты".to_string()
        },
    });
    let nil = *TabularSection::new(Default::default(), "temp").uuid();
    let mut section = TabularSection::new(nil, "Трудозатраты");
    section.set_attributes(vec![TabularSectionAttribute::new(
        nil,
        "Часы",
        AttributeType::Number { precision: 10, scale: 2 },
    )]);
    tasks.add_tabular_section(section);
    config.add_metadata_object(tasks);

    let mut kinds = MetadataObject::new(MdoType::Enum, "ВидыЗадач");
    kinds.enum_values =
        vec![EnumValue { name: "Ошибка".to_string(), name_en: None, uuid: "1".to_string() }];
    config.add_metadata_object(kinds);
    config.add_metadata_object(MetadataObject::new(MdoType::Enum, "ПустоеПеречисление"));

    config
}

fn diagnostics(query: &str) -> Vec<SdblDiagnostic> {
    let ast = parser::parse_sdbl(query);
    let package = lower_sdbl_to_hir(&ast, Some(Arc::new(config())));
    package.all_diagnostics().cloned().collect()
}

fn unknown_fields(query: &str) -> Vec<(String, String)> {
    diagnostics(query)
        .into_iter()
        .filter_map(|d| match d {
            SdblDiagnostic::UnknownField { table_name, field_name, .. } => {
                Some((table_name, field_name))
            }
            _ => None,
        })
        .collect()
}

fn missing_sources(query: &str) -> Vec<String> {
    diagnostics(query)
        .into_iter()
        .filter_map(|d| match d {
            SdblDiagnostic::QueryToMissingMetadata { table_name, .. } => Some(table_name),
            _ => None,
        })
        .collect()
}

fn unknown_values(query: &str) -> Vec<(String, String)> {
    diagnostics(query)
        .into_iter()
        .filter_map(|d| match d {
            SdblDiagnostic::UnknownPredefinedValue { object_name, value_name, .. } => {
                Some((object_name, value_name))
            }
            _ => None,
        })
        .collect()
}

fn through_temp_table(copy: &str, read: &str) -> String {
    format!(
        "ВЫБРАТЬ {copy} КАК Проект ПОМЕСТИТЬ ВТ ИЗ Справочник.Задачи КАК Т;\n\
         ВЫБРАТЬ {read} КАК Результат ИЗ ВТ КАК Б"
    )
}

#[test]
fn a_missing_field_behind_a_reference_column_of_a_temporary_table_is_reported() {
    assert_eq!(
        unknown_fields(&through_temp_table("Т.Проект", "Б.Проект.НетТакогоПоля")),
        [("Справочник.Проекты".to_string(), "НетТакогоПоля".to_string())]
    );
}

#[test]
fn a_declared_field_behind_a_reference_column_of_a_temporary_table_is_silent() {
    for field in ["Статус"] {
        assert_eq!(
            unknown_fields(&through_temp_table("Т.Проект", &format!("Б.Проект.{field}"))),
            [],
            "{field}"
        );
    }
}

#[test]
fn the_same_text_over_a_metadata_table_is_reported_as_before() {
    assert_eq!(
        unknown_fields("ВЫБРАТЬ Т.Проект.НетТакогоПоля КАК П ИЗ Справочник.Задачи КАК Т"),
        [("Справочник.Проекты".to_string(), "НетТакогоПоля".to_string())]
    );
}

#[test]
fn the_column_keeps_its_provenance_through_a_second_temporary_table() {
    let query = "ВЫБРАТЬ Т.Проект КАК Проект ПОМЕСТИТЬ ВТ1 ИЗ Справочник.Задачи КАК Т;\n\
                 ВЫБРАТЬ А.Проект КАК Проект ПОМЕСТИТЬ ВТ2 ИЗ ВТ1 КАК А;\n\
                 ВЫБРАТЬ Б.Проект.НетТакогоПоля КАК П ИЗ ВТ2 КАК Б";
    assert_eq!(
        unknown_fields(query),
        [("Справочник.Проекты".to_string(), "НетТакогоПоля".to_string())]
    );
}

#[test]
fn a_column_typed_by_an_expression_is_not_walked() {
    let copy = "ВЫРАЗИТЬ(Т.Проект КАК Справочник.Проекты)";
    assert_eq!(unknown_fields(&through_temp_table(copy, "Б.Проект.НетТакогоПоля")), []);
}

#[test]
fn a_column_of_a_union_temporary_table_is_not_walked() {
    let query = "ВЫБРАТЬ Т.Проект КАК Проект ПОМЕСТИТЬ ВТ ИЗ Справочник.Задачи КАК Т\n\
                 ОБЪЕДИНИТЬ ВСЕ\n\
                 ВЫБРАТЬ Т.Проект ИЗ Справочник.Задачи КАК Т;\n\
                 ВЫБРАТЬ Б.Проект.НетТакогоПоля КАК П ИЗ ВТ КАК Б";
    assert_eq!(unknown_fields(query), []);
}

#[test]
fn a_missing_enum_value_is_reported_and_an_existing_one_is_not() {
    let missing = "ВЫБРАТЬ 1 КАК Ч ИЗ Справочник.Задачи КАК Т ГДЕ Т.Ссылка = ЗНАЧЕНИЕ(Перечисление.ВидыЗадач.Услуга)";
    assert_eq!(
        unknown_values(missing),
        [("Перечисление.ВидыЗадач".to_string(), "Услуга".to_string())]
    );
    let present = missing.replace("Услуга", "Ошибка");
    assert_eq!(unknown_values(&present), []);
    let empty_ref = missing.replace("Услуга", "ПустаяСсылка");
    assert_eq!(unknown_values(&empty_ref), []);
}

#[test]
fn an_enum_without_listed_values_proves_nothing() {
    let query = "ВЫБРАТЬ 1 КАК Ч ИЗ Справочник.Задачи КАК Т ГДЕ Т.Ссылка = ЗНАЧЕНИЕ(Перечисление.ПустоеПеречисление.Любое)";
    assert_eq!(unknown_values(query), []);
}

#[test]
fn a_missing_predefined_item_is_reported_and_an_existing_one_is_not() {
    let missing =
        "ВЫБРАТЬ 1 КАК Ч ИЗ Справочник.Задачи КАК Т ГДЕ Т.Проект = ЗНАЧЕНИЕ(Справочник.Проекты.Запасной)";
    assert_eq!(
        unknown_values(missing),
        [("Справочник.Проекты".to_string(), "Запасной".to_string())]
    );
    assert_eq!(unknown_values(&missing.replace("Запасной", "Основной")), []);
}

#[test]
fn an_unread_predefined_set_proves_nothing() {
    let mut config = config();
    let mut catalog = MetadataObject::new(MdoType::Catalog, "Склады");
    catalog.predefined_unread = true;
    config.add_metadata_object(catalog);
    let ast = parser::parse_sdbl(
        "ВЫБРАТЬ 1 КАК Ч ИЗ Справочник.Задачи КАК Т ГДЕ Т.Проект = ЗНАЧЕНИЕ(Справочник.Склады.Любой)",
    );
    let package = lower_sdbl_to_hir(&ast, Some(Arc::new(config)));
    assert!(!package
        .all_diagnostics()
        .any(|d| matches!(d, SdblDiagnostic::UnknownPredefinedValue { .. })));
}

#[test]
fn a_missing_tabular_section_is_a_missing_source() {
    assert_eq!(
        missing_sources("ВЫБРАТЬ Т.Часы КАК Ч ИЗ Справочник.Задачи.НетТакойЧасти КАК Т"),
        ["Справочник.Задачи.НетТакойЧасти".to_string()]
    );
}

#[test]
fn an_existing_tabular_section_and_the_changes_table_are_sources() {
    assert_eq!(
        missing_sources("ВЫБРАТЬ Т.Часы КАК Ч ИЗ Справочник.Задачи.Трудозатраты КАК Т"),
        Vec::<String>::new()
    );
    assert_eq!(
        missing_sources("ВЫБРАТЬ Т.Узел КАК Ч ИЗ Справочник.Задачи.Изменения КАК Т"),
        Vec::<String>::new()
    );
}

#[test]
fn a_tabular_section_of_a_missing_object_is_reported_once_as_the_object() {
    assert_eq!(
        missing_sources("ВЫБРАТЬ Т.Часы КАК Ч ИЗ Справочник.НетТакого.Трудозатраты КАК Т"),
        ["Справочник.НетТакого.Трудозатраты".to_string()]
    );
}
