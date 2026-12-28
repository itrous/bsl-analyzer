//! Platform types that are variants of a broader platform type.
//!
//! The bundled facts name a parameter by the broadest type it takes: a reader is
//! `ОбъектЧтенияXML`, a node is `УзелDOM`. The value passed is one of the variants, `ЧтениеXML`
//! or `ЭлементDOM`, and the platform help lists those instead.
//!
//! shortcut: manual table of platform type families (new families added to platform facts later
//! will not appear automatically), replace with extracted parent types in `PlatformSnapshot` /
//! `PlatformType` covering both EDT facts and HBK help when #1310 lands.

use stdx::case::eq_ignore_case;

/// The Russian and the English name of a type.
type Names = (&'static str, &'static str);

struct Family {
    ru: &'static str,
    en: &'static str,
    /// `true` when the base type is purely an abstract interface whose runtime value is always one
    /// of its variants (`УзелDOM`, `УзелHTML`, `ЭлементHTML`, `КомпонентаСхемыXML`, …); `false`
    /// when a plain base instance exists at runtime without a variant's extra members (`Поток`
    /// from `ОткрытьПотокДляЧтения`, `ОбъектЗаписиXML` from `Новый ОбъектЗаписиXML()`).
    abstract_base: bool,
    variants: &'static [Names],
}

fn name_eq_ci(actual: &str, ru: &str, en: &str) -> bool {
    actual.eq_ignore_ascii_case(en) || eq_ignore_case(actual, ru)
}

/// Broader platform types with their variants. Every variant carries all members of its broader
/// type. `УзелDOM` and `УзелHTML` are distinct families (`DOMNode` carries XML namespace methods
/// absent from `HTMLNode`, and methods accepting both name `УзелDOM, УзелHTML` explicitly).
const FAMILIES: &[Family] = &[
    Family {
        ru: "ОбъектЧтенияXML",
        en: "XMLReaderObject",
        abstract_base: true,
        variants: &[
            ("ЧтениеУзловDOM", "DOMNodeReader"),
            ("ЧтениеFastInfoset", "FastInfosetReader"),
            ("ЧтениеXML", "XMLReader"),
        ],
    },
    Family {
        ru: "ОбъектЗаписиXML",
        en: "XMLRecordObject",
        abstract_base: false,
        variants: &[
            ("ЗаписьУзловDOM", "DOMNodeWriter"),
            ("ЗаписьFastInfoset", "FastInfosetWriter"),
            ("ЗаписьXML", "XMLWriter"),
        ],
    },
    Family {
        ru: "Поток",
        en: "Stream",
        abstract_base: false,
        variants: &[("ФайловыйПоток", "FileStream"), ("ПотокВПамяти", "MemoryStream")],
    },
    Family {
        ru: "УзелDOM",
        en: "DOMNode",
        abstract_base: true,
        variants: &[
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
        ],
    },
    Family {
        ru: "УзелHTML",
        en: "HTMLNode",
        abstract_base: true,
        variants: &[
            ("АтрибутHTML", "HTMLAttribute"),
            ("УзелСимвольныхДанныхHTML", "HTMLCharacterDataNode"),
            ("КомментарийHTML", "HTMLComment"),
            ("ДокументHTML", "HTMLDocument"),
            ("ЭлементHTML", "HTMLElement"),
            ("ТекстHTML", "HTMLText"),
        ],
    },
    Family {
        ru: "ЭлементHTML",
        en: "HTMLElement",
        abstract_base: true,
        variants: &[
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
    },
    Family {
        ru: "КомпонентаСхемыXML",
        en: "SchemaXMLComponent",
        abstract_base: true,
        variants: &[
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
            ("ФасетОбщегоКоличестваРазрядовXS", "XSTotalDigitsFacet"),
            ("ФасетПробельныхСимволовXS", "XSWhitespaceFacet"),
            ("МаскаXS", "XSWildcard"),
            ("ОпределенияXPathXS", "XSXPathDefinition"),
        ],
    },
    Family {
        ru: "ОпределениеТипаСхемыXML",
        en: "XMLSchemaTypeDefinition",
        abstract_base: true,
        variants: &[
            ("ОпределениеПростогоТипаXS", "XSSimpleTypeDefinition"),
            ("ОпределениеСоставногоТипаXS", "XSComplexTypeDefinition"),
        ],
    },
];

/// Whether the platform type `name` is a variant of `base`, directly or through a family
/// between them. A type is not a variant of itself.
pub fn is_platform_type_variant_of(name: &str, base: &str) -> bool {
    FAMILIES.iter().find(|family| name_eq_ci(base, family.ru, family.en)).is_some_and(|family| {
        family
            .variants
            .iter()
            .any(|(ru, en)| name_eq_ci(name, ru, en) || is_platform_type_variant_of(name, ru))
    })
}

/// Whether `name` is an abstract broader platform family whose runtime instances are always one of
/// its variants (so an argument typed as `name` may narrow to a concrete variant when a slot names
/// one). Concrete bases like `Поток` and `ОбъектЗаписиXML` return `false`.
pub fn is_abstract_platform_family(name: &str) -> bool {
    FAMILIES
        .iter()
        .find(|family| name_eq_ci(name, family.ru, family.en))
        .is_some_and(|family| family.abstract_base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PlatformData;
    use std::collections::HashSet;

    fn members(ty: &str) -> HashSet<String> {
        let data = PlatformData::instance();
        let methods = data.get_type_methods(ty).into_iter().map(|m| m.name.to_string());
        let properties = data.get_type_properties(ty).into_iter().map(|p| p.name.to_string());
        methods.chain(properties).collect()
    }

    /// The list is written by hand, so the facts check it: a renamed type, a wrong family, or an
    /// abstract flag on a constructible base shows up here.
    #[test]
    fn a_variant_has_every_member_of_its_family() {
        let data = PlatformData::instance();
        for family in FAMILIES {
            let base = members(family.en);
            assert!(!base.is_empty(), "{} has no members in the bundled facts", family.ru);
            if family.abstract_base {
                assert!(
                    data.get_constructors(family.en).is_empty(),
                    "{} has a constructor and cannot be marked abstract_base",
                    family.ru
                );
            }
            for (ru, en) in family.variants {
                let ty = data.get_type(ru);
                assert!(ty.is_some_and(|ty| ty.english_name == *en), "{ru} is not {en}");
                // The facts keep only the own members of the document body.
                if *en == "HTMLBodyElement" {
                    continue;
                }
                let missing: Vec<_> = base.difference(&members(en)).cloned().collect();
                assert!(missing.is_empty(), "{ru} lacks {missing:?} of {}", family.ru);
            }
        }
    }

    #[test]
    fn no_variant_has_duplicate_paths_to_its_family() {
        for family in FAMILIES {
            for (ru, en) in family.variants {
                let paths = family
                    .variants
                    .iter()
                    .filter(|(v_ru, v_en)| {
                        name_eq_ci(en, v_ru, v_en) || is_platform_type_variant_of(en, v_ru)
                    })
                    .count();
                assert_eq!(paths, 1, "{ru} ({en}) has {paths} paths under {}", family.ru);
            }
        }
    }

    #[test]
    fn a_variant_is_found_in_either_language_and_through_a_family_between() {
        assert!(is_platform_type_variant_of("ЧтениеXML", "ОбъектЧтенияXML"));
        assert!(is_platform_type_variant_of("xmlreader", "объектчтенияxml"));
        assert!(is_platform_type_variant_of("ПотокВПамяти", "Stream"));
        assert!(is_platform_type_variant_of("ЭлементЯкорьHTML", "УзелHTML"));
        assert!(is_platform_type_variant_of("ОпределениеСоставногоТипаXS", "КомпонентаСхемыXML"));
        assert!(is_platform_type_variant_of(
            "ОпределениеСоставногоТипаXS",
            "XMLSchemaTypeDefinition"
        ));
        assert!(!is_platform_type_variant_of("УзелHTML", "УзелDOM"));
        assert!(!is_platform_type_variant_of("ЭлементЯкорьHTML", "УзелDOM"));
        assert!(!is_platform_type_variant_of("ОбъектЧтенияXML", "ЧтениеXML"));
        assert!(!is_platform_type_variant_of("ОбъектЧтенияXML", "ОбъектЧтенияXML"));
        assert!(!is_platform_type_variant_of("ЗаписьXML", "ОбъектЧтенияXML"));
        assert!(!is_platform_type_variant_of("ЭлементDOM", "УзелHTML"));
        assert!(!is_platform_type_variant_of("СписокУзловDOM", "УзелDOM"));

        assert!(is_abstract_platform_family("УзелHTML"));
        assert!(is_abstract_platform_family("DOMNode"));
        assert!(!is_abstract_platform_family("Поток"));
        assert!(!is_abstract_platform_family("Stream"));
        assert!(!is_abstract_platform_family("ОбъектЗаписиXML"));
        assert!(!is_abstract_platform_family("XMLRecordObject"));
    }
}
