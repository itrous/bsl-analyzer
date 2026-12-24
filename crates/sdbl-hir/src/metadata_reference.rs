use bsl_metadata::declaration_identity::DeclarationSegment;
use bsl_metadata::MdoType;
use text_size::TextRange;

/// A query token bound by its own scope, before source-set identity is attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataReference {
    pub range: TextRange,
    pub owner_kind: MdoType,
    pub owner_name: String,
    pub members: Vec<DeclarationSegment>,
    /// True for metadata object names in expressions (`CAST`, `VALUE`, `REFS`), which are not table/container sources.
    pub is_expression_object_ref: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataReferenceIssue {
    pub range: TextRange,
    pub reason: MetadataReferenceIssueKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataReferenceIssueKind {
    Unresolved,
    Ambiguous,
    OutputAlias,
    DerivedField,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configuration() -> std::sync::Arc<bsl_metadata::Configuration> {
        let mut configuration = bsl_metadata::Configuration::new("Preview");
        for (name, uuid) in [("Partners", 1), ("Customers", 2)] {
            let xml=format!("<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses' xmlns:v8='http://v8.1c.ru/8.1/data/core' xmlns:xs='http://www.w3.org/2001/XMLSchema'><Catalog uuid='00000000-0000-0000-0000-{uuid:012}'><Properties><Name>{name}</Name></Properties><ChildObjects><Attribute uuid='00000000-0000-0000-0001-{uuid:012}'><Properties><Name>Caption</Name><Type><v8:Type>xs:string</v8:Type></Type></Properties></Attribute></ChildObjects></Catalog></MetaDataObject>");
            configuration
                .add_metadata_object(bsl_metadata::xml_parser::parse_catalog_xml(&xml).unwrap());
        }
        std::sync::Arc::new(configuration)
    }

    #[test]
    fn query_metadata_references_keep_alias_owner_and_identifier_ranges() {
        let query =
            "SELECT P.Caption, C.Caption FROM Catalog.Partners AS P, Catalog.Customers AS C";
        let lowered = crate::lower_sdbl_to_hir(&parser::parse_sdbl(query), Some(configuration()));
        let fields = lowered
            .source_map
            .metadata_references()
            .iter()
            .filter(|reference| !reference.members.is_empty())
            .collect::<Vec<_>>();
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].owner_name, "Partners");
        assert_eq!(fields[1].owner_name, "Customers");
        assert!(fields.iter().all(|reference| &query[reference.range] == "Caption"));
    }

    #[test]
    fn ambiguous_unqualified_field_is_not_a_confirmed_metadata_reference() {
        let query = "SELECT Caption FROM Catalog.Partners AS P, Catalog.Customers AS C";
        let lowered = crate::lower_sdbl_to_hir(&parser::parse_sdbl(query), Some(configuration()));
        assert!(lowered
            .source_map
            .metadata_references()
            .iter()
            .all(|reference| reference.members.is_empty()));
        assert!(lowered
            .source_map
            .metadata_reference_issues()
            .iter()
            .any(|issue| issue.reason == MetadataReferenceIssueKind::Ambiguous));
    }

    #[test]
    fn query_metadata_references_accept_bilingual_table_roots_and_aliases() {
        for query in [
            "SELECT P.Caption FROM Catalog.Partners AS P",
            "ВЫБРАТЬ П.Caption ИЗ Справочник.Partners КАК П",
        ] {
            let lowered =
                crate::lower_sdbl_to_hir(&parser::parse_sdbl(query), Some(configuration()));
            let fields = lowered
                .source_map
                .metadata_references()
                .iter()
                .filter(|reference| !reference.members.is_empty())
                .collect::<Vec<_>>();
            assert_eq!(fields.len(), 1, "{query}");
            assert_eq!(fields[0].owner_name, "Partners");
            assert_eq!(&query[fields[0].range], "Caption");
        }
    }

    /// `Orders.Partner` refers to `Partners`, whose `Caption` is a string; `Kinds` has `Cash`.
    fn typed_configuration() -> std::sync::Arc<bsl_metadata::Configuration> {
        use bsl_metadata::{Attribute, AttributeType, MetadataObject};
        let mut configuration = (*configuration()).clone();
        let mut orders = MetadataObject::new(MdoType::Document, "Orders");
        orders.add_attribute(Attribute {
            name: "Partner".into(),
            name_en: None,
            attr_type: AttributeType::Ref { mdo_type: MdoType::Catalog, name: "Partners".into() },
        });
        configuration.add_metadata_object(orders);
        let kinds = "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><Enum uuid='00000000-0000-0000-0000-000000000010'><Properties><Name>Kinds</Name></Properties><ChildObjects><EnumValue uuid='00000000-0000-0000-0000-000000000011'><Properties><Name>Cash</Name></Properties></EnumValue></ChildObjects></Enum></MetaDataObject>";
        configuration.add_metadata_object(bsl_metadata::xml_parser::parse_enum_xml(kinds).unwrap());
        std::sync::Arc::new(configuration)
    }

    type Members<'a> = Vec<(String, &'a str)>;

    /// Member references as (metadata path, query text), and the query texts of the issues.
    fn members_and_issues(query: &str) -> (Members<'_>, Vec<&str>) {
        let lowered =
            crate::lower_sdbl_to_hir(&parser::parse_sdbl(query), Some(typed_configuration()));
        let members = lowered
            .source_map
            .metadata_references()
            .iter()
            .filter_map(|found| {
                let member = found.members.last()?;
                let path = format!("{}.{}.{}", found.owner_name, member.kind, member.name);
                Some((path, &query[found.range]))
            })
            .collect();
        let issues = lowered.source_map.metadata_reference_issues();
        (members, issues.iter().map(|issue| &query[issue.range]).collect())
    }

    #[test]
    fn enum_values_and_cast_members_are_references_at_their_names() {
        for query in [
            "SELECT CAST(&P AS Document.Orders).Partner.caption AS A FROM Catalog.Customers AS C \
             WHERE &K = VALUE(Enum.Kinds.cash)",
            "ВЫБРАТЬ ВЫРАЗИТЬ(&P КАК Документ.Orders).Partner.caption КАК А ИЗ Справочник.Customers КАК C \
             ГДЕ &K = ЗНАЧЕНИЕ(Перечисление.Kinds.cash)",
            "SELECT ((CAST(&P AS Document.Orders))).Partner.caption AS A FROM Catalog.Customers AS C \
             WHERE &K = VALUE(Enum.Kinds.cash)",
            "SELECT (CAST(&P AS Document.Orders).Partner).caption AS A FROM Catalog.Customers AS C \
             WHERE &K = VALUE(Enum.Kinds.cash)",
        ] {
            let (members, issues) = members_and_issues(query);
            assert_eq!(
                members,
                [
                    ("Orders.Attribute.Partner".to_string(), "Partner"),
                    ("Partners.Attribute.Caption".to_string(), "caption"),
                    ("Kinds.EnumValue.Cash".to_string(), "cash"),
                ],
                "{query}"
            );
            assert!(issues.is_empty(), "{query}: {issues:?}");
        }
    }

    #[test]
    fn unresolved_enum_values_and_cast_members_are_issues() {
        for (expression, name) in [
            ("VALUE(Enum.Kinds.Missing)", "Missing"),
            ("VALUE(Enum.Unknown.Cash)", "Cash"),
            ("ЗНАЧЕНИЕ(Перечисление.Kinds.Missing)", "Missing"),
            ("CAST(&P AS Document.Orders).Missing", "Missing"),
            ("CAST(&P AS Document.Orders).Partner.Missing", "Missing"),
            ("CAST(&P AS Document.Unknown).Partner", "Partner"),
            ("ВЫРАЗИТЬ(&P КАК Документ.Orders).Missing", "Missing"),
            ("(ВЫРАЗИТЬ(&P КАК Документ.Orders)).Missing", "Missing"),
            ("((CAST(&P AS Document.Orders)).Partner).Inner", "Inner"),
            ("(CAST(&P AS Document.Orders).Partner).Inner", "Inner"),
            ("(C.Caption).Inner", "Inner"),
            ("(O.Partner).Caption", "Caption"),
            ("(CASE WHEN TRUE THEN C.Caption END).Inner", "Inner"),
            ("ISNULL(C.Caption, &P).Inner", "Inner"),
        ] {
            let query = format!(
                "SELECT {expression} AS A FROM Catalog.Customers AS C, Document.Orders AS O"
            );
            let (members, issues) = members_and_issues(&query);
            assert_eq!(issues, [name], "{query}");
            assert!(members.iter().all(|(_, text)| *text != name), "{query}: {members:?}");
        }
    }

    #[test]
    fn names_that_are_no_declared_members_give_neither_references_nor_issues() {
        for expression in [
            "VALUE(Enum.Kinds.EmptyRef)",
            "ЗНАЧЕНИЕ(Перечисление.Kinds.ПустаяСсылка)",
            "VALUE(Catalog.Customers.EmptyRef)",
            "VALUE(Catalog.Customers.Main)",
            "ЗНАЧЕНИЕ(Справочник.Customers.Main)",
            "VALUE(BusinessProcess.Approval.RoutePoint.Start)",
            "ЗНАЧЕНИЕ(БизнесПроцесс.Approval.ТочкаМаршрута.Start)",
            "VALUE(AccumulationRecordType.Receipt)",
            "ЗНАЧЕНИЕ(ВидДвиженияНакопления.Приход)",
            "VALUE(PRESENTATION(Enum.Kinds.Cash))",
            "VALUE(DISTINCT Enum.Kinds.Cash)",
            "CAST(&P AS Catalog.Customers).Presentation",
        ] {
            let query = format!("SELECT {expression} AS A FROM Catalog.Customers AS C");
            let (members, issues) = members_and_issues(&query);
            assert!(members.is_empty() && issues.is_empty(), "{query}: {members:?} {issues:?}");
        }
    }

    #[test]
    fn cast_member_chains_respect_owner_standard_fields_defined_types_and_composites() {
        use bsl_metadata::{Attribute, AttributeType, DefinedType, MetadataObject, Uuid};
        let mut cfg = (*typed_configuration()).clone();
        cfg.add_metadata_object(
            bsl_metadata::xml_parser::parse_chart_of_accounts_xml(
                "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'>\
                 <ChartOfAccounts uuid='11111111-1111-1111-1111-111111111111'>\
                 <Properties><Name>Main</Name></Properties>\
                 </ChartOfAccounts></MetaDataObject>",
            )
            .unwrap(),
        );
        cfg.add_defined_type(
            DefinedType::builder()
                .uuid(Uuid::from_u128(1))
                .name("PartnerRef")
                .underlying_type(AttributeType::Ref {
                    mdo_type: MdoType::Catalog,
                    name: "Partners".into(),
                })
                .build(),
        );
        let mut doc = MetadataObject::new(MdoType::Document, "Bills");
        doc.add_attribute(Attribute {
            name: "Период".into(),
            name_en: None,
            attr_type: AttributeType::DateTime,
        });
        doc.add_attribute(Attribute {
            name: "TypedPartner".into(),
            name_en: None,
            attr_type: AttributeType::DefinedType { name: "PartnerRef".into() },
        });
        doc.add_attribute(Attribute {
            name: "AnyPartner".into(),
            name_en: None,
            attr_type: AttributeType::Composite {
                types: ["Partners", "Customers"]
                    .map(|n| AttributeType::Ref { mdo_type: MdoType::Catalog, name: n.into() })
                    .to_vec(),
            },
        });
        cfg.add_metadata_object(doc);
        let cfg = std::sync::Arc::new(cfg);
        let run = |query: &str| {
            let lowered = crate::lower_sdbl_to_hir(&parser::parse_sdbl(query), Some(cfg.clone()));
            let members: Vec<(String, String)> = lowered
                .source_map
                .metadata_references()
                .iter()
                .filter_map(|found| {
                    let member = found.members.last()?;
                    Some((
                        format!("{}.{}.{}", found.owner_name, member.kind, member.name),
                        query[found.range].to_string(),
                    ))
                })
                .collect();
            let issues: Vec<String> = lowered
                .source_map
                .metadata_reference_issues()
                .iter()
                .map(|issue| query[issue.range].to_string())
                .collect();
            (members, issues)
        };

        // ChartOfAccounts synthesized standard attributes stay standard, not declared Attributes.
        assert_eq!(
            run("SELECT CAST(&A AS ChartOfAccounts.Main).OffBalance AS A FROM Catalog.Customers AS C"),
            (vec![], vec![])
        );
        // A user attribute on Document named like a register standard attribute is still declared.
        assert_eq!(
            run("SELECT CAST(&D AS Document.Bills).Период AS A FROM Catalog.Customers AS C"),
            (vec![("Bills.Attribute.Период".into(), "Период".into())], vec![])
        );
        // Single-ref DefinedType hops resolve after CAST and through parens.
        assert_eq!(
            run("SELECT CAST(&D AS Document.Bills).TypedPartner.Caption AS A, \
                 (CAST(&D AS Document.Bills).TypedPartner).Caption AS B \
                 FROM Catalog.Customers AS C"),
            (
                vec![
                    ("Bills.Attribute.TypedPartner".into(), "TypedPartner".into()),
                    ("Partners.Attribute.Caption".into(), "Caption".into()),
                    ("Bills.Attribute.TypedPartner".into(), "TypedPartner".into()),
                    ("Partners.Attribute.Caption".into(), "Caption".into()),
                ],
                vec![]
            )
        );
        // A composite intermediate field must not collapse to its first branch across parens.
        let (members, issues) = run(
            "SELECT (CAST(&D AS Document.Bills).AnyPartner.Ref).Caption AS A FROM Catalog.Customers AS C",
        );
        assert!(members.iter().all(|(_, text)| text != "Caption"), "{members:?} {issues:?}");
        assert_eq!(issues, vec!["Ref", "Caption"]);
    }

    #[test]
    fn defined_type_characteristic_value_and_composite_dag_do_not_falsely_resolve_or_blow_up() {
        use bsl_metadata::{
            Attribute, AttributeType, DefinedType, MetadataObject, MetadataResolver,
            QueryMetadataResolver, Register, Uuid,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        // CharacteristicValue through DefinedType must not bind to the chart's own attributes.
        let mut cfg = (*typed_configuration()).clone();
        cfg.add_defined_type(
            DefinedType::builder()
                .uuid(Uuid::from_u128(2))
                .name("PropValue")
                .underlying_type(AttributeType::CharacteristicValue { name: "Props".into() })
                .build(),
        );
        let mut props = MetadataObject::new(MdoType::ChartOfCharacteristicTypes, "Props");
        props.add_attribute(Attribute {
            name: "Caption".into(),
            name_en: None,
            attr_type: AttributeType::Boolean,
        });
        cfg.add_metadata_object(props);
        let mut doc = MetadataObject::new(MdoType::Document, "Bills");
        doc.add_attribute(Attribute {
            name: "Prop".into(),
            name_en: None,
            attr_type: AttributeType::DefinedType { name: "PropValue".into() },
        });
        doc.add_attribute(Attribute {
            name: "DirectProp".into(),
            name_en: None,
            attr_type: AttributeType::CharacteristicValue { name: "Props".into() },
        });
        doc.add_attribute(Attribute {
            name: "ChartRef".into(),
            name_en: None,
            attr_type: AttributeType::Ref {
                mdo_type: MdoType::ChartOfCharacteristicTypes,
                name: "Props".into(),
            },
        });
        cfg.add_metadata_object(doc);
        let cfg = Arc::new(cfg);
        for (query, attr) in [
            ("SELECT CAST(&D AS Document.Bills).Prop.Caption AS A FROM Catalog.Customers AS C", "Prop"),
            ("SELECT (CAST(&D AS Document.Bills).Prop).Caption AS A FROM Catalog.Customers AS C", "Prop"),
            ("SELECT B.Prop.Caption AS A FROM Document.Bills AS B", "Prop"),
            ("SELECT CAST(&D AS Document.Bills).DirectProp.Caption AS A FROM Catalog.Customers AS C", "DirectProp"),
            ("SELECT (CAST(&D AS Document.Bills).DirectProp).Caption AS A FROM Catalog.Customers AS C", "DirectProp"),
            ("SELECT B.DirectProp.Caption AS A FROM Document.Bills AS B", "DirectProp"),
        ] {
            let lowered = crate::lower_sdbl_to_hir(&parser::parse_sdbl(query), Some(cfg.clone()));
            let members: Vec<_> = lowered
                .source_map
                .metadata_references()
                .iter()
                .filter_map(|found| {
                    let member = found.members.last()?;
                    Some((
                        format!("{}.{}.{}", found.owner_name, member.kind, member.name),
                        &query[found.range],
                    ))
                })
                .collect();
            let issues: Vec<_> = lowered
                .source_map
                .metadata_reference_issues()
                .iter()
                .map(|issue| &query[issue.range])
                .collect();
            assert_eq!(members, [(format!("Bills.Attribute.{attr}"), attr)], "{query}");
            assert_eq!(issues, ["Caption"], "{query}");
        }
        // A genuine Ref to ChartOfCharacteristicTypes still resolves the chart's own attributes.
        let chart_query =
            "SELECT CAST(&D AS Document.Bills).ChartRef.Caption AS A FROM Catalog.Customers AS C";
        let lowered = crate::lower_sdbl_to_hir(&parser::parse_sdbl(chart_query), Some(cfg.clone()));
        let chart_members: Vec<_> = lowered
            .source_map
            .metadata_references()
            .iter()
            .filter_map(|found| {
                let member = found.members.last()?;
                Some((
                    format!("{}.{}.{}", found.owner_name, member.kind, member.name),
                    &chart_query[found.range],
                ))
            })
            .collect();
        assert_eq!(
            chart_members,
            [
                ("Bills.Attribute.ChartRef".to_string(), "ChartRef"),
                ("Props.Attribute.Caption".to_string(), "Caption"),
            ]
        );
        assert!(lowered.source_map.metadata_reference_issues().is_empty());

        // Composite DefinedType DAG stops at the first composite without expanding branches.
        #[derive(Debug)]
        struct CountingDagResolver {
            calls: AtomicUsize,
            doc: Arc<MetadataObject>,
        }
        impl MetadataResolver for CountingDagResolver {
            fn resolve_defined_type(&self, name: &str) -> Option<AttributeType> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                let idx: usize = name.strip_prefix('D')?.parse().ok()?;
                if idx < 19 {
                    Some(AttributeType::Composite {
                        types: vec![
                            AttributeType::DefinedType { name: format!("D{}", idx + 1) },
                            AttributeType::DefinedType { name: format!("D{}", idx + 2) },
                        ],
                    })
                } else {
                    Some(AttributeType::Boolean)
                }
            }
        }
        impl QueryMetadataResolver for CountingDagResolver {
            fn resolve_metadata_object(
                &self,
                mdo_type: MdoType,
                name: &str,
            ) -> Option<Arc<MetadataObject>> {
                (mdo_type == MdoType::Document && name == "Bills").then(|| self.doc.clone())
            }
            fn resolve_register(&self, _: MdoType, _: &str) -> Option<Arc<Register>> {
                None
            }
        }
        let mut dag_doc = MetadataObject::new(MdoType::Document, "Bills");
        dag_doc.add_attribute(Attribute {
            name: "Field".into(),
            name_en: None,
            attr_type: AttributeType::DefinedType { name: "D0".into() },
        });
        let resolver = CountingDagResolver { calls: AtomicUsize::new(0), doc: Arc::new(dag_doc) };
        let query =
            "SELECT (CAST(&D AS Document.Bills)).Field.Caption AS A FROM Catalog.Customers AS C";
        let lowered =
            crate::lower_sdbl_to_hir_with_resolver(&parser::parse_sdbl(query), Some(&resolver));
        assert_eq!(resolver.calls.load(Ordering::Relaxed), 1);
        let issues: Vec<_> = lowered
            .source_map
            .metadata_reference_issues()
            .iter()
            .map(|issue| &query[issue.range])
            .collect();
        assert_eq!(issues, ["Caption"]);
    }

    #[test]
    fn implicit_physical_table_alias_resolves_select_and_where() {
        let query = "SELECT Partners.Caption FROM Catalog.Partners WHERE partners.Caption = \"x\"";
        let lowered = crate::lower_sdbl_to_hir(&parser::parse_sdbl(query), Some(configuration()));
        assert!(
            lowered.queries().iter().all(|query| query
                .hir
                .diagnostics
                .iter()
                .all(|diagnostic| !diagnostic.is_error())),
            "{lowered:#?}"
        );
        let fields = lowered
            .source_map
            .metadata_references()
            .iter()
            .filter(|reference| !reference.members.is_empty())
            .collect::<Vec<_>>();
        assert_eq!(fields.len(), 2, "{lowered:#?}");
        assert!(fields.iter().all(|reference| reference.owner_name == "Partners"));
    }

    #[test]
    fn explicit_physical_alias_does_not_bind_an_unrelated_owner() {
        let query = "SELECT P.Caption, Customers.Caption FROM Catalog.Partners AS P, Catalog.Customers WHERE Customers.Caption = \"x\"";
        let lowered = crate::lower_sdbl_to_hir(&parser::parse_sdbl(query), Some(configuration()));
        let fields = lowered
            .source_map
            .metadata_references()
            .iter()
            .filter(|reference| !reference.members.is_empty())
            .collect::<Vec<_>>();
        assert_eq!(
            fields.iter().map(|reference| reference.owner_name.as_str()).collect::<Vec<_>>(),
            ["Partners", "Customers", "Customers"]
        );
    }

    #[test]
    fn cast_value_and_refs_record_object_metadata_references() {
        let cases = [
            "ВЫБРАТЬ C.Ссылка ИЗ Справочник.Customers КАК C ГДЕ C.Ссылка ССЫЛКА Справочник.Partners",
            "ВЫБРАТЬ C.Ссылка ИЗ Справочник.Customers КАК C ГДЕ C.Ссылка НЕ ССЫЛКА Справочник.Partners",
            "SELECT C.Ref FROM Catalog.Customers AS C WHERE C.Ref REFS Catalog.Partners",
            "ВЫБРАТЬ C.Ссылка ИЗ Справочник.Customers КАК C ГДЕ C.Ссылка = ВЫРАЗИТЬ(C.Ссылка КАК Справочник.Partners)",
            "SELECT CAST(C.Ref AS Catalog.Partners).Caption FROM Catalog.Customers AS C",
            "ВЫБРАТЬ C.Ссылка ИЗ Справочник.Customers КАК C ГДЕ C.Ссылка = ЗНАЧЕНИЕ(Справочник.Partners.ПустаяСсылка)",
            "SELECT C.Ref FROM Catalog.Customers AS C WHERE C.Ref = VALUE(Catalog.Partners.EmptyRef)",
        ];
        for query in cases {
            let lowered =
                crate::lower_sdbl_to_hir(&parser::parse_sdbl(query), Some(configuration()));
            let partners = lowered
                .source_map
                .metadata_references()
                .iter()
                .filter(|reference| {
                    reference.owner_kind == MdoType::Catalog
                        && reference.owner_name == "Partners"
                        && reference.members.is_empty()
                })
                .collect::<Vec<_>>();
            assert_eq!(
                partners.len(),
                1,
                "query: {query}\nrefs: {:?}",
                lowered.source_map.metadata_references()
            );
            assert_eq!(&query[partners[0].range], "Partners", "query: {query}");
            assert!(partners[0].is_expression_object_ref, "query: {query}");
        }
    }

    #[test]
    fn expression_object_references_skip_primitives_system_enums_and_missing_objects() {
        let query = "\
            ВЫБРАТЬ \
                ВЫРАЗИТЬ(C.Caption КАК СТРОКА(20)) КАК Строка, \
                ВЫРАЗИТЬ(C.Ссылка КАК Справочник.Missing) КАК НетОбъекта \
            ИЗ Справочник.Customers КАК C \
            ГДЕ C.Ссылка = ЗНАЧЕНИЕ(ВидДвиженияНакопления.Приход) \
                И C.Ссылка = ЗНАЧЕНИЕ(Справочник.Missing.ПустаяСсылка) \
                И C.Ссылка ССЫЛКА Справочник.Missing";
        let lowered = crate::lower_sdbl_to_hir(&parser::parse_sdbl(query), Some(configuration()));
        let objects = lowered
            .source_map
            .metadata_references()
            .iter()
            .filter(|reference| reference.members.is_empty())
            .collect::<Vec<_>>();
        assert_eq!(objects.len(), 1, "{objects:#?}");
        assert_eq!(objects[0].owner_name, "Customers");
        assert!(!objects[0].is_expression_object_ref);
    }

    #[test]
    fn graph_only_lowering_does_not_record_expression_metadata_references() {
        let query = "\
            ВЫБРАТЬ C.Ссылка ИЗ Справочник.Customers КАК C \
            ГДЕ C.Ссылка ССЫЛКА Справочник.Partners \
                И C.Ссылка = ВЫРАЗИТЬ(C.Ссылка КАК Справочник.Partners) \
                И C.Ссылка = ЗНАЧЕНИЕ(Справочник.Partners.ПустаяСсылка)";
        let cfg = configuration();
        let lowered =
            crate::lower_sdbl_to_hir_for_graph(&parser::parse_sdbl(query), Some(cfg.as_ref()));
        assert!(
            lowered
                .source_map
                .metadata_references()
                .iter()
                .all(|reference| reference.owner_name != "Partners"),
            "{:?}",
            lowered.source_map.metadata_references()
        );
    }

    #[test]
    fn value_argument_shape_accepts_parens_and_rejects_non_path_forms() {
        let valid = "SELECT VALUE((Catalog.Partners.EmptyRef)) AS X FROM Catalog.Customers AS C";
        let lowered = crate::lower_sdbl_to_hir(&parser::parse_sdbl(valid), Some(configuration()));
        let partners = lowered
            .source_map
            .metadata_references()
            .iter()
            .filter(|reference| reference.owner_name == "Partners")
            .collect::<Vec<_>>();
        assert_eq!(partners.len(), 1, "{partners:#?}");
        assert_eq!(&valid[partners[0].range], "Partners");

        for invalid in [
            "SELECT VALUE(PRESENTATION(Catalog.Partners)) AS X FROM Catalog.Customers AS Catalog",
            "SELECT VALUE(Catalog.Partners.EmptyRef.(Caption)) AS X FROM Catalog.Customers AS C",
            "SELECT VALUE(DISTINCT Catalog.Partners.EmptyRef) AS X FROM Catalog.Customers AS C",
        ] {
            let lowered =
                crate::lower_sdbl_to_hir(&parser::parse_sdbl(invalid), Some(configuration()));
            assert!(
                lowered
                    .source_map
                    .metadata_references()
                    .iter()
                    .all(|reference| reference.owner_name != "Partners"),
                "{invalid}: {:?}",
                lowered.source_map.metadata_references()
            );
        }
    }
}
