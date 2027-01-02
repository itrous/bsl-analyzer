//! The outer query of `ИЗ (...) КАК П` sees only the columns the nested query names.
//!
//! The naming rules behind the expectations were measured by running queries on 8.3.27.2490.
//! Silence on a projection that is not fully known is the analyzer's own choice.

use std::sync::Arc;

use bsl_metadata::{Attribute, AttributeType, Configuration, MdoType, MetadataObject};
use sdbl_hir::{lower_sdbl_to_hir, ResolvedTable, SdblDiagnostic};

fn configuration() -> Arc<Configuration> {
    let mut config = Configuration::new("TestConfig");
    let mut kinds = MetadataObject::new(MdoType::Catalog, "Виды");
    kinds.add_attribute(Attribute {
        name: "Артикул".into(),
        name_en: None,
        attr_type: AttributeType::Number { precision: 10, scale: 2 },
    });
    config.add_metadata_object(kinds);

    let mut goods = MetadataObject::new(MdoType::Catalog, "Товары");
    // A standard attribute is an ordinary attribute of the model, as the XML reader lists it.
    goods.add_attribute(Attribute {
        name: "Ссылка".into(),
        name_en: Some("Ref".into()),
        attr_type: AttributeType::Ref {
            mdo_type: MdoType::Catalog, name: "Товары".to_string()
        },
    });
    goods.add_attribute(Attribute {
        name: "Вид".into(),
        name_en: None,
        attr_type: AttributeType::Ref { mdo_type: MdoType::Catalog, name: "Виды".to_string() },
    });
    config.add_metadata_object(goods);
    Arc::new(config)
}

/// `(table, field, available columns)` of every `UnknownField`.
fn unknown(query: &str) -> Vec<(String, String, Vec<String>)> {
    let ast = parser::parse_sdbl(query);
    lower_sdbl_to_hir(&ast, Some(configuration()))
        .all_diagnostics()
        .filter_map(|diagnostic| match diagnostic {
            SdblDiagnostic::UnknownField { table_name, field_name, available_fields, .. } => {
                Some((table_name.clone(), field_name.clone(), available_fields.to_vec()))
            }
            _ => None,
        })
        .collect()
}

fn missing(field: &str, available: &[&str]) -> (String, String, Vec<String>) {
    let available = available.iter().map(|name| name.to_string()).collect();
    ("П".to_string(), field.to_string(), available)
}

fn outer(read: &str, inner: &str) -> String {
    format!("ВЫБРАТЬ {read} КАК Р ИЗ ({inner}) КАК П")
}

fn accepted(read: &str, inner: &str) {
    assert_eq!(unknown(&outer(read, inner)), [], "{read} from ({inner})");
}

#[test]
fn the_renamed_alias_of_a_nested_query_is_reported() {
    let query = "ВЫБРАТЬ
\tВложенный.Товар КАК Товар
ИЗ
\t(ВЫБРАТЬ ПЕРВЫЕ 1
\t\tТовары.Ссылка КАК КодТовара
\tИЗ
\t\tСправочник.Товары КАК Товары) КАК Вложенный";
    assert_eq!(
        unknown(query),
        [("Вложенный".to_string(), "Товар".to_string(), vec!["КодТовара".to_string()])]
    );
    assert_eq!(unknown(&query.replace("КАК КодТовара", "КАК Товар")), []);

    let ast = parser::parse_sdbl(query);
    let ranges: Vec<&str> = lower_sdbl_to_hir(&ast, Some(configuration()))
        .all_diagnostics()
        .filter(|d| matches!(d, SdblDiagnostic::UnknownField { .. }))
        .map(|d| &query[d.range()])
        .collect();
    assert_eq!(ranges, ["Товар"]);
}

#[test]
fn the_message_lists_the_available_columns() {
    let query = outer("П.Нет", "ВЫБРАТЬ Т.Ссылка КАК А, Т.Вид КАК Б ИЗ Справочник.Товары КАК Т");
    let ast = parser::parse_sdbl(&query);
    let messages: Vec<String> = lower_sdbl_to_hir(&ast, Some(configuration()))
        .all_diagnostics()
        .map(SdblDiagnostic::message)
        .collect();
    assert_eq!(messages, ["Поле 'Нет' не найдено в таблице 'П'. Доступные поля: А, Б"]);
}

#[test]
fn two_levels_of_nesting_report_the_level_that_lost_the_name() {
    let inner = "ВЫБРАТЬ М.А КАК Б ИЗ (ВЫБРАТЬ Т.Ссылка КАК А ИЗ Справочник.Товары КАК Т) КАК М";
    accepted("П.Б", inner);
    assert_eq!(unknown(&outer("П.А", inner)), [missing("А", &["Б"])]);
}

/// `(name, English name)` of the columns the source `П` of `query` offers.
fn columns(inner: &str) -> Vec<(String, Option<String>)> {
    let ast = parser::parse_sdbl(&outer("1", inner));
    let package = lower_sdbl_to_hir(&ast, Some(configuration()));
    let source = &package.queries()[0].hir.from[0];
    match source.metadata.as_ref() {
        Some(ResolvedTable::TempTable { fields, .. }) => {
            fields.iter().map(|f| (f.name.clone(), f.name_en.clone())).collect()
        }
        other => panic!("not a nested query: {other:?}"),
    }
}

fn names(inner: &str) -> Vec<String> {
    columns(inner).into_iter().map(|(name, _)| name).collect()
}

#[test]
fn a_column_without_an_alias_is_named_as_the_platform_names_it() {
    let goods = "ИЗ Справочник.Товары КАК Т";
    accepted("П.Ссылка", &format!("ВЫБРАТЬ Т.Ссылка {goods}"));
    accepted("П.ref", &format!("ВЫБРАТЬ Т.Ссылка {goods}"));
    accepted("П.Ссылка", &format!("ВЫБРАТЬ Т.Ref {goods}"));
    accepted("П.ссылка1", &format!("ВЫБРАТЬ Т.Ссылка, Т.Ссылка {goods}"));
    accepted("П.Ссылка", "ВЫБРАТЬ Ссылка ИЗ Справочник.Товары");
    accepted("П.Ссылка", "ВЫБРАТЬ Справочник.Товары.Ссылка ИЗ Справочник.Товары");

    assert_eq!(names(&format!("ВЫБРАТЬ Т.Вид.Артикул {goods}")), ["ВидАртикул"]);
    assert_eq!(names(&format!("ВЫБРАТЬ Т.Вид, Т.Ссылка КАК Вид {goods}")), ["Вид1", "Вид"]);
    assert_eq!(
        names(&format!("ВЫБРАТЬ Т.Вид, Т.Вид, Т.Вид КАК Вид1 {goods}")),
        ["Вид", "Вид2", "Вид1"]
    );
    assert_eq!(
        columns(&format!("ВЫБРАТЬ Т.Ссылка {goods}")),
        [("Ссылка".to_string(), Some("Ref".to_string()))]
    );
}

#[test]
fn the_same_name_from_different_sources_is_numbered() {
    let inner = "ВЫБРАТЬ А.Ссылка, Б.Ссылка ИЗ Справочник.Товары КАК А, Справочник.Товары КАК Б";
    accepted("П.Ссылка1", inner);
    assert_eq!(unknown(&outer("П.Нет", inner)), [missing("Нет", &["Ссылка", "Ссылка1"])]);
}

#[test]
fn only_the_nested_query_that_lacks_the_column_is_reported() {
    let query = "ВЫБРАТЬ А.Товар КАК Х, Б.Товар КАК У \
                 ИЗ (ВЫБРАТЬ Т.Ссылка КАК Товар ИЗ Справочник.Товары КАК Т) КАК А, \
                 (ВЫБРАТЬ Т.Ссылка КАК КодТовара ИЗ Справочник.Товары КАК Т) КАК Б";
    assert_eq!(
        unknown(query),
        [("Б".to_string(), "Товар".to_string(), vec!["КодТовара".to_string()])]
    );
}

#[test]
fn a_head_naming_no_source_is_reported_next_to_a_nested_query() {
    let query = outer("Х.А", "ВЫБРАТЬ Т.Ссылка КАК А ИЗ Справочник.Товары КАК Т");
    let ast = parser::parse_sdbl(&query);
    let unknown: Vec<String> = lower_sdbl_to_hir(&ast, Some(configuration()))
        .all_diagnostics()
        .filter_map(|d| match d {
            SdblDiagnostic::UnknownSource { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(unknown, ["Х"]);
}

#[test]
fn without_metadata_or_with_a_query_extension_nothing_is_reported() {
    let closed = outer("П.Нет", "ВЫБРАТЬ Т.Ссылка КАК А ИЗ Справочник.Товары КАК Т");
    let extended = outer("П.Нет", "ВЫБРАТЬ Т.Ссылка КАК А {ВЫБРАТЬ А} ИЗ Справочник.Товары КАК Т");
    assert_eq!(unknown(&extended), []);
    let ast = parser::parse_sdbl(&closed);
    assert!(!lower_sdbl_to_hir(&ast, None)
        .all_diagnostics()
        .any(|d| matches!(d, SdblDiagnostic::UnknownField { .. })));
}

#[test]
fn an_alias_answers_only_to_its_own_spelling() {
    let inner = "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Справочник.Товары КАК Т";
    assert_eq!(unknown(&outer("П.Ref", inner)), [missing("Ref", &["Ссылка"])]);
}

#[test]
fn a_projection_that_is_not_fully_known_stays_silent() {
    let goods = "ИЗ Справочник.Товары КАК Т";
    for inner in [
        format!("ВЫБРАТЬ * {goods}"),
        format!("ВЫБРАТЬ Т.* {goods}"),
        format!("ВЫБРАТЬ Т.Ссылка, 1 {goods}"),
        format!("ВЫБРАТЬ (Т.Ссылка) {goods}"),
        // A dereference without an alias: its other spellings are not modelled.
        format!("ВЫБРАТЬ Т.Вид.Артикул {goods}"),
        "ВЫБРАТЬ Т.Ссылка ИЗ Справочник.НетТакого КАК Т".to_string(),
    ] {
        accepted("П.Нет", &inner);
    }
}

#[test]
fn the_first_part_of_a_union_names_the_columns() {
    let inner = "ВЫБРАТЬ Т.Ссылка КАК А ИЗ Справочник.Товары КАК Т \
                 ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ Т.Ссылка КАК Б ИЗ Справочник.Товары КАК Т";
    accepted("П.А", inner);
    assert_eq!(unknown(&outer("П.Б", inner)), [missing("Б", &["А"])]);
}

#[test]
fn a_nested_query_on_the_right_of_a_join_is_checked() {
    let query = "SELECT П.Нет КАК Р FROM Справочник.Товары КАК Т LEFT JOIN \
                 (SELECT Т.Ссылка AS А FROM Справочник.Товары AS Т) AS П ON Т.Ссылка = П.а";
    assert_eq!(unknown(query), [missing("Нет", &["А"])]);
}

#[test]
fn a_temporary_table_names_its_columns_the_same_way() {
    let package = "ВЫБРАТЬ Т.Ссылка, Т.Ссылка ПОМЕСТИТЬ ВТ ИЗ Справочник.Товары КАК Т;\n\
                   ВЫБРАТЬ П.Ссылка1, П.Ref КАК Р ИЗ ВТ КАК П";
    assert_eq!(unknown(package), []);
    assert_eq!(
        unknown(&package.replace("П.Ссылка1", "П.Нет")),
        [("ВТ".to_string(), "Нет".to_string(), Vec::new())]
    );
}

#[test]
fn a_dereference_follows_a_column_by_the_other_spelling_of_its_standard_field() {
    let query = outer("П.Ref.Артикул", "ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Товары КАК Т");
    let ast = parser::parse_sdbl(&query);
    let package = lower_sdbl_to_hir(&ast, Some(configuration()));
    let mut chains = Vec::new();
    package.queries()[0].hir.collect_dereference_chains(&mut chains);
    assert_eq!(chains, [(MdoType::Catalog, "Товары".to_string(), vec!["Артикул".to_string()])]);
}

#[test]
fn russian_and_english_standard_field_names_are_numbered_independently() {
    let goods = "ИЗ Справочник.Товары КАК Т";
    // `КАК Ref` takes `Ref`, so unaliased `Т.Ссылка` keeps `Ссылка` and gets `Ref1`.
    assert_eq!(
        columns(&format!("ВЫБРАТЬ Т.Ссылка, Т.Вид КАК Ref {goods}")),
        [("Ссылка".to_string(), Some("Ref1".to_string())), ("Ref".to_string(), None)]
    );
    accepted("П.Ссылка, П.Ref, П.Ref1", &format!("ВЫБРАТЬ Т.Ссылка, Т.Вид КАК Ref {goods}"));
    // Explicit alias `Ref` wins for dereference typing and does not collide with `Т.Ссылка`.
    assert_eq!(
        unknown(
            "ВЫБРАТЬ Т.Ссылка, Т.Вид КАК Ref ПОМЕСТИТЬ ВТ ИЗ Справочник.Товары КАК Т;\n\
             ВЫБРАТЬ П.Ref.Артикул, П.Ref1 КАК Р ИЗ ВТ КАК П"
        ),
        []
    );

    // `КАК Ссылка` takes `Ссылка`, so unaliased `Т.Ссылка` gets `Ссылка1` while keeping `Ref`.
    assert_eq!(
        columns(&format!("ВЫБРАТЬ Т.Ссылка, Т.Вид КАК Ссылка {goods}")),
        [("Ссылка1".to_string(), Some("Ref".to_string())), ("Ссылка".to_string(), None)]
    );
    accepted("П.Ссылка1, П.Ref, П.Ссылка", &format!("ВЫБРАТЬ Т.Ссылка, Т.Вид КАК Ссылка {goods}"));
    assert_eq!(
        unknown(&outer("П.Ref1", &format!("ВЫБРАТЬ Т.Ссылка, Т.Вид КАК Ссылка {goods}"))),
        [missing("Ref1", &["Ссылка1", "Ссылка"])]
    );

    // Three-column numbering with an alias occupying `Ref1` vs `Ссылка1`.
    assert_eq!(
        columns(&format!("ВЫБРАТЬ Т.Ссылка, Т.Ссылка, Т.Вид КАК Ref1 {goods}")),
        [
            ("Ссылка".to_string(), Some("Ref".to_string())),
            ("Ссылка1".to_string(), Some("Ref2".to_string())),
            ("Ref1".to_string(), None),
        ]
    );
    assert_eq!(
        columns(&format!("ВЫБРАТЬ Т.Ссылка, Т.Ссылка, Т.Вид КАК Ссылка1 {goods}")),
        [
            ("Ссылка".to_string(), Some("Ref".to_string())),
            ("Ссылка2".to_string(), Some("Ref1".to_string())),
            ("Ссылка1".to_string(), None),
        ]
    );
}

#[test]
fn open_projection_columns_stay_provisional_and_do_not_collide_with_outer_aliases() {
    let q = "ВЫБРАТЬ Ref.А КАК Р ИЗ (ВЫБРАТЬ (Т.Ссылка).Вид, 1 КАК А ИЗ Справочник.Товары КАК Т) КАК Ref";
    let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(q), Some(configuration()));
    assert!(
        !pkg.all_diagnostics().any(
            |d| matches!(d, SdblDiagnostic::AmbiguousQualifiedHead { head, .. } if head == "Ref")
        ),
        "parenthesized dereference must not claim non-provisional Ref: {:?}",
        pkg.all_diagnostics().collect::<Vec<_>>()
    );

    let after_star =
        "ВЫБРАТЬ Ссылка.А КАК Р ИЗ (ВЫБРАТЬ *, Т.Ссылка, 1 КАК А ИЗ Справочник.Товары КАК Т) КАК Ссылка";
    let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(after_star), Some(configuration()));
    assert!(
        !pkg.all_diagnostics().any(|d| matches!(
            d,
            SdblDiagnostic::AmbiguousQualifiedHead { head, .. } if head == "Ссылка"
        )),
        "unaliased column after `*` must stay provisional: {:?}",
        pkg.all_diagnostics().collect::<Vec<_>>()
    );
}

#[test]
fn order_by_resolves_numbered_select_output_names_before_joined_subqueries() {
    let q = "ВЫБРАТЬ А.Вид, Б.Вид \
             ИЗ (ВЫБРАТЬ Т.Вид, Т.Вид ИЗ Справочник.Товары КАК Т) КАК А, \
                (ВЫБРАТЬ Т.Вид, Т.Вид ИЗ Справочник.Товары КАК Т) КАК Б \
             УПОРЯДОЧИТЬ ПО Вид1";
    let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(q), Some(configuration()));
    assert!(
        !pkg.all_diagnostics()
            .any(|d| matches!(d, SdblDiagnostic::AmbiguousColumnRef { column_name, .. } if column_name == "Вид1")),
        "ORDER BY Вид1 must resolve to the second select output: {:?}",
        pkg.all_diagnostics().collect::<Vec<_>>()
    );
}

#[test]
fn unaliased_source_qualifier_prefers_the_longest_matching_table_name() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xs="http://www.w3.org/2001/XMLSchema" version="2.10">
    <AccumulationRegister uuid="20000000-0000-0000-0000-000000000001">
        <Properties><Name>Остатки1</Name><RegisterType>Balance</RegisterType></Properties>
        <ChildObjects>
            <Resource uuid="20000000-0000-0000-0000-000000000003">
                <Properties><Name>Ресурс2</Name><Type><v8:Type>xs:decimal</v8:Type></Type></Properties>
            </Resource>
        </ChildObjects>
    </AccumulationRegister>
</MetaDataObject>"#;
    let mut config = Configuration::new("TestConfig");
    config.add_register(bsl_metadata::xml_parser::parse_accumulation_register_xml(xml).unwrap());
    let config = Arc::new(config);

    let q = "ВЫБРАТЬ П.Ресурс2Остаток ИЗ (\
             ВЫБРАТЬ РегистрНакопления.Остатки1.Остатки.Ресурс2Остаток \
             ИЗ РегистрНакопления.Остатки1, РегистрНакопления.Остатки1.Остатки()\
             ) КАК П";
    let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(q), Some(config));
    let meta = pkg.queries()[0].hir.from[0].metadata.as_ref().unwrap();
    assert_eq!(meta.fields()[0].name, "Ресурс2Остаток");
    assert!(meta.field_model_complete());
    assert!(
        !pkg.all_diagnostics().any(|d| matches!(d, SdblDiagnostic::UnknownField { .. })),
        "unexpected UnknownField: {:?}",
        pkg.all_diagnostics().collect::<Vec<_>>()
    );
}

#[test]
fn repeated_unknown_fields_against_a_wide_subquery_share_their_available_fields_buffer() {
    let list = |p: &str| (0..128).map(|i| format!("{p}{i}")).collect::<Vec<_>>().join(", ");
    let q = format!("SELECT {} FROM (SELECT {}) AS P", list("P.X"), list("1 AS Y"));
    let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(&q), Some(configuration()));
    let mut diag_count = 0usize;
    let mut ptrs = std::collections::HashSet::new();
    for d in pkg.all_diagnostics() {
        if let SdblDiagnostic::UnknownField { available_fields, .. } = d {
            diag_count += 1;
            for name in available_fields.iter() {
                ptrs.insert(name.as_ptr());
            }
        }
    }
    assert_eq!(diag_count, 128);
    assert_eq!(
        ptrs.len(),
        128,
        "all misses against the same subquery must share one Arc<[String]>"
    );
}

#[test]
fn many_repeated_unaliased_columns_are_numbered_in_linear_time() {
    let inner = format!("ВЫБРАТЬ {} ИЗ Справочник.Товары КАК Т", vec!["Т.Вид"; 1000].join(", "));
    let out = names(&inner);
    assert_eq!(out.len(), 1000);
    assert_eq!(out[0], "Вид");
    assert_eq!(out[1], "Вид1");
    assert_eq!(out[999], "Вид999");
}

#[test]
fn provisional_columns_stay_provisional_when_reprojected_without_alias() {
    let q = "ВЫБРАТЬ Ref.А КАК Р \
             ИЗ (ВЫБРАТЬ М.Ссылка, 1 КАК А \
                 ИЗ (ВЫБРАТЬ Д.*, Т.Ссылка \
                     ИЗ (ВЫБРАТЬ 1 КАК Ссылка) КАК Д, Справочник.Товары КАК Т) КАК М) КАК Ref";
    let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(q), Some(configuration()));
    assert!(
        !pkg.all_diagnostics().any(
            |d| matches!(d, SdblDiagnostic::AmbiguousQualifiedHead { head, .. } if head == "Ref")
        ),
        "reprojected provisional column must not trigger AmbiguousQualifiedHead: {:?}",
        pkg.all_diagnostics().collect::<Vec<_>>()
    );
}

#[test]
fn totals_and_order_by_respect_final_output_names_provisionality_and_union_first_branch() {
    let mut config = Configuration::new("TestConfig");
    let mut log = MetadataObject::new(MdoType::Catalog, "Лог");
    log.add_attribute(Attribute {
        name: "Описание".into(),
        name_en: None,
        attr_type: AttributeType::String { length: None },
    });
    log.add_attribute(Attribute {
        name: "Номер".into(),
        name_en: None,
        attr_type: AttributeType::String { length: Some(20) },
    });
    config.add_metadata_object(log);
    let config = Arc::new(config);

    let unlimited = |query: &str| {
        lower_sdbl_to_hir(&parser::parse_sdbl(query), Some(Arc::clone(&config)))
            .all_diagnostics()
            .filter(|d| matches!(d, SdblDiagnostic::UnlimitedStringUsage { .. }))
            .cloned()
            .collect::<Vec<_>>()
    };

    // Explicit alias `КАК Описание1` on limited string wins over unaliased `П.Описание1` (which
    // becomes `Описание11`), so `ИТОГИ ... ПО Описание1` targets the limited column.
    assert_eq!(
        unlimited(
            "ВЫБРАТЬ П.Описание1, П.Номер КАК Описание1, 1 КАК Ч \
             ИЗ (ВЫБРАТЬ Т.Описание, Т.Описание, Т.Номер ИЗ Справочник.Лог КАК Т) КАК П \
             ИТОГИ СУММА(Ч) ПО Описание1"
        ),
        []
    );

    // Union trailing `ORDER BY` resolves against the first branch's outputs (`Описание1` is
    // limited `Т.Номер`), not the last branch's local auto-numbered `Описание1`.
    assert_eq!(
        unlimited(
            "ВЫБРАТЬ Т.Номер КАК Описание1, Т.Описание КАК Текст ИЗ Справочник.Лог КАК Т \
             ОБЪЕДИНИТЬ ВСЕ \
             ВЫБРАТЬ Т.Номер КАК Описание, Т.Описание ИЗ Справочник.Лог КАК Т \
             УПОРЯДОЧИТЬ ПО Описание1"
        ),
        []
    );

    // A provisional output after `А.*` must not be treated as a proven unlimited string in ORDER BY.
    assert_eq!(
        unlimited(
            "ВЫБРАТЬ А.*, Т.Номер КАК Описание, Т.Описание \
             ИЗ (ВЫБРАТЬ 1 КАК Описание1) КАК А, Справочник.Лог КАК Т \
             УПОРЯДОЧИТЬ ПО Описание1"
        ),
        []
    );

    // Aliasing a provisional column of a subquery must not promote its unproved type to unlimited.
    assert_eq!(
        unlimited(
            "ВЫБРАТЬ М.Описание1 КАК Ключ \
             ИЗ (ВЫБРАТЬ А.*, Т.Номер КАК Описание, Т.Описание \
                 ИЗ (ВЫБРАТЬ Л.Номер КАК Описание1 ИЗ Справочник.Лог КАК Л) КАК А, \
                    Справочник.Лог КАК Т) КАК М \
             ОБЪЕДИНИТЬ ВСЕ \
             ВЫБРАТЬ Т.Номер КАК Ключ ИЗ Справочник.Лог КАК Т \
             УПОРЯДОЧИТЬ ПО Ключ"
        ),
        []
    );
}

#[test]
fn union_order_by_and_reprojected_provisional_english_names_do_not_collide_with_sources() {
    // Open first branch (`Д.*`): `УПОРЯДОЧИТЬ ПО Ключ` must not fall through to the last branch's
    // local sources `А` and `Б`.
    let union_open = "ВЫБРАТЬ Д.* ИЗ (ВЫБРАТЬ 1 КАК Ключ) КАК Д \
                      ОБЪЕДИНИТЬ ВСЕ \
                      ВЫБРАТЬ А.Ключ КАК Ключ \
                      ИЗ (ВЫБРАТЬ 2 КАК Ключ) КАК А, (ВЫБРАТЬ 3 КАК Ключ) КАК Б \
                      УПОРЯДОЧИТЬ ПО Ключ";
    let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(union_open), None);
    assert!(
        !pkg.all_diagnostics().any(|d| matches!(
            d,
            SdblDiagnostic::AmbiguousColumnRef { column_name, .. } if column_name == "Ключ"
        )),
        "union ORDER BY must not fall through to last-branch sources: {:?}",
        pkg.all_diagnostics().collect::<Vec<_>>()
    );

    // Reprojecting a provisional bilingual column preserves `Ref` in `outputs` so `ORDER BY Ref`
    // resolves to the output (as Unknown) instead of colliding across unrelated sources `А` and `Б`.
    let reprojected_en = "ВЫБРАТЬ М.Ссылка \
                          ИЗ (ВЫБРАТЬ Д.*, Т.Ссылка \
                              ИЗ (ВЫБРАТЬ 1 КАК Ч) КАК Д, Справочник.Товары КАК Т) КАК М, \
                             (ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Товары КАК Т) КАК А, \
                             (ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Товары КАК Т) КАК Б \
                          УПОРЯДОЧИТЬ ПО Ref";
    let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(reprojected_en), Some(configuration()));
    assert!(
        !pkg.all_diagnostics().any(|d| matches!(
            d,
            SdblDiagnostic::AmbiguousColumnRef { column_name, .. } if column_name == "Ref"
        )),
        "reprojected provisional bilingual column must keep Ref in outputs: {:?}",
        pkg.all_diagnostics().collect::<Vec<_>>()
    );

    // Open first branch (`Д.*`) with metadata: `УПОРЯДОЧИТЬ ПО Ключ` must not be highlighted as
    // `UnresolvedFieldName` by peeking behind the opaque union outputs frame at the last branch.
    let union_open_highlight =
        "ВЫБРАТЬ Д.* ИЗ (ВЫБРАТЬ Т.Вид КАК Ключ ИЗ Справочник.Товары КАК Т) КАК Д \
                                ОБЪЕДИНИТЬ ВСЕ \
                                ВЫБРАТЬ Т.Вид КАК Ключ ИЗ Справочник.Товары КАК Т \
                                УПОРЯДОЧИТЬ ПО Ключ";
    let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(union_open_highlight), Some(configuration()));
    assert!(
        !pkg.source_map
            .tokens_by_category(sdbl_hir::TokenCategory::UnresolvedFieldName)
            .iter()
            .any(|t| t.text.as_str() == "Ключ"),
        "union ORDER BY must not mark Ключ as UnresolvedFieldName: {:?}",
        pkg.source_map.tokens_by_category(sdbl_hir::TokenCategory::UnresolvedFieldName)
    );
}

#[test]
fn union_derived_and_temp_tables_keep_platform_column_names_and_merged_types() {
    // Union derived table: first branch names (`Ссылка`, `Ссылка1`, `Ref`, `Ref1`) stay intact
    // while column types merge across branches (`Товары | Виды`).
    let sub = "ВЫБРАТЬ П.Ссылка, П.Ссылка1, П.Ref, П.Ref1 \
               ИЗ (ВЫБРАТЬ Т.Ссылка, Т.Ссылка ИЗ Справочник.Товары КАК Т \
                   ОБЪЕДИНИТЬ ВСЕ \
                   ВЫБРАТЬ Т.Вид, Т.Вид ИЗ Справочник.Товары КАК Т) КАК П";
    let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(sub), Some(configuration()));
    let meta = pkg.queries()[0].hir.from[0].metadata.as_ref().unwrap();
    assert!(meta.field_model_complete());
    assert_eq!(meta.fields()[0].name, "Ссылка");
    assert_eq!(meta.fields()[0].name_en.as_deref(), Some("Ref"));
    assert_eq!(meta.fields()[1].name, "Ссылка1");
    assert_eq!(meta.fields()[1].name_en.as_deref(), Some("Ref1"));
    assert!(
        matches!(meta.fields()[0].ty, sdbl_hir::SdblType::Composite { ref types } if types.len() == 2),
        "expected merged composite type for union column 0, got {:?}",
        meta.fields()[0].ty
    );
    assert!(!pkg.all_diagnostics().any(|d| matches!(d, SdblDiagnostic::UnknownField { .. })));

    // `ДОБАВИТЬ ВТ` matches platform-numbered and bilingual standard columns via `output_columns`.
    let append_ok = "ВЫБРАТЬ Т.Ссылка, Т.Ссылка ПОМЕСТИТЬ ВТ ИЗ Справочник.Товары КАК Т;\n\
                     ВЫБРАТЬ Т.Ref, Т.Ссылка ДОБАВИТЬ ВТ ИЗ Справочник.Товары КАК Т";
    let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(append_ok), Some(configuration()));
    assert!(
        !pkg.all_diagnostics().any(|d| matches!(d, SdblDiagnostic::TempTableAppendMismatch { .. })),
        "platform-numbered and bilingual ADD columns must match: {:?}",
        pkg.all_diagnostics().collect::<Vec<_>>()
    );

    // Mismatched type in `ДОБАВИТЬ ВТ` on a bilingual standard column still reports TypeMismatch.
    let append_bad_ty = "ВЫБРАТЬ Т.Ссылка ПОМЕСТИТЬ ВТ ИЗ Справочник.Товары КАК Т;\n\
                         ВЫБРАТЬ 1 КАК Ref ДОБАВИТЬ ВТ";
    let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(append_bad_ty), Some(configuration()));
    assert!(
        pkg.all_diagnostics().any(|d| matches!(
            d,
            SdblDiagnostic::TempTableAppendMismatch {
                problem: sdbl_hir::TempTableAppendProblem::TypeMismatch { .. },
                ..
            }
        )),
        "type mismatch on bilingual ADD column must still report: {:?}",
        pkg.all_diagnostics().collect::<Vec<_>>()
    );

    // Primary-name match in `ДОБАВИТЬ ВТ` beats secondary bilingual match so `Ссылка1`/`Ref` binds
    // to target `Ссылка1` instead of colliding with earlier `Ссылка`/`Ref`.
    let append_primary_priority =
        "ВЫБРАТЬ Т.Ссылка, Т.Ссылка КАК Ссылка1 ПОМЕСТИТЬ ВТ ИЗ Справочник.Товары КАК Т;\n\
         ВЫБРАТЬ П.Ссылка, П.Ссылка1 ДОБАВИТЬ ВТ \
         ИЗ (ВЫБРАТЬ Т.Ссылка КАК Ссылка, Т.Ссылка ИЗ Справочник.Товары КАК Т) КАК П";
    let pkg =
        lower_sdbl_to_hir(&parser::parse_sdbl(append_primary_priority), Some(configuration()));
    assert!(
        !pkg.all_diagnostics().any(|d| matches!(d, SdblDiagnostic::TempTableAppendMismatch { .. })),
        "primary name Ссылка1 must match target Ссылка1 without duplicate collision: {:?}",
        pkg.all_diagnostics().collect::<Vec<_>>()
    );

    // Named columns in a UNION keep their merged types even alongside an unnamed literal column.
    let union_with_literal = "SELECT 1 AS X INTO TT;\n\
         SELECT D.X AS X ADD TT FROM (SELECT \"a\" AS X, 1 UNION ALL SELECT \"b\", 2) AS D";
    let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(union_with_literal), None);
    assert!(
        pkg.all_diagnostics().any(|d| matches!(
            d,
            SdblDiagnostic::TempTableAppendMismatch {
                problem: sdbl_hir::TempTableAppendProblem::TypeMismatch { .. },
                ..
            }
        )),
        "named UNION column beside unnamed literal must keep merged String type: {:?}",
        pkg.all_diagnostics().collect::<Vec<_>>()
    );
    let union_ref_with_literal = "ВЫБРАТЬ П.Вид.Артикул КАК А \
         ИЗ (ВЫБРАТЬ Т.Вид, 1 ИЗ Справочник.Товары КАК Т \
             ОБЪЕДИНИТЬ ВСЕ \
             ВЫБРАТЬ Т.Вид, 2 ИЗ Справочник.Товары КАК Т) КАК П";
    let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(union_ref_with_literal), Some(configuration()));
    let meta = pkg.queries()[0].hir.from[0].metadata.as_ref().unwrap();
    assert!(
        matches!(meta.fields()[0].ty, sdbl_hir::SdblType::Ref(_)),
        "expected Ref type on named column beside unnamed literal, got {:?}",
        meta.fields()[0].ty
    );

    // Union trailing `ORDER BY` uses union-merged types across all branches (no false TypeMismatch
    // when branch 2 widens the type, and unlimited string from branch 2 is still flagged).
    let union_order_by_wide =
        "SELECT 1 AS X UNION ALL SELECT \"s\" AS X ORDER BY CASE WHEN X = \"s\" THEN 0 ELSE 1 END";
    let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(union_order_by_wide), None);
    assert!(
        !pkg.all_diagnostics().any(|d| matches!(d, SdblDiagnostic::TypeMismatch { .. })),
        "UNION ORDER BY must use merged Number | String type: {:?}",
        pkg.all_diagnostics().collect::<Vec<_>>()
    );
    let union_order_by_unlimited =
        "SELECT CAST(&A AS STRING(10)) AS X UNION ALL SELECT CAST(&B AS STRING) AS X ORDER BY X";
    let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(union_order_by_unlimited), None);
    assert!(
        pkg.all_diagnostics().any(|d| matches!(d, SdblDiagnostic::UnlimitedStringUsage { .. })),
        "UNION ORDER BY must see unlimited string from second branch: {:?}",
        pkg.all_diagnostics().collect::<Vec<_>>()
    );

    // `check_grouped_asterisk` skips provisional columns (e.g. parenthesized `(Т.Ссылка)`).
    let grouped_provisional = "ВЫБРАТЬ Д.*, КОЛИЧЕСТВО(*) КАК Ч \
         ИЗ (ВЫБРАТЬ (Т.Ссылка), Т.Вид КАК Вид ИЗ Справочник.Товары КАК Т) КАК Д \
         СГРУППИРОВАТЬ ПО Д.Вид";
    let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(grouped_provisional), Some(configuration()));
    assert!(
        !pkg.all_diagnostics().any(|d| matches!(d, SdblDiagnostic::GroupingError { .. })),
        "provisional subquery column must not trigger GroupingError under Д.*: {:?}",
        pkg.all_diagnostics().collect::<Vec<_>>()
    );

    // An aliased inline table or SKD query extension leaves the derived table's schema open even
    // without metadata, so an unqualified column in an inner subquery must not resolve through it
    // to an outer frame's column of another type.
    let open_inline_table_subquery = r#"
        SELECT 1 AS Code INTO TT;
        SELECT A.Code
        FROM TT AS A
        WHERE A.Code IN (
            SELECT 1
            FROM (
                SELECT З.Товары.(НомерСтроки КАК НомерСтроки) КАК Товары
                FROM Документ.Задание AS З
            ) AS B
            WHERE Code LIKE "A%"
        )
    "#;
    let parsed = parser::parse_sdbl(open_inline_table_subquery);
    assert!(!parsed.has_errors());
    let pkg = lower_sdbl_to_hir(&parsed, None);
    assert!(
        !pkg.all_diagnostics().any(|d| matches!(d, SdblDiagnostic::TypeMismatch { .. })),
        "aliased InlineTable subquery must remain open without metadata: {:?}",
        pkg.all_diagnostics().collect::<Vec<_>>()
    );
}
