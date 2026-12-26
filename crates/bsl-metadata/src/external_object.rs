//! External data processors and reports: the EPF/ERF designer exports.
//!
//! An export is the `DataProcessors/<Name>` (or `Reports/<Name>`) subtree of a
//! configuration dump with the collection directory cut off: `<Name>.xml` beside
//! `<Name>/`, and no `Configuration.xml` anywhere. Its object element is
//! `ExternalDataProcessor` or `ExternalReport`, and its object type — the one a
//! form's main attribute carries — is `ExternalDataProcessorObject.<Name>`.
//!
//! Which of the two an export is gets decided ONCE, when the project validates
//! the declared root, and travels with the root from then on: the structure
//! listing takes it from the workspace snapshot instead of reading the file, so
//! discovery keeps to the [`DirTree`] it is handed. The whole-config load reads
//! the file anyway and decides by the element it finds; the parser checks that
//! the element matches the kind it was asked for, so a root declared as one kind
//! whose export is the other yields an error, not an object of the wrong kind.

use std::path::{Path, PathBuf};

use bsl_conventions::{
    conventional_of, find_stored_child_ci_in, has_extension, ConventionalName, DirTree, EntryKind,
    SegmentMatch, MDO_EXTENSION, XML_EXTENSION,
};

use crate::loader::DiscoveredMdo;
use crate::metadata_object::{MdoType, MetadataObject};

/// Why a directory is not one external object export (Designer XML or EDT MDO).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalRootProblem {
    IsAConfiguration,
    NoObjectXml,
    AmbiguousObjectXml,
    ObjectElementMissing,
    NotAnExternalObject { tag: String },
    ObjectDirMissing { object: String },
}

/// What an external object export contains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ExternalObjectKind {
    /// `<ExternalDataProcessor>` — an EPF export.
    DataProcessor,
    /// `<ExternalReport>` — an ERF export.
    Report,
}

impl ExternalObjectKind {
    /// The element name under `MetaDataObject`, as the designer spells it.
    pub fn element_name(self) -> &'static str {
        match self {
            Self::DataProcessor => "ExternalDataProcessor",
            Self::Report => "ExternalReport",
        }
    }

    pub fn from_element(tag: &str) -> Option<Self> {
        match tag {
            "ExternalDataProcessor" => Some(Self::DataProcessor),
            "ExternalReport" => Some(Self::Report),
            _ => None,
        }
    }

    pub fn mdo_type(self) -> MdoType {
        match self {
            Self::DataProcessor => MdoType::ExternalDataProcessor,
            Self::Report => MdoType::ExternalReport,
        }
    }

    pub fn of_mdo_type(mdo_type: MdoType) -> Option<Self> {
        match mdo_type {
            MdoType::ExternalDataProcessor => Some(Self::DataProcessor),
            MdoType::ExternalReport => Some(Self::Report),
            _ => None,
        }
    }

    pub fn edt_collection_name(self) -> &'static str {
        match self {
            Self::DataProcessor => "ExternalDataProcessors",
            Self::Report => "ExternalReports",
        }
    }
}

/// Map an external collection directory spelling (`ExternalDataProcessors`,
/// `ВнешниеОбработки`, `ExternalReports`, `ВнешниеОтчеты`, …) to its kind.
pub fn external_collection_kind(collection: &str) -> Option<ExternalObjectKind> {
    match crate::source_layout::english_collection_for_alias(collection)? {
        "ExternalDataProcessors" => Some(ExternalObjectKind::DataProcessor),
        "ExternalReports" => Some(ExternalObjectKind::Report),
        _ => None,
    }
}

fn edt_external_mdos_in(root: &Path, tree: &dyn DirTree) -> Vec<PathBuf> {
    let mut mdos = Vec::new();
    for entry in tree.entries(root) {
        if !entry.is_dir() {
            continue;
        }
        let Some(col_name) = entry.path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if external_collection_kind(col_name).is_none() {
            continue;
        }
        for obj_entry in tree.entries(&entry.path) {
            if !obj_entry.is_dir() {
                continue;
            }
            let Some(obj_name) = obj_entry.path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let names = tree.child_names(&obj_entry.path);
            if let Some(mdo) = bsl_conventions::find_listed_child_stem_exact(
                &obj_entry.path,
                names.iter().map(std::ffi::OsString::as_os_str),
                obj_name,
                MDO_EXTENSION,
            )
            .filter(|p| tree.kind_of(p) == Some(EntryKind::File))
            {
                mdos.push(mdo);
            }
        }
    }
    mdos.sort();
    mdos
}

fn direct_designer_xmls_in(root: &Path, tree: &dyn DirTree) -> Vec<PathBuf> {
    let mut xmls: Vec<PathBuf> = tree
        .entries(root)
        .into_iter()
        .filter(|entry| entry.is_file())
        .map(|entry| entry.path)
        .filter(|path| has_extension(path, XML_EXTENSION))
        .collect();
    xmls.sort();
    xmls
}

fn contains_configuration_xml(xmls: &[PathBuf]) -> bool {
    xmls.iter().any(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| conventional_of(name) == Some(ConventionalName::ConfigurationXml))
    })
}

/// The one object descriptor directly under a resolved export root:
/// - Designer: the single `<Name>.xml` directly under `root` (takes precedence over EDT)
/// - EDT: the single `<ExternalCollection>/<Name>/<Name>.mdo` directly under `root`
///
/// Returns `None` for a configuration root (`Configuration.xml` or `Configuration/Configuration.mdo`),
/// an empty directory, or several exports in one directory.
pub fn external_object_xml(root: &Path, tree: &dyn DirTree) -> Option<PathBuf> {
    if crate::source_layout::configuration_descriptor_in(root, tree).is_some() {
        return None;
    }
    let xmls = direct_designer_xmls_in(root, tree);
    if contains_configuration_xml(&xmls) {
        return None;
    }
    if !xmls.is_empty() {
        return match xmls.as_slice() {
            [only] => Some(only.clone()),
            _ => None,
        };
    }
    let mdos = edt_external_mdos_in(root, tree);
    match mdos.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    }
}

/// Resolve an external object root (direct Designer/EDT export or 1-step EDT `<project>/src`)
/// without reading file contents. Returns `(resolved_root, descriptor_path)`.
pub fn resolve_external_object_descriptor_in(
    root: &Path,
    tree: &dyn DirTree,
) -> Option<(PathBuf, PathBuf)> {
    if crate::source_layout::configuration_descriptor_in(root, tree).is_some() {
        return None;
    }
    if let Some(main) = external_object_xml(root, tree) {
        return Some((root.to_path_buf(), main));
    }
    // Only descend 1 step into `src/` when `root` itself has neither direct Designer XMLs
    // nor direct EDT external MDOs (ambiguous direct MDOs must stay rejected, matching
    // `classify_external_root_in`).
    if !direct_designer_xmls_in(root, tree).is_empty()
        || !edt_external_mdos_in(root, tree).is_empty()
    {
        return None;
    }
    let src_dir = find_stored_child_ci_in(tree, root, "src")
        .filter(|p| tree.kind_of(p) == Some(EntryKind::Dir))?;
    if crate::source_layout::configuration_descriptor_in(&src_dir, tree).is_some() {
        return None;
    }
    // Never normalize `root` -> `root/src` when `src/` also carries direct Designer `.xml`
    // files: `external_object_xml(&src_dir)` gives direct `.xml` precedence over EDT `.mdo`,
    // which would flip object identity after normalization.
    if !direct_designer_xmls_in(&src_dir, tree).is_empty() {
        return None;
    }
    let mdos = edt_external_mdos_in(&src_dir, tree);
    match mdos.as_slice() {
        [only] => Some((src_dir, only.clone())),
        _ => None,
    }
}

/// Classify a directory as one external data processor or report export in either
/// Designer XML (`<Name>.xml` + `<Name>/`) or EDT (`[src/]<ExternalCollection>/<Name>/<Name>.mdo`).
///
/// Reads at most `cap` bytes from the descriptor file through [`stdx::read_gate::open`].
/// Returns `(resolved_root, kind, object_name)` on success.
pub fn classify_external_root_in(
    dir: &Path,
    tree: &dyn DirTree,
    cap: u64,
) -> Result<(PathBuf, ExternalObjectKind, String), ExternalRootProblem> {
    if crate::source_layout::configuration_descriptor_in(dir, tree).is_some() {
        return Err(ExternalRootProblem::IsAConfiguration);
    }
    let xmls = direct_designer_xmls_in(dir, tree);
    if contains_configuration_xml(&xmls) {
        return Err(ExternalRootProblem::IsAConfiguration);
    }
    if !xmls.is_empty() {
        let main = match xmls.as_slice() {
            [only] => only,
            _ => return Err(ExternalRootProblem::AmbiguousObjectXml),
        };
        let head = read_bounded_head(main, cap).ok_or(ExternalRootProblem::NoObjectXml)?;
        let tag = first_element_under_metadata_object(&head)
            .ok_or(ExternalRootProblem::ObjectElementMissing)?;
        let kind = ExternalObjectKind::from_element(&tag)
            .ok_or(ExternalRootProblem::NotAnExternalObject { tag })?;
        let object = main.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default();
        if bsl_conventions::find_stored_child_exact_in(tree, dir, object)
            .and_then(|p| tree.kind_of(&p))
            != Some(EntryKind::Dir)
        {
            return Err(ExternalRootProblem::ObjectDirMissing {
                object: stdx::unicode::normalize_nfc(object).into_owned(),
            });
        }
        return Ok((dir.to_path_buf(), kind, stdx::unicode::normalize_nfc(object).into_owned()));
    }

    let direct_mdos = edt_external_mdos_in(dir, tree);
    if !direct_mdos.is_empty() {
        return classify_edt_external_mdos(dir, &direct_mdos, cap);
    }

    if let Some(src_dir) = find_stored_child_ci_in(tree, dir, "src")
        .filter(|p| tree.kind_of(p) == Some(EntryKind::Dir))
    {
        if crate::source_layout::configuration_descriptor_in(&src_dir, tree).is_some() {
            return Err(ExternalRootProblem::IsAConfiguration);
        }
        let src_mdos = edt_external_mdos_in(&src_dir, tree);
        if !src_mdos.is_empty() {
            if !direct_designer_xmls_in(&src_dir, tree).is_empty() {
                return Err(ExternalRootProblem::AmbiguousObjectXml);
            }
            return classify_edt_external_mdos(&src_dir, &src_mdos, cap);
        }
    }

    Err(ExternalRootProblem::NoObjectXml)
}

fn classify_edt_external_mdos(
    resolved_root: &Path,
    mdos: &[PathBuf],
    cap: u64,
) -> Result<(PathBuf, ExternalObjectKind, String), ExternalRootProblem> {
    let main = match mdos {
        [only] => only,
        _ => return Err(ExternalRootProblem::AmbiguousObjectXml),
    };
    let head = read_bounded_head(main, cap).ok_or(ExternalRootProblem::NoObjectXml)?;
    let tag =
        first_edt_mdclass_root_element(&head).ok_or(ExternalRootProblem::ObjectElementMissing)?;
    let kind = ExternalObjectKind::from_element(&tag)
        .ok_or(ExternalRootProblem::NotAnExternalObject { tag: tag.clone() })?;
    let collection_kind = main
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .and_then(external_collection_kind);
    if collection_kind != Some(kind) {
        return Err(ExternalRootProblem::NotAnExternalObject { tag });
    }
    let object = main
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(|s| stdx::unicode::normalize_nfc(s).into_owned())
        .unwrap_or_default();
    Ok((resolved_root.to_path_buf(), kind, object))
}

fn read_bounded_head(path: &Path, cap: u64) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let file = stdx::read_gate::open(path).ok()?;
    let mut head = Vec::new();
    file.take(cap).read_to_end(&mut head).ok()?;
    Some(head)
}

/// The name of the first element inside `<MetaDataObject …>`, skipping comments
/// and processing instructions. `None` when there is no `MetaDataObject` at all.
fn first_element_under_metadata_object(head: &[u8]) -> Option<String> {
    use crate::source_layout::find_bytes;
    const OPEN: &[u8] = b"<MetaDataObject";
    let start = find_bytes(head, OPEN)? + OPEN.len();
    let mut i = start + find_bytes(&head[start..], b">")? + 1;
    while i < head.len() {
        let rest = &head[i..];
        if !rest.starts_with(b"<") {
            i += 1;
            continue;
        }
        if rest.starts_with(b"<!--") {
            i += 4 + find_bytes(&rest[4..], b"-->")? + 3;
            continue;
        }
        if rest.starts_with(b"<?") {
            i += 2 + find_bytes(&rest[2..], b"?>")? + 2;
            continue;
        }
        let name: Vec<u8> = rest[1..]
            .iter()
            .take_while(|b| !b.is_ascii_whitespace() && **b != b'>' && **b != b'/')
            .copied()
            .collect();
        return String::from_utf8(name).ok().filter(|name| !name.is_empty());
    }
    None
}

/// Local name of the root element if `head` opens an EDT `mdclass` document.
/// Parses only the root opening tag (self-closed), staying O(header) even on huge `.mdo` files.
fn first_edt_mdclass_root_element(head: &[u8]) -> Option<String> {
    use crate::source_layout::find_bytes;
    let mut i = if head.starts_with(&[0xEF, 0xBB, 0xBF]) { 3 } else { 0 };
    while i < head.len() {
        let rest = &head[i..];
        if rest[0].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if rest.starts_with(b"<!--") {
            i += 4 + find_bytes(&rest[4..], b"-->")? + 3;
            continue;
        }
        if rest.starts_with(b"<?") {
            i += 2 + find_bytes(&rest[2..], b"?>")? + 2;
            continue;
        }
        if !rest.starts_with(b"<") || rest.starts_with(b"</") || rest.starts_with(b"<!") {
            return None;
        }
        let mut quote: Option<u8> = None;
        let mut end = None;
        for (offset, &b) in rest.iter().enumerate().skip(1) {
            match quote {
                Some(q) if b == q => quote = None,
                Some(_) => {}
                None if b == b'"' || b == b'\'' => quote = Some(b),
                None if b == b'>' => {
                    end = Some(offset);
                    break;
                }
                None => {}
            }
        }
        let end = end?;
        let raw_tag = std::str::from_utf8(&rest[..=end]).ok()?;
        let self_closed = if raw_tag.ends_with("/>") {
            raw_tag.to_owned()
        } else {
            format!("{}/>", &raw_tag[..raw_tag.len() - 1])
        };
        let doc = roxmltree::Document::parse(&self_closed).ok()?;
        let root = doc.root_element();
        if crate::xml_parser::helpers::is_edt_mdclass_root(root) {
            return Some(root.tag_name().name().to_owned());
        }
        return None;
    }
    None
}

/// Whether `path` has the path shape of an EDT external object descriptor
/// (`.../<ExternalCollection>/<Name>/<Name>.mdo`, matching the exact object stem and
/// any English/Russian external collection spelling).
pub fn is_edt_external_descriptor_path(path: &Path) -> bool {
    if !has_extension(path, MDO_EXTENSION) {
        return false;
    }
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let Some(obj_dir) = path.parent() else {
        return false;
    };
    let Some(obj_name) = obj_dir.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if !stdx::unicode::eq_nfc(stem, obj_name) {
        return false;
    }
    obj_dir
        .parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .and_then(external_collection_kind)
        .is_some()
}

/// Candidate external object names for an `ObjectModule.bsl` path inside a resolved
/// external root, constrained to the root's `kind` and (when known) active layout
/// (`active_is_edt`):
/// - Designer: `<root>/<Name>/Ext/ObjectModule.bsl`
/// - EDT: `<root>/<ExternalCollection>/<Name>/ObjectModule.bsl` where
///   `external_collection_kind(<ExternalCollection>) == Some(kind)`
///
/// Paths in the inactive layout, wrong external collection, or nested subtrees return
/// an empty list so stray `ObjectModule.bsl` files are never bound to the active export.
pub fn external_object_owner_name_candidates<'a>(
    file_path: &'a Path,
    root: &Path,
    canonical_root: &Path,
    kind: ExternalObjectKind,
    active_is_edt: Option<bool>,
) -> Vec<&'a str> {
    let Ok(rel) = file_path.strip_prefix(root).or_else(|_| file_path.strip_prefix(canonical_root))
    else {
        return Vec::new();
    };
    let mut comps = rel.components();
    let (Some(c1), Some(c2), Some(c3), None) =
        (comps.next(), comps.next(), comps.next(), comps.next())
    else {
        return Vec::new();
    };
    let (Some(first), Some(second), Some(third)) =
        (c1.as_os_str().to_str(), c2.as_os_str().to_str(), c3.as_os_str().to_str())
    else {
        return Vec::new();
    };
    if conventional_of(third) != Some(ConventionalName::ObjectModule) {
        return Vec::new();
    }
    let is_edt_shape = external_collection_kind(first) == Some(kind);
    let is_designer_shape = conventional_of(second) == Some(ConventionalName::Ext);
    let mut out = Vec::new();
    if is_edt_shape && active_is_edt != Some(false) {
        out.push(second);
    }
    if is_designer_shape && active_is_edt != Some(true) && !out.contains(&first) {
        out.push(first);
    }
    out
}

/// Whether `file_path` is the `ObjectModule.bsl` belonging to the specific active
/// external object `descriptor`:
/// - EDT (`<Collection>/<Obj>/<Obj>.mdo`): `<Collection>/<Obj>/ObjectModule.bsl`
/// - Designer (`<Obj>.xml`): `<Obj>/Ext/ObjectModule.bsl`
///
/// Compares the owning directory against `descriptor` directly (falling back to
/// `canonicalize` for symlinked roots) so stray `ObjectModule.bsl` files in sibling
/// collections, different-cased directories, or the inactive layout never bind.
pub fn external_object_module_matches_descriptor(file_path: &Path, descriptor: &Path) -> bool {
    external_object_module_matches_descriptor_with(file_path, descriptor, |a, b| {
        a == b
            || std::fs::canonicalize(a)
                .ok()
                .zip(std::fs::canonicalize(b).ok())
                .is_some_and(|(ca, cb)| ca == cb)
    })
}

/// [`external_object_module_matches_descriptor`] with a custom directory equality predicate
/// (used by snapshot-only queries to compare via captured symlink aliases instead of probing
/// live disk symlinks).
pub fn external_object_module_matches_descriptor_with(
    file_path: &Path,
    descriptor: &Path,
    same_dir: impl Fn(&Path, &Path) -> bool,
) -> bool {
    let Some(file_name) = file_path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if conventional_of(file_name) != Some(ConventionalName::ObjectModule) {
        return false;
    }
    if has_extension(descriptor, MDO_EXTENSION) {
        let Some(expected_dir) = descriptor.parent() else {
            return false;
        };
        file_path.parent().is_some_and(|actual| same_dir(actual, expected_dir))
    } else {
        let Some(ext_dir) = file_path.parent() else {
            return false;
        };
        let is_ext = ext_dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| conventional_of(n) == Some(ConventionalName::Ext));
        if !is_ext {
            return false;
        }
        let expected_obj_dir = descriptor.with_extension("");
        ext_dir.parent().is_some_and(|actual| {
            same_dir(actual, &expected_obj_dir)
                || match (
                    actual.parent(),
                    expected_obj_dir.parent(),
                    actual.file_name().and_then(|n| n.to_str()),
                    expected_obj_dir.file_name().and_then(|n| n.to_str()),
                ) {
                    (Some(ap), Some(ep), Some(an), Some(en)) => {
                        same_dir(ap, ep) && stdx::unicode::eq_nfc(an, en)
                    }
                    _ => false,
                }
        })
    }
}

/// Format-consistent `ObjectModule.bsl` candidate derived directly from the enrolled
/// descriptor path (`<Name>.xml` -> `<Name>/Ext/ObjectModule.bsl`;
/// `<Collection>/<Name>/<Name>.mdo` -> `<Collection>/<Name>/ObjectModule.bsl`).
///
/// Preserves the exact on-disk collection casing (including non-ASCII Russian folders)
/// and guarantees a leftover Designer module cannot hijack an active EDT root.
pub fn external_object_module_path_from_descriptor(
    main: &Path,
) -> Option<(PathBuf, &'static [SegmentMatch])> {
    use SegmentMatch as M;
    if has_extension(main, MDO_EXTENSION) {
        let dir = main.parent()?;
        Some((dir.join(ConventionalName::ObjectModule.canonical()), &[M::Ci][..]))
    } else {
        Some((
            main.with_extension("")
                .join(ConventionalName::Ext.canonical())
                .join(ConventionalName::ObjectModule.canonical()),
            &[M::Exact, M::Ci, M::Ci][..],
        ))
    }
}

/// Candidate `ObjectModule.bsl` paths for an external object under `root`, covering both
/// Designer (`<Name>/Ext/ObjectModule.bsl`) and EDT (`<Collection>/<Name>/ObjectModule.bsl`).
pub fn external_object_module_candidates(
    root: &Path,
    kind: ExternalObjectKind,
    object_name: &str,
) -> Vec<(PathBuf, &'static [SegmentMatch])> {
    use SegmentMatch as M;
    let mut out = Vec::with_capacity(5);
    out.push((
        root.join(object_name)
            .join(ConventionalName::Ext.canonical())
            .join(ConventionalName::ObjectModule.canonical()),
        &[M::Exact, M::Ci, M::Ci][..],
    ));
    let en = kind.edt_collection_name();
    out.push((
        root.join(en).join(object_name).join(ConventionalName::ObjectModule.canonical()),
        &[M::Ci, M::Exact, M::Ci][..],
    ));
    for &ru in crate::source_layout::russian_collection_aliases(en) {
        out.push((
            root.join(ru).join(object_name).join(ConventionalName::ObjectModule.canonical()),
            &[M::Ci, M::Exact, M::Ci][..],
        ));
    }
    out
}

fn edt_mdo_collection_kind(main: &Path) -> Option<ExternalObjectKind> {
    main.parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .and_then(external_collection_kind)
}

/// The structure of an export root of a known kind: one metadata object whose
/// main file is the root's object XML. The external counterpart of
/// [`crate::discover_metadata_structure`], keyed on the kind the project
/// established rather than on the file's content.
pub fn discover_external_object_structure(
    root: &Path,
    tree: &dyn DirTree,
    kind: ExternalObjectKind,
) -> Option<DiscoveredMdo> {
    let main = external_object_xml(root, tree)?;
    if has_extension(&main, MDO_EXTENSION) && edt_mdo_collection_kind(&main) != Some(kind) {
        return None;
    }
    let name = stdx::unicode::normalize_nfc(main.file_stem()?.to_str()?).into_owned();
    Some(DiscoveredMdo { mdo_type: kind.mdo_type(), name, main, predefined: None })
}

/// Whole-config loading of an export root: the object XML read and parsed, its
/// kind decided by the element it carries. `None` when the root is not an
/// export or its element is neither external kind; a malformed export logs and
/// yields `None` too, the way a malformed object in a configuration dump does.
pub fn load_external_object(root: &Path) -> Option<MetadataObject> {
    load_external_object_in(root, &bsl_conventions::RealFs)
}

/// [`load_external_object`] reading through `tree`.
pub(crate) fn load_external_object_in(root: &Path, tree: &dyn DirTree) -> Option<MetadataObject> {
    let main = external_object_xml(root, tree)?;
    let text = match stdx::read_gate::read_to_string(&main) {
        Ok(text) => text,
        Err(error) => {
            tracing::warn!(path = %main.display(), %error, "cannot read external object");
            return None;
        }
    };
    let doc = match crate::xml_parser::helpers::parse_xml(&text) {
        Ok(doc) => doc,
        Err(error) => {
            tracing::warn!(path = %main.display(), %error, "cannot parse external object");
            return None;
        }
    };
    let element = if crate::xml_parser::helpers::is_edt_mdclass_root(doc.root_element()) {
        doc.root_element()
    } else if let Some(element) = crate::xml_parser::helpers::find_mdo_element(&doc) {
        element
    } else {
        tracing::warn!(path = %main.display(), "external object XML carries no object element");
        return None;
    };
    let kind = ExternalObjectKind::from_element(element.tag_name().name())?;
    if has_extension(&main, MDO_EXTENSION) && edt_mdo_collection_kind(&main) != Some(kind) {
        tracing::warn!(
            path = %main.display(),
            ?kind,
            "external object MDO kind does not match its collection directory"
        );
        return None;
    }
    let parsed = match kind {
        ExternalObjectKind::DataProcessor => {
            crate::xml_parser::parse_external_data_processor_xml(&text)
        }
        ExternalObjectKind::Report => crate::xml_parser::parse_external_report_xml(&text),
    };
    match parsed {
        Ok(object) => Some(object),
        Err(error) => {
            tracing::warn!(path = %main.display(), %error, "cannot parse external object");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata_object::AttributeType;
    use bsl_conventions::{PathSetTree, RealFs};

    /// The shape of `~/share/АРМПроизводство.7z`, trimmed to what the loader reads.
    const ARM_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" version="2.20">
	<ExternalDataProcessor uuid="3696c164-ad14-4a0d-b659-10e3bf6d6ad2">
		<Properties>
			<Name>АРМПроизводство</Name>
			<Synonym/>
			<DefaultForm>ExternalDataProcessor.АРМПроизводство.Form.Форма</DefaultForm>
		</Properties>
		<ChildObjects>
			<Attribute uuid="d010948a-27f1-4b21-80a2-361efec05def">
				<Properties>
					<Name>АвторизованныйПользователь</Name>
					<Type><v8:Type>cfg:CatalogRef.Пользователи</v8:Type></Type>
				</Properties>
			</Attribute>
			<TabularSection uuid="e3b4f1c2-0000-4000-8000-000000000001">
				<Properties><Name>Этапы</Name></Properties>
				<ChildObjects>
					<Attribute uuid="e3b4f1c2-0000-4000-8000-000000000002">
						<Properties><Name>Номер</Name><Type><v8:Type>xs:decimal</v8:Type></Type></Properties>
					</Attribute>
				</ChildObjects>
			</TabularSection>
			<Form>Форма</Form>
		</ChildObjects>
	</ExternalDataProcessor>
</MetaDataObject>"#;

    fn write_export(root: &Path, name: &str, xml: &str) {
        std::fs::create_dir_all(root.join(name).join("Forms")).unwrap();
        std::fs::write(root.join(format!("{name}.xml")), xml).unwrap();
    }

    #[test]
    fn an_export_parses_into_an_external_object_with_its_own_attributes() {
        let object = crate::xml_parser::parse_external_data_processor_xml(ARM_XML).unwrap();
        assert_eq!(object.mdo_type, MdoType::ExternalDataProcessor);
        assert_eq!(object.name, "АРМПроизводство");
        let attribute = object.find_attribute("АвторизованныйПользователь").expect("attribute");
        assert!(matches!(
            &attribute.attr_type,
            AttributeType::Ref { mdo_type: MdoType::Catalog, name } if name.as_str() == "Пользователи"
        ));
        assert!(object.find_tabular_section("Этапы").is_some());
    }

    #[test]
    fn the_parser_refuses_an_element_of_another_kind() {
        let as_report = crate::xml_parser::parse_external_report_xml(ARM_XML);
        assert!(as_report.is_err(), "an EPF read as an ERF must not yield a report");
        let internal = ARM_XML.replace("ExternalDataProcessor", "DataProcessor");
        assert!(
            crate::xml_parser::parse_external_data_processor_xml(&internal).is_err(),
            "an internal object's export is not an external one"
        );
        // The control: the same element read as its own kind still parses.
        assert!(crate::xml_parser::parse_data_processor_xml(&internal).is_ok());
    }

    #[test]
    fn a_form_main_attribute_types_the_external_object() {
        let form = |type_name: &str| {
            crate::xml_parser::parse_form_xml(&format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
	<Attributes>
		<Attribute name="Объект" id="1">
			<Type><v8:Type>{type_name}</v8:Type></Type>
			<MainAttribute>true</MainAttribute>
		</Attribute>
	</Attributes>
</Form>"#
            ))
            .unwrap()
        };
        let epf = form("cfg:ExternalDataProcessorObject.АРМПроизводство");
        let main = epf.main_attribute().expect("main attribute");
        assert!(
            matches!(
                &main.attr_type,
                AttributeType::Ref { mdo_type: MdoType::ExternalDataProcessor, name }
                    if name.as_str() == "АРМПроизводство"
            ),
            "got {:?}",
            main.attr_type
        );
        let erf = form("cfg:ExternalReportObject.Отчет");
        assert!(matches!(
            &erf.main_attribute().unwrap().attr_type,
            AttributeType::Ref { mdo_type: MdoType::ExternalReport, .. }
        ));
    }

    #[test]
    fn discovery_takes_the_kind_it_is_given_and_reads_no_content() {
        let tree = PathSetTree::from_files(
            [
                "/epf/АРМ.xml",
                "/epf/АРМ/Forms/Форма.xml",
                "/epf/АРМ/Forms/Форма/Ext/Form/Module.bsl",
            ]
            .map(PathBuf::from),
        );
        let found = discover_external_object_structure(
            Path::new("/epf"),
            &tree,
            ExternalObjectKind::Report,
        )
        .expect("one export");
        assert_eq!(found.mdo_type, MdoType::ExternalReport, "the kind is the caller's");
        assert_eq!(found.name, "АРМ");
        assert_eq!(found.main, PathBuf::from("/epf/АРМ.xml"));
        assert!(found.predefined.is_none());

        let configuration = PathSetTree::from_files(
            ["/cf/Configuration.xml", "/cf/Catalogs/Товары.xml"].map(PathBuf::from),
        );
        assert!(
            discover_external_object_structure(
                Path::new("/cf"),
                &configuration,
                ExternalObjectKind::DataProcessor
            )
            .is_none(),
            "a configuration root is never an export"
        );
        let two = PathSetTree::from_files(["/x/A.xml", "/x/B.xml"].map(PathBuf::from));
        assert!(external_object_xml(Path::new("/x"), &two).is_none(), "one export per root");
    }

    #[test]
    fn a_whole_config_load_of_an_export_root_holds_exactly_the_object() {
        let dir = stdx::test_temp::tempdir().unwrap();
        write_export(dir.path(), "АРМПроизводство", ARM_XML);

        let object = load_external_object(dir.path()).expect("the export loads");
        assert_eq!(object.mdo_type, MdoType::ExternalDataProcessor);

        let configuration = crate::load_from_directory(dir.path()).unwrap();
        assert_eq!(configuration.metadata_objects().len(), 1);
        assert!(configuration
            .find_metadata_object(MdoType::ExternalDataProcessor, "АРМПроизводство")
            .is_some());
        assert!(
            configuration.find_metadata_object(MdoType::DataProcessor, "АРМПроизводство").is_none(),
            "the export is not an internal data processor"
        );

        assert!(
            external_object_xml(dir.path(), &RealFs).is_some(),
            "the real tree agrees with the listed one"
        );
    }

    #[test]
    fn external_kinds_are_never_manager_collections() {
        for kind in [MdoType::ExternalDataProcessor, MdoType::ExternalReport] {
            assert!(kind.manager_type_prefix().is_none(), "{kind:?}: no manager");
            assert!(kind.russian_plural().is_none(), "{kind:?}: no collection");
            assert!(!MdoType::all().contains(&kind), "{kind:?}: not enumerated");
        }
        // `ВнешниеОбработки` is the platform's own manager (`Создать`, `Подключить`),
        // not a collection of named objects: the plural must stay unmapped.
        assert_eq!(MdoType::from_plural("ВнешниеОбработки"), None);
        assert_eq!(MdoType::from_plural("ExternalDataProcessors"), None);
        assert_eq!("ВнешняяОбработка".parse::<MdoType>(), Ok(MdoType::ExternalDataProcessor));
        assert_eq!("ExternalReport".parse::<MdoType>(), Ok(MdoType::ExternalReport));
    }

    const EDT_EPF_MDO: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:ExternalDataProcessor xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="3696c164-ad14-4a0d-b659-10e3bf6d6ad2">
  <name>АРМПроизводство</name>
  <defaultForm>ExternalDataProcessor.АРМПроизводство.Form.Форма</defaultForm>
  <attributes uuid="d010948a-27f1-4b21-80a2-361efec05def">
    <name>АвторизованныйПользователь</name>
    <type>
      <types>CatalogRef.Пользователи</types>
    </type>
  </attributes>
  <tabularSections uuid="e3b4f1c2-0000-4000-8000-000000000001">
    <name>Этапы</name>
    <attributes uuid="e3b4f1c2-0000-4000-8000-000000000002">
      <name>Номер</name>
      <type>
        <types>Number</types>
        <numberQualifiers>
          <precision>10</precision>
        </numberQualifiers>
      </type>
    </attributes>
  </tabularSections>
  <forms uuid="a1111111-1111-4111-8111-111111111111">
    <name>Форма</name>
  </forms>
</mdclass:ExternalDataProcessor>"#;

    const EDT_ERF_MDO: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:ExternalReport xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="4696c164-ad14-4a0d-b659-10e3bf6d6ad2">
  <name>ОтчетОстатков</name>
  <attributes uuid="d010948a-27f1-4b21-80a2-361efec05de0">
    <name>ПериодОтчета</name>
    <type>
      <types>Date</types>
    </type>
  </attributes>
</mdclass:ExternalReport>"#;

    #[test]
    fn edt_epf_and_erf_parse_discover_and_classify_with_parity() {
        let epf = crate::xml_parser::parse_external_data_processor_xml(EDT_EPF_MDO).unwrap();
        assert_eq!(epf.mdo_type, MdoType::ExternalDataProcessor);
        assert_eq!(epf.name, "АРМПроизводство");
        assert!(matches!(
            &epf.find_attribute("АвторизованныйПользователь").unwrap().attr_type,
            AttributeType::Ref { mdo_type: MdoType::Catalog, name } if name == "Пользователи"
        ));
        assert!(epf.find_tabular_section("Этапы").is_some());
        assert!(crate::xml_parser::parse_external_report_xml(EDT_EPF_MDO).is_err());

        let erf = crate::xml_parser::parse_external_report_xml(EDT_ERF_MDO).unwrap();
        assert_eq!(erf.mdo_type, MdoType::ExternalReport);
        assert_eq!(erf.name, "ОтчетОстатков");
        assert!(crate::xml_parser::parse_external_data_processor_xml(EDT_ERF_MDO).is_err());

        // EDT Form.form main attribute types ExternalDataProcessorObject / ExternalReportObject.
        let edt_form = |type_name: &str| {
            crate::xml_parser::parse_form_xml(&format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<form:Form xmlns:form="http://g5.1c.ru/v8/dt/form">
  <attributes>
    <name>Объект</name>
    <id>1</id>
    <valueType>
      <types>{type_name}</types>
    </valueType>
    <main>true</main>
  </attributes>
</form:Form>"#
            ))
            .unwrap()
        };
        assert!(matches!(
            &edt_form("ExternalDataProcessorObject.АРМПроизводство").main_attribute().unwrap().attr_type,
            AttributeType::Ref { mdo_type: MdoType::ExternalDataProcessor, name }
                if name == "АРМПроизводство"
        ));
        assert!(matches!(
            &edt_form("ExternalReportObject.ОтчетОстатков").main_attribute().unwrap().attr_type,
            AttributeType::Ref { mdo_type: MdoType::ExternalReport, name }
                if name == "ОтчетОстатков"
        ));

        // On-disk EDT project root (`<proj>/src/ExternalDataProcessors/<Name>/<Name>.mdo`)
        // resolves 1-step `src/`, classifies cleanly, and loads via `load_from_directory`.
        let dir = stdx::test_temp::tempdir().unwrap();
        let proj = dir.path().join("my_epf");
        let obj_dir = proj.join("src/ExternalDataProcessors/АРМПроизводство");
        std::fs::create_dir_all(obj_dir.join("Forms/Форма")).unwrap();
        std::fs::write(obj_dir.join("АРМПроизводство.mdo"), EDT_EPF_MDO).unwrap();

        let (resolved, kind, name) =
            classify_external_root_in(&proj, &RealFs, 1024 * 1024).unwrap();
        assert_eq!(resolved, proj.join("src"));
        assert_eq!(kind, ExternalObjectKind::DataProcessor);
        assert_eq!(name, "АРМПроизводство");

        let config = crate::load_from_directory(&resolved).unwrap();
        assert_eq!(config.metadata_objects().len(), 1);
        assert!(config
            .find_metadata_object(MdoType::ExternalDataProcessor, "АРМПроизводство")
            .is_some());

        // Huge `.mdo` body larger than `cap` still classifies via self-closed opening tag.
        let huge_dir = stdx::test_temp::tempdir().unwrap();
        let huge_obj = huge_dir.path().join("ВнешниеОтчеты/БольшойОтчет");
        std::fs::create_dir_all(&huge_obj).unwrap();
        let huge_mdo = format!(
            "{}{}</mdclass:ExternalReport>",
            r#"<?xml version="1.0" encoding="UTF-8"?><mdclass:ExternalReport xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="1"><name>БольшойОтчет</name>"#,
            "<comment>".to_owned() + &"x".repeat(2048) + "</comment>"
        );
        std::fs::write(huge_obj.join("БольшойОтчет.mdo"), huge_mdo).unwrap();
        let (r_root, r_kind, r_name) =
            classify_external_root_in(huge_dir.path(), &RealFs, 512).unwrap();
        assert_eq!(r_root, huge_dir.path());
        assert_eq!(r_kind, ExternalObjectKind::Report);
        assert_eq!(r_name, "БольшойОтчет");

        // Owner-name extraction handles both Designer and EDT layouts.
        assert_eq!(
            external_object_owner_name_candidates(
                &resolved.join("ExternalDataProcessors/АРМПроизводство/ObjectModule.bsl"),
                &resolved,
                &resolved,
                ExternalObjectKind::DataProcessor,
                Some(true),
            ),
            vec!["АРМПроизводство"]
        );
        assert_eq!(
            external_object_owner_name_candidates(
                &huge_dir.path().join("ВнешниеОтчеты/БольшойОтчет/ObjectModule.bsl"),
                huge_dir.path(),
                huge_dir.path(),
                ExternalObjectKind::Report,
                Some(true),
            ),
            vec!["БольшойОтчет"]
        );
        assert_eq!(
            external_object_owner_name_candidates(
                Path::new("/epf/АРМ/Ext/ObjectModule.bsl"),
                Path::new("/epf"),
                Path::new("/epf"),
                ExternalObjectKind::DataProcessor,
                Some(false),
            ),
            vec!["АРМ"]
        );
        assert!(is_edt_external_descriptor_path(Path::new(
            "/ws/my_epf/src/ExternalDataProcessors/Tool/Tool.mdo"
        )));
        assert!(is_edt_external_descriptor_path(Path::new(
            "/ws/my_epf/ВнешниеОтчеты/Отчет/Отчет.MDO"
        )));
        assert!(!is_edt_external_descriptor_path(Path::new(
            "/ws/my_epf/src/ExternalDataProcessors/Tool/Other.mdo"
        )));
        assert!(!is_edt_external_descriptor_path(Path::new(
            "/ws/my_cf/src/Configuration/Configuration.mdo"
        )));
    }

    #[test]
    fn edt_external_rejections_match_designer_contracts() {
        let dir = stdx::test_temp::tempdir().unwrap();

        // Configuration.mdo inside `src/` is rejected as IsAConfiguration.
        let cfg = dir.path().join("cfg_proj");
        std::fs::create_dir_all(cfg.join("src/Configuration")).unwrap();
        std::fs::write(
            cfg.join("src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"/>"#,
        )
        .unwrap();
        assert_eq!(
            classify_external_root_in(&cfg, &RealFs, 1024 * 1024),
            Err(ExternalRootProblem::IsAConfiguration)
        );

        // Internal DataProcessor inside ExternalDataProcessors is rejected as NotAnExternalObject.
        let internal = dir.path().join("internal");
        let int_dir = internal.join("ExternalDataProcessors/Foo");
        std::fs::create_dir_all(&int_dir).unwrap();
        std::fs::write(
            int_dir.join("Foo.mdo"),
            r#"<mdclass:DataProcessor xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"/>"#,
        )
        .unwrap();
        assert_eq!(
            classify_external_root_in(&internal, &RealFs, 1024 * 1024),
            Err(ExternalRootProblem::NotAnExternalObject { tag: "DataProcessor".into() })
        );

        // Two external objects under one root are rejected as AmbiguousObjectXml.
        let two = dir.path().join("two");
        for (col, name, mdo) in
            [("ExternalDataProcessors", "A", EDT_EPF_MDO), ("ExternalReports", "B", EDT_ERF_MDO)]
        {
            let d = two.join(col).join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(format!("{name}.mdo")), mdo).unwrap();
        }
        assert_eq!(
            classify_external_root_in(&two, &RealFs, 1024 * 1024),
            Err(ExternalRootProblem::AmbiguousObjectXml)
        );
        // Ambiguous direct EDT MDOs must NOT fall through to a third MDO inside `src/`.
        let third = two.join("src/ExternalReports/C");
        std::fs::create_dir_all(&third).unwrap();
        std::fs::write(third.join("C.mdo"), EDT_ERF_MDO).unwrap();
        assert!(
            resolve_external_object_descriptor_in(&two, &RealFs).is_none(),
            "ambiguous direct EDT MDOs must not descend into src/"
        );
        assert_eq!(
            classify_external_root_in(&two, &RealFs, 1024 * 1024),
            Err(ExternalRootProblem::AmbiguousObjectXml)
        );

        // Stray Designer XML inside `src/` beside EDT MDO must not flip object identity on normalization.
        let mixed = dir.path().join("mixed_src");
        let mixed_obj = mixed.join("src/ExternalDataProcessors/Tool");
        std::fs::create_dir_all(&mixed_obj).unwrap();
        std::fs::write(mixed_obj.join("Tool.mdo"), EDT_EPF_MDO).unwrap();
        std::fs::write(mixed.join("src/Old.xml"), ARM_XML.replace("АРМПроизводство", "Old"))
            .unwrap();
        assert_eq!(
            classify_external_root_in(&mixed, &RealFs, 1024 * 1024),
            Err(ExternalRootProblem::AmbiguousObjectXml)
        );
        assert!(resolve_external_object_descriptor_in(&mixed, &RealFs).is_none());

        // Colliding `<ExternalCollection>/Ext/ObjectModule.bsl` yields both EDT `Ext`
        // and Designer `<ExternalCollection>` candidates only when layout is unknown and
        // collection kind matches; mismatched collections, inactive layouts, and nested paths
        // are rejected.
        let r = Path::new("/epf");
        assert_eq!(
            external_object_owner_name_candidates(
                Path::new("/epf/ExternalReports/Ext/ObjectModule.bsl"),
                r,
                r,
                ExternalObjectKind::Report,
                None,
            ),
            vec!["Ext", "ExternalReports"]
        );
        assert_eq!(
            external_object_owner_name_candidates(
                Path::new("/epf/ExternalReports/Ext/ObjectModule.bsl"),
                r,
                r,
                ExternalObjectKind::Report,
                Some(true),
            ),
            vec!["Ext"]
        );
        assert_eq!(
            external_object_owner_name_candidates(
                Path::new("/epf/ExternalReports/Tool/ObjectModule.bsl"),
                r,
                r,
                ExternalObjectKind::DataProcessor,
                Some(false),
            ),
            Vec::<&str>::new()
        );
        assert_eq!(
            external_object_owner_name_candidates(
                Path::new("/epf/ВнешниеОтчеты/Ext/ObjectModule.bsl"),
                r,
                r,
                ExternalObjectKind::Report,
                None,
            ),
            vec!["Ext", "ВнешниеОтчеты"]
        );
        assert_eq!(
            external_object_owner_name_candidates(
                Path::new("/epf/ExternalReports/Ext/Forms/Форма/Module.bsl"),
                r,
                r,
                ExternalObjectKind::Report,
                Some(true),
            ),
            Vec::<&str>::new()
        );

        // Mismatched EDT collection vs root element tag is rejected by `classify_external_root_in`.
        let bad_col = stdx::test_temp::tempdir().unwrap();
        let bad_obj = bad_col.path().join("ExternalReports/АРМПроизводство");
        std::fs::create_dir_all(&bad_obj).unwrap();
        std::fs::write(bad_obj.join("АРМПроизводство.mdo"), EDT_EPF_MDO).unwrap();
        assert!(
            classify_external_root_in(bad_col.path(), &RealFs, 1024 * 1024).is_err(),
            "ExternalDataProcessor .mdo inside ExternalReports/ must be rejected"
        );
        assert!(
            load_external_object(bad_col.path()).is_none(),
            "whole-config load must also reject ExternalDataProcessor .mdo inside ExternalReports/"
        );

        // Non-UTF8 path segment must NOT be silently dropped and shift positions into a match.
        #[cfg(unix)]
        {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt;
            let dir = r.join(OsString::from_vec(vec![b'B', 0xff]));
            let file = dir.join("Name/Ext/ObjectModule.bsl");
            assert_eq!(
                external_object_owner_name_candidates(
                    &file,
                    r,
                    r,
                    ExternalObjectKind::DataProcessor,
                    Some(false),
                ),
                Vec::<&str>::new(),
                "non-UTF8 ancestor segment must not shift path components into a Designer match"
            );
        }

        // Case-folding tree preserves real on-disk `.MDO` spelling identically to `PathSetTree`.
        let cf_root = Path::new("/ws");
        let upper_mdo = cf_root.join("ExternalReports/T/T.MDO");
        let fs = bsl_conventions::test_support::CaseFoldingTree::from_files([upper_mdo.clone()]);
        let set = PathSetTree::from_files([upper_mdo.clone()]);
        assert_eq!(external_object_xml(cf_root, &fs), external_object_xml(cf_root, &set));

        // Exact object stem is matched BEFORE extension case variant even when a wrong-case
        // stem (`t.mdo`) is present alongside `T.MDO`.
        let wrong_stem = cf_root.join("ExternalReports/T/t.mdo");
        let exact_tree = PathSetTree::from_files([wrong_stem, upper_mdo.clone()]);
        assert_eq!(external_object_xml(cf_root, &exact_tree), Some(upper_mdo.clone()));
        assert!(
            discover_external_object_structure(
                cf_root,
                &exact_tree,
                ExternalObjectKind::DataProcessor
            )
            .is_none(),
            "ExternalReports/.mdo must not be surfaced as a DataProcessor structure"
        );
        assert_eq!(
            discover_external_object_structure(cf_root, &exact_tree, ExternalObjectKind::Report)
                .map(|d| d.main),
            Some(upper_mdo)
        );
    }
}
