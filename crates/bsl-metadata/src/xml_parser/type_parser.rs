use crate::error::Result;
use crate::metadata_object::{AttributeType, MdoType, PlatformValueType};

static REF_TYPE_MAP: &[(&str, MdoType)] = &[
    ("cfg:CatalogRef", MdoType::Catalog),
    ("cfg:CatalogObject", MdoType::Catalog),
    ("cfg:DocumentRef", MdoType::Document),
    ("cfg:DocumentObject", MdoType::Document),
    ("cfg:InformationRegisterRef", MdoType::InformationRegister),
    ("cfg:AccumulationRegisterRef", MdoType::AccumulationRegister),
    ("cfg:AccountingRegisterRef", MdoType::AccountingRegister),
    ("cfg:CalculationRegisterRef", MdoType::CalculationRegister),
    ("cfg:EnumRef", MdoType::Enum),
    ("cfg:TaskRef", MdoType::Task),
    ("cfg:TaskObject", MdoType::Task),
    ("cfg:ExchangePlanRef", MdoType::ExchangePlan),
    ("cfg:ExchangePlanObject", MdoType::ExchangePlan),
    ("cfg:BusinessProcessRef", MdoType::BusinessProcess),
    ("cfg:BusinessProcessObject", MdoType::BusinessProcess),
    ("cfg:BusinessProcessRoutePointRef", MdoType::BusinessProcess),
    ("cfg:ChartOfCharacteristicTypesRef", MdoType::ChartOfCharacteristicTypes),
    ("cfg:ChartOfCharacteristicTypesObject", MdoType::ChartOfCharacteristicTypes),
    ("cfg:ChartOfAccountsRef", MdoType::ChartOfAccounts),
    ("cfg:ChartOfAccountsObject", MdoType::ChartOfAccounts),
    ("cfg:ChartOfCalculationTypesRef", MdoType::ChartOfCalculationTypes),
    ("cfg:ChartOfCalculationTypesObject", MdoType::ChartOfCalculationTypes),
    ("cfg:DataProcessorObject", MdoType::DataProcessor),
    ("cfg:ReportObject", MdoType::Report),
    ("cfg:ExternalDataProcessorObject", MdoType::ExternalDataProcessor),
    ("cfg:ExternalReportObject", MdoType::ExternalReport),
    ("cfg:ConstantValueManager", MdoType::Constant),
    ("cfg:QueueMessage", MdoType::Queue),
    ("cfg:QueueManager", MdoType::Queue),
    ("cfg:InformationRegisterRecordSet", MdoType::InformationRegister),
    ("cfg:AccumulationRegisterRecordSet", MdoType::AccumulationRegister),
    ("cfg:AccountingRegisterRecordSet", MdoType::AccountingRegister),
    ("cfg:CalculationRegisterRecordSet", MdoType::CalculationRegister),
];

static TYPE_SET_MAP: &[(&str, MdoType)] = &[
    ("cfg:CatalogRef", MdoType::Catalog),
    ("cfg:DocumentRef", MdoType::Document),
    ("cfg:BusinessProcessRef", MdoType::BusinessProcess),
    ("cfg:TaskRef", MdoType::Task),
    ("cfg:EnumRef", MdoType::Enum),
    ("cfg:InformationRegisterRef", MdoType::InformationRegister),
    ("cfg:AccumulationRegisterRef", MdoType::AccumulationRegister),
    ("cfg:AccountingRegisterRef", MdoType::AccountingRegister),
    ("cfg:CalculationRegisterRef", MdoType::CalculationRegister),
    ("cfg:ChartOfCharacteristicTypesRef", MdoType::ChartOfCharacteristicTypes),
    ("cfg:ChartOfAccountsRef", MdoType::ChartOfAccounts),
    ("cfg:ChartOfCalculationTypesRef", MdoType::ChartOfCalculationTypes),
    ("cfg:ExchangePlanRef", MdoType::ExchangePlan),
];

static OBJECT_TYPE_MAP: &[(&str, MdoType)] = &[
    ("cfg:CatalogObject", MdoType::Catalog),
    ("cfg:DocumentObject", MdoType::Document),
    ("cfg:BusinessProcessObject", MdoType::BusinessProcess),
    ("cfg:TaskObject", MdoType::Task),
    ("cfg:DataProcessorObject", MdoType::DataProcessor),
    ("cfg:ReportObject", MdoType::Report),
    ("cfg:ExternalDataProcessorObject", MdoType::ExternalDataProcessor),
    ("cfg:ExternalReportObject", MdoType::ExternalReport),
    ("cfg:ChartOfCharacteristicTypesObject", MdoType::ChartOfCharacteristicTypes),
    ("cfg:ChartOfCalculationTypesObject", MdoType::ChartOfCalculationTypes),
    ("cfg:BusinessProcessRoutePointRef", MdoType::BusinessProcess),
];

struct TypeQualifiers {
    string_length: Option<u32>,
    number_digits: Option<u8>,
    number_fraction_digits: Option<u8>,
    date_fractions: Option<String>,
}

impl TypeQualifiers {
    fn from_node(type_node: roxmltree::Node<'_, '_>) -> Self {
        let string_length = type_node
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "StringQualifiers")
            .and_then(|sq| {
                sq.children()
                    .find(|n| n.is_element() && n.tag_name().name() == "Length")
                    .and_then(|n| n.text())
                    .and_then(|s| s.parse().ok())
            });

        let (number_digits, number_fraction_digits) = type_node
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "NumberQualifiers")
            .map(|nq| {
                let digits = nq
                    .children()
                    .find(|n| n.is_element() && n.tag_name().name() == "Digits")
                    .and_then(|n| n.text())
                    .and_then(|s| s.parse().ok());
                let frac = nq
                    .children()
                    .find(|n| n.is_element() && n.tag_name().name() == "FractionDigits")
                    .and_then(|n| n.text())
                    .and_then(|s| s.parse().ok());
                (digits, frac)
            })
            .unwrap_or((None, None));

        let date_fractions = type_node
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "DateQualifiers")
            .and_then(|dq| {
                dq.children()
                    .find(|n| n.is_element() && n.tag_name().name() == "DateFractions")
                    .and_then(|n| n.text())
                    .map(|s| s.to_string())
            });

        TypeQualifiers { string_length, number_digits, number_fraction_digits, date_fractions }
    }
}

pub(crate) fn parse_xml_type_token(node: roxmltree::Node<'_, '_>) -> Result<AttributeType> {
    let raw = node
        .text()
        .ok_or_else(|| crate::MetadataError::InvalidFormat("Type token is empty".into()))?;
    let parent = node.parent_element().unwrap_or(node);
    parse_single_type(&canonical_type_name(node, raw), &TypeQualifiers::from_node(parent))
}

/// Parse an EDT `mcore:TypeDescription` element (`<type>` / `<valueType>` /
fn extract_edt_type_qualifiers(type_node: roxmltree::Node<'_, '_>) -> TypeQualifiers {
    use super::helpers::{edt_child_text, edt_find_child};

    let string_length = edt_find_child(type_node, "stringQualifiers")
        .map(|sq| edt_child_text(sq, "length").and_then(|s| s.trim().parse().ok()).unwrap_or(0));

    let (number_digits, number_fraction_digits) = edt_find_child(type_node, "numberQualifiers")
        .map(|nq| {
            let digits = edt_child_text(nq, "precision").and_then(|s| s.trim().parse().ok());
            let frac = edt_child_text(nq, "scale").and_then(|s| s.trim().parse().ok()).or(Some(0));
            (digits, frac)
        })
        .unwrap_or((None, None));

    // In `core:DateQualifiers` (`Mcore.xcore`), `dateFractions` enum literal 0 is
    // `DateTime`, so EDT emits `<dateQualifiers/>` for DateTime and spells
    // `<dateFractions>Date</dateFractions>` for pure Date. When `<dateQualifiers>`
    // itself is absent, match Designer's `xs:dateTime`-without-qualifiers default (`Date`).
    let date_fractions = edt_find_child(type_node, "dateQualifiers").map(|dq| {
        edt_child_text(dq, "dateFractions")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| "DateTime".to_string())
    });

    TypeQualifiers { string_length, number_digits, number_fraction_digits, date_fractions }
}

/// Parse an EDT `mcore:TypeDescription` element (`<type>` / `<valueType>` /
/// `<commandParameterType>`): unprefixed `<types>` tokens plus optional
/// `<stringQualifiers>`, `<numberQualifiers>`, `<dateQualifiers>`.
pub(crate) fn parse_edt_type_description(
    type_node: roxmltree::Node<'_, '_>,
) -> Result<AttributeType> {
    parse_edt_type_description_with_object_flag(type_node).map(|(ty, _)| ty)
}

/// Like [`parse_edt_type_description`], also reporting whether the type description names
/// a single applied object (`CatalogObject.X`, `DocumentObject.X`, …) rather than a reference.
pub(crate) fn parse_edt_type_description_with_object_flag(
    type_node: roxmltree::Node<'_, '_>,
) -> Result<(AttributeType, bool)> {
    let qualifiers = extract_edt_type_qualifiers(type_node);

    let mut all_types = Vec::new();
    for token in type_node
        .children()
        .filter(|n| {
            n.is_element() && n.tag_name().namespace().is_none() && n.tag_name().name() == "types"
        })
        .filter_map(|n| n.text().map(str::trim))
        .filter(|s| !s.is_empty())
    {
        all_types.push(parse_edt_type_token_with_object_flag(token, &qualifiers)?);
    }

    match all_types.len() {
        0 => Ok((AttributeType::Unknown, false)),
        1 => Ok(all_types.into_iter().next().unwrap()),
        _ => Ok((
            AttributeType::Composite { types: all_types.into_iter().map(|(ty, _)| ty).collect() },
            false,
        )),
    }
}

/// Parse an EDT `mdclassExtension:TypeDescriptionExtension` (`<typeExtension>` /
/// `<commandParameterTypeExtension>`): repeated `<types>` entries with `<state>`
/// (`Checked` / `Extended` / `Notify`; explicit `None` is inactive) and `<type>`.
pub(crate) fn parse_edt_type_extension(
    type_ext_node: roxmltree::Node<'_, '_>,
) -> Result<AttributeType> {
    use super::helpers::edt_child_text;
    use rustc_hash::FxHashSet;

    let qualifiers = extract_edt_type_qualifiers(type_ext_node);
    let mut all_types = Vec::new();
    let mut seen = FxHashSet::default();
    for entry in type_ext_node.children().filter(|n| {
        n.is_element() && n.tag_name().namespace().is_none() && n.tag_name().name() == "types"
    }) {
        let active = edt_child_text(entry, "state")
            .is_some_and(|s| matches!(s.trim(), "Checked" | "Extended" | "Notify"));
        if !active {
            continue;
        }
        let Some(token) = edt_child_text(entry, "type").map(str::trim).filter(|s| !s.is_empty())
        else {
            continue;
        };
        let parsed = parse_edt_type_token(token, &qualifiers)?;
        if seen.insert(parsed.clone()) {
            all_types.push(parsed);
        }
    }
    match all_types.len() {
        0 => Ok(AttributeType::Unknown),
        1 => Ok(all_types.into_iter().next().unwrap()),
        _ => Ok(AttributeType::Composite { types: all_types }),
    }
}

/// Parse an EDT owner's effective type from `<type_tag>` and/or
/// `<extension><ext_type_tag>` (`MdClassExtension.typeExtension` /
/// `commandParameterTypeExtension`), merging both without duplicates.
pub(crate) fn parse_edt_effective_type(
    owner: roxmltree::Node<'_, '_>,
    type_tag: &str,
    ext_type_tag: &str,
) -> Result<Option<AttributeType>> {
    use super::helpers::{edt_extension_node, edt_find_child};
    use rustc_hash::FxHashSet;

    let base_node = edt_find_child(owner, type_tag);
    let ext_node = edt_extension_node(owner).and_then(|ext| edt_find_child(ext, ext_type_tag));
    match (base_node, ext_node) {
        (None, None) => Ok(None),
        // Fast path for normal `<type>` without `<typeExtension>`: single linear pass.
        (Some(node), None) => Ok(Some(parse_edt_type_description(node)?)),
        (None, Some(node)) => {
            let ext_ty = parse_edt_type_extension(node)?;
            // An inactive `<typeExtension>` (only `<state>None</state>`) without an explicit
            // `<type>` leaves the type unstated so base inheritance is preserved.
            Ok((ext_ty != AttributeType::Unknown).then_some(ext_ty))
        }
        (Some(base), Some(ext)) => {
            let mut types = Vec::new();
            let mut seen = FxHashSet::default();
            let mut push_attr_type = |ty: AttributeType| match ty {
                AttributeType::Unknown => {}
                AttributeType::Composite { types: inner } => {
                    for item in inner {
                        if seen.insert(item.clone()) {
                            types.push(item);
                        }
                    }
                }
                other => {
                    if seen.insert(other.clone()) {
                        types.push(other);
                    }
                }
            };
            push_attr_type(parse_edt_type_description(base)?);
            push_attr_type(parse_edt_type_extension(ext)?);
            Ok(Some(match types.len() {
                0 => AttributeType::Unknown,
                1 => types.into_iter().next().unwrap(),
                _ => AttributeType::Composite { types },
            }))
        }
    }
}

/// Parse a single EDT `<types>` token (e.g. `CatalogRef.Partners`, `String`) without qualifiers.
pub(crate) fn parse_edt_type_name(token: &str) -> Result<AttributeType> {
    parse_edt_type_token(
        token,
        &TypeQualifiers {
            string_length: None,
            number_digits: None,
            number_fraction_digits: None,
            date_fractions: None,
        },
    )
}

fn parse_edt_type_token(token: &str, qualifiers: &TypeQualifiers) -> Result<AttributeType> {
    parse_edt_type_token_with_object_flag(token, qualifiers).map(|(ty, _)| ty)
}

fn parse_edt_type_token_with_object_flag(
    token: &str,
    qualifiers: &TypeQualifiers,
) -> Result<(AttributeType, bool)> {
    let ty = match token {
        "Boolean" => AttributeType::Boolean,
        "String" => AttributeType::String { length: qualifiers.string_length },
        "Number" => {
            let precision = qualifiers.number_digits.unwrap_or(10);
            let scale = qualifiers.number_fraction_digits.unwrap_or(0);
            AttributeType::Number { precision, scale }
        }
        "Date" => {
            let is_datetime = qualifiers
                .date_fractions
                .as_deref()
                .is_some_and(|df| df.eq_ignore_ascii_case("DateTime"));
            if is_datetime {
                AttributeType::DateTime
            } else {
                AttributeType::Date
            }
        }
        "UUID" => AttributeType::Uuid,
        "ValueStorage" => AttributeType::ValueStorage,
        "AnyRef" | "AnyIBRef" => AttributeType::AnyRef,
        "ValueList" | "ValueListType" => AttributeType::Platform(PlatformValueType::ValueList),
        "ValueTable" => AttributeType::Platform(PlatformValueType::ValueTable),
        "ValueTree" => AttributeType::Platform(PlatformValueType::ValueTree),
        "StandardPeriod" => AttributeType::Platform(PlatformValueType::StandardPeriod),
        "StandardBeginningDate" => {
            AttributeType::Platform(PlatformValueType::StandardBeginningDate)
        }
        "TypeDescription" => AttributeType::Platform(PlatformValueType::TypeDescription),
        "FixedStructure" => AttributeType::Platform(PlatformValueType::FixedStructure),
        "FixedArray" => AttributeType::Platform(PlatformValueType::FixedArray),
        "FixedMap" => AttributeType::Platform(PlatformValueType::FixedMap),
        "Type" => AttributeType::Platform(PlatformValueType::Type),
        "Null" => AttributeType::Platform(PlatformValueType::Null),
        "FormattedString" => AttributeType::Platform(PlatformValueType::FormattedString),
        "Picture" => AttributeType::Platform(PlatformValueType::Picture),
        "Color" => AttributeType::Platform(PlatformValueType::Color),
        "Font" => AttributeType::Platform(PlatformValueType::Font),
        "SpreadsheetDocument" => AttributeType::Platform(PlatformValueType::SpreadsheetDocument),
        "FormattedDocument" => AttributeType::Platform(PlatformValueType::FormattedDocument),
        "Chart" => AttributeType::Platform(PlatformValueType::Chart),
        "GanttChart" => AttributeType::Platform(PlatformValueType::GanttChart),
        "DataCompositionSettingsComposer" | "SettingsComposer" => {
            AttributeType::Platform(PlatformValueType::SettingsComposer)
        }
        "DataCompositionFilter" => {
            AttributeType::Platform(PlatformValueType::DataCompositionFilter)
        }
        "DynamicList" => AttributeType::Platform(PlatformValueType::DynamicList),
        "ConstantsSet" => AttributeType::Platform(PlatformValueType::ConstantsSet),
        "ReportBuilder" => AttributeType::Platform(PlatformValueType::ReportBuilder),
        _ => {
            let cfg_token = format!("cfg:{token}");
            if let Some(ts) = parse_type_set(&cfg_token) {
                return Ok((ts, false));
            }
            if token.contains('.') || OBJECT_TYPE_MAP.iter().any(|(k, _)| *k == cfg_token.as_str())
            {
                return parse_reference_type_with_object_flag(&cfg_token);
            }
            if let Some(ty) = bsl_platform::PlatformDataInner::instance().get_type(token) {
                return Ok((AttributeType::PlatformNamed(ty.name.to_string()), false));
            }
            AttributeType::UnknownNamed(token.to_string())
        }
    };
    Ok((ty, false))
}

pub(crate) fn parse_type_xml(type_node: roxmltree::Node<'_, '_>) -> Result<AttributeType> {
    parse_type_xml_with_object_flag(type_node).map(|(ty, _)| ty)
}

/// Like [`parse_type_xml`], also reporting whether the `<Type>` element names a single
/// applied object (`cfg:CatalogObject.X`, `cfg:DocumentObject.X`, …) rather than a reference.
pub(crate) fn parse_type_xml_with_object_flag(
    type_node: roxmltree::Node<'_, '_>,
) -> Result<(AttributeType, bool)> {
    let qualifiers = TypeQualifiers::from_node(type_node);

    let type_strs: Vec<String> = type_node
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "Type")
        .filter_map(|n| n.text().map(|raw| canonical_type_name(n, raw)))
        .collect();

    let type_set_strs: Vec<String> = type_node
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "TypeSet")
        .filter_map(|n| n.text().map(|raw| canonical_type_name(n, raw)))
        .collect();

    let mut all_types = Vec::new();

    for type_str in &type_strs {
        let parsed = parse_single_type_with_object_flag(type_str, &qualifiers)?;
        all_types.push(parsed);
    }

    for type_set in &type_set_strs {
        tracing::debug!(
            type_set = %type_set,
            concrete_types_count = type_strs.len(),
            "parse_type_xml: found TypeSet"
        );

        let parsed = parse_type_set(type_set)
            .unwrap_or_else(|| AttributeType::UnknownNamed(type_set.to_string()));
        tracing::debug!(type_set = %type_set, "adding TypeSet to types list");
        all_types.push((parsed, false));
    }

    match all_types.len() {
        0 => {
            // A `<Type/>` with no entries is an ordinary shape in metadata XML, not
            // an error — log at debug so it does not flood a whole-config scan.
            tracing::debug!(
                types = ?type_strs,
                type_sets = ?type_set_strs,
                "parse_type_xml: no types collected, returning Unknown"
            );
            Ok((AttributeType::Unknown, false))
        }
        1 => {
            tracing::debug!("parse_type_xml: single type");
            Ok(all_types.into_iter().next().unwrap())
        }
        _ => {
            tracing::debug!(types_count = all_types.len(), "parse_type_xml: composite type");
            Ok((
                AttributeType::Composite {
                    types: all_types.into_iter().map(|(ty, _)| ty).collect(),
                },
                false,
            ))
        }
    }
}

fn canonical_type_name(node: roxmltree::Node<'_, '_>, raw: &str) -> String {
    let raw = raw.trim();
    let Some((prefix, local)) = raw.split_once(':') else {
        return raw.to_string();
    };
    match node.lookup_namespace_uri(Some(prefix)) {
        Some("http://www.w3.org/2001/XMLSchema") => format!("xs:{local}"),
        Some("http://v8.1c.ru/8.1/data/enterprise/current-config") => format!("cfg:{local}"),
        Some(namespace) if prefix == "cfg" || prefix == "xs" => format!("{{{namespace}}}{local}"),
        _ => raw.to_string(),
    }
}

fn parse_type_set(type_set: &str) -> Option<AttributeType> {
    if type_set == "cfg:AnyIBRef" {
        return Some(AttributeType::AnyRef);
    }

    if type_set == "cfg:BusinessProcessRoutePointRef" {
        return Some(AttributeType::AnyObjectRef { mdo_type: MdoType::BusinessProcess });
    }

    if let Some(name) = type_set.strip_prefix("cfg:DefinedType.") {
        return Some(AttributeType::DefinedType { name: name.to_string() });
    }

    if let Some(name) = type_set.strip_prefix("cfg:Characteristic.") {
        return Some(AttributeType::CharacteristicValue { name: name.to_string() });
    }

    if let Some((_, mdo_type)) = TYPE_SET_MAP.iter().find(|(k, _)| *k == type_set) {
        return Some(AttributeType::AnyObjectRef { mdo_type: *mdo_type });
    }

    tracing::debug!(type_set = %type_set, "ignoring unrecognized TypeSet");
    None
}

fn parse_single_type(type_str: &str, qualifiers: &TypeQualifiers) -> Result<AttributeType> {
    parse_single_type_with_object_flag(type_str, qualifiers).map(|(ty, _)| ty)
}

fn parse_single_type_with_object_flag(
    type_str: &str,
    qualifiers: &TypeQualifiers,
) -> Result<(AttributeType, bool)> {
    tracing::debug!(type_str = %type_str, "parse_single_type");

    let ty = match type_str {
        "xs:boolean" => AttributeType::Boolean,

        "xs:string" => AttributeType::String { length: qualifiers.string_length },

        "xs:decimal" => {
            let precision = qualifiers.number_digits.unwrap_or(10);
            let scale = qualifiers.number_fraction_digits.unwrap_or(0);
            AttributeType::Number { precision, scale }
        }

        "xs:dateTime" => {
            let is_datetime = qualifiers
                .date_fractions
                .as_deref()
                .is_some_and(|df| df.eq_ignore_ascii_case("DateTime"));

            if is_datetime {
                AttributeType::DateTime
            } else {
                AttributeType::Date
            }
        }

        s if s.starts_with("cfg:") => return parse_reference_type_with_object_flag(s),

        "v8:UUID" => AttributeType::Uuid,
        "v8:ValueStorage" => AttributeType::ValueStorage,

        _ => match parse_platform_value_type(type_str) {
            Some(pvt) => AttributeType::Platform(pvt),
            None => match resolve_platform_named(type_str) {
                Some(resolved) => resolved,
                None => {
                    tracing::warn!(type_str = %type_str, "unknown type");
                    AttributeType::UnknownNamed(type_str.to_string())
                }
            },
        },
    };
    Ok((ty, false))
}

/// Resolve a namespaced platform token (`<prefix>:<LocalName>`) against the
/// platform catalogue by its local name. 1C emits the same logical type under
/// version-namespaced prefixes (`d5p1:`/`d7p1:`/…), so matching whole tokens is
/// fragile; the local name after the last `:` is the stable key, and the
/// catalogue is indexed bilingually, so the English local name resolves to the
/// canonical Russian name.
fn resolve_platform_named(type_str: &str) -> Option<AttributeType> {
    let (_prefix, local) = type_str.rsplit_once(':')?;
    let ty = bsl_platform::PlatformDataInner::instance().get_type(local)?;
    Some(AttributeType::PlatformNamed(ty.name.to_string()))
}

fn parse_platform_value_type(type_str: &str) -> Option<PlatformValueType> {
    let pvt = match type_str {
        "v8:ValueListType" => PlatformValueType::ValueList,
        "v8:ValueTable" => PlatformValueType::ValueTable,
        "v8:ValueTree" => PlatformValueType::ValueTree,
        "v8:StandardPeriod" => PlatformValueType::StandardPeriod,
        "v8:StandardBeginningDate" => PlatformValueType::StandardBeginningDate,
        "v8:TypeDescription" => PlatformValueType::TypeDescription,
        "v8:FixedStructure" => PlatformValueType::FixedStructure,
        "v8:FixedArray" => PlatformValueType::FixedArray,
        "v8:FixedMap" => PlatformValueType::FixedMap,
        "v8:Type" => PlatformValueType::Type,
        "v8:Null" => PlatformValueType::Null,
        "v8ui:FormattedString" => PlatformValueType::FormattedString,
        "v8ui:Picture" => PlatformValueType::Picture,
        "v8ui:Color" => PlatformValueType::Color,
        "v8ui:Font" => PlatformValueType::Font,
        "mxl:SpreadsheetDocument" => PlatformValueType::SpreadsheetDocument,
        "fd:FormattedDocument" => PlatformValueType::FormattedDocument,
        "d7p1:Chart" => PlatformValueType::Chart,
        "d5p1:GanttChart" => PlatformValueType::GanttChart,
        "dcsset:SettingsComposer" => PlatformValueType::SettingsComposer,
        "dcsset:Filter" => PlatformValueType::DataCompositionFilter,
        _ => return None,
    };
    Some(pvt)
}

fn parse_cfg_platform_type(type_str: &str) -> Option<PlatformValueType> {
    let pvt = match type_str {
        "cfg:DynamicList" => PlatformValueType::DynamicList,
        "cfg:ConstantsSet" => PlatformValueType::ConstantsSet,
        "cfg:ReportBuilder" => PlatformValueType::ReportBuilder,
        _ => return None,
    };
    Some(pvt)
}

fn parse_reference_type_with_object_flag(type_str: &str) -> Result<(AttributeType, bool)> {
    if let Some(pvt) = parse_cfg_platform_type(type_str) {
        return Ok((AttributeType::Platform(pvt), false));
    }

    if let Some((_, mdo_type)) = OBJECT_TYPE_MAP.iter().find(|(k, _)| *k == type_str) {
        tracing::info!(type_str = %type_str, "Matched object type special case");
        return Ok((
            AttributeType::AnyObjectRef { mdo_type: *mdo_type },
            type_str.ends_with("Object"),
        ));
    }

    let parts: Vec<&str> = type_str.split('.').collect();
    if parts.len() != 2 || parts[1].trim().is_empty() {
        tracing::warn!(type_str = %type_str, "invalid reference type format");
        return Ok((AttributeType::UnknownNamed(type_str.to_string()), false));
    }

    let ref_type = parts[0];
    let name = parts[1].trim().to_string();

    if let Some((_, mdo_type)) = REF_TYPE_MAP.iter().find(|(k, _)| *k == ref_type) {
        return Ok((
            AttributeType::Ref { mdo_type: *mdo_type, name },
            ref_type.ends_with("Object"),
        ));
    }

    if ref_type == "cfg:InformationRegisterRecordManager" {
        return Ok((AttributeType::InformationRegisterRecordManager { name }, false));
    }

    if ref_type.ends_with("RecordManager") {
        tracing::debug!(type_str = %type_str, "record-manager type not modelled yet; treated as Unknown");
        return Ok((AttributeType::UnknownNamed(type_str.to_string()), false));
    }

    tracing::warn!(
        ref_type = %ref_type,
        full_type_str = %type_str,
        "unsupported reference type"
    );
    Ok((AttributeType::UnknownNamed(type_str.to_string()), false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn qualifiers() -> TypeQualifiers {
        TypeQualifiers {
            string_length: None,
            number_digits: None,
            number_fraction_digits: None,
            date_fractions: None,
        }
    }

    #[test]
    fn classifies_every_platform_value_token() {
        for (token, expected) in [
            ("v8:ValueListType", PlatformValueType::ValueList),
            ("v8:ValueTable", PlatformValueType::ValueTable),
            ("v8:ValueTree", PlatformValueType::ValueTree),
            ("v8:StandardPeriod", PlatformValueType::StandardPeriod),
            ("v8:StandardBeginningDate", PlatformValueType::StandardBeginningDate),
            ("v8:TypeDescription", PlatformValueType::TypeDescription),
            ("v8:FixedStructure", PlatformValueType::FixedStructure),
            ("v8:FixedArray", PlatformValueType::FixedArray),
            ("v8:FixedMap", PlatformValueType::FixedMap),
            ("v8:Type", PlatformValueType::Type),
            ("v8:Null", PlatformValueType::Null),
            ("v8ui:FormattedString", PlatformValueType::FormattedString),
            ("v8ui:Picture", PlatformValueType::Picture),
            ("v8ui:Color", PlatformValueType::Color),
            ("v8ui:Font", PlatformValueType::Font),
            ("mxl:SpreadsheetDocument", PlatformValueType::SpreadsheetDocument),
            ("fd:FormattedDocument", PlatformValueType::FormattedDocument),
            ("d7p1:Chart", PlatformValueType::Chart),
            ("d5p1:GanttChart", PlatformValueType::GanttChart),
            ("dcsset:SettingsComposer", PlatformValueType::SettingsComposer),
            ("dcsset:Filter", PlatformValueType::DataCompositionFilter),
        ] {
            assert_eq!(parse_platform_value_type(token), Some(expected), "token {token}");
            assert_eq!(
                parse_single_type(token, &qualifiers()).unwrap(),
                AttributeType::Platform(expected),
                "single-type {token}",
            );
        }
    }

    #[test]
    fn cfg_whole_token_platform_types_resolve() {
        for (token, expected) in [
            ("cfg:DynamicList", PlatformValueType::DynamicList),
            ("cfg:ConstantsSet", PlatformValueType::ConstantsSet),
            ("cfg:ReportBuilder", PlatformValueType::ReportBuilder),
        ] {
            assert_eq!(
                parse_single_type(token, &qualifiers()).unwrap(),
                AttributeType::Platform(expected),
                "cfg platform token {token}",
            );
        }
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn namespaced_platform_tokens_resolve_via_catalogue() {
        for (token, expected_ru) in [
            ("d5p1:TextDocument", "ТекстовыйДокумент"),
            ("pdfdoc:PDFDocument", "ДокументPDF"),
            ("ent:AccountingRecordType", "ВидДвиженияБухгалтерии"),
            ("d5p1:GeographicalSchema", "ГеографическаяСхема"),
        ] {
            assert_eq!(
                parse_single_type(token, &qualifiers()).unwrap(),
                AttributeType::PlatformNamed(expected_ru.to_string()),
                "token {token}",
            );
        }
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn xdto_named_token_resolves_to_class_type() {
        // `FlowchartContextType` is the XDTO type name of `ГрафическаяСхема`;
        // the token must resolve to the class type via the catalogue's XDTO alias.
        assert_eq!(
            parse_single_type("d5p1:FlowchartContextType", &qualifiers()).unwrap(),
            AttributeType::PlatformNamed("ГрафическаяСхема".to_string()),
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn platform_token_resolution_is_namespace_prefix_agnostic() {
        // 1C emits the same logical type under version-namespaced prefixes;
        // both must resolve to the same Russian type name.
        let d5 = parse_single_type("d5p1:Chart", &qualifiers()).unwrap();
        assert_eq!(d5, AttributeType::PlatformNamed("Диаграмма".to_string()));
    }

    #[test]
    fn unknown_namespaced_token_keeps_its_presentation() {
        assert_eq!(
            parse_single_type("zzz:DefinitelyNotAType", &qualifiers()).unwrap(),
            AttributeType::UnknownNamed("zzz:DefinitelyNotAType".to_string()),
        );
    }

    #[test]
    fn undotted_chart_of_characteristic_types_object_token_is_any_object_ref() {
        assert_eq!(
            parse_single_type("cfg:ChartOfCharacteristicTypesObject", &qualifiers()).unwrap(),
            AttributeType::AnyObjectRef { mdo_type: MdoType::ChartOfCharacteristicTypes },
        );
    }

    #[test]
    fn undotted_chart_of_calculation_types_object_token_is_any_object_ref() {
        assert_eq!(
            parse_single_type("cfg:ChartOfCalculationTypesObject", &qualifiers()).unwrap(),
            AttributeType::AnyObjectRef { mdo_type: MdoType::ChartOfCalculationTypes },
        );
    }

    #[test]
    fn record_manager_token_names_its_register() {
        assert_eq!(
            parse_single_type("cfg:InformationRegisterRecordManager.Курсы", &qualifiers()).unwrap(),
            AttributeType::InformationRegisterRecordManager { name: "Курсы".to_string() },
        );
    }

    /// A record set is a collection, not a record: it must not be read as the
    /// record manager of the same register.
    #[test]
    fn record_set_token_stays_a_register_reference() {
        assert_eq!(
            parse_single_type("cfg:InformationRegisterRecordSet.Курсы", &qualifiers()).unwrap(),
            AttributeType::Ref {
                mdo_type: MdoType::InformationRegister,
                name: "Курсы".to_string(),
            },
        );
    }

    #[test]
    fn uuid_and_value_storage_keep_dedicated_variants() {
        assert_eq!(parse_platform_value_type("v8:UUID"), None);
        assert_eq!(parse_platform_value_type("v8:ValueStorage"), None);
        assert_eq!(parse_single_type("v8:UUID", &qualifiers()).unwrap(), AttributeType::Uuid);
        assert_eq!(
            parse_single_type("v8:ValueStorage", &qualifiers()).unwrap(),
            AttributeType::ValueStorage
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn fill_checking_is_not_a_value_type_but_resolves_via_catalogue() {
        // Not one of the hand-modelled kernel value types...
        assert_eq!(parse_platform_value_type("v8:FillChecking"), None);
        // ...but it is a real platform type, so the catalogue fallback resolves it.
        assert_eq!(
            parse_single_type("v8:FillChecking", &qualifiers()).unwrap(),
            AttributeType::PlatformNamed("ПроверкаЗаполнения".to_string())
        );
    }

    #[test]
    fn truly_unknown_token_keeps_its_presentation() {
        assert_eq!(parse_platform_value_type("v8:Nonsense"), None);
        assert_eq!(
            parse_single_type("v8:Nonsense", &qualifiers()).unwrap(),
            AttributeType::UnknownNamed("v8:Nonsense".to_string())
        );
    }

    #[test]
    fn unsupported_type_set_is_kept_beside_resolved_types() {
        let doc = roxmltree::Document::parse(
            "<Type><Type>xs:string</Type><TypeSet>cfg:FutureTypeSet</TypeSet><TypeSet>cfg:AnotherFutureTypeSet</TypeSet></Type>",
        )
        .unwrap();
        assert_eq!(
            parse_type_xml(doc.root_element()).unwrap(),
            AttributeType::Composite {
                types: vec![
                    AttributeType::String { length: None },
                    AttributeType::UnknownNamed("cfg:FutureTypeSet".to_string()),
                    AttributeType::UnknownNamed("cfg:AnotherFutureTypeSet".to_string()),
                ],
            }
        );
    }

    #[test]
    fn characteristic_value_is_not_a_chart_reference() {
        let value =
            roxmltree::Document::parse("<Type><TypeSet>cfg:Characteristic.Виды</TypeSet></Type>")
                .unwrap();
        let reference = roxmltree::Document::parse(
            "<Type><Type>cfg:ChartOfCharacteristicTypesRef.Виды</Type></Type>",
        )
        .unwrap();
        assert_eq!(
            parse_type_xml(value.root_element()).unwrap(),
            AttributeType::CharacteristicValue { name: "Виды".to_string() },
        );
        assert_eq!(
            parse_type_xml(reference.root_element()).unwrap(),
            AttributeType::Ref {
                mdo_type: MdoType::ChartOfCharacteristicTypes,
                name: "Виды".to_string(),
            },
        );
    }

    #[test]
    fn edt_large_composite_types_and_type_extensions_parse_in_linear_time() {
        let n = 1500usize;
        let entries: String =
            (0..n).map(|i| format!("<types>CatalogRef.C{i:04}</types>")).collect();
        let xml = format!(
            r#"<m:DefinedType xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000001"><name>T</name><type>{entries}</type></m:DefinedType>"#
        );
        let dt = crate::xml_parser::parse_defined_type_xml(&xml).unwrap();
        match dt.underlying_type() {
            AttributeType::Composite { types } => assert_eq!(types.len(), n),
            other => panic!("expected Composite of {n}, got {other:?}"),
        }

        let ext_entries: String = (0..n)
            .map(|i| {
                format!("<types><state>Extended</state><type>CatalogRef.C{i:04}</type></types>")
            })
            .collect();
        let ext_xml = format!(
            r#"<m:DefinedType xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000002"><name>T</name><type>{entries}</type><extension><typeExtension>{ext_entries}<types><state>Extended</state><type>DocumentRef.D1</type></types></typeExtension></extension></m:DefinedType>"#
        );
        let merged = crate::xml_parser::parse_defined_type_xml(&ext_xml).unwrap();
        match merged.underlying_type() {
            AttributeType::Composite { types } => assert_eq!(types.len(), n + 1),
            other => panic!("expected deduplicated Composite of {}, got {other:?}", n + 1),
        }
    }
}
