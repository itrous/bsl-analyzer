//! Platform types that are variants of a broader platform type.
//!
//! The bundled facts name a parameter by the broadest type it takes: a reader is
//! `ОбъектЧтенияXML`, a node is `УзелDOM`. The value passed is one of the variants, `ЧтениеXML`
//! or `ЭлементDOM`, and the platform help lists those instead.

use crate::platform_type_name::name_eq_ci;

/// The Russian and the English name of a type.
type Names = (&'static str, &'static str);

/// A broader type with its variants. A variant has every member of the broader type. The one
/// exception is `УзелHTML`: a document tree takes it wherever it takes `УзелDOM`.
const FAMILIES: &[(&str, &str, &[Names])] = &[
    (
        "ОбъектЧтенияXML",
        "XMLReaderObject",
        &[
            ("ЧтениеУзловDOM", "DOMNodeReader"),
            ("ЧтениеFastInfoset", "FastInfosetReader"),
            ("ЧтениеXML", "XMLReader"),
        ],
    ),
    (
        "ОбъектЗаписиXML",
        "XMLRecordObject",
        &[
            ("ЗаписьУзловDOM", "DOMNodeWriter"),
            ("ЗаписьFastInfoset", "FastInfosetWriter"),
            ("ЗаписьXML", "XMLWriter"),
        ],
    ),
    ("Поток", "Stream", &[("ФайловыйПоток", "FileStream"), ("ПотокВПамяти", "MemoryStream")]),
    (
        "УзелDOM",
        "DOMNode",
        &[
            ("АтрибутDOM", "DOMAttribute"),
            ("СекцияCDATADOM", "DOMCDATASection"),
            ("УзелСимвольныхДанныхDOM", "DOMCharacterDataNode"),
            ("КомментарийDOM", "DOMComment"),
            ("ДокументDOM", "DOMDocument"),
            ("ФрагментДокументаDOM", "DOMDocumentFragment"),
            ("ОпределениеТипаДокументаDOM", "DOMDocumentType"),
            ("ЭлементDOM", "DOMElement"),
            ("СущностьDOM", "DOMEntity"),
            ("СсылкаНаСущностьDOM", "DOMEntityReference"),
            ("НотацияDOM", "DOMNotation"),
            ("ИнструкцияОбработкиDOM", "DOMProcessingInstruction"),
            ("ТекстDOM", "DOMText"),
            ("ПространствоИменXPath", "XPathNamespace"),
            ("УзелHTML", "HTMLNode"),
        ],
    ),
    (
        "УзелHTML",
        "HTMLNode",
        &[
            ("АтрибутHTML", "HTMLAttribute"),
            ("УзелСимвольныхДанныхHTML", "HTMLCharacterDataNode"),
            ("КомментарийHTML", "HTMLComment"),
            ("ДокументHTML", "HTMLDocument"),
            ("ЭлементHTML", "HTMLElement"),
            ("ТекстHTML", "HTMLText"),
        ],
    ),
    (
        "ЭлементHTML",
        "HTMLElement",
        &[
            ("ЭлементЯкорьHTML", "HTMLAnchorElement"),
            ("ЭлементАплетHTML", "HTMLAppletElement"),
            ("ЭлементТелоHTML", "HTMLBodyElement"),
            ("ЭлементКнопкаHTML", "HTMLButtonElement"),
            ("ЭлементБлокHTML", "HTMLDivElement"),
            ("ЭлементВставкаHTML", "HTMLEmbedElement"),
            ("ЭлементФормаHTML", "HTMLFormElement"),
            ("ЭлементФреймHTML", "HTMLFrameElement"),
            ("ЭлементНаборФреймовHTML", "HTMLFrameSetElement"),
            ("ЭлементЛинияHTML", "HTMLHRElement"),
            ("ЭлементЗаголовокHTML", "HTMLHeadElement"),
            ("ЭлементРазметкаHTML", "HTMLHtmlElement"),
            ("ЭлементПлавающийФреймHTML", "HTMLIFrameElement"),
            ("ЭлементКартинкаHTML", "HTMLImageElement"),
            ("ЭлементВводаHTML", "HTMLInputElement"),
            ("ЭлементСвязьHTML", "HTMLLinkElement"),
            ("ЭлементМетаHTML", "HTMLMetaElement"),
            ("ЭлементОбъектHTML", "HTMLObjectElement"),
            ("ЭлементФорматированногоТекстаHTML", "HTMLPreElement"),
            ("ЭлементСкриптHTML", "HTMLScriptElement"),
            ("ЭлементЗаголовокТаблицыHTML", "HTMLTableCaptionElement"),
            ("ЭлементЯчейкаТаблицыHTML", "HTMLTableCellElement"),
            ("ЭлементКолонкаТаблицыHTML", "HTMLTableColElement"),
            ("ЭлементТаблицаHTML", "HTMLTableElement"),
            ("ЭлементСтрокаТаблицыHTML", "HTMLTableRowElement"),
        ],
    ),
    (
        "КомпонентаСхемыXML",
        "SchemaXMLComponent",
        &[
            ("ФиксированныйФасетСхемыXML", "FixedXMLSchemaFacet"),
            ("ИменованнаяКомпонентаСхемыXML", "NamedSchemaXMLComponent"),
            ("СхемаXML", "XMLSchema"),
            ("ДирективаСхемыXML", "XMLSchemaDirective"),
            ("ФасетСхемыXML", "XMLSchemaFacet"),
            ("ФасетДлиныСхемыXML", "XMLSchemaLengthFacet"),
            ("КомпонентаСвойстваСхемыXML", "XMLSchemaPropertyComponent"),
            ("ФасетОграниченияДиапазонаСхемыXML", "XMLSchemaRangeConstraintFacet"),
            ("ПереопределяемаяКомпонентаСхемыXML", "XMLSchemaRedefinedComponent"),
            ("ОпределениеТипаСхемыXML", "XMLSchemaTypeDefinition"),
            ("АннотацияXS", "XSAnnotation"),
            ("ИнформацияДляПриложенияXS", "XSAppInfo"),
            ("ОбъявлениеАтрибутаXS", "XSAttributeDeclaration"),
            ("ОпределениеГруппыАтрибутовXS", "XSAttributeGroupDefinition"),
            ("ИспользованиеАтрибутаXS", "XSAttributeUse"),
            ("ОпределениеСоставногоТипаXS", "XSComplexTypeDefinition"),
            ("ДокументацияXS", "XSDocumentation"),
            ("ОбъявлениеЭлементаXS", "XSElementDeclaration"),
            ("ФасетПеречисленияXS", "XSEnumerationFacet"),
            ("ФасетКоличестваРазрядовДробнойЧастиXS", "XSFractionDigitsFacet"),
            ("ОпределениеОграниченияИдентичностиXS", "XSIdentityConstraintDefinition"),
            ("ИмпортXS", "XSImport"),
            ("ВключениеXS", "XSInclude"),
            ("ФасетДлиныXS", "XSLengthFacet"),
            ("ФасетМаксимальногоИсключающегоЗначенияXS", "XSMaxExclusiveFacet"),
            ("ФасетМаксимальногоВключающегоЗначенияXS", "XSMaxInclusiveFacet"),
            ("ФасетМаксимальнойДлиныXS", "XSMaxLengthFacet"),
            ("ФасетМинимальногоИсключающегоЗначенияXS", "XSMinExclusiveFacet"),
            ("ФасетМинимальногоВключающегоЗначенияXS", "XSMinInclusiveFacet"),
            ("ФасетМинимальнойДлиныXS", "XSMinLengthFacet"),
            ("ГруппаМоделиXS", "XSModelGroup"),
            ("ОпределениеГруппыМоделиXS", "XSModelGroupDefinition"),
            ("ОбъявлениеНотацииXS", "XSNotationDeclaration"),
            ("ФрагментXS", "XSParticle"),
            ("ФасетОбразцаXS", "XSPatternFacet"),
            ("ПереопределениеXS", "XSRedefine"),
            ("ОпределениеПростогоТипаXS", "XSSimpleTypeDefinition"),
            ("ФасетОбщегоКоличестваРазрядовXS", "XSTotalDigitsFacet"),
            ("ФасетПробельныхСимволовXS", "XSWhitespaceFacet"),
            ("МаскаXS", "XSWildcard"),
            ("ОпределенияXPathXS", "XSXPathDefinition"),
        ],
    ),
    (
        "ОпределениеТипаСхемыXML",
        "XMLSchemaTypeDefinition",
        &[
            ("ОпределениеПростогоТипаXS", "XSSimpleTypeDefinition"),
            ("ОпределениеСоставногоТипаXS", "XSComplexTypeDefinition"),
        ],
    ),
];

/// Whether the platform type `name` is a variant of `base`, directly or through a family
/// between them. A type is not a variant of itself.
pub(crate) fn is_variant_of(name: &str, base: &str) -> bool {
    FAMILIES.iter().find(|(ru, en, _)| name_eq_ci(base, ru, en)).is_some_and(|(_, _, variants)| {
        variants.iter().any(|(ru, en)| name_eq_ci(name, ru, en) || is_variant_of(name, ru))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bsl_platform::PlatformData;
    use std::collections::HashSet;

    fn members(ty: &str) -> HashSet<String> {
        let data = PlatformData::instance();
        let methods = data.get_type_methods(ty).into_iter().map(|m| m.name.to_string());
        let properties = data.get_type_properties(ty).into_iter().map(|p| p.name.to_string());
        methods.chain(properties).collect()
    }

    /// The list is written by hand, so the facts check it: a renamed type or a wrong family
    /// shows up here.
    #[test]
    fn a_variant_has_every_member_of_its_family() {
        for (base_ru, base_en, variants) in FAMILIES {
            let base = members(base_en);
            assert!(!base.is_empty(), "{base_ru} has no members in the bundled facts");
            for (ru, en) in *variants {
                let ty = PlatformData::instance().get_type(ru);
                assert!(ty.is_some_and(|ty| ty.english_name == *en), "{ru} is not {en}");
                // The facts keep only the own members of the document body.
                if *en == "HTMLNode" || *en == "HTMLBodyElement" {
                    continue;
                }
                let missing: Vec<_> = base.difference(&members(en)).cloned().collect();
                assert!(missing.is_empty(), "{ru} lacks {missing:?} of {base_ru}");
            }
        }
    }

    #[test]
    fn a_variant_is_found_in_either_language_and_through_a_family_between() {
        assert!(is_variant_of("ЧтениеXML", "ОбъектЧтенияXML"));
        assert!(is_variant_of("xmlreader", "объектчтенияxml"));
        assert!(is_variant_of("ПотокВПамяти", "Stream"));
        assert!(is_variant_of("ЭлементЯкорьHTML", "УзелHTML"));
        assert!(is_variant_of("ЭлементЯкорьHTML", "УзелDOM"));
        assert!(is_variant_of("ОпределениеСоставногоТипаXS", "XMLSchemaTypeDefinition"));
        assert!(!is_variant_of("ОбъектЧтенияXML", "ЧтениеXML"));
        assert!(!is_variant_of("ОбъектЧтенияXML", "ОбъектЧтенияXML"));
        assert!(!is_variant_of("ЗаписьXML", "ОбъектЧтенияXML"));
        assert!(!is_variant_of("ЭлементDOM", "УзелHTML"));
        assert!(!is_variant_of("СписокУзловDOM", "УзелDOM"));
    }
}
