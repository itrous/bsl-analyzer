//! Discovery of form/template declarations and readable content within a source root.

use std::path::{Path, PathBuf};

use bsl_conventions::{ConventionalName, DirTree, EntryKind, XML_EXTENSION};

const COLLECTIONS: &[&str] = &[
    "Catalogs",
    "Documents",
    "DocumentJournals",
    "Constants",
    "Enums",
    "BusinessProcesses",
    "Tasks",
    "ExchangePlans",
    "ChartsOfAccounts",
    "ChartsOfCharacteristicTypes",
    "ChartsOfCalculationTypes",
    "DataProcessors",
    "Reports",
    "ExternalDataProcessors",
    "ExternalReports",
    "InformationRegisters",
    "AccumulationRegisters",
    "CalculationRegisters",
    "AccountingRegisters",
    "ExternalDataSources",
    "FilterCriteria",
    "SettingsStorages",
];

/// Descriptor identity is separate from its content and from a same-named base object.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InspectionIdentity {
    pub uuid: uuid::Uuid,
    pub name: String,
    pub object_belonging: crate::ObjectBelonging,
    pub extends: Option<uuid::Uuid>,
    pub form_type: Option<String>,
    pub template_type: Option<String>,
}

impl InspectionIdentity {
    /// Read a descriptor using the standard default for absent ownership.
    pub fn from_xml(xml: &str, kind: &str) -> crate::Result<Self> {
        Self::read_xml(xml, kind, false)
    }

    /// A native extension form can omit ownership when it declares no adoption.
    pub fn from_extension_form_xml(xml: &str, kind: &str) -> crate::Result<Self> {
        Self::read_xml(xml, kind, true)
    }

    /// Extract an inline `<forms>` or `<templates>` descriptor from an EDT owner `.mdo`.
    /// When `expected_owner` is `Some((kind, name))`, rejects an `.mdo` whose root kind or
    /// declared `<name>` disagrees with the owner directory.
    /// Returns `Ok(None)` when the owner `.mdo` does not declare `item_name`.
    pub fn from_edt_owner_xml(
        xml: &str,
        kind: &str,
        item_name: &str,
        extension_form: bool,
        expected_owner: Option<(&str, &str)>,
    ) -> crate::Result<Option<Self>> {
        EdtOwnerInlineIndex::parse(xml).lookup(kind, item_name, extension_form, expected_owner)
    }

    fn from_edt_node(node: roxmltree::Node<'_, '_>, kind: &str, extension_form: bool) -> Self {
        use crate::xml_parser::helpers::{
            edt_child_text, edt_find_child, parse_edt_extension_ownership,
        };
        let (mut object_belonging, extends) = parse_edt_extension_ownership(node);
        if extension_form
            && object_belonging == crate::ObjectBelonging::Own
            && (node.attribute("extendedConfigurationObject").is_some()
                || edt_find_child(node, "extendedConfigurationObject").is_some())
        {
            object_belonging = crate::ObjectBelonging::Unknown;
        }
        let form_type = match edt_find_child(node, "formType") {
            Some(ft) => ft.text().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
            None if matches!(kind, "Form" | "CommonForm")
                && object_belonging == crate::ObjectBelonging::Own =>
            {
                Some("Managed".into())
            }
            None => None,
        };
        let template_type = match edt_find_child(node, "templateType") {
            Some(tt) => tt.text().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
            None if matches!(kind, "Template" | "CommonTemplate")
                && object_belonging == crate::ObjectBelonging::Own =>
            {
                Some("SpreadsheetDocument".into())
            }
            None => None,
        };
        Self {
            uuid: node.attribute("uuid").and_then(|s| s.parse().ok()).unwrap_or_default(),
            name: edt_child_text(node, "name").map(str::trim).unwrap_or_default().into(),
            object_belonging,
            extends,
            form_type,
            template_type,
        }
    }

    fn read_xml(xml: &str, kind: &str, extension_form: bool) -> crate::Result<Self> {
        use crate::xml_parser::helpers::{
            child_text, find_child, is_edt_mdclass_root, parse_extension_ownership,
        };
        let document = roxmltree::Document::parse(xml.trim_start_matches('\u{feff}'))
            .map_err(|e| crate::MetadataError::InvalidFormat(e.to_string()))?;
        let root = document.root_element();
        if is_edt_mdclass_root(root) {
            if root.tag_name().name() != kind {
                return Err(crate::MetadataError::InvalidFormat(format!(
                    "Expected {kind} descriptor"
                )));
            }
            return Ok(Self::from_edt_node(root, kind, extension_form));
        }
        if root.tag_name().name() != "MetaDataObject"
            || root.tag_name().namespace() != Some("http://v8.1c.ru/8.3/MDClasses")
        {
            return Err(crate::MetadataError::InvalidFormat("Expected metadata descriptor".into()));
        }
        let node = find_child(root, kind).ok_or_else(|| {
            crate::MetadataError::InvalidFormat(format!("Expected {kind} descriptor"))
        })?;
        let props = find_child(node, "Properties").ok_or_else(|| {
            crate::MetadataError::InvalidFormat("Descriptor properties unavailable".into())
        })?;
        let (mut object_belonging, extends) = parse_extension_ownership(props);
        if extension_form
            && object_belonging == crate::ObjectBelonging::Own
            && find_child(props, "ExtendedConfigurationObject").is_some()
        {
            object_belonging = crate::ObjectBelonging::Unknown;
        }
        Ok(Self {
            uuid: node.attribute("uuid").and_then(|s| s.parse().ok()).unwrap_or_default(),
            name: child_text(props, "Name").unwrap_or_default().into(),
            object_belonging,
            extends,
            form_type: child_text(props, "FormType").map(str::to_owned),
            template_type: child_text(props, "TemplateType").map(str::to_owned),
        })
    }

    pub fn adopts(&self, base: &Self) -> bool {
        let base_origin = match base.object_belonging {
            crate::ObjectBelonging::Adopted => base.extends.unwrap_or(base.uuid),
            _ => base.uuid,
        };
        self.object_belonging == crate::ObjectBelonging::Adopted
            && !base.uuid.is_nil()
            && !base_origin.is_nil()
            && stdx::case::eq_ignore_case(&self.name, &base.name)
            && self.extends == Some(base_origin)
    }
}

/// Extract inline `<forms>` or `<templates>` names declared inside an EDT owner `.mdo`,
/// distinguishing parse/root/owner-mismatch errors from a genuinely empty list.
pub fn edt_owner_inline_names_checked(
    xml: &str,
    kind: &str,
    expected_owner: Option<(&str, &str)>,
) -> crate::Result<Vec<String>> {
    EdtOwnerInlineIndex::parse(xml).names_checked(kind, expected_owner)
}

/// Pre-parsed inline `<forms>` and `<templates>` declarations of one EDT owner `.mdo`,
/// designed for Salsa memoization so per-form/template queries parse the owner `.mdo` once
/// per revision instead of once per child file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EdtOwnerInlineIndex {
    valid: bool,
    owner_kind: Option<String>,
    owner_name: Option<String>,
    forms: rustc_hash::FxHashMap<String, Option<(InspectionIdentity, bool, bool)>>,
    templates: rustc_hash::FxHashMap<String, Option<(InspectionIdentity, bool, bool)>>,
    form_names: Vec<String>,
    template_names: Vec<String>,
    forms_invalid: bool,
    templates_invalid: bool,
}

impl EdtOwnerInlineIndex {
    pub fn parse(xml: &str) -> Self {
        use crate::xml_parser::helpers::{edt_child_text, edt_find_child, is_edt_mdclass_root};
        let Ok(document) = roxmltree::Document::parse(xml.trim_start_matches('\u{feff}')) else {
            return Self::default();
        };
        let root = document.root_element();
        if !is_edt_mdclass_root(root) {
            return Self::default();
        }
        let owner_kind = Some(root.tag_name().name().to_owned());
        let owner_name = edt_child_text(root, "name").map(str::trim).map(str::to_owned);
        let mut forms: rustc_hash::FxHashMap<String, Option<(InspectionIdentity, bool, bool)>> =
            rustc_hash::FxHashMap::default();
        let mut templates: rustc_hash::FxHashMap<String, Option<(InspectionIdentity, bool, bool)>> =
            rustc_hash::FxHashMap::default();
        let mut form_names = Vec::new();
        let mut template_names = Vec::new();
        let mut forms_invalid = false;
        let mut templates_invalid = false;

        for child in
            root.children().filter(|n| n.is_element() && n.tag_name().namespace().is_none())
        {
            let (kind, map, names, invalid) = match child.tag_name().name() {
                "forms" => ("Form", &mut forms, &mut form_names, &mut forms_invalid),
                "templates" => {
                    ("Template", &mut templates, &mut template_names, &mut templates_invalid)
                }
                _ => continue,
            };
            let Some(name) =
                edt_child_text(child, "name").map(str::trim).filter(|name| !name.is_empty())
            else {
                *invalid = true;
                continue;
            };
            let key = stdx::case::fold_lower_per_char(name);
            let has_ext_ref = child.attribute("extendedConfigurationObject").is_some()
                || edt_find_child(child, "extendedConfigurationObject").is_some();
            let has_explicit_type = match kind {
                "Form" => edt_find_child(child, "formType").is_some(),
                _ => edt_find_child(child, "templateType").is_some(),
            };
            let id = InspectionIdentity::from_edt_node(child, kind, false);
            match map.entry(key) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(Some((id, has_ext_ref, has_explicit_type)));
                    names.push(name.to_owned());
                }
                std::collections::hash_map::Entry::Occupied(mut slot) => {
                    slot.insert(None);
                    *invalid = true;
                }
            }
        }

        Self {
            valid: true,
            owner_kind,
            owner_name,
            forms,
            templates,
            form_names,
            template_names,
            forms_invalid,
            templates_invalid,
        }
    }

    fn check_owner(&self, expected_owner: Option<(&str, &str)>) -> crate::Result<()> {
        if !self.valid {
            return Err(crate::MetadataError::InvalidFormat(
                "Expected EDT metadata owner descriptor".into(),
            ));
        }
        if let Some((owner_kind, owner_name)) = expected_owner {
            let kind_ok =
                self.owner_kind.as_deref().is_some_and(|k| k.eq_ignore_ascii_case(owner_kind));
            let name_ok = self
                .owner_name
                .as_deref()
                .is_some_and(|n| stdx::case::eq_ignore_case(n, owner_name));
            if !kind_ok || !name_ok {
                return Err(crate::MetadataError::InvalidFormat(format!(
                    "Owner descriptor mismatch: expected {owner_kind}.{owner_name}"
                )));
            }
        }
        Ok(())
    }

    /// Look up one inline `<forms>` or `<templates>` declaration in O(1), preserving the exact
    /// error/absence/extension semantics of [`InspectionIdentity::from_edt_owner_xml`].
    pub fn lookup(
        &self,
        kind: &str,
        item_name: &str,
        extension_form: bool,
        expected_owner: Option<(&str, &str)>,
    ) -> crate::Result<Option<InspectionIdentity>> {
        self.check_owner(expected_owner)?;
        let map = match kind {
            "Form" => &self.forms,
            "Template" => &self.templates,
            _ => {
                return Err(crate::MetadataError::InvalidFormat(format!(
                    "Expected Form or Template descriptor, got {kind}"
                )));
            }
        };
        let key = stdx::case::fold_lower_per_char(item_name);
        match map.get(&key) {
            None => Ok(None),
            Some(None) => Err(crate::MetadataError::InvalidFormat(format!(
                "Ambiguous inline {kind} declaration: {item_name}"
            ))),
            Some(Some((id, has_ext_ref, has_explicit_type))) => {
                let mut id = id.clone();
                if extension_form
                    && *has_ext_ref
                    && id.object_belonging == crate::ObjectBelonging::Own
                {
                    id.object_belonging = crate::ObjectBelonging::Unknown;
                    if !*has_explicit_type {
                        id.form_type = None;
                        id.template_type = None;
                    }
                }
                Ok(Some(id))
            }
        }
    }

    /// Return all inline names for `kind` (`"Form"` / `"Template"`), or an error if the owner
    /// descriptor is invalid, mismatched, or contains unnamed/duplicate inline entries.
    pub fn names_checked(
        &self,
        kind: &str,
        expected_owner: Option<(&str, &str)>,
    ) -> crate::Result<Vec<String>> {
        self.check_owner(expected_owner)?;
        let (names, invalid) = match kind {
            "Form" => (&self.form_names, self.forms_invalid),
            "Template" => (&self.template_names, self.templates_invalid),
            _ => {
                return Err(crate::MetadataError::InvalidFormat(format!(
                    "Expected Form or Template kind, got {kind}"
                )));
            }
        };
        if invalid {
            return Err(crate::MetadataError::InvalidFormat(format!(
                "Invalid or duplicate inline {kind} declaration"
            )));
        }
        Ok(names.clone())
    }

    pub fn estimated_heap_size(&self) -> usize {
        let entry_bytes = |map: &rustc_hash::FxHashMap<
            String,
            Option<(InspectionIdentity, bool, bool)>,
        >|
         -> usize {
            stdx::heap::map_table_bytes::<String, Option<(InspectionIdentity, bool, bool)>>(
                map.len(),
            ) + map
                .iter()
                .map(|(k, v)| {
                    k.capacity()
                        + v.as_ref().map_or(0, |(id, _, _)| {
                            id.name.capacity()
                                + id.form_type.as_ref().map_or(0, String::capacity)
                                + id.template_type.as_ref().map_or(0, String::capacity)
                        })
                })
                .sum::<usize>()
        };
        self.owner_kind.as_ref().map_or(0, String::capacity)
            + self.owner_name.as_ref().map_or(0, String::capacity)
            + entry_bytes(&self.forms)
            + entry_bytes(&self.templates)
            + self.form_names.iter().map(String::capacity).sum::<usize>()
            + self.template_names.iter().map(String::capacity).sum::<usize>()
    }
}

fn is_forms_container_dir(name: &str) -> bool {
    name.eq_ignore_ascii_case(ConventionalName::Forms.canonical())
        || stdx::case::eq_ignore_case(name, "Формы")
}

fn is_templates_container_dir(name: &str) -> bool {
    name.eq_ignore_ascii_case("Templates") || stdx::case::eq_ignore_case(name, "Макеты")
}

pub(crate) fn is_owner_collection_dir(name: &str) -> bool {
    COLLECTIONS.iter().any(|c| c.eq_ignore_ascii_case(name))
        || crate::module_path::is_known_collection_dir(name)
}

/// Only declared form/template containers are traversed; arbitrary subtrees are not.
pub fn discover(root: &Path, tree: &dyn DirTree) -> Vec<PathBuf> {
    let mut result = Vec::new();
    for dir_os in tree.child_names(root) {
        let Some(dir_name) = dir_os.to_str() else {
            continue;
        };
        let dir_path = root.join(&dir_os);
        if crate::source_layout::is_common_forms_container(dir_name) {
            if tree.kind_of(&dir_path) == Some(EntryKind::Dir) {
                collect_container_dir(&dir_path, true, true, tree, &mut result);
            }
        } else if crate::source_layout::is_common_templates_container(dir_name) {
            if tree.kind_of(&dir_path) == Some(EntryKind::Dir) {
                collect_container_dir(&dir_path, false, true, tree, &mut result);
            }
        } else if is_owner_collection_dir(dir_name)
            && tree.kind_of(&dir_path) == Some(EntryKind::Dir)
        {
            for object in tree.entries(&dir_path).into_iter().filter(|e| e.kind == EntryKind::Dir) {
                collect_object_dir(&object.path, tree, &mut result);
            }
        }
    }
    result.sort();
    result.dedup();
    result
}

/// Discover form/template/command inspection files under a single metadata object
/// directory (used for root-level external data processors and external reports
/// whose object folder sits directly under the source root without a collection dir).
pub fn discover_object_dir(object_dir: &Path, tree: &dyn DirTree) -> Vec<PathBuf> {
    let mut result = Vec::new();
    collect_object_dir(object_dir, tree, &mut result);
    for child_os in tree.child_names(object_dir) {
        let Some(child_name) = child_os.to_str() else {
            continue;
        };
        if !child_name.eq_ignore_ascii_case(ConventionalName::Commands.canonical())
            && !stdx::case::eq_ignore_case(child_name, "Команды")
        {
            continue;
        }
        let commands_dir = object_dir.join(&child_os);
        if tree.kind_of(&commands_dir) != Some(EntryKind::Dir) {
            continue;
        }
        for entry in tree.entries(&commands_dir) {
            if entry.kind == EntryKind::File
                && bsl_conventions::has_extension(&entry.path, XML_EXTENSION)
            {
                result.push(entry.path);
            }
        }
    }
    result.sort();
    result.dedup();
    result
}

fn is_nested_object_collection_dir(name: &str) -> bool {
    name.eq_ignore_ascii_case("Tables")
        || stdx::case::eq_ignore_case(name, "Таблицы")
        || name.eq_ignore_ascii_case("Cubes")
        || stdx::case::eq_ignore_case(name, "Кубы")
        || name.eq_ignore_ascii_case("DimensionTables")
        || stdx::case::eq_ignore_case(name, "ТаблицыИзмерений")
}

fn collect_object_dir(object_dir: &Path, tree: &dyn DirTree, result: &mut Vec<PathBuf>) {
    for child_os in tree.child_names(object_dir) {
        let Some(child_name) = child_os.to_str() else {
            continue;
        };
        let child_path = object_dir.join(&child_os);
        if is_forms_container_dir(child_name) {
            if tree.kind_of(&child_path) == Some(EntryKind::Dir) {
                collect_container_dir(&child_path, true, false, tree, result);
            }
        } else if is_templates_container_dir(child_name) {
            if tree.kind_of(&child_path) == Some(EntryKind::Dir) {
                collect_container_dir(&child_path, false, false, tree, result);
            }
        } else if is_nested_object_collection_dir(child_name)
            && tree.kind_of(&child_path) == Some(EntryKind::Dir)
        {
            for nested in tree.entries(&child_path).into_iter().filter(|e| e.kind == EntryKind::Dir)
            {
                collect_object_dir(&nested.path, tree, result);
            }
        }
    }
}

fn collect_container_dir(
    container: &Path,
    form: bool,
    is_common: bool,
    tree: &dyn DirTree,
    result: &mut Vec<PathBuf>,
) {
    for entry in tree.entries(container) {
        if entry.kind == EntryKind::File
            && bsl_conventions::has_extension(&entry.path, XML_EXTENSION)
        {
            result.push(entry.path);
        } else if entry.kind == EntryKind::Dir {
            let entry_names = tree.child_names(&entry.path);
            if is_common {
                if let Some(stem) = entry.path.file_name().and_then(|n| n.to_str()) {
                    let mdo = bsl_conventions::find_listed_child_stem_exact(
                        &entry.path,
                        entry_names.iter().map(std::ffi::OsString::as_os_str),
                        stem,
                        bsl_conventions::MDO_EXTENSION,
                    )
                    .or_else(|| {
                        let exact =
                            entry.path.join(format!("{stem}.{}", bsl_conventions::MDO_EXTENSION));
                        (tree.kind_of(&exact) == Some(EntryKind::File)).then_some(exact)
                    });
                    if let Some(mdo) = mdo {
                        if tree.kind_of(&mdo) == Some(EntryKind::File) {
                            result.push(mdo);
                        }
                    }
                }
            }
            let edt_files: &[ConventionalName] = if form {
                &[
                    ConventionalName::FormForm,
                    ConventionalName::FormOform,
                    ConventionalName::FormJson,
                ]
            } else {
                &[ConventionalName::TemplateDcs, ConventionalName::TemplateMxlx]
            };
            for file in edt_files {
                if let Some(path) = bsl_conventions::find_stored_child_ci_with_names(
                    tree,
                    &entry.path,
                    file.canonical(),
                    &entry_names,
                ) {
                    if tree.kind_of(&path) == Some(EntryKind::File) {
                        result.push(path);
                    }
                }
            }
            let Some(ext) = bsl_conventions::find_stored_child_ci_with_names(
                tree,
                &entry.path,
                ConventionalName::Ext.canonical(),
                &entry_names,
            ) else {
                continue;
            };
            let ext_names = tree.child_names(&ext);
            let files = if form {
                [ConventionalName::FormXml, ConventionalName::FormBin]
            } else {
                [ConventionalName::TemplateXml, ConventionalName::TemplateBin]
            };
            for file in files {
                if let Some(path) = bsl_conventions::find_stored_child_ci_with_names(
                    tree,
                    &ext,
                    file.canonical(),
                    &ext_names,
                ) {
                    if tree.kind_of(&path) == Some(EntryKind::File) {
                        result.push(path);
                    }
                }
            }
            if form {
                if let Some(form_directory) = bsl_conventions::find_stored_child_ci_with_names(
                    tree,
                    &ext,
                    ConventionalName::Form.canonical(),
                    &ext_names,
                ) {
                    if let Some(path) = bsl_conventions::find_stored_child_ci_in(
                        tree,
                        &form_directory,
                        ConventionalName::FormJson.canonical(),
                    ) {
                        if tree.kind_of(&path) == Some(EntryKind::File) {
                            result.push(path);
                        }
                    }
                }
            }
        }
    }
}

/// Does a changed path name one of the supported inputs, including a removed file?
pub fn is_input(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else { return false };
    let Some(parts) = relative.iter().map(|p| p.to_str()).collect::<Option<Vec<_>>>() else {
        return false;
    };
    let (is_common, is_forms, tail) = match parts.as_slice() {
        [collection, tail @ ..] if crate::source_layout::is_common_forms_container(collection) => {
            (true, true, tail)
        }
        [collection, tail @ ..]
            if crate::source_layout::is_common_templates_container(collection) =>
        {
            (true, false, tail)
        }
        [collection, _, rest @ ..] if is_owner_collection_dir(collection) => {
            let mut cur = rest;
            while let [nested_col, _, after @ ..] = cur {
                if is_nested_object_collection_dir(nested_col) {
                    cur = after;
                } else {
                    break;
                }
            }
            match cur {
                [container, tail @ ..] if is_forms_container_dir(container) => (false, true, tail),
                [container, tail @ ..] if is_templates_container_dir(container) => {
                    (false, false, tail)
                }
                _ => return false,
            }
        }
        _ => return false,
    };
    match tail {
        [descriptor] => Path::new(descriptor)
            .extension()
            .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case(XML_EXTENSION)),
        [name, file] => {
            if is_common
                && Path::new(file).file_stem().and_then(|s| s.to_str()) == Some(*name)
                && bsl_conventions::has_extension(Path::new(file), bsl_conventions::MDO_EXTENSION)
            {
                return true;
            }
            let edt_files: &[&str] = if is_forms {
                &[
                    ConventionalName::FormForm.canonical(),
                    ConventionalName::FormOform.canonical(),
                    ConventionalName::FormJson.canonical(),
                ]
            } else {
                &[
                    ConventionalName::TemplateDcs.canonical(),
                    ConventionalName::TemplateMxlx.canonical(),
                ]
            };
            edt_files.iter().any(|candidate| file.eq_ignore_ascii_case(candidate))
        }
        [_, ext, file] => {
            let ext_files: &[&str] = if is_forms {
                &[ConventionalName::FormXml.canonical(), ConventionalName::FormBin.canonical()]
            } else {
                &[
                    ConventionalName::TemplateXml.canonical(),
                    ConventionalName::TemplateBin.canonical(),
                ]
            };
            ext.eq_ignore_ascii_case(ConventionalName::Ext.canonical())
                && ext_files.iter().any(|candidate| file.eq_ignore_ascii_case(candidate))
        }
        [_, ext, form, file] => {
            is_forms
                && ext.eq_ignore_ascii_case(ConventionalName::Ext.canonical())
                && form.eq_ignore_ascii_case(ConventionalName::Form.canonical())
                && file.eq_ignore_ascii_case(ConventionalName::FormJson.canonical())
        }
        _ => false,
    }
}

/// Binary inputs are enrolled as immutable fingerprints, never decoded as source text.
pub fn is_binary_fingerprint(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        name.to_string_lossy().eq_ignore_ascii_case(ConventionalName::FormBin.canonical())
            || name.to_string_lossy().eq_ignore_ascii_case(ConventionalName::FormOform.canonical())
            || name
                .to_string_lossy()
                .eq_ignore_ascii_case(ConventionalName::TemplateBin.canonical())
    })
}

/// Capture content identity and legacy sidecar freshness once in the input owner.
pub fn binary_fingerprint(path: &Path) -> std::io::Result<BinaryFingerprint> {
    match stdx::read_gate::open(path) {
        Ok(file) => fingerprint(path, file, &bsl_conventions::RealFs, |sidecar| {
            std::fs::metadata(sidecar)?.modified()
        }),
        Err(err) => {
            // Even when opening the binary is denied (e.g. chmod 000), stat still provides
            // mtime so legacy sidecar freshness agrees with direct `parse_form_from_bsl_path`.
            let binary_modified = std::fs::metadata(path).and_then(|meta| meta.modified()).ok();
            let stale =
                legacy_sidecar_stale(path, binary_modified, &bsl_conventions::RealFs, |sidecar| {
                    std::fs::metadata(sidecar)?.modified()
                });
            if stale.is_some() {
                Ok(BinaryFingerprint { sha256: String::new(), legacy_sidecar_stale: stale })
            } else {
                Err(err)
            }
        }
    }
}

/// Fingerprint a form using the same directory view and file-opening authority
/// as its source inputs. Hashing streams the container without retaining it.
pub fn binary_fingerprint_with(
    path: &Path,
    tree: &dyn bsl_conventions::DirTree,
    mut open: impl FnMut(&Path) -> std::io::Result<std::fs::File>,
) -> std::io::Result<BinaryFingerprint> {
    match open(path) {
        Ok(file) => fingerprint(path, file, tree, |sidecar| open(sidecar)?.metadata()?.modified()),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            // Mode 000 blocks opening the binary for SHA-256, but stat still yields its
            // mtime so legacy sidecar freshness agrees with `binary_fingerprint` and `is_stale_in`.
            let binary_modified = std::fs::metadata(path).and_then(|meta| meta.modified()).ok();
            let stale = legacy_sidecar_stale(path, binary_modified, tree, |sidecar| {
                open(sidecar)?.metadata()?.modified()
            });
            if stale.is_some() {
                Ok(BinaryFingerprint { sha256: String::new(), legacy_sidecar_stale: stale })
            } else {
                Err(err)
            }
        }
        Err(err) => Err(err),
    }
}

fn legacy_sidecar_stale(
    path: &Path,
    binary_modified: Option<std::time::SystemTime>,
    tree: &dyn bsl_conventions::DirTree,
    mut modified: impl FnMut(&Path) -> std::io::Result<std::time::SystemTime>,
) -> Option<bool> {
    let file_name = path.file_name().and_then(|n| n.to_str())?;
    let parent = path.parent()?;
    let sidecar = match bsl_conventions::conventional_of(file_name) {
        Some(ConventionalName::FormBin) => bsl_conventions::resolve_stored_chain_ci_in(
            tree,
            parent,
            &[ConventionalName::Form.canonical(), ConventionalName::FormJson.canonical()],
        ),
        Some(ConventionalName::FormOform) => bsl_conventions::find_stored_child_ci_in(
            tree,
            parent,
            ConventionalName::FormJson.canonical(),
        ),
        _ => None,
    };
    sidecar.and_then(|path| Some(binary_modified? > modified(&path).ok()?))
}

fn fingerprint(
    path: &Path,
    mut source: std::fs::File,
    tree: &dyn bsl_conventions::DirTree,
    modified: impl FnMut(&Path) -> std::io::Result<std::time::SystemTime>,
) -> std::io::Result<BinaryFingerprint> {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    std::io::copy(&mut source, &mut digest)?;
    let sha256 = format!("{:x}", digest.finalize());
    let binary_modified = source.metadata().ok().and_then(|meta| meta.modified().ok());
    // Release the binary handle before probing or waiting on the sidecar so a pause
    // starting between the two opens never leaves Form.bin held open.
    drop(source);
    let stale = legacy_sidecar_stale(path, binary_modified, tree, modified);
    Ok(BinaryFingerprint { sha256, legacy_sidecar_stale: stale })
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BinaryFingerprint {
    pub sha256: String,
    pub legacy_sidecar_stale: Option<bool>,
}

impl BinaryFingerprint {
    pub fn estimated_heap_size(&self) -> usize {
        self.sha256.capacity()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn inspection_discovery_is_scoped_and_retains_stored_spelling() {
        let temporary = stdx::test_temp::tempdir().unwrap();
        let root = temporary.path();
        for file in [
            "documents/Order/forms/Dialog.xml",
            "documents/Order/forms/Dialog/EXT/FORM.XML",
            "documents/Order/forms/Legacy/Ext/Form.bin",
            "documents/Order/forms/Legacy/Ext/Form/Form.json",
            "documents/Order/templates/Print/Ext/Template.xml",
            "CommonForms/Shared.xml",
            "CommonForms/Shared/Ext/Form.xml",
            "Elsewhere/Forms/NotAForm/Ext/Form.xml",
        ] {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        let files = discover(root, &bsl_conventions::RealFs);
        assert_eq!(files.len(), 7);
        assert!(files.iter().all(|p| is_input(root, p)));
        assert!(is_input(root, &root.join("Documents/Removed/Forms/Gone/Ext/Form.xml")));
        assert!(!is_input(root, &root.join("Elsewhere/Forms/Gone/Ext/Form.xml")));
    }

    #[test]
    fn sibling_discovery_reads_each_parent_listing_once() {
        use std::{cell::RefCell, collections::HashMap};

        struct Observed {
            tree: bsl_conventions::PathSetTree,
            listings: RefCell<HashMap<PathBuf, usize>>,
        }
        impl DirTree for Observed {
            fn kind_of(&self, path: &Path) -> Option<EntryKind> {
                self.tree.kind_of(path)
            }
            fn entries(&self, dir: &Path) -> Vec<bsl_conventions::TreeEntry> {
                self.tree.entries(dir)
            }
            fn child_names(&self, dir: &Path) -> Vec<OsString> {
                *self.listings.borrow_mut().entry(dir.to_owned()).or_default() += 1;
                self.tree.child_names(dir)
            }
        }
        let root = Path::new("/workspace");
        let paths = [
            "Documents/Order/Forms/Card/Ext/Form.xml",
            "Documents/Order/Forms/Card/Ext/Form.bin",
            "Documents/Order/Forms/Card/Ext/Form/Form.json",
            "Documents/Order/Templates/Print/Ext/Template.xml",
            "Documents/Order/Templates/Print/Ext/Template.bin",
            "CommonForms/Shared/Ext/Form.xml",
        ];
        let mut expected = paths.map(|path| root.join(path)).to_vec();
        let tree = Observed {
            tree: bsl_conventions::PathSetTree::from_files(expected.clone()),
            listings: RefCell::new(HashMap::new()),
        };
        expected.sort();
        assert_eq!(discover(root, &tree), expected);
        let listings = tree.listings.borrow();
        for path in [
            root.to_owned(),
            root.join("Documents/Order"),
            root.join("Documents/Order/Forms/Card/Ext"),
            root.join("Documents/Order/Templates/Print/Ext"),
            root.join("CommonForms/Shared/Ext"),
        ] {
            assert_eq!(listings.get(&path), Some(&1), "{}", path.display());
        }
    }

    #[test]
    fn reused_listings_keep_source_exclusions_on_missing_names() {
        let temporary = stdx::test_temp::tempdir().unwrap();
        let root = temporary.path();
        for name in [
            "Documents/Order/Forms/Card/Ext/Form.xml",
            "Documents/Order/Forms/Card/Ext/Form.bin",
            "Documents/Order/Templates/Print/Ext/Template.xml",
        ] {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        let excluded = stdx::path_exclusion::ExcludedPaths::new([
            root.join("Documents/Order/Forms/Card/Ext/Form.bin"),
            root.join("Documents/Order/Templates"),
        ]);
        let tree = crate::ScopedFs::new(&excluded);
        assert_eq!(discover(root, &tree), [root.join("Documents/Order/Forms/Card/Ext/Form.xml")]);
    }

    #[test]
    fn binary_fingerprint_changes_even_when_no_readable_form_exists() {
        let temporary = stdx::test_temp::tempdir().unwrap();
        let path = temporary.path().join("Form.bin");
        std::fs::write(&path, b"first").unwrap();
        let first = binary_fingerprint(&path).unwrap();
        std::fs::write(&path, b"second").unwrap();
        assert_ne!(first, binary_fingerprint(&path).unwrap());
        assert_eq!(first.sha256.len(), 64);
    }

    #[test]
    fn nested_dimension_tables_and_exact_mdo_case_match_discover_and_is_input() {
        let root = Path::new("/p");
        let dim_form =
            root.join("ExternalDataSources/Db/Cubes/C1/DimensionTables/T1/Forms/F/Form.form");
        let tree = bsl_conventions::PathSetTree::from_files([
            dim_form.clone(),
            root.join("CommonForms/F/F.MDO"),
            root.join("CommonForms/F/F.mdo"),
            root.join("CommonForms/F/Form.form"),
        ]);
        let found = discover(root, &tree);
        assert!(found.contains(&dim_form));
        assert!(is_input(root, &dim_form));
        assert!(found.contains(&root.join("CommonForms/F/F.mdo")));
        assert!(!found.contains(&root.join("CommonForms/F/F.MDO")));
    }

    #[test]
    fn edt_templates_and_identities_match_discover_and_is_input() {
        let root = Path::new("/edt");
        let files = [
            root.join("CommonTemplates/Print/Print.mdo"),
            root.join("CommonTemplates/Print/Template.mxlx"),
            root.join("Reports/Sales/Templates/Main/Template.dcs"),
            root.join("Catalogs/Items/Templates/Label/Template.mxlx"),
        ];
        let tree = bsl_conventions::PathSetTree::from_files(files.clone());
        let found = discover(root, &tree);
        for file in &files {
            assert!(found.contains(file), "missing {}", file.display());
            assert!(is_input(root, file), "not input {}", file.display());
        }
        assert!(!is_input(root, &root.join("CommonTemplates/Print/Form.form")));
        assert!(!is_input(root, &root.join("CommonForms/Dialog/Template.dcs")));

        let common_form = InspectionIdentity::from_xml(
            r#"<mdclass:CommonForm xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000001"><name>Dialog</name></mdclass:CommonForm>"#,
            "CommonForm",
        )
        .unwrap();
        assert_eq!(common_form.form_type.as_deref(), Some("Managed"));

        let common_template = InspectionIdentity::from_xml(
            r#"<mdclass:CommonTemplate xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000002"><name>Print</name></mdclass:CommonTemplate>"#,
            "CommonTemplate",
        )
        .unwrap();
        assert_eq!(common_template.template_type.as_deref(), Some("SpreadsheetDocument"));

        let owner_xml = r#"<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000010">
            <name>Orders</name>
            <forms uuid="10000000-0000-0000-0000-000000000011"><name>Dialog</name></forms>
            <forms uuid="10000000-0000-0000-0000-000000000012"><name>OldDialog</name><formType>Ordinary</formType></forms>
            <templates uuid="10000000-0000-0000-0000-000000000013"><name>Main</name><templateType>DataCompositionSchema</templateType></templates>
        </mdclass:Catalog>"#;
        assert_eq!(
            edt_owner_inline_names_checked(owner_xml, "Form", Some(("Catalog", "Orders"))).unwrap(),
            ["Dialog", "OldDialog"]
        );
        assert_eq!(
            edt_owner_inline_names_checked(owner_xml, "Template", Some(("Catalog", "Orders")))
                .unwrap(),
            ["Main"]
        );
        let form = InspectionIdentity::from_edt_owner_xml(
            owner_xml,
            "Form",
            "Dialog",
            false,
            Some(("Catalog", "Orders")),
        )
        .unwrap()
        .unwrap();
        assert_eq!(form.form_type.as_deref(), Some("Managed"));
        let ord = InspectionIdentity::from_edt_owner_xml(
            owner_xml,
            "Form",
            "OldDialog",
            false,
            Some(("Catalog", "Orders")),
        )
        .unwrap()
        .unwrap();
        assert_eq!(ord.form_type.as_deref(), Some("Ordinary"));
        assert!(InspectionIdentity::from_edt_owner_xml(
            owner_xml,
            "Form",
            "Missing",
            false,
            Some(("Catalog", "Orders")),
        )
        .unwrap()
        .is_none());
        assert!(InspectionIdentity::from_edt_owner_xml(
            owner_xml,
            "Form",
            "Dialog",
            false,
            Some(("Document", "Other")),
        )
        .is_err());
        let tmpl = InspectionIdentity::from_edt_owner_xml(
            owner_xml,
            "Template",
            "Main",
            false,
            Some(("Catalog", "Orders")),
        )
        .unwrap()
        .unwrap();
        assert_eq!(tmpl.template_type.as_deref(), Some("DataCompositionSchema"));
    }
}
