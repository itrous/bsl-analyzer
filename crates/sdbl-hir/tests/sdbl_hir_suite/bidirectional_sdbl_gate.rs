//! Bidirectional SDBL gate:
//!
//! 1. Positive corpus — valid 1C query shapes (real multi-clause queries, `ПО`/`BY` as
//!    qualifiers, inline tabular-section projections referencing outer aliases and nested
//!    subqueries) must parse with zero errors, emit zero false `UnavailableAlias`/`UnknownField`,
//!    and surface all referenced objects and attributes for `query_ref`.
//! 2. Negative corpus — malformed constructs (duplicate `ORDER BY`, comma-less `TOTALS`
//!    aggregates, reserved `ПО` as implicit/explicit alias, dangling dot before `И`/`ИЛИ`)
//!    must report parse errors while preserving surrounding query clauses.

use std::sync::Arc;

use bsl_metadata::{
    tabular_section::{TabularSection, TabularSectionAttribute},
    Attribute, AttributeType, Configuration, MdoType, MetadataObject, Uuid,
};
use sdbl_hir::{lower_sdbl_to_hir, lower_sdbl_to_hir_for_graph, SdblDiagnostic};
use syntax::SyntaxKind;

fn task_configuration() -> Configuration {
    let mut config = Configuration::new("GateConfig");

    let mut reasons = MetadataObject::new(MdoType::Catalog, "Причины");
    reasons.add_attribute(Attribute {
        name: "Ссылка".into(),
        name_en: Some("Ref".into()),
        attr_type: AttributeType::Ref { mdo_type: MdoType::Catalog, name: "Причины".into() },
    });
    reasons.add_attribute(Attribute {
        name: "Наименование".into(),
        name_en: Some("Description".into()),
        attr_type: AttributeType::String { length: Some(150) },
    });
    reasons.add_attribute(Attribute {
        name: "Группа".into(),
        name_en: None,
        attr_type: AttributeType::String { length: Some(50) },
    });
    config.add_metadata_object(reasons);

    let mut task_doc = MetadataObject::new(MdoType::Document, "Задание");
    task_doc.add_attribute(Attribute {
        name: "Ссылка".into(),
        name_en: Some("Ref".into()),
        attr_type: AttributeType::Ref {
            mdo_type: MdoType::Document, name: "Задание".into()
        },
    });
    task_doc.add_attribute(Attribute {
        name: "Комментарий".into(),
        name_en: None,
        attr_type: AttributeType::String { length: Some(200) },
    });

    let reason_ref =
        AttributeType::Ref { mdo_type: MdoType::Catalog, name: "Причины".to_string() };
    let mut goods = TabularSection::new(Uuid::new_v4(), "Товары");
    goods.set_attributes(vec![TabularSectionAttribute::new(
        Uuid::new_v4(),
        "Причина",
        reason_ref.clone(),
    )]);
    let mut services = TabularSection::new(Uuid::new_v4(), "Услуги");
    services.set_attributes(vec![TabularSectionAttribute::new(
        Uuid::new_v4(),
        "Услуга",
        AttributeType::String { length: Some(50) },
    )]);
    task_doc.add_tabular_section(goods);
    task_doc.add_tabular_section(services);
    config.add_metadata_object(task_doc);

    config
}

#[test]
fn positive_corpus_parses_cleanly() {
    for query in [
        "ВЫБРАТЬ П.Покупатель КАК Покупатель, СУММА(П.Сумма) КАК Сумма ИЗ РегистрНакопления.Продажи КАК П ГДЕ П.Период МЕЖДУ &Начало И &Конец СГРУППИРОВАТЬ ПО П.Покупатель ИМЕЮЩИЕ СУММА(П.Сумма) > 100 УПОРЯДОЧИТЬ ПО Сумма УБЫВ ИТОГИ СУММА(Сумма) ПО ОБЩИЕ, Покупатель",
        "ВЫБРАТЬ А ИЗ Т ИТОГИ СУММА(А) КАК С, КОЛИЧЕСТВО(А) КАК К ПО А УПОРЯДОЧИТЬ ПО А АВТОУПОРЯДОЧИВАНИЕ",
        "ВЫБРАТЬ А ИЗ Т УПОРЯДОЧИТЬ ПО А ИТОГИ СУММА(А) ПО А",
        "ВЫБРАТЬ ПО.А ИЗ Т",
        "SELECT BY.A FROM T",
        "ВЫБРАТЬ Итоги.А ИЗ Т КАК Итоги",
        "ВЫБРАТЬ 1 КАК Б, ПО.А ИЗ Т",
        "ВЫБРАТЬ Выбрать.А ИЗ Справочник.Валюты КАК Выбрать",
        "ВЫБРАТЬ Уничтожить.А ИЗ Т КАК Уничтожить",
        "SELECT A FROM T TOTALS DROP.A BY A",
        "ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ Врем ИЗ Справочник.Товары КАК Т; ВЫБРАТЬ Вр.Код ИЗ Врем КАК Вр; УНИЧТОЖИТЬ Врем",
    ] {
        let parse = parser::parse_sdbl(query);
        assert!(!parse.has_errors(), "valid query must parse cleanly: `{query}` -> {:?}", parse.errors());
    }
}

#[test]
fn negative_corpus_reports_errors_and_preserves_structure() {
    // Duplicate ORDER BY (both body + tail and tail + tail).
    for query in [
        "ВЫБРАТЬ А ИЗ Т УПОРЯДОЧИТЬ ПО А УПОРЯДОЧИТЬ ПО Б",
        "ВЫБРАТЬ А ИЗ Т УПОРЯДОЧИТЬ ПО А АВТОУПОРЯДОЧИВАНИЕ УПОРЯДОЧИТЬ ПО Б",
        "ВЫБРАТЬ А ИЗ Т ИТОГИ СУММА(А) ПО А УПОРЯДОЧИТЬ ПО А УПОРЯДОЧИТЬ ПО Б",
        "SELECT A FROM T ORDER BY A ORDER BY B",
        "SELECT A FROM T ORDER BY A UNION ALL SELECT A FROM U ORDER BY A",
        "ВЫБРАТЬ А ИЗ Т УПОРЯДОЧИТЬ ПО А УПОРЯДОЧИТЬ ПО Б ИТОГИ СУММА(А) ПО А",
    ] {
        let parse = parser::parse_sdbl(query);
        assert!(parse.has_errors(), "duplicate ORDER BY must report an error: `{query}`");
    }

    // Duplicate ORDER BY before TOTALS must report an error while preserving the trailing TOTALS node.
    let dup_before_totals =
        parser::parse_sdbl("ВЫБРАТЬ А ИЗ Т УПОРЯДОЧИТЬ ПО А УПОРЯДОЧИТЬ ПО Б ИТОГИ СУММА(А) ПО А");
    assert!(dup_before_totals.has_errors());
    assert!(
        dup_before_totals
            .syntax_node()
            .descendants()
            .any(|n| n.kind() == SyntaxKind::SDBL_TOTALS_BY),
        "trailing TOTALS clause must stay parsed after duplicate ORDER BY"
    );
    assert_eq!(
        dup_before_totals.syntax_node().text().to_string(),
        "ВЫБРАТЬ А ИЗ Т УПОРЯДОЧИТЬ ПО А УПОРЯДОЧИТЬ ПО Б ИТОГИ СУММА(А) ПО А"
    );

    // Comma-less TOTALS aggregate lists must report an error while keeping `ПО А`.
    for query in [
        "ВЫБРАТЬ А ИЗ Т ИТОГИ СУММА(А) КОЛИЧЕСТВО(А) ПО А",
        "ВЫБРАТЬ А ИЗ Т ИТОГИ СУММА(А) КАК С1 КОЛИЧЕСТВО(А) ПО А",
        "SELECT A FROM T TOTALS SUM(A) COUNT(A) BY A",
    ] {
        let parse = parser::parse_sdbl(query);
        assert!(parse.has_errors(), "comma-less TOTALS must report an error: `{query}`");
        let root = parse.syntax_node();
        assert!(
            root.descendants().any(|n| n.kind() == SyntaxKind::SDBL_TOTALS_BY),
            "TOTALS clause must stay intact after missing-comma error: `{query}`"
        );
        assert_eq!(root.text().to_string(), query, "lossless tree required for `{query}`");
    }

    // Bare `ПО` as field/source alias reports the reserved alias error and keeps `FROM`.
    for query in ["ВЫБРАТЬ А ПО ИЗ Т", "ВЫБРАТЬ А ИЗ Т ПО", "ВЫБРАТЬ ПО.А ИЗ Т КАК ПО"]
    {
        let parse = parser::parse_sdbl(query);
        assert!(parse.has_errors(), "reserved alias `ПО` must report an error: `{query}`");
        let root = parse.syntax_node();
        assert!(
            root.descendants().any(|n| n.kind() == SyntaxKind::SDBL_FROM_CLAUSE),
            "FROM clause must remain parsed in `{query}`"
        );
        assert!(
            !parse.errors().iter().any(|e| format!("{e:?}").contains("ожидался список полей")),
            "`ПО.` must not make selected_fields think the field list is absent in `{query}`: {:?}",
            parse.errors()
        );
    }
}

#[test]
fn inline_table_allows_outer_alias_and_validates_missing_fields_without_false_unavailable_alias() {
    let config = Arc::new(task_configuration());

    for valid_field in [
        "Причина.Наименование КАК Причина",
        "Задание.Товары.Причина КАК Причина",
        "Задание.Товары.Причина.Наименование КАК Причина",
        "ВЫБОР КОГДА Задание.Товары.Причина = ЗНАЧЕНИЕ(Справочник.Причины.ПустаяСсылка) ТОГДА 1 ИНАЧЕ 0 КОНЕЦ КАК Флаг",
        "Задание.Комментарий КАК Комментарий",
        "ВЫБОР КОГДА Задание.Товары.Причина В (ВЫБРАТЬ П.Ссылка ИЗ Справочник.Причины КАК П) ТОГДА 1 ИНАЧЕ 0 КОНЕЦ КАК Флаг",
    ] {
        let query = format!(
            "ВЫБРАТЬ Задание.Ссылка КАК Ссылка, Задание.Товары.(НомерСтроки КАК НомерСтроки, {valid_field}) КАК Товары ИЗ Документ.Задание КАК Задание"
        );
        let parse = parser::parse_sdbl(&query);
        assert!(!parse.has_errors(), "parse errors on `{query}`: {:?}", parse.errors());
        let package = lower_sdbl_to_hir(&parse, Some(Arc::clone(&config)));
        let diags: Vec<_> = package
            .all_diagnostics()
            .filter(|d| {
                matches!(
                    d,
                    SdblDiagnostic::UnavailableAlias { .. } | SdblDiagnostic::UnknownField { .. }
                )
            })
            .collect();
        assert!(diags.is_empty(), "expected 0 alias/field diagnostics for `{valid_field}`, got {diags:?}");
    }

    // Positive control 1: missing field on `Задание.Товары.НетТакого` must emit `UnknownField`
    // (NOT `UnavailableAlias`).
    let missing_query = "ВЫБРАТЬ Задание.Товары.(Задание.Товары.НетТакого КАК Х) КАК Товары ИЗ Документ.Задание КАК Задание";
    let missing_pkg =
        lower_sdbl_to_hir(&parser::parse_sdbl(missing_query), Some(Arc::clone(&config)));
    assert!(
        !missing_pkg
            .all_diagnostics()
            .any(|d| matches!(d, SdblDiagnostic::UnavailableAlias { .. })),
        "missing field must not be reported as UnavailableAlias"
    );
    assert!(
        missing_pkg.all_diagnostics().any(|d| matches!(
            d,
            SdblDiagnostic::UnknownField { field_name, .. } if field_name == "НетТакого"
        )),
        "expected UnknownField on `НетТакого`, got {:?}",
        missing_pkg.all_diagnostics().collect::<Vec<_>>()
    );

    // Positive control 2: an inline table inside a derived table must STILL flag an alias
    // declared outside that derived table as `UnavailableAlias`.
    let derived_query = "ВЫБРАТЬ П.Товары КАК Товары ИЗ Документ.Задание КАК Внеш ЛЕВОЕ СОЕДИНЕНИЕ (ВЫБРАТЬ З.Товары.(Внеш.Комментарий КАК К) КАК Товары ИЗ Документ.Задание КАК З) КАК П ПО ИСТИНА";
    let derived_pkg =
        lower_sdbl_to_hir(&parser::parse_sdbl(derived_query), Some(Arc::clone(&config)));
    assert!(
        derived_pkg.all_diagnostics().any(|d| matches!(
            d,
            SdblDiagnostic::UnavailableAlias { alias, .. } if alias == "Внеш"
        )),
        "alias outside enclosing derived table must remain unavailable inside inline table"
    );

    // Positive control 3: inner tabular-section column takes priority over an outer alias
    // with the same name (`Причина.Группа` binds to TS column `Причина`, not outer `КАК Причина`).
    let shadowed_query = "ВЫБРАТЬ Причина.Товары.(Причина.Группа КАК Группа) КАК Товары ИЗ Документ.Задание КАК Причина";
    let shadowed_pkg = lower_sdbl_to_hir(&parser::parse_sdbl(shadowed_query), Some(config));
    let shadowed_diags: Vec<_> = shadowed_pkg
        .all_diagnostics()
        .filter(|d| {
            matches!(
                d,
                SdblDiagnostic::UnavailableAlias { .. } | SdblDiagnostic::UnknownField { .. }
            )
        })
        .collect();
    assert!(
        shadowed_diags.is_empty(),
        "inline-table column must shadow outer alias of the same name: {shadowed_diags:?}"
    );
}

#[test]
fn inline_table_subquery_and_outer_alias_attributes_are_collected_for_graph() {
    let config = Arc::new(task_configuration());
    let query = r#"
        ВЫБРАТЬ
            Задание.Ссылка КАК Ссылка,
            Задание.Товары.(
                НомерСтроки КАК НомерСтроки,
                Задание.Комментарий КАК Комментарий,
                ВЫБОР
                    КОГДА Причина В
                        (ВЫБРАТЬ
                            П.Ссылка КАК Ссылка
                        ИЗ
                            Справочник.Причины КАК П
                        ГДЕ
                            П.Группа = &Группа)
                    ТОГДА 1
                    ИНАЧЕ 0
                КОНЕЦ КАК Отмечена
            ) КАК Товары
        ИЗ
            Документ.Задание КАК Задание
    "#;
    let parse = parser::parse_sdbl(query);
    assert!(!parse.has_errors(), "{:?}", parse.errors());

    for package in [
        lower_sdbl_to_hir(&parse, Some(Arc::clone(&config))),
        lower_sdbl_to_hir_for_graph(&parse, Some(config.as_ref())),
    ] {
        let mut attrs = Vec::new();
        let mut tables = Vec::new();
        for q in package.queries() {
            q.hir.collect_resolved_attributes(&mut attrs);
            q.hir.collect_resolved_tables(&mut tables);
        }
        assert!(
            attrs.iter().any(|read| {
                read.mdo_type == MdoType::Catalog
                    && read.object_name == "Причины"
                    && read.section_name.is_none()
                    && read.attr_name == "Группа"
            }),
            "subquery attribute `Причины.Группа` inside inline table must be collected: {attrs:?}"
        );
        assert!(
            attrs.iter().any(|read| {
                read.mdo_type == MdoType::Document
                    && read.object_name == "Задание"
                    && read.section_name.is_none()
                    && read.attr_name == "Комментарий"
            }),
            "outer alias attribute `Задание.Комментарий` inside inline table must be collected: {attrs:?}"
        );
        assert!(
            tables.iter().any(|t| matches!(
                t.metadata.as_ref(),
                Some(sdbl_hir::ResolvedTable::Metadata { mdo_type: MdoType::Catalog, name, .. })
                    if name == "Причины"
            )),
            "subquery table `Справочник.Причины` must be collected"
        );
    }

    // Correlated outer alias reference inside a subquery inside an inline table, unaliased
    // outer source, and `ЗНАЧЕНИЕ(...)` with an outer alias named `Справочник`.
    let correlated = r#"
        ВЫБРАТЬ
            З.Товары.(
                ВЫБОР КОГДА Причина В (
                    ВЫБРАТЬ П.Ссылка ИЗ Справочник.Причины КАК П ГДЕ П.Группа = З.Комментарий
                ) ТОГДА 1 ИНАЧЕ 0 КОНЕЦ КАК Флаг
            ) КАК Товары
        ИЗ Документ.Задание КАК З
    "#;
    let corr_pkg =
        lower_sdbl_to_hir_for_graph(&parser::parse_sdbl(correlated), Some(config.as_ref()));
    let mut corr_attrs = Vec::new();
    for q in corr_pkg.queries() {
        q.hir.collect_resolved_attributes(&mut corr_attrs);
    }
    assert!(
        corr_attrs.iter().any(|read| {
            read.mdo_type == MdoType::Document
                && read.object_name == "Задание"
                && read.section_name.is_none()
                && read.attr_name == "Комментарий"
        }),
        "correlated outer ref `З.Комментарий` inside inline-table subquery must be collected: {corr_attrs:?}"
    );

    let unaliased =
        "ВЫБРАТЬ Задание.Товары.(Задание.Комментарий КАК К) КАК Товары ИЗ Документ.Задание";
    let unaliased_pkg =
        lower_sdbl_to_hir_for_graph(&parser::parse_sdbl(unaliased), Some(config.as_ref()));
    let mut unaliased_attrs = Vec::new();
    for q in unaliased_pkg.queries() {
        q.hir.collect_resolved_attributes(&mut unaliased_attrs);
    }
    assert!(
        unaliased_attrs.iter().any(|read| {
            read.mdo_type == MdoType::Document
                && read.object_name == "Задание"
                && read.section_name.is_none()
                && read.attr_name == "Комментарий"
        }),
        "unaliased outer source `Задание.Комментарий` must be collected: {unaliased_attrs:?}"
    );

    let value_lit = "ВЫБРАТЬ Справочник.Товары.(ЗНАЧЕНИЕ(Справочник.Комментарий.ПустаяСсылка) КАК В) КАК Товары ИЗ Документ.Задание КАК Справочник";
    let value_pkg =
        lower_sdbl_to_hir_for_graph(&parser::parse_sdbl(value_lit), Some(config.as_ref()));
    let mut value_attrs = Vec::new();
    for q in value_pkg.queries() {
        q.hir.collect_resolved_attributes(&mut value_attrs);
    }
    assert!(
        !value_attrs.iter().any(|read| {
            read.mdo_type == MdoType::Document
                && read.object_name == "Задание"
                && read.attr_name == "Комментарий"
        }),
        "`ЗНАЧЕНИЕ(...)` must not produce a false column attribute read: {value_attrs:?}"
    );

    // Local source without metadata (journal / parameter table) must shadow outer alias of the same name.
    let mut cfg_with_journal = task_configuration();
    cfg_with_journal.set_document_journals(["Продажи".to_string()].into_iter().collect());
    for shadowed_subq in [
        "ВЫБРАТЬ 1 ИЗ Документ.Задание КАК Ж ГДЕ &Текст В (ВЫБРАТЬ Ж.Комментарий ИЗ ЖурналДокументов.Продажи КАК Ж)",
        "ВЫБРАТЬ Т.Ссылка КАК С ИЗ Документ.Задание КАК Т ГДЕ Т.Ссылка В (ВЫБРАТЬ Т.Комментарий ИЗ &Таблица КАК Т)",
    ] {
        let pkg =
            lower_sdbl_to_hir_for_graph(&parser::parse_sdbl(shadowed_subq), Some(&cfg_with_journal));
        let mut attrs = Vec::new();
        for q in pkg.queries() {
            q.hir.collect_resolved_attributes(&mut attrs);
        }
        assert!(
            attrs.is_empty(),
            "local source with metadata == None must shadow outer alias in `{shadowed_subq}`: {attrs:?}"
        );
    }

    // Inline-table column `Причина` takes priority over an unaliased outer `Справочник.Причина` in `query_ref`.
    let mut cfg_with_same_name = task_configuration();
    let mut other_reason = MetadataObject::new(MdoType::Catalog, "Причина");
    other_reason.add_attribute(Attribute {
        name: "Группа".into(),
        name_en: None,
        attr_type: AttributeType::Boolean,
    });
    cfg_with_same_name.add_metadata_object(other_reason);
    let ts_shadow = "ВЫБРАТЬ З.Товары.(Причина.Группа КАК Группа) КАК Товары ИЗ Документ.Задание КАК З, Справочник.Причина";
    let ts_shadow_pkg =
        lower_sdbl_to_hir_for_graph(&parser::parse_sdbl(ts_shadow), Some(&cfg_with_same_name));
    let mut ts_shadow_attrs = Vec::new();
    for q in ts_shadow_pkg.queries() {
        q.hir.collect_resolved_attributes(&mut ts_shadow_attrs);
    }
    assert!(
        !ts_shadow_attrs
            .iter()
            .any(|read| read.object_name == "Причина" && read.attr_name == "Группа"),
        "inline-table column must not bind to outer `Справочник.Причина`: {ts_shadow_attrs:?}"
    );

    // `ТИП(Справочник.Комментарий)` inside a subquery must not bind to outer alias `КАК Справочник`.
    let mut cfg_with_type = task_configuration();
    cfg_with_type.add_metadata_object(MetadataObject::new(MdoType::Catalog, "Комментарий"));
    let type_subq = "ВЫБРАТЬ 1 ИЗ Документ.Задание КАК Справочник ГДЕ &Тип В (ВЫБРАТЬ ТИП(Справочник.Комментарий) КАК Т ИЗ Справочник.Причины КАК П)";
    let type_pkg =
        lower_sdbl_to_hir_for_graph(&parser::parse_sdbl(type_subq), Some(&cfg_with_type));
    let mut type_attrs = Vec::new();
    for q in type_pkg.queries() {
        q.hir.collect_resolved_attributes(&mut type_attrs);
    }
    assert!(
        type_attrs.is_empty(),
        "`ТИП(...)` must not produce a false correlated attribute read: {type_attrs:?}"
    );

    // Inline-table chain tokens stay `FieldName` even when trailing hops are unknown or an
    // outer alias shares the head's name (composite/unknown tails must not paint as unresolved).
    for (sql, needle) in [
        (
            "ВЫБРАТЬ Причина.Товары.(Причина.НетТакого КАК Х) ИЗ Документ.Задание КАК Причина",
            "Причина.НетТакого",
        ),
        ("ВЫБРАТЬ З.Товары.(Причина.Ссылка.НетТакого КАК Х) ИЗ Документ.Задание КАК З", "Ссылка"),
    ] {
        let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(sql), Some(Arc::clone(&config)));
        let pos = (sql.find(needle).unwrap() as u32).into();
        assert_eq!(
            pkg.source_map.token_at_position(pos).map(|(_, c)| c),
            Some(sdbl_hir::TokenCategory::FieldName),
            "expected FieldName for `{needle}` in `{sql}`"
        );
    }
}

#[test]
fn type_function_emits_referenced_metadata_object_and_ignores_primitives() {
    let mut cfg = task_configuration();
    cfg.add_metadata_object(MetadataObject::new(MdoType::Catalog, "Цены"));
    cfg.add_metadata_object(MetadataObject::new(MdoType::Catalog, "Товары"));
    let cfg = Arc::new(cfg);

    for query in [
        "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Справочник.Товары КАК Т ГДЕ ТИПЗНАЧЕНИЯ(Т.Ссылка) = ТИП(Справочник.Цены)",
        "SELECT T.Ref AS Ref FROM Catalog.Товары AS T WHERE VALUETYPE(T.Ref) = TYPE(Catalog.Цены)",
    ] {
        let parse = parser::parse_sdbl(query);
        assert!(!parse.has_errors(), "{:?}", parse.errors());
        for pkg in [
            lower_sdbl_to_hir(&parse, Some(Arc::clone(&cfg))),
            lower_sdbl_to_hir_for_graph(&parse, Some(cfg.as_ref())),
        ] {
            let mut objs = Vec::new();
            for q in pkg.queries() {
                q.hir.collect_referenced_objects(&mut objs);
            }
            assert!(
                objs.iter().any(|(ty, name)| *ty == MdoType::Catalog && name == "Цены"),
                "`ТИП(Справочник.Цены)` must emit referenced object in `{query}`: {objs:?}"
            );
        }
    }

    // `ТИП(...)` inside a non-first UNION ALL branch of an IN-subquery is also lowered and collected.
    let union_in = "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Справочник.Причины КАК Т ГДЕ Т.Ссылка В (ВЫБРАТЬ 1 КАК Х ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ ТИП(Справочник.Цены) КАК Х)";
    let union_in_pkg =
        lower_sdbl_to_hir_for_graph(&parser::parse_sdbl(union_in), Some(cfg.as_ref()));
    let mut union_objs = Vec::new();
    for q in union_in_pkg.queries() {
        q.hir.collect_referenced_objects(&mut union_objs);
    }
    assert!(
        union_objs.iter().any(|(ty, name)| *ty == MdoType::Catalog && name == "Цены"),
        "`ТИП(Справочник.Цены)` in UNION ALL branch of IN-subquery must emit referenced object: {union_objs:?}"
    );
    let has_union_all_flag = union_in_pkg.queries().iter().any(|q| {
        q.hir.where_clause.as_ref().is_some_and(|w| match w {
            sdbl_hir::ExprHir::In { values: sdbl_hir::InValues::Subquery(sq), .. } => {
                sq.unions.len() == 1 && sq.unions[0].all
            }
            _ => false,
        })
    });
    assert!(has_union_all_flag, "IN-subquery UNION ALL must preserve `all: true` on UnionHir");

    // Non-first UNION ALL branches of an IN-subquery must report RefOveruse only once, even when
    // the branch reuses the outer query's alias.
    let ref_overuse_in_union = "ВЫБРАТЬ Т.Ссылка КАК С ИЗ Справочник.Причины КАК Т ГДЕ Т.Ссылка В (ВЫБРАТЬ П.Ссылка КАК С ИЗ Справочник.Причины КАК П ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ Т.Ссылка.Ссылка КАК С ИЗ Справочник.Причины КАК Т)";
    let ref_overuse_pkg =
        lower_sdbl_to_hir(&parser::parse_sdbl(ref_overuse_in_union), Some(Arc::clone(&cfg)));
    let ref_overuse_count = ref_overuse_pkg
        .all_diagnostics()
        .filter(|d| matches!(d, SdblDiagnostic::RefOveruse { .. }))
        .count();
    assert_eq!(ref_overuse_count, 1, "UNION ALL branch of IN-subquery must report RefOveruse once");

    for prim_query in [
        "ВЫБРАТЬ 1 КАК А ГДЕ ТИПЗНАЧЕНИЯ(1) = ТИП(ЧИСЛО)",
        "ВЫБРАТЬ 1 КАК А ГДЕ ТИПЗНАЧЕНИЯ(\"x\") = ТИП(СТРОКА)",
        "ВЫБРАТЬ 1 КАК А ГДЕ ТИПЗНАЧЕНИЯ(ИСТИНА) = ТИП(БУЛЕВО)",
        "SELECT 1 AS A WHERE VALUETYPE(1) = TYPE(NUMBER)",
    ] {
        let pkg = lower_sdbl_to_hir_for_graph(&parser::parse_sdbl(prim_query), Some(cfg.as_ref()));
        let mut objs = Vec::new();
        for q in pkg.queries() {
            q.hir.collect_referenced_objects(&mut objs);
        }
        assert!(
            objs.is_empty(),
            "primitive TYPE() must not emit objects in `{prim_query}`: {objs:?}"
        );
    }
}

#[test]
fn unknown_field_validates_temp_tables_and_calculation_register_schedule_data() {
    use bsl_metadata::{Dimension, Register, RegisterResource};

    let mut cfg = task_configuration();
    let mut hours_res = RegisterResource::new(Uuid::new_v4(), "Часы");
    hours_res.set_attr_type(AttributeType::Number { precision: 10, scale: 2 });
    cfg.add_register(
        Register::builder()
            .uuid(Uuid::new_v4())
            .name("ГрафикиРаботы")
            .mdo_type(MdoType::InformationRegister)
            .add_resource(hours_res)
            .build(),
    );
    let emp_dim = Dimension::builder()
        .uuid(Uuid::new_v4())
        .name("Сотрудник")
        .deny_incomplete_values(false)
        .master(false)
        .indexing(String::new())
        .build();
    cfg.add_register(
        Register::builder()
            .uuid(Uuid::new_v4())
            .name("Начисления")
            .mdo_type(MdoType::CalculationRegister)
            .add_dimension(emp_dim)
            .schedule(Some("ГрафикиРаботы".to_string()))
            .schedule_value(Some("Часы".to_string()))
            .build(),
    );
    cfg.add_register(
        Register::builder()
            .uuid(Uuid::new_v4())
            .name("НачисленияБезГрафика")
            .mdo_type(MdoType::CalculationRegister)
            .build(),
    );
    let cfg = Arc::new(cfg);

    // 1. Temporary table with explicit named fields reports unknown fields.
    let vt_bad = "ВЫБРАТЬ 1 КАК Поле ПОМЕСТИТЬ ВТ; ВЫБРАТЬ ВТ.НетТакогоПоля КАК Поле ИЗ ВТ КАК ВТ";
    let vt_bad_pkg = lower_sdbl_to_hir(&parser::parse_sdbl(vt_bad), Some(Arc::clone(&cfg)));
    assert!(
        vt_bad_pkg.all_diagnostics().any(|d| matches!(
            d,
            SdblDiagnostic::UnknownField { field_name, .. } if field_name == "НетТакогоПоля"
        )),
        "expected UnknownField on temp table: {:?}",
        vt_bad_pkg.all_diagnostics().collect::<Vec<_>>()
    );

    let vt_ok = "ВЫБРАТЬ 1 КАК Поле ПОМЕСТИТЬ ВТ; ВЫБРАТЬ ВТ.Поле КАК Поле ИЗ ВТ КАК ВТ";
    let vt_ok_pkg = lower_sdbl_to_hir(&parser::parse_sdbl(vt_ok), Some(Arc::clone(&cfg)));
    assert!(
        !vt_ok_pkg.all_diagnostics().any(|d| matches!(d, SdblDiagnostic::UnknownField { .. })),
        "valid temp-table field must not emit UnknownField"
    );

    // Wildcard, inline-table expansion, unnamed CASE expression, and metadata-less queries keep
    // field_model_complete = false (no false positives, and preserves METADATA_DEPENDENT_CODES).
    let vt_star =
        "ВЫБРАТЬ * ПОМЕСТИТЬ ВТ ИЗ Справочник.Причины; ВЫБРАТЬ ВТ.Любое КАК Х ИЗ ВТ КАК ВТ";
    let vt_star_pkg = lower_sdbl_to_hir(&parser::parse_sdbl(vt_star), Some(Arc::clone(&cfg)));
    assert!(
        !vt_star_pkg.all_diagnostics().any(|d| matches!(d, SdblDiagnostic::UnknownField { .. })),
        "wildcard temp table must not emit false UnknownField"
    );

    let vt_inline = "ВЫБРАТЬ Т.Товары.(Причина) ПОМЕСТИТЬ ВТ ИЗ Документ.Задание КАК Т; ВЫБРАТЬ ВТ.Любое КАК Х ИЗ ВТ КАК ВТ";
    let vt_inline_pkg = lower_sdbl_to_hir(&parser::parse_sdbl(vt_inline), Some(Arc::clone(&cfg)));
    assert!(
        !vt_inline_pkg.all_diagnostics().any(|d| matches!(d, SdblDiagnostic::UnknownField { .. })),
        "inline-table temp table must not emit false UnknownField: {:?}",
        vt_inline_pkg.all_diagnostics().collect::<Vec<_>>()
    );

    let vt_unnamed_case = "ВЫБРАТЬ ВЫБОР КОГДА ИСТИНА ТОГДА 1 ИНАЧЕ 0 КОНЕЦ ПОМЕСТИТЬ ВТ; ВЫБРАТЬ ВТ.Поле1 КАК Х ИЗ ВТ КАК ВТ";
    let vt_unnamed_case_pkg =
        lower_sdbl_to_hir(&parser::parse_sdbl(vt_unnamed_case), Some(Arc::clone(&cfg)));
    assert!(
        !vt_unnamed_case_pkg
            .all_diagnostics()
            .any(|d| matches!(d, SdblDiagnostic::UnknownField { .. })),
        "unnamed CASE temp table must not emit false UnknownField"
    );

    let vt_paren_member = "ВЫБРАТЬ (Т.Ссылка).Наименование ПОМЕСТИТЬ ВТ ИЗ Справочник.Причины КАК Т; ВЫБРАТЬ ВТ.Наименование КАК Х ИЗ ВТ КАК ВТ";
    let vt_paren_member_pkg =
        lower_sdbl_to_hir(&parser::parse_sdbl(vt_paren_member), Some(Arc::clone(&cfg)));
    assert!(
        !vt_paren_member_pkg
            .all_diagnostics()
            .any(|d| matches!(d, SdblDiagnostic::UnknownField { .. })),
        "parenthesized member dereference temp table must not emit false UnknownField"
    );

    let vt_no_meta_pkg = lower_sdbl_to_hir(&parser::parse_sdbl(vt_bad), None);
    assert!(
        !vt_no_meta_pkg.all_diagnostics().any(|d| matches!(d, SdblDiagnostic::UnknownField { .. })),
        "temp table without metadata must not emit UnknownField"
    );

    // 2. CalculationRegister.ДанныеГрафика validates schedule-value fields when <ScheduleValue> is set.
    let sched_bad = "ВЫБРАТЬ ДанныеГрафика.НомерСтроки КАК НомерСтроки, ДанныеГрафика.ЧасыФактическийПериодДействия КАК Окей, ДанныеГрафика.ЧасыФактическийПериодДейстВВВ КАК Часы ИЗ РегистрРасчета.Начисления.ДанныеГрафика(Регистратор = &Регистратор) КАК ДанныеГрафика";
    let sched_bad_pkg = lower_sdbl_to_hir(&parser::parse_sdbl(sched_bad), Some(Arc::clone(&cfg)));
    let unknown_fields: Vec<_> = sched_bad_pkg
        .all_diagnostics()
        .filter_map(|d| match d {
            SdblDiagnostic::UnknownField { field_name, .. } => Some(field_name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(unknown_fields, ["ЧасыФактическийПериодДейстВВВ"]);

    // Synthetic schedule-value fields are marked standard (not declared register attributes), so
    // graph attribute_of / metadata_references stay clean.
    let mut resolved_attrs = Vec::new();
    for q in sched_bad_pkg.queries() {
        q.hir.collect_resolved_attributes(&mut resolved_attrs);
    }
    assert!(
        !resolved_attrs.iter().any(|read| read.attr_name.starts_with("Часы")),
        "synthetic ДанныеГрафика schedule-value fields must not emit attribute_of: {resolved_attrs:?}"
    );

    // Without <ScheduleValue> in metadata, ДанныеГрафика stays conservative (no false positives).
    let sched_unspec = "ВЫБРАТЬ ДГ.ЧасыФактическийПериодДействия КАК Часы ИЗ РегистрРасчета.НачисленияБезГрафика.ДанныеГрафика(Регистратор = &Регистратор) КАК ДГ";
    let sched_unspec_pkg = lower_sdbl_to_hir(&parser::parse_sdbl(sched_unspec), Some(cfg));
    assert!(
        !sched_unspec_pkg
            .all_diagnostics()
            .any(|d| matches!(d, SdblDiagnostic::UnknownField { .. })),
        "ДанныеГрафика without ScheduleValue must stay silent"
    );
}

#[test]
fn query_function_compatibility_mode_checks_platform_release() {
    let config_with_mode = |mode: &str| -> Arc<Configuration> {
        let xml = format!(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><Configuration><Properties><Name>Test</Name><CompatibilityMode>{mode}</CompatibilityMode></Properties></Configuration></MetaDataObject>"#
        );
        Arc::new(Configuration::from_xml_str(&xml).unwrap())
    };

    let cfg_17 = config_with_mode("Version8_3_17");
    let cfg_20 = config_with_mode("Version8_3_20");
    let cfg_27 = config_with_mode("Version8_3_27");
    let cfg_dont = config_with_mode("DontUse");

    // 8.3.17 rejects 8.3.20+ (`ВРЕГ`, `SQRT`) and 8.3.22+ (`УНИКАЛЬНЫЙИДЕНТИФИКАТОР`) functions,
    // while keeping pre-8.3.20 functions (`ПОДСТРОКА`) and `ВЫРАЗИТЬ(... КАК СТРОКА(10))` clean.
    let q_vreg = "ВЫБРАТЬ ВРЕГ(Т.Наименование) КАК Имя ИЗ Справочник.Товары КАК Т";
    let pkg_17 = lower_sdbl_to_hir(&parser::parse_sdbl(q_vreg), Some(Arc::clone(&cfg_17)));
    assert!(
        pkg_17.all_diagnostics().any(|d| matches!(
            d,
            SdblDiagnostic::UnknownFunction { function_name, available_since: Some("8.3.20"), .. }
                if function_name == "ВРЕГ"
        )),
        "ВРЕГ must be rejected on Version8_3_17: {:?}",
        pkg_17.all_diagnostics().collect::<Vec<_>>()
    );
    let q_cast = "ВЫБРАТЬ ПОДСТРОКА(ВЫРАЗИТЬ(Т.Наименование КАК СТРОКА(10)), 1, 2) КАК Имя ИЗ Справочник.Товары КАК Т";
    let pkg_cast_17 = lower_sdbl_to_hir(&parser::parse_sdbl(q_cast), Some(Arc::clone(&cfg_17)));
    assert!(
        !pkg_cast_17.all_diagnostics().any(|d| matches!(d, SdblDiagnostic::UnknownFunction { .. })),
        "ПОДСТРОКА and ВЫРАЗИТЬ(... КАК СТРОКА(10)) must stay valid on Version8_3_17"
    );

    // 8.3.20 accepts `ВРЕГ`, rejects `УНИКАЛЬНЫЙИДЕНТИФИКАТОР` (8.3.22).
    let pkg_20 = lower_sdbl_to_hir(&parser::parse_sdbl(q_vreg), Some(Arc::clone(&cfg_20)));
    assert!(
        !pkg_20.all_diagnostics().any(|d| matches!(d, SdblDiagnostic::UnknownFunction { .. })),
        "ВРЕГ must be accepted on Version8_3_20"
    );
    let q_uuid = "ВЫБРАТЬ УНИКАЛЬНЫЙИДЕНТИФИКАТОР(Т.Ссылка) КАК Ид ИЗ Справочник.Товары КАК Т";
    let pkg_uuid_20 = lower_sdbl_to_hir(&parser::parse_sdbl(q_uuid), Some(cfg_20));
    assert!(pkg_uuid_20.all_diagnostics().any(|d| matches!(
        d,
        SdblDiagnostic::UnknownFunction { available_since: Some("8.3.22"), .. }
    )));

    // 8.3.27, DontUse, and malformed mode strings accept all of them without panicking or false positives.
    let cfg_malformed = config_with_mode("Version8_3_+17");
    for cfg in [cfg_27, cfg_dont, cfg_malformed] {
        let pkg = lower_sdbl_to_hir(&parser::parse_sdbl(q_uuid), Some(cfg));
        assert!(!pkg
            .all_diagnostics()
            .any(|d| matches!(d, SdblDiagnostic::UnknownFunction { .. })));
    }
}

#[test]
fn virtual_table_dimension_filter_in_where_flags_empty_condition_param() {
    use bsl_metadata::{Dimension, Register, RegisterResource};

    let mut cfg = task_configuration();
    let mut qty = RegisterResource::new(Uuid::new_v4(), "Количество");
    qty.set_attr_type(AttributeType::Number { precision: 15, scale: 3 });
    let warehouse = Dimension::builder()
        .uuid(Uuid::new_v4())
        .name("Склад")
        .deny_incomplete_values(false)
        .master(false)
        .indexing(String::new())
        .build();
    let item = Dimension::builder()
        .uuid(Uuid::new_v4())
        .name("Номенклатура")
        .deny_incomplete_values(false)
        .master(false)
        .indexing(String::new())
        .build();
    cfg.add_register(
        Register::builder()
            .uuid(Uuid::new_v4())
            .name("ТоварыНаСкладах")
            .mdo_type(MdoType::AccumulationRegister)
            .add_dimension(warehouse)
            .add_dimension(item)
            .add_resource(qty)
            .build(),
    );
    let cfg = Arc::new(cfg);

    let count_vt_diags = |sql: &str| {
        lower_sdbl_to_hir(&parser::parse_sdbl(sql), Some(Arc::clone(&cfg)))
            .all_diagnostics()
            .filter(|d| matches!(d, SdblDiagnostic::VirtualTableCallWithoutParameters { .. }))
            .count()
    };

    // Reported: dimension filter in WHERE while condition param is empty (#388 / std657),
    // with targeted message naming the dimension and the actual virtual-table parameter slots.
    let vt_where_pkg = lower_sdbl_to_hir(
        &parser::parse_sdbl(
            "ВЫБРАТЬ Обороты.Номенклатура КАК Номенклатура, Обороты.КоличествоОборот КАК Количество ИЗ РегистрНакопления.ТоварыНаСкладах.Обороты(&Начало, &Конец) КАК Обороты ГДЕ Обороты.Склад = &Склад",
        ),
        Some(Arc::clone(&cfg)),
    );
    let vt_where_diags: Vec<_> = vt_where_pkg
        .all_diagnostics()
        .filter(|d| matches!(d, SdblDiagnostic::VirtualTableCallWithoutParameters { .. }))
        .collect();
    assert_eq!(vt_where_diags.len(), 1);
    match vt_where_diags[0] {
        SdblDiagnostic::VirtualTableCallWithoutParameters {
            expected_params,
            filter_in_where,
            ..
        } => {
            assert_eq!(filter_in_where.as_deref(), Some("Склад"));
            assert!(expected_params.iter().any(|p| p == "НачалоПериода"));
            let msg = vt_where_diags[0].message();
            assert!(msg.contains("Склад") && msg.contains("Условие"), "unexpected message: {msg}");
        }
        _ => unreachable!(),
    }
    assert_eq!(
        count_vt_diags(
            "ВЫБРАТЬ Остатки.Номенклатура КАК Номенклатура, Остатки.КоличествоОстаток КАК Количество ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период, ) КАК Остатки ГДЕ Остатки.Склад = &Склад"
        ),
        1
    );
    assert_eq!(
        count_vt_diags(
            "ВЫБРАТЬ Остатки.Номенклатура КАК Н ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период) КАК Остатки ГДЕ Остатки.Склад В (&СписокСкладов)"
        ),
        1
    );

    // Silent: no WHERE, condition already filled, resource-only filter, OR branch, cross-table
    // condition, optional side of flat or nested LEFT/RIGHT/FULL JOIN, any subquery in the
    // conjunct or dot-dereference implicit join (std657 §2.1), or predicate mixing a dimension
    // with a computed output resource.
    for silent in [
        "ВЫБРАТЬ Остатки.Номенклатура КАК Н ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период, ) КАК Остатки",
        "ВЫБРАТЬ Остатки.Номенклатура КАК Н ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период, Номенклатура = &Ном) КАК Остатки ГДЕ Остатки.Склад = &Склад",
        "ВЫБРАТЬ Остатки.Номенклатура КАК Н ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период, ) КАК Остатки ГДЕ Остатки.КоличествоОстаток > 0",
        "ВЫБРАТЬ Остатки.Номенклатура КАК Н ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период, ) КАК Остатки ГДЕ Остатки.Склад = &Склад ИЛИ Остатки.КоличествоОстаток > 0",
        "ВЫБРАТЬ Остатки.Номенклатура КАК Н ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период, ) КАК Остатки ГДЕ Остатки.Склад.ПометкаУдаления = ЛОЖЬ",
        "ВЫБРАТЬ Остатки.Номенклатура КАК Н ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период, ) КАК Остатки ГДЕ (Остатки.Склад).ПометкаУдаления = ЛОЖЬ",
        "ВЫБРАТЬ Остатки.Номенклатура КАК Н ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период, ) КАК Остатки ГДЕ (Остатки.Склад).ПометкаУдаления",
        "ВЫБРАТЬ Остатки.Номенклатура КАК Н ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период, ) КАК Остатки ГДЕ ВЫРАЗИТЬ(Остатки.Склад КАК Справочник.Причины).Наименование = &Н",
        "ВЫБРАТЬ Остатки.Номенклатура КАК Н ИЗ Справочник.Причины КАК П ВНУТРЕННЕЕ СОЕДИНЕНИЕ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период, ) КАК Остатки ПО ИСТИНА ГДЕ Остатки.Склад = П.Ссылка",
        "ВЫБРАТЬ Остатки.Номенклатура КАК Н ИЗ Справочник.Причины КАК П ЛЕВОЕ СОЕДИНЕНИЕ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период, ) КАК Остатки ПО ИСТИНА ГДЕ Остатки.Склад = &Склад",
        "ВЫБРАТЬ Остатки.Номенклатура КАК Н ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период, ) КАК Остатки ПРАВОЕ СОЕДИНЕНИЕ Справочник.Причины КАК П ПО ИСТИНА ГДЕ Остатки.Склад = &Склад",
        "ВЫБРАТЬ Остатки.Номенклатура КАК Н ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период, ) КАК Остатки ПОЛНОЕ СОЕДИНЕНИЕ Справочник.Причины КАК П ПО ИСТИНА ГДЕ Остатки.Склад = &Склад",
        "ВЫБРАТЬ О.Номенклатура КАК Н ИЗ Справочник.Причины КАК А ВНУТРЕННЕЕ СОЕДИНЕНИЕ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период) КАК О ПРАВОЕ СОЕДИНЕНИЕ Справочник.Причины КАК Б ПО ИСТИНА ПО ИСТИНА ГДЕ О.Склад = &Склад",
        "ВЫБРАТЬ О.Номенклатура КАК Н ИЗ Справочник.Причины КАК А ЛЕВОЕ СОЕДИНЕНИЕ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период) КАК О ВНУТРЕННЕЕ СОЕДИНЕНИЕ Справочник.Причины КАК Б ПО ИСТИНА ПО ИСТИНА ГДЕ О.Склад = &Склад",
        "ВЫБРАТЬ Остатки.Номенклатура КАК Н ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период) КАК Остатки ГДЕ Остатки.Склад В (ВЫБРАТЬ ПЕРВЫЕ 1 Б.Ссылка КАК С ИЗ Справочник.Причины КАК Б УПОРЯДОЧИТЬ ПО С)",
        "ВЫБРАТЬ Остатки.Номенклатура КАК Н ИЗ Справочник.Причины КАК П ВНУТРЕННЕЕ СОЕДИНЕНИЕ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период, ) КАК Остатки ПО ИСТИНА ГДЕ Остатки.Склад В (ВЫБРАТЬ Внутр.Ссылка ИЗ Справочник.Причины КАК Внутр ГДЕ Внутр.Ссылка = П.Ссылка)",
        "ВЫБРАТЬ О.Номенклатура КАК Н ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период) КАК О ГДЕ О.Склад В (ВЫБРАТЬ Ключ КАК С ИЗ (ВЫБРАТЬ Б.Ссылка КАК Ключ ИЗ Справочник.Причины КАК Б) ГДЕ О.КоличествоОстаток > 0)",
        "ВЫБРАТЬ О.Номенклатура КАК Н ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период, ) КАК О, Справочник.Причины КАК П ГДЕ О.Склад В (ВЫБРАТЬ П.Группа КАК С ИЗ &ТЗ)",
        "ВЫБРАТЬ (Т.Ссылка).Наименование ПОМЕСТИТЬ ВТ ИЗ Справочник.Причины КАК Т; ВЫБРАТЬ О.Номенклатура КАК Н ИЗ Справочник.Причины КАК П ПРАВОЕ СОЕДИНЕНИЕ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период) КАК О ПО П.Ссылка = О.Номенклатура ГДЕ О.Склад В (ВЫБРАТЬ &Склад КАК С ИЗ ВТ ГДЕ Ссылка = &Причина)",
        "ВЫБРАТЬ Остатки.Номенклатура КАК Н ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период, ) КАК Остатки ГДЕ Остатки.Склад = ВЫБОР КОГДА Остатки.КоличествоОстаток > 0 ТОГДА &С1 ИНАЧЕ &С2 КОНЕЦ",
    ] {
        assert_eq!(count_vt_diags(silent), 0, "must stay silent: `{silent}`");
    }
}
