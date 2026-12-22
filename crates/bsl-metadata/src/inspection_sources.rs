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

    fn read_xml(xml: &str, kind: &str, extension_form: bool) -> crate::Result<Self> {
        use crate::xml_parser::helpers::{child_text, find_child, parse_extension_ownership};
        let document = roxmltree::Document::parse(xml.trim_start_matches('\u{feff}'))
            .map_err(|e| crate::MetadataError::InvalidFormat(e.to_string()))?;
        let root = document.root_element();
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

fn is_common_forms_dir(name: &str) -> bool {
    name.eq_ignore_ascii_case("CommonForms") || stdx::case::eq_ignore_case(name, "ОбщиеФормы")
}

fn is_common_templates_dir(name: &str) -> bool {
    name.eq_ignore_ascii_case("CommonTemplates") || stdx::case::eq_ignore_case(name, "ОбщиеМакеты")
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
        if is_common_forms_dir(dir_name) {
            if tree.kind_of(&dir_path) == Some(EntryKind::Dir) {
                collect_container_dir(&dir_path, true, true, tree, &mut result);
            }
        } else if is_common_templates_dir(dir_name) {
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
            if form {
                let form_names = tree.child_names(&entry.path);
                if is_common {
                    if let Some(stem) = entry.path.file_name().and_then(|n| n.to_str()) {
                        if let Some(mdo) = bsl_conventions::find_child_stem_exact_in(
                            tree,
                            &entry.path,
                            stem,
                            bsl_conventions::MDO_EXTENSION,
                        ) {
                            if tree.kind_of(&mdo) == Some(EntryKind::File) {
                                result.push(mdo);
                            }
                        }
                    }
                }
                for file in [
                    ConventionalName::FormForm,
                    ConventionalName::FormOform,
                    ConventionalName::FormJson,
                ] {
                    if let Some(path) = bsl_conventions::find_stored_child_ci_with_names(
                        tree,
                        &entry.path,
                        file.canonical(),
                        &form_names,
                    ) {
                        if tree.kind_of(&path) == Some(EntryKind::File) {
                            result.push(path);
                        }
                    }
                }
            }
            let Some(ext) = bsl_conventions::find_stored_child_ci_in(
                tree,
                &entry.path,
                ConventionalName::Ext.canonical(),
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
    let parts: Vec<_> = relative.iter().filter_map(|p| p.to_str()).collect();
    let (is_common_forms, tail) = match parts.as_slice() {
        [collection, tail @ ..] if is_common_forms_dir(collection) => (true, tail),
        [collection, tail @ ..] if is_common_templates_dir(collection) => (false, tail),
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
                [container, tail @ ..]
                    if is_forms_container_dir(container)
                        || is_templates_container_dir(container) =>
                {
                    (false, tail)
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
            if is_common_forms
                && Path::new(file).file_stem().and_then(|s| s.to_str()) == Some(*name)
                && bsl_conventions::has_extension(Path::new(file), bsl_conventions::MDO_EXTENSION)
            {
                return true;
            }
            [
                ConventionalName::FormForm.canonical(),
                ConventionalName::FormOform.canonical(),
                ConventionalName::FormJson.canonical(),
            ]
            .iter()
            .any(|name| file.eq_ignore_ascii_case(name))
        }
        [_, ext, file] => {
            ext.eq_ignore_ascii_case(ConventionalName::Ext.canonical())
                && [
                    ConventionalName::FormXml.canonical(),
                    ConventionalName::FormBin.canonical(),
                    ConventionalName::TemplateXml.canonical(),
                    ConventionalName::TemplateBin.canonical(),
                ]
                .iter()
                .any(|name| file.eq_ignore_ascii_case(name))
        }
        [_, ext, form, file] => {
            ext.eq_ignore_ascii_case(ConventionalName::Ext.canonical())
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
}
