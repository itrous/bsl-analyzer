use crate::enums::ObjectBelonging;
use crate::error::{MetadataError, Result};
use crate::metadata_object::{MdoType, StandardAttributeKind};
use crate::register::RegisterAttribute;
use uuid::Uuid;

pub(crate) fn parse_uuid(s: &str, context: &str) -> Result<Uuid> {
    s.parse::<Uuid>()
        .map_err(|e| MetadataError::InvalidFormat(format!("Invalid {} UUID: {}", context, e)))
}

/// The `uuid` attribute of the MDO element, tolerant: an absent or malformed
/// uuid degrades to `nil` instead of failing the whole object — a consumer of
/// the uuid (the vendor-support map) then sees an unidentified object, which it
/// already must handle, while the object keeps serving its other consumers.
pub(crate) fn mdo_uuid(mdo: roxmltree::Node<'_, '_>) -> Uuid {
    mdo.attribute("uuid")
        .and_then(|raw| {
            raw.parse()
                .inspect_err(|err| {
                    tracing::debug!(uuid_raw = %raw, %err, "ignored malformed object uuid");
                })
                .ok()
        })
        .unwrap_or(Uuid::nil())
}

pub(crate) fn create_register_standard_attribute(
    kind: &StandardAttributeKind,
    mdo_type: MdoType,
    object_name: &str,
) -> RegisterAttribute {
    let nil_uuid = Uuid::nil();
    let mut attr = RegisterAttribute::new(nil_uuid, kind.russian_name());
    attr.set_name_en(kind.english_name());
    attr.set_attr_type(kind.attribute_type(mdo_type, object_name));
    attr
}

pub(crate) fn find_child<'a>(
    node: roxmltree::Node<'a, 'a>,
    tag: &str,
) -> Option<roxmltree::Node<'a, 'a>> {
    node.children().find(|n| n.is_element() && n.tag_name().name() == tag)
}

pub(crate) fn child_text<'a>(node: roxmltree::Node<'a, 'a>, tag: &str) -> Option<&'a str> {
    find_child(node, tag).and_then(|n| n.text())
}

/// First child element with `tag` in the same XML namespace as `node`,
/// ignoring foreign-namespace elements with the same local name.
pub(crate) fn same_ns_find_child<'a>(
    node: roxmltree::Node<'a, 'a>,
    tag: &str,
) -> Option<roxmltree::Node<'a, 'a>> {
    node.children().find(|n| {
        n.is_element()
            && n.tag_name().namespace() == node.tag_name().namespace()
            && n.tag_name().name() == tag
    })
}

/// Text of the first child element with `tag` in the same XML namespace as `node`,
/// ignoring foreign-namespace elements with the same local name.
pub(crate) fn same_ns_child_text<'a>(node: roxmltree::Node<'a, 'a>, tag: &str) -> Option<&'a str> {
    same_ns_find_child(node, tag).and_then(|n| n.text())
}

pub(crate) fn parse_designer_document_posting(
    props: roxmltree::Node<'_, '_>,
) -> Option<crate::DocumentPosting> {
    same_ns_child_text(props, "Posting").and_then(crate::DocumentPosting::parse)
}

pub(crate) fn parse_edt_document_posting(
    root: roxmltree::Node<'_, '_>,
    use_default: bool,
) -> Option<crate::DocumentPosting> {
    edt_child_text_or_default(root, "posting", use_default, "Allow")
        .as_deref()
        .and_then(crate::DocumentPosting::parse)
}

pub(crate) fn edt_find_child<'a>(
    node: roxmltree::Node<'a, 'a>,
    tag: &str,
) -> Option<roxmltree::Node<'a, 'a>> {
    node.children().find(|n| {
        n.is_element() && n.tag_name().namespace().is_none() && n.tag_name().name() == tag
    })
}

pub(crate) fn edt_child_text<'a>(node: roxmltree::Node<'a, 'a>, tag: &str) -> Option<&'a str> {
    edt_find_child(node, tag).and_then(|n| n.text())
}

/// Read an EDT child element's trimmed non-empty text, or return `default` ONLY when the
/// element is absent (`None`) and `use_default` is true. An explicitly present empty tag
/// (e.g. `<codeType/>`) yields `None` so it never substitutes an EMF default.
pub(crate) fn edt_child_text_or_default(
    node: roxmltree::Node<'_, '_>,
    tag: &str,
    use_default: bool,
    default: &str,
) -> Option<String> {
    match edt_find_child(node, tag) {
        Some(child) => child.text().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
        None if use_default => Some(default.to_owned()),
        None => None,
    }
}

pub(crate) fn parse_object_belonging(props: roxmltree::Node<'_, '_>) -> ObjectBelonging {
    match find_child(props, "ObjectBelonging") {
        None => ObjectBelonging::Own,
        Some(node) => match node.text().map(str::trim) {
            Some("Native" | "Own") => ObjectBelonging::Own,
            Some("Adopted") => ObjectBelonging::Adopted,
            _ => ObjectBelonging::Unknown,
        },
    }
}

/// Reads whether an object is adopted from the base configuration and which base
/// object it extends. A malformed base reference is dropped rather than failing the
/// object, so the object still loads, only without being merged into its base.
pub(crate) fn parse_extension_ownership(
    props: roxmltree::Node<'_, '_>,
) -> (ObjectBelonging, Option<Uuid>) {
    let belonging = parse_object_belonging(props);
    let extends = child_text(props, "ExtendedConfigurationObject").and_then(|raw| {
        Uuid::parse_str(raw)
            .inspect_err(|err| {
                tracing::warn!(uuid_raw = %raw, %err, "ignored malformed ExtendedConfigurationObject");
            })
            .ok()
    });
    (belonging, extends)
}

pub(crate) fn child_bool(node: roxmltree::Node<'_, '_>, tag: &str) -> bool {
    child_text(node, tag).is_some_and(|s| s.eq_ignore_ascii_case("true"))
}

/// Strict tri-state boolean parser: recognises `true`/`1` and `false`/`0` (case-insensitive)
/// and yields `None` for empty or malformed text so invalid XML never masquerades as `false`.
pub(crate) fn parse_strict_bool(raw: &str) -> Option<bool> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("true") || trimmed == "1" {
        Some(true)
    } else if trimmed.eq_ignore_ascii_case("false") || trimmed == "0" {
        Some(false)
    } else {
        None
    }
}

/// Concatenates every text child of `node` (rejecting nested elements) before applying
/// [`parse_strict_bool`], so XML comments/PIs splitting text cannot hide junk or break valid values.
pub(crate) fn node_strict_bool(node: roxmltree::Node<'_, '_>) -> Option<bool> {
    let mut text = String::new();
    for child in node.children() {
        if child.is_element() {
            return None;
        }
        if child.is_text() {
            if let Some(chunk) = child.text() {
                text.push_str(chunk);
            }
        }
    }
    parse_strict_bool(&text)
}

pub(crate) fn child_u32(node: roxmltree::Node<'_, '_>, tag: &str) -> Option<u32> {
    // Configurator XML is tight, but a dumped or hand-edited element can carry a newline or a
    // space around the digits. Parsing that as absent would drop a count the file did state.
    child_text(node, tag).and_then(|s| s.trim().parse().ok())
}

pub(crate) fn find_mdo_element<'a>(
    doc: &'a roxmltree::Document<'a>,
) -> Option<roxmltree::Node<'a, 'a>> {
    doc.root_element().children().find(|n| n.is_element())
}

pub(crate) const EDT_MDCLASS_NS: &str = "http://g5.1c.ru/v8/dt/metadata/mdclass";
pub(crate) const EDT_MDCLASS_EXT_NS: &str = "http://g5.1c.ru/v8/dt/metadata/mdclass/extension";
pub(crate) const EDT_FORM_NS: &str = "http://g5.1c.ru/v8/dt/form";

pub(crate) fn is_edt_mdclass_root(root: roxmltree::Node<'_, '_>) -> bool {
    matches!(root.tag_name().namespace(), Some(EDT_MDCLASS_NS | EDT_MDCLASS_EXT_NS))
}

pub(crate) fn is_edt_form_root(root: roxmltree::Node<'_, '_>) -> bool {
    root.tag_name().namespace() == Some(EDT_FORM_NS) && root.tag_name().name() == "Form"
}

pub(crate) fn edt_extension_node<'a>(
    root: roxmltree::Node<'a, 'a>,
) -> Option<roxmltree::Node<'a, 'a>> {
    edt_find_child(root, "extension")
}

/// Whether an EDT `<extension xsi:type="mdclassExtension:...">` element marks `tag`
/// with an active `MdPropertyState` (`Checked`, `Extended`, or `Notify`).
/// Used to apply EMF default values on omitted properties of `Adopted` EDT objects
/// while leaving `None` / absent properties unstated for base inheritance.
pub(crate) fn edt_extension_prop_active(ext: Option<roxmltree::Node<'_, '_>>, tag: &str) -> bool {
    ext.and_then(|node| edt_child_text(node, tag))
        .is_some_and(|state| matches!(state.trim(), "Checked" | "Extended" | "Notify"))
}

pub(crate) fn parse_edt_extension_ownership(
    root: roxmltree::Node<'_, '_>,
) -> (ObjectBelonging, Option<Uuid>) {
    let belonging = match edt_find_child(root, "objectBelonging") {
        None => ObjectBelonging::Own,
        Some(node) => match node.text().map(str::trim) {
            Some("Native" | "Own") => ObjectBelonging::Own,
            Some("Adopted") => ObjectBelonging::Adopted,
            _ => ObjectBelonging::Unknown,
        },
    };
    let extends = root
        .attribute("extendedConfigurationObject")
        .or_else(|| edt_child_text(root, "extendedConfigurationObject"))
        .and_then(|raw| {
            Uuid::parse_str(raw.trim())
                .inspect_err(|err| {
                    tracing::warn!(uuid_raw = %raw, %err, "ignored malformed extendedConfigurationObject");
                })
                .ok()
        });
    (belonging, extends)
}

/// Extract `(xml_tag, ObjectBelonging)` from a Designer XML or EDT `.mdo` descriptor without
/// parsing attributes, tabular sections, predefined items, or common attributes.
pub fn parse_object_belonging_from_xml(xml: &str) -> Option<(String, ObjectBelonging)> {
    let doc = parse_xml(xml).ok()?;
    let root = doc.root_element();
    if is_edt_mdclass_root(root) {
        return Some((root.tag_name().name().to_owned(), parse_edt_extension_ownership(root).0));
    }
    let mdo = find_mdo_element(&doc)?;
    let props = find_child(mdo, "Properties")?;
    Some((mdo.tag_name().name().to_owned(), parse_object_belonging(props)))
}

/// For an edited Role, Subsystem, or CommonModule descriptor file (Designer `.xml` or
/// EDT `<Name>/<Name>.mdo`), confirm that the `<Name>` declared inside the file still
/// matches its filename stem. Returns `true` for non-descriptor paths and other kinds.
pub fn descriptor_declared_name_matches_path(path: &std::path::Path) -> bool {
    use crate::traits::MdObject as _;
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return true;
    };
    let Some(parent) = path.parent() else {
        return true;
    };
    let kind_dir = if bsl_conventions::has_extension(path, bsl_conventions::XML_EXTENSION) {
        parent.file_name().and_then(|n| n.to_str())
    } else if bsl_conventions::has_extension(path, bsl_conventions::MDO_EXTENSION)
        && parent
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|dir| stdx::unicode::eq_nfc(dir, stem))
    {
        parent.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str())
    } else {
        None
    };
    let Some(kind) =
        kind_dir.and_then(crate::mdo_collections::by_plural_name).and_then(|c| c.mdo_type)
    else {
        return true;
    };
    if !matches!(
        kind,
        crate::MdoType::Role | crate::MdoType::Subsystem | crate::MdoType::CommonModule
    ) {
        return true;
    }
    let Ok(xml) = stdx::read_gate::read_to_string(path) else {
        return false;
    };
    let parsed_name = match kind {
        crate::MdoType::Role => {
            crate::parse_role_from_texts(&xml, None).map(|role| role.name().to_owned())
        }
        crate::MdoType::Subsystem => {
            crate::parse_subsystem_from_text(&xml).map(|sub| sub.name().to_owned())
        }
        crate::MdoType::CommonModule => {
            crate::parse_common_module_from_text(&xml).map(|cm| cm.name().to_owned())
        }
        _ => unreachable!(),
    };
    parsed_name.as_deref() == Some(stem)
}

pub(crate) fn parse_xml(xml: &str) -> Result<roxmltree::Document<'_>> {
    let xml = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    roxmltree::Document::parse(xml)
        .map_err(|e| MetadataError::InvalidFormat(format!("XML parse error: {}", e)))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EdtInlineFormEntry {
    pub name: String,
    pub form_type: crate::enums::FormType,
    pub uuid: Uuid,
}

/// Pre-parsed inline `<forms>` and `<commands>` declarations of an EDT owner `.mdo`.
///
/// Keyed by folded lowercase name for O(1) lookup and meant to be memoised per
/// Salsa revision of the owner file (never cached in global mutable state).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EdtOwnerChildren {
    pub(crate) forms: rustc_hash::FxHashMap<String, EdtInlineFormEntry>,
    pub(crate) commands: rustc_hash::FxHashMap<String, (String, Uuid)>,
}

impl EdtOwnerChildren {
    pub(crate) fn find_form(&self, name: &str) -> Option<&EdtInlineFormEntry> {
        let key = stdx::case::CaseExt::fold_lower(stdx::unicode::normalize_nfc(name).as_ref());
        self.forms.get(&key)
    }

    pub(crate) fn find_command(&self, name: &str) -> Option<(&str, Uuid)> {
        let key = stdx::case::CaseExt::fold_lower(stdx::unicode::normalize_nfc(name).as_ref());
        self.commands.get(&key).map(|(resolved, uuid)| (resolved.as_str(), *uuid))
    }

    pub fn estimated_heap_size(&self) -> usize {
        stdx::heap::map_table_bytes::<String, EdtInlineFormEntry>(self.forms.len())
            + self.forms.iter().map(|(k, v)| k.capacity() + v.name.capacity()).sum::<usize>()
            + stdx::heap::map_table_bytes::<String, (String, Uuid)>(self.commands.len())
            + self.commands.iter().map(|(k, (v, _))| k.capacity() + v.capacity()).sum::<usize>()
    }
}

/// Extract inline `<forms>` and `<commands>` declarations from an EDT owner `.mdo`
/// XML text without touching the filesystem.
pub fn parse_edt_owner_children_xml(
    xml: &str,
) -> std::result::Result<EdtOwnerChildren, MetadataError> {
    let doc = parse_xml(xml)?;
    let root = doc.root_element();
    if !is_edt_mdclass_root(root) {
        return Err(MetadataError::InvalidFormat("Expected EDT mdclass root".to_string()));
    }

    let mut forms = rustc_hash::FxHashMap::default();
    let mut commands = rustc_hash::FxHashMap::default();
    for child in root.children().filter(|n| n.is_element()) {
        match child.tag_name().name() {
            "forms" => {
                let Some(name) = child_text(child, "name").map(str::trim).filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let form_type = child_text(child, "formType")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(crate::enums::FormType::from_name)
                    .unwrap_or(crate::enums::FormType::Managed);
                let key =
                    stdx::case::CaseExt::fold_lower(stdx::unicode::normalize_nfc(name).as_ref());
                forms.entry(key).or_insert(EdtInlineFormEntry {
                    name: name.to_string(),
                    form_type,
                    uuid: mdo_uuid(child),
                });
            }
            "commands" => {
                let Some(name) = child_text(child, "name").map(str::trim).filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let key =
                    stdx::case::CaseExt::fold_lower(stdx::unicode::normalize_nfc(name).as_ref());
                commands.entry(key).or_insert((name.to_string(), mdo_uuid(child)));
            }
            _ => {}
        }
    }

    Ok(EdtOwnerChildren { forms, commands })
}

pub(crate) fn trimmed_child_text(node: roxmltree::Node<'_, '_>, tag: &str) -> Option<String> {
    child_text(node, tag).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

pub(crate) fn trimmed_edt_child_text(node: roxmltree::Node<'_, '_>, tag: &str) -> Option<String> {
    edt_child_text(node, tag).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Extra configuration child-object kinds declared in `Configuration.xml` / `Configuration.mdo`
/// that are not held as typed collections on `Configuration` (plus `DocumentJournal` fallback
/// when the journal directory scan did not run).
/// Tuple: `(designer_tag, edt_tag, canonical_russian_singular, aliases)`.
const EXTRA_CHILD_KINDS: &[(&str, &str, &str, &[&str])] = &[
    (
        "CommonForm",
        "commonForms",
        "ОбщаяФорма",
        &["commonform", "commonforms", "общаяформа", "общиеформы"],
    ),
    (
        "CommonTemplate",
        "commonTemplates",
        "ОбщийМакет",
        &["commontemplate", "commontemplates", "общиймакет", "общиемакеты"],
    ),
    (
        "DocumentJournal",
        "documentJournals",
        "ЖурналДокументов",
        &["documentjournal", "documentjournals", "журналдокументов", "журналыдокументов"],
    ),
    (
        "SessionParameter",
        "sessionParameters",
        "ПараметрСеанса",
        &["sessionparameter", "sessionparameters", "параметрсеанса", "параметрысеанса"],
    ),
    (
        "CommandGroup",
        "commandGroups",
        "ГруппаКоманд",
        &["commandgroup", "commandgroups", "группакоманд", "группыкоманд"],
    ),
    (
        "CommonAttribute",
        "commonAttributes",
        "ОбщийРеквизит",
        &["commonattribute", "commonattributes", "общийреквизит", "общиереквизиты"],
    ),
    (
        "FilterCriterion",
        "filterCriteria",
        "КритерийОтбора",
        &["filtercriterion", "filtercriteria", "критерийотбора", "критерииотбора"],
    ),
    (
        "SettingsStorage",
        "settingsStorages",
        "ХранилищеНастроек",
        &["settingsstorage", "settingsstorages", "хранилищенастроек", "хранилищанастроек"],
    ),
    (
        "StyleItem",
        "styleItems",
        "ЭлементСтиля",
        &["styleitem", "styleitems", "элементстиля", "элементыстиля"],
    ),
    ("Style", "styles", "Стиль", &["style", "styles", "стиль", "стили"]),
    ("Language", "languages", "Язык", &["language", "languages", "язык", "языки"]),
    (
        "XDTOPackage",
        "xdtoPackages",
        "ПакетXDTO",
        &["xdtopackage", "xdtopackages", "пакетxdto", "пакетыxdto"],
    ),
    (
        "WSReference",
        "wsReferences",
        "WSСсылка",
        &["wsreference", "wsreferences", "wsссылка", "wsссылки"],
    ),
    (
        "FunctionalOptionsParameter",
        "functionalOptionsParameters",
        "ПараметрФункциональныхОпций",
        &[
            "functionaloptionsparameter",
            "functionaloptionsparameters",
            "параметрфункциональныхопций",
            "параметрыфункциональныхопций",
        ],
    ),
    (
        "DocumentNumerator",
        "documentNumerators",
        "НумераторДокументов",
        &["documentnumerator", "documentnumerators", "нумератордокументов", "нумераторыдокументов"],
    ),
    (
        "Sequence",
        "sequences",
        "Последовательность",
        &["sequence", "sequences", "последовательность", "последовательности"],
    ),
    ("Bot", "bots", "Бот", &["bot", "bots", "бот", "боты"]),
];

/// Map a Russian/English singular or plural name of an extra child-object kind to its
/// canonical Russian singular category name used in `Configuration::declared_child_objects`.
pub fn extra_child_kind_alias(raw: &str) -> Option<&'static str> {
    let lower = stdx::case::CaseExt::fold_lower(raw.trim());
    EXTRA_CHILD_KINDS
        .iter()
        .find(|(_, _, _, aliases)| aliases.contains(&lower.as_str()))
        .map(|(_, _, ru, _)| *ru)
}

pub(crate) fn parse_declared_extra_child_objects_designer(
    config_node: roxmltree::Node<'_, '_>,
) -> std::collections::BTreeMap<String, Vec<String>> {
    let mut result: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    let Some(children) = find_child(config_node, "ChildObjects") else {
        return result;
    };
    let mut seen: std::collections::HashMap<&'static str, std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    for node in children.children().filter(|n| n.is_element()) {
        let tag = node.tag_name().name();
        let Some((_, _, ru, _)) = EXTRA_CHILD_KINDS.iter().find(|(d, _, _, _)| *d == tag) else {
            continue;
        };
        let Some(name) = node.text().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        if seen.entry(ru).or_default().insert(stdx::case::fold_lower_per_char(name)) {
            result.entry((*ru).to_string()).or_default().push(name.to_string());
        }
    }
    result
}

pub(crate) fn parse_declared_extra_child_objects_edt(
    config_node: roxmltree::Node<'_, '_>,
) -> std::collections::BTreeMap<String, Vec<String>> {
    let mut result: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    let mut seen: std::collections::HashMap<&'static str, std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    for node in config_node.children().filter(|n| n.is_element()) {
        let tag = node.tag_name().name();
        let Some((_, _, ru, _)) = EXTRA_CHILD_KINDS.iter().find(|(_, e, _, _)| *e == tag) else {
            continue;
        };
        let Some(raw) = node.text().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        // EDT entries look like `CommonForm.Вопрос` or plain `Вопрос`.
        let name = raw.rsplit_once('.').map_or(raw, |(_, tail)| tail).trim();
        if name.is_empty() {
            continue;
        }
        if seen.entry(ru).or_default().insert(stdx::case::fold_lower_per_char(name)) {
            result.entry((*ru).to_string()).or_default().push(name.to_string());
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::MdObject;
    use crate::xml_parser::*;

    fn object(kind: &str, ownership: &str) -> String {
        format!(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><{kind} uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Object</Name>{ownership}</Properties><ChildObjects/></{kind}></MetaDataObject>"#
        )
    }

    #[test]
    fn native_catalog_exports_with_omitted_ownership_remain_own() {
        for xml in [
            include_str!("../../fixtures/extension_common_attributes/base/Catalogs/BaseCatalog.xml"),
            include_str!("../../fixtures/extension_common_attributes/extensions/explicit-use/Catalogs/NativeCatalog.xml"),
        ] {
            let doc = parse_xml(xml).unwrap();
            let props = find_child(find_mdo_element(&doc).unwrap(), "Properties").unwrap();
            assert!(find_child(props, "ObjectBelonging").is_none());
            let mdo = parse_catalog_xml(xml).unwrap();
            assert_eq!(mdo.object_belonging, ObjectBelonging::Own);
            assert!(mdo.extends_uuid().is_none());
        }
    }

    #[test]
    fn every_ownership_reader_distinguishes_native_defaults_from_explicit_unknown() {
        type MdoParser = fn(&str) -> Result<crate::MetadataObject>;
        let objects: &[(&str, MdoParser)] = &[
            ("Catalog", parse_catalog_xml),
            ("Document", parse_document_xml),
            ("BusinessProcess", parse_business_process_xml),
            ("ChartOfCharacteristicTypes", parse_chart_of_characteristic_types_xml),
            ("Task", parse_task_xml),
            ("ExchangePlan", parse_exchange_plan_xml),
            ("ChartOfAccounts", parse_chart_of_accounts_xml),
            ("ChartOfCalculationTypes", parse_chart_of_calculation_types_xml),
            ("DataProcessor", parse_data_processor_xml),
            ("Report", parse_report_xml),
            ("ExternalDataProcessor", parse_external_data_processor_xml),
            ("ExternalReport", parse_external_report_xml),
            ("Enum", parse_enum_xml),
            ("Constant", parse_constant_xml),
        ];
        type RegisterParser = fn(&str) -> Result<crate::Register>;
        let registers: &[(&str, RegisterParser)] = &[
            ("InformationRegister", parse_information_register_xml),
            ("AccumulationRegister", parse_accumulation_register_xml),
            ("AccountingRegister", parse_accounting_register_xml),
            ("CalculationRegister", parse_calculation_register_xml),
        ];
        for (marker, expected) in [
            ("", ObjectBelonging::Own),
            ("<ObjectBelonging>Native</ObjectBelonging>", ObjectBelonging::Own),
            ("<ObjectBelonging>Own</ObjectBelonging>", ObjectBelonging::Own),
            ("<ObjectBelonging>Adopted</ObjectBelonging>", ObjectBelonging::Adopted),
            ("<ObjectBelonging/>", ObjectBelonging::Unknown),
            ("<ObjectBelonging> </ObjectBelonging>", ObjectBelonging::Unknown),
            ("<ObjectBelonging>Future</ObjectBelonging>", ObjectBelonging::Unknown),
        ] {
            for (kind, parse) in objects {
                assert_eq!(
                    parse(&object(kind, marker)).unwrap().object_belonging,
                    expected,
                    "{kind}: {marker}"
                );
            }
            for (kind, parse) in registers {
                assert_eq!(
                    parse(&object(kind, marker)).unwrap().object_belonging(),
                    expected,
                    "{kind}: {marker}"
                );
            }
            assert_eq!(
                parse_common_module_xml(&object("CommonModule", marker))
                    .unwrap()
                    .object_belonging(),
                expected,
                "CommonModule: {marker}"
            );
            assert_eq!(
                parse_subsystem_xml(&object("Subsystem", marker)).unwrap().object_belonging,
                expected,
                "Subsystem: {marker}"
            );
            assert_eq!(
                parse_common_attribute_xml(&object("CommonAttribute", marker))
                    .unwrap()
                    .object_belonging,
                expected,
                "CommonAttribute: {marker}"
            );
        }
    }

    #[test]
    fn adopted_objects_still_require_a_valid_matching_base_identity() {
        let base = parse_catalog_xml(&object("Catalog", "")).unwrap();
        for target in ["", "<ExtendedConfigurationObject>invalid</ExtendedConfigurationObject>"] {
            let borrowed = parse_catalog_xml(&object(
                "Catalog",
                &format!("<ObjectBelonging>Adopted</ObjectBelonging>{target}"),
            ))
            .unwrap();
            assert_eq!(borrowed.object_belonging, ObjectBelonging::Adopted);
            assert!(borrowed.extends_uuid().is_none());
            assert!(!borrowed.adopts(&base));
        }
        let borrowed = parse_catalog_xml(&object("Catalog", "<ObjectBelonging>Adopted</ObjectBelonging><ExtendedConfigurationObject>00000000-0000-0000-0000-000000000001</ExtendedConfigurationObject>")).unwrap();
        assert!(borrowed.adopts(&base));
        let mut other = base.clone();
        other.set_uuid(Uuid::from_u128(2));
        assert!(!borrowed.adopts(&other));
        other = base.clone();
        other.name = "Other".into();
        assert!(!borrowed.adopts(&other));
        other = base.clone();
        other.mdo_type = MdoType::Document;
        assert!(!borrowed.adopts(&other));
    }

    #[test]
    fn descriptor_name_check_recognizes_nfc_equivalent_edt_role_paths() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("Roles/И\u{306}ога/Йога.mdo");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "<m:Role xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='00000000-0000-0000-0000-000000000010'><name>Другая</name></m:Role>",
        )
        .unwrap();
        assert!(!descriptor_declared_name_matches_path(&path));
        std::fs::write(
            &path,
            "<m:Role xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='00000000-0000-0000-0000-000000000010'><name>Йога</name></m:Role>",
        )
        .unwrap();
        assert!(descriptor_declared_name_matches_path(&path));
    }
}
