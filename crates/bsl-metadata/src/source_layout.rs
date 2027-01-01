//! Layout Gateway for 1C configuration trees (Designer XML vs 1C:EDT).
//!
//! All structural layout decisions — root descriptor probing, Designer-over-EDT
//! precedence, binary/text metadata classification, and header candidate paths —
//! live here once so outer crates stay format-agnostic.

use std::path::{Path, PathBuf};

use bsl_conventions::{
    conventional_of, find_stored_child_ci_in, find_stored_child_ci_with_names,
    resolve_stored_chain_ci_in, ConventionalName, DirTree, EntryKind, RealFs, SegmentMatch,
};

/// On-disk storage format of a single configuration root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceFormat {
    Designer,
    Edt,
}

/// Detected root descriptor file and its storage format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootDescriptor {
    pub format: SourceFormat,
    pub path: PathBuf,
}

fn designer_descriptor_in(root: &Path, tree: &dyn DirTree) -> Option<PathBuf> {
    find_stored_child_ci_in(tree, root, ConventionalName::ConfigurationXml.canonical())
        .filter(|path| tree.kind_of(path) == Some(EntryKind::File))
}

pub fn edt_descriptor_in(root: &Path, tree: &dyn DirTree) -> Option<PathBuf> {
    resolve_stored_chain_ci_in(
        tree,
        root,
        &[
            ConventionalName::Configuration.canonical(),
            ConventionalName::ConfigurationMdo.canonical(),
        ],
    )
    .filter(|path| tree.kind_of(path) == Some(EntryKind::File))
}

/// Probe a root for its configuration descriptor.
///
/// Designer (`Configuration.xml`) always takes precedence over EDT
/// (`Configuration/Configuration.mdo`) when both markers coexist in the same root.
pub fn configuration_descriptor_in(root: &Path, tree: &dyn DirTree) -> Option<RootDescriptor> {
    // List `root` once and probe both Designer and EDT markers against the shared names.
    let names = tree.child_names(root);
    if let Some(path) = find_stored_child_ci_with_names(
        tree,
        root,
        ConventionalName::ConfigurationXml.canonical(),
        &names,
    )
    .filter(|path| tree.kind_of(path) == Some(EntryKind::File))
    {
        return Some(RootDescriptor { format: SourceFormat::Designer, path });
    }
    if let Some(config_dir) = find_stored_child_ci_with_names(
        tree,
        root,
        ConventionalName::Configuration.canonical(),
        &names,
    ) {
        if let Some(path) = find_stored_child_ci_in(
            tree,
            &config_dir,
            ConventionalName::ConfigurationMdo.canonical(),
        )
        .filter(|path| tree.kind_of(path) == Some(EntryKind::File))
        {
            return Some(RootDescriptor { format: SourceFormat::Edt, path });
        }
    }
    None
}

/// Convenience wrapper around [`configuration_descriptor_in`] over [`RealFs`].
pub fn configuration_descriptor(root: &Path) -> Option<RootDescriptor> {
    configuration_descriptor_in(root, &RealFs)
}

/// Bounded header properties read from a configuration root's descriptor
/// (`Configuration.xml` or `Configuration/Configuration.mdo`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescriptorSettings {
    pub is_extension: bool,
    pub compatibility_mode: Option<String>,
    pub default_run_mode: Option<String>,
    pub ordinary_forms_in_managed_app: Option<bool>,
}

/// Resolve an explicitly specified configuration path (CLI `--configuration-root`,
/// TOML `configuration_root`, shared dependency).
///
/// Checks `path` directly first; if absent, checks exactly one EDT project
/// nesting step `path/src/Configuration/Configuration.mdo` and normalizes the
/// returned root to `path/src` (still letting Designer win if `path/src` also
/// carries `Configuration.xml`).
pub fn resolve_explicit_configuration_root(
    path: &Path,
    tree: &dyn DirTree,
) -> Option<(PathBuf, RootDescriptor)> {
    if let Some(desc) = configuration_descriptor_in(path, tree) {
        return Some((path.to_path_buf(), desc));
    }
    let src_dir = find_stored_child_ci_in(tree, path, "src")
        .filter(|p| tree.kind_of(p) == Some(EntryKind::Dir))?;
    edt_descriptor_in(&src_dir, tree)?;
    let desc = configuration_descriptor_in(&src_dir, tree)?;
    Some((src_dir, desc))
}

/// Read bounded header settings from a configuration root in either format
/// (`Configuration.xml` or `Configuration/Configuration.mdo`), respecting `tree`.
///
/// Returns `None` when no descriptor is visible in `tree`, the file cannot be
/// opened/read, or an EDT descriptor exceeds `cap` bytes or fails to parse.
pub fn read_descriptor_settings_in(
    root: &Path,
    tree: &dyn DirTree,
    cap: u64,
) -> Option<DescriptorSettings> {
    use std::io::Read as _;

    let desc = configuration_descriptor_in(root, tree)?;
    let file = stdx::read_gate::open(&desc.path).ok()?;
    match desc.format {
        SourceFormat::Edt => {
            let mut buf = Vec::new();
            file.take(cap.saturating_add(1)).read_to_end(&mut buf).ok()?;
            if buf.len() as u64 > cap {
                return None;
            }
            let text = std::str::from_utf8(&buf).ok()?;
            let header = crate::Configuration::from_xml_str(text).ok()?;
            let is_extension = header.is_extension();
            Some(DescriptorSettings {
                is_extension,
                compatibility_mode: (!is_extension)
                    .then(|| header.compatibility_mode().map(str::to_owned))
                    .flatten(),
                default_run_mode: (!is_extension)
                    .then(|| header.default_run_mode().map(str::to_owned))
                    .flatten(),
                ordinary_forms_in_managed_app: (!is_extension)
                    .then(|| header.ordinary_forms_in_managed_application_declared())
                    .flatten(),
            })
        }
        SourceFormat::Designer => {
            let mut reader = file.take(cap);
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8 * 1024];
            let mut scan = DesignerStreamScan::default();
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(_) => return None,
                }
                match scan.advance(&buf) {
                    DesignerHeadScan::Extension => {
                        return Some(DescriptorSettings {
                            is_extension: true,
                            compatibility_mode: None,
                            default_run_mode: None,
                            ordinary_forms_in_managed_app: None,
                        });
                    }
                    DesignerHeadScan::PropertiesClosed => break,
                    DesignerHeadScan::NeedMore => {}
                }
            }
            Some(parse_designer_head_settings(&buf))
        }
    }
}

/// Convenience wrapper around [`read_descriptor_settings_in`] over [`RealFs`].
pub fn read_descriptor_settings(root: &Path, cap: u64) -> Option<DescriptorSettings> {
    read_descriptor_settings_in(root, &RealFs, cap)
}

const DESIGNER_EXTENSION_MARKER: &[u8] = b"<ConfigurationExtensionPurpose";

enum DesignerHeadScan {
    Extension,
    PropertiesClosed,
    NeedMore,
}

pub(crate) fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[derive(Default)]
struct DesignerStreamScan {
    pos: usize,
    in_comment: bool,
}

impl DesignerStreamScan {
    fn advance(&mut self, buf: &[u8]) -> DesignerHeadScan {
        const COMMENT_OPEN: &[u8] = b"<!--";
        const COMMENT_CLOSE: &[u8] = b"-->";
        const PROPERTIES_CLOSE: &[u8] = b"</Properties>";
        let max_marker = DESIGNER_EXTENSION_MARKER.len().max(PROPERTIES_CLOSE.len());

        while self.pos < buf.len() {
            if self.in_comment {
                let rest = &buf[self.pos..];
                match find_bytes(rest, COMMENT_CLOSE) {
                    Some(end) => {
                        self.pos += end + COMMENT_CLOSE.len();
                        self.in_comment = false;
                    }
                    None => {
                        self.pos = buf.len().saturating_sub(COMMENT_CLOSE.len() - 1);
                        return DesignerHeadScan::NeedMore;
                    }
                }
                continue;
            }
            let rest = &buf[self.pos..];
            if rest.starts_with(COMMENT_OPEN) {
                self.pos += COMMENT_OPEN.len();
                self.in_comment = true;
                continue;
            }
            if rest.starts_with(DESIGNER_EXTENSION_MARKER) {
                return DesignerHeadScan::Extension;
            }
            if rest.starts_with(PROPERTIES_CLOSE) {
                return DesignerHeadScan::PropertiesClosed;
            }
            if rest.len() < max_marker {
                return DesignerHeadScan::NeedMore;
            }
            self.pos += 1;
        }
        DesignerHeadScan::NeedMore
    }
}

fn scan_designer_head_marker(head: &[u8]) -> DesignerHeadScan {
    const COMMENT_OPEN: &[u8] = b"<!--";
    const COMMENT_CLOSE: &[u8] = b"-->";
    const PROPERTIES_CLOSE: &[u8] = b"</Properties>";

    let mut i = 0;
    while i < head.len() {
        let rest = &head[i..];
        if rest.starts_with(COMMENT_OPEN) {
            match find_bytes(&rest[COMMENT_OPEN.len()..], COMMENT_CLOSE) {
                Some(end) => i += COMMENT_OPEN.len() + end + COMMENT_CLOSE.len(),
                None => return DesignerHeadScan::NeedMore,
            }
            continue;
        }
        if rest.starts_with(DESIGNER_EXTENSION_MARKER) {
            return DesignerHeadScan::Extension;
        }
        if rest.starts_with(PROPERTIES_CLOSE) {
            return DesignerHeadScan::PropertiesClosed;
        }
        i += 1;
    }
    DesignerHeadScan::NeedMore
}

pub fn parse_designer_head_settings(head: &[u8]) -> DescriptorSettings {
    if matches!(scan_designer_head_marker(head), DesignerHeadScan::Extension) {
        return DescriptorSettings {
            is_extension: true,
            compatibility_mode: None,
            default_run_mode: None,
            ordinary_forms_in_managed_app: None,
        };
    }
    let compatibility_mode = designer_head_property(head, b"<CompatibilityMode>");
    let default_run_mode = designer_head_property(head, b"<DefaultRunMode>");
    let ordinary_forms_in_managed_app =
        designer_head_property(head, b"<UseOrdinaryFormInManagedApplication>").and_then(|value| {
            match value.as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            }
        });
    DescriptorSettings {
        is_extension: false,
        compatibility_mode,
        default_run_mode,
        ordinary_forms_in_managed_app,
    }
}

fn designer_head_property(head: &[u8], open: &[u8]) -> Option<String> {
    const COMMENT_OPEN: &[u8] = b"<!--";
    const COMMENT_CLOSE: &[u8] = b"-->";
    const PROPERTIES_CLOSE: &[u8] = b"</Properties>";

    let mut i = 0;
    while i < head.len() {
        let rest = &head[i..];
        if rest.starts_with(COMMENT_OPEN) {
            i += COMMENT_OPEN.len() + find_bytes(&rest[COMMENT_OPEN.len()..], COMMENT_CLOSE)?;
            i += COMMENT_CLOSE.len();
            continue;
        }
        if rest.starts_with(DESIGNER_EXTENSION_MARKER) || rest.starts_with(PROPERTIES_CLOSE) {
            return None;
        }
        if rest.starts_with(open) {
            let value = &rest[open.len()..];
            let end = find_bytes(value, b"<")?;
            let value = std::str::from_utf8(&value[..end]).ok()?.trim();
            return (!value.is_empty()).then(|| value.to_owned());
        }
        i += 1;
    }
    None
}

/// Determine the storage format of `root`. Markerless directories stay
/// [`SourceFormat::Designer`] so legacy heuristics never trigger EDT discovery.
pub fn detect_root_format_in(root: &Path, tree: &dyn DirTree) -> SourceFormat {
    configuration_descriptor_in(root, tree).map_or(SourceFormat::Designer, |d| d.format)
}

/// Whether `dir` is a genuine configuration root directory within `tree`, rejecting
/// metadata collection directories (e.g. `Catalogs/`) that happen to contain an
/// object literally named `Configuration` (`Catalogs/Configuration/Configuration.mdo`
/// or `Catalogs/Configuration.xml`).
/// Validate that `dir` is a genuine configuration root (not a collection folder
/// containing an object named `Configuration`) and return its bounded header
/// settings in a single bounded read of at most `cap + 1` bytes.
///
/// Returns `None` if `dir` is not a configuration root; `Some(None)` if `dir` is
/// a configuration root whose descriptor is empty, unreadable, or exceeds `cap`;
/// `Some(Some(settings))` when header settings were parsed.
fn is_collection_dir_under_config_root(dir: &Path, tree: &dyn DirTree) -> bool {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let is_collection = crate::module_path::is_known_collection_dir(name)
        || crate::read_object::ReadObjectKind::parse(name).is_some()
        || matches!(
            stdx::case::fold_lower_per_char(name).as_str(),
            "commonforms"
                | "общиеформы"
                | "commontemplates"
                | "общиемакеты"
                | "commonmodules"
                | "общиемодули"
                | "commonattributes"
                | "общиереквизиты"
                | "definedtypes"
                | "определяемыетипы"
                | "eventsubscriptions"
                | "подпискинасобытия"
                | "scheduledjobs"
                | "регламентныезадания"
                | "roles"
                | "роли"
                | "subsystems"
                | "подсистемы"
                | "httpservices"
                | "httpсервисы"
                | "webservices"
                | "webсервисы"
                | "integrationservices"
                | "сервисыинтеграции"
                | "functionaloptionsparameters"
                | "параметрыфункциональныхопций"
                | "sessionparameters"
                | "параметрысеанса"
                | "styles"
                | "стили"
                | "styleitems"
                | "элементыстиля"
                | "xdtopackages"
                | "пакетыxdto"
                | "wsreferences"
                | "wsссылки"
                | "commandgroups"
                | "группыкоманд"
                | "interfaces"
                | "интерфейсы"
                | "languages"
                | "языки"
                | "bots"
                | "боты"
        );
    is_collection
        && dir.parent().is_some_and(|parent| configuration_descriptor_in(parent, tree).is_some())
}

pub fn inspect_configuration_root_in(
    dir: &Path,
    tree: &dyn DirTree,
    cap: u64,
) -> Option<Option<DescriptorSettings>> {
    use std::io::Read as _;

    // Reject collection directories before listing `dir`: collection folders can hold
    // thousands of objects whereas their parent root has only a few dozen entries.
    if is_collection_dir_under_config_root(dir, tree) {
        return None;
    }
    let desc = configuration_descriptor_in(dir, tree)?;
    if desc.format == SourceFormat::Edt {
        let Ok(file) = stdx::read_gate::open(&desc.path) else {
            return Some(None);
        };
        let mut buf = Vec::new();
        if file.take(cap.saturating_add(1)).read_to_end(&mut buf).is_err() {
            return Some(None);
        }
        if buf.len() as u64 > cap {
            return Some(None);
        }
        let Ok(text) = std::str::from_utf8(&buf) else {
            return Some(None);
        };
        if text.trim().is_empty() {
            return Some(None);
        }
        let header = match crate::Configuration::from_xml_str(text) {
            Ok(header) => header,
            Err(_) => {
                // Only reject as "not a configuration root" when the XML parses cleanly
                // and its root element is a different metadata kind (e.g. a Catalog named
                // `Configuration`). A damaged/truncated `Configuration.mdo` is still a root.
                if roxmltree::Document::parse(text.trim_start_matches('\u{feff}'))
                    .ok()
                    .is_some_and(|doc| doc.root_element().tag_name().name() != "Configuration")
                {
                    return None;
                }
                return Some(None);
            }
        };
        let is_extension = header.is_extension();
        return Some(Some(DescriptorSettings {
            is_extension,
            compatibility_mode: (!is_extension)
                .then(|| header.compatibility_mode().map(str::to_owned))
                .flatten(),
            default_run_mode: (!is_extension)
                .then(|| header.default_run_mode().map(str::to_owned))
                .flatten(),
            ordinary_forms_in_managed_app: (!is_extension)
                .then(|| header.ordinary_forms_in_managed_application_declared())
                .flatten(),
        }));
    }
    Some(read_descriptor_settings_in(dir, tree, cap))
}

pub fn is_configuration_root_dir_in(dir: &Path, tree: &dyn DirTree) -> bool {
    if is_collection_dir_under_config_root(dir, tree) {
        return false;
    }
    let Some(desc) = configuration_descriptor_in(dir, tree) else {
        return false;
    };
    if desc.format == SourceFormat::Designer {
        // Designer marker presence is sufficient without opening `Configuration.xml`
        // (avoids blocking on `read_gate::open` during source pauses).
        return true;
    }
    const ROOT_PROBE_CAP: u64 = 8 * 1024 * 1024;
    inspect_configuration_root_in(dir, tree, ROOT_PROBE_CAP).is_some()
}

/// Convenience wrapper around [`is_configuration_root_dir_in`] over [`RealFs`].
pub fn is_configuration_root_dir(dir: &Path) -> bool {
    is_configuration_root_dir_in(dir, &RealFs)
}

/// Whether the managed form dialog (`Ext/Form.xml` in Designer or `Form.form` in EDT)
/// exists and is visible in `tree` for a form module path.
pub fn managed_form_dialog_exists_in(module_path: &Path, tree: &dyn DirTree) -> bool {
    let normalized = module_path.to_string_lossy().replace('\\', "/");
    if matches!(
        crate::module_path::parse_form_module_path(&normalized),
        Some(
            crate::module_path::FormModulePath::Common { is_edt: true, .. }
                | crate::module_path::FormModulePath::Object { is_edt: true, .. }
        )
    ) {
        return module_path.parent().is_some_and(|form_dir| {
            bsl_conventions::find_child_ci_in(
                tree,
                form_dir,
                ConventionalName::FormForm.canonical(),
            )
            .is_some_and(|p| tree.kind_of(&p) == Some(EntryKind::File))
        });
    }
    module_path.parent().and_then(Path::parent).is_some_and(|ext| {
        bsl_conventions::find_child_ci_in(tree, ext, ConventionalName::FormXml.canonical())
            .is_some_and(|p| tree.kind_of(&p) == Some(EntryKind::File))
    })
}

/// Convenience wrapper around [`managed_form_dialog_exists_in`] over [`RealFs`].
pub fn managed_form_dialog_exists(module_path: &Path) -> bool {
    managed_form_dialog_exists_in(module_path, &RealFs)
}

/// Whether `root` carries both a Designer and an EDT root descriptor.
pub fn has_both_root_markers_in(root: &Path, tree: &dyn DirTree) -> bool {
    designer_descriptor_in(root, tree).is_some() && edt_descriptor_in(root, tree).is_some()
}

/// Whether `path` points to a configuration root descriptor in either format
/// (`Configuration.xml` or `Configuration/Configuration.mdo`).
pub fn is_configuration_descriptor_path(path: &Path) -> bool {
    descriptor_root_of(path).is_some()
}

/// Extract `(format, config_root)` from a root descriptor path without I/O.
pub fn descriptor_root_of(path: &Path) -> Option<(SourceFormat, PathBuf)> {
    let file = path.file_name()?.to_str()?;
    match conventional_of(file)? {
        ConventionalName::ConfigurationXml => {
            Some((SourceFormat::Designer, path.parent()?.to_path_buf()))
        }
        ConventionalName::ConfigurationMdo => {
            let parent = path.parent()?;
            let parent_name = parent.file_name()?.to_str()?;
            if conventional_of(parent_name) == Some(ConventionalName::Configuration) {
                Some((SourceFormat::Edt, parent.parent()?.to_path_buf()))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Whether `path` is the vendor support file of a configuration in either format
/// (`Ext/ParentConfigurations.bin` or `Configuration/Configuration.distr`).
pub fn is_vendor_support_path(path: &Path) -> bool {
    let Some(file) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some(parent) = path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(
        (conventional_of(parent), conventional_of(file)),
        (Some(ConventionalName::Ext), Some(ConventionalName::ParentConfigurationsBin))
            | (Some(ConventionalName::Configuration), Some(ConventionalName::ConfigurationDistr))
    )
}

/// Candidate relative descriptor paths (Designer first, then EDT) and per-segment match
/// modes for a top-level metadata object in `collection_dir`.
pub fn metadata_descriptor_relative_paths(
    collection_dir: &str,
    name: &str,
) -> Vec<(PathBuf, Vec<bsl_conventions::SegmentMatch>)> {
    use bsl_conventions::SegmentMatch as M;
    vec![
        (
            PathBuf::from(collection_dir)
                .join(format!("{name}.{}", bsl_conventions::XML_EXTENSION)),
            vec![M::Ci, M::StemExactExtCi],
        ),
        (
            PathBuf::from(collection_dir)
                .join(name)
                .join(format!("{name}.{}", bsl_conventions::MDO_EXTENSION)),
            vec![M::Ci, M::Exact, M::StemExactExtCi],
        ),
    ]
}

/// Candidate relative descriptor paths (Designer first, then EDT) for a (possibly nested)
/// subsystem chain `["Parent", ..., "Leaf"]`.
pub fn subsystem_descriptor_relative_paths(
    chain: &[&str],
) -> Vec<(PathBuf, Vec<bsl_conventions::SegmentMatch>)> {
    use bsl_conventions::SegmentMatch as M;
    let Some((&leaf, ancestors)) = chain.split_last() else {
        return Vec::new();
    };
    let mut designer_path = PathBuf::new();
    let mut designer_modes = Vec::with_capacity(chain.len() * 2);
    for ancestor in ancestors {
        designer_path.push("Subsystems");
        designer_path.push(ancestor);
        designer_modes.extend([M::Ci, M::Exact]);
    }
    designer_path.push("Subsystems");
    designer_path.push(format!("{leaf}.{}", bsl_conventions::XML_EXTENSION));
    designer_modes.extend([M::Ci, M::StemExactExtCi]);

    let mut edt_path = PathBuf::new();
    let mut edt_modes = Vec::with_capacity(chain.len() * 2 + 1);
    for ancestor in ancestors {
        edt_path.push("Subsystems");
        edt_path.push(ancestor);
        edt_modes.extend([M::Ci, M::Exact]);
    }
    edt_path.push("Subsystems");
    edt_path.push(leaf);
    edt_path.push(format!("{leaf}.{}", bsl_conventions::MDO_EXTENSION));
    edt_modes.extend([M::Ci, M::Exact, M::StemExactExtCi]);

    vec![(designer_path, designer_modes), (edt_path, edt_modes)]
}

/// Byte span of the declared object name inside a Designer `.xml` (`<Properties><Name>…</Name>`)
/// or EDT `.mdo` (direct child `<name>…</name>` of the root element) descriptor.
pub fn find_descriptor_name_byte_range(text: &str, name: &str) -> Option<(usize, usize)> {
    use crate::xml_parser::helpers::{
        find_child, find_mdo_element, is_edt_mdclass_root, parse_xml,
    };

    // `parse_xml` strips a leading UTF-8 BOM, so `roxmltree` byte ranges are relative to `xml`.
    let bom_len = if text.starts_with('\u{feff}') { '\u{feff}'.len_utf8() } else { 0 };
    let xml = &text[bom_len..];

    let span_from_element = |elem: roxmltree::Node<'_, '_>| -> Option<(usize, usize)> {
        let mut combined = String::new();
        for child in elem.children().filter(|c| c.is_text()) {
            combined.push_str(child.text()?);
        }
        if !stdx::case::eq_ignore_case(combined.trim(), name) {
            return None;
        }
        // Derive the inner raw slice from the element's own range rather than
        // `child.range()`, because `roxmltree` merges adjacent text/CDATA tokens
        // into one text node whose `range()` covers only the first token.
        let elem_range = elem.range();
        let elem_slice = xml.get(elem_range.clone())?;
        let open_end = elem_slice.find('>')? + 1;
        let close_start = elem_slice.rfind("</")?;
        if open_end >= close_start {
            return None;
        }
        let mut raw_start = elem_range.start + open_end;
        let mut raw_end = elem_range.start + close_start;
        let mut raw_slice = xml.get(raw_start..raw_end)?;
        let leading = raw_slice.len() - raw_slice.trim_start().len();
        let trailing = raw_slice.len() - raw_slice.trim_end().len();
        raw_start += leading;
        raw_end = raw_end.checked_sub(trailing)?;
        if raw_start >= raw_end {
            return None;
        }
        raw_slice = xml.get(raw_start..raw_end)?;
        // Unwrap a single whole-value CDATA section (`<![CDATA[...]]>`) without
        // disturbing mixed `text<![CDATA[...]]>` or multiple CDATA sections.
        if let Some(inner) = raw_slice.strip_prefix("<![CDATA[").and_then(|s| s.strip_suffix("]]>"))
        {
            if !inner.contains("]]>") {
                let inner_lead = inner.len() - inner.trim_start().len();
                let inner_trail = inner.len() - inner.trim_end().len();
                let s = raw_start + "<![CDATA[".len() + inner_lead;
                let e = raw_end - "]]>".len() - inner_trail;
                if s < e {
                    raw_start = s;
                    raw_end = e;
                }
            }
        }
        Some((bom_len + raw_start, bom_len + raw_end))
    };

    if let Ok(doc) = parse_xml(text) {
        let root = doc.root_element();
        if is_edt_mdclass_root(root) {
            return find_child(root, "name").and_then(span_from_element);
        }
        if let Some(mdo) = find_mdo_element(&doc) {
            if let Some(props) = find_child(mdo, "Properties") {
                return find_child(props, "Name").and_then(span_from_element);
            }
        }
    }

    // Fallback for bare Designer XML snippets without a full `<MetaDataObject>` wrapper.
    text.match_indices(name).find_map(|(idx, matched)| {
        let end = idx.checked_add(matched.len())?;
        let before = text.get(..idx)?.trim_end();
        let after = text.get(end..)?.trim_start();
        (before.ends_with("<Name>") && after.starts_with("</Name>")).then_some((idx, end))
    })
}

/// Whether `ext` is an EDT metadata file extension (excluding `.bsl`).
pub fn is_edt_metadata_extension(ext: &str) -> bool {
    [
        bsl_conventions::MDO_EXTENSION,
        bsl_conventions::FORM_EXTENSION,
        bsl_conventions::OFORM_EXTENSION,
        bsl_conventions::RIGHTS_EXTENSION,
        bsl_conventions::DISTR_EXTENSION,
        bsl_conventions::CMI_EXTENSION,
        bsl_conventions::DCS_EXTENSION,
        bsl_conventions::MXLX_EXTENSION,
        bsl_conventions::PMF_EXTENSION,
    ]
    .iter()
    .any(|known| ext.eq_ignore_ascii_case(known))
}

/// Whether `path` is a binary metadata file that must never be decoded as UTF-8.
pub fn is_binary_metadata_path(path: &Path) -> bool {
    let Some(file) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(
        conventional_of(file),
        Some(
            ConventionalName::FormOform
                | ConventionalName::FormBin
                | ConventionalName::TemplateBin
                | ConventionalName::ModuleBin
        )
    )
}

/// Ordered candidate header paths with their storage format and segment match modes
/// for VFS resolution (Designer first, then EDT).
pub fn header_candidates_with_format(
    root: &Path,
) -> [(SourceFormat, PathBuf, &'static [SegmentMatch]); 2] {
    const DESIGNER_MODES: &[SegmentMatch] = &[SegmentMatch::Ci];
    const EDT_MODES: &[SegmentMatch] = &[SegmentMatch::Ci, SegmentMatch::Ci];
    [
        (
            SourceFormat::Designer,
            root.join(ConventionalName::ConfigurationXml.canonical()),
            DESIGNER_MODES,
        ),
        (
            SourceFormat::Edt,
            root.join(ConventionalName::Configuration.canonical())
                .join(ConventionalName::ConfigurationMdo.canonical()),
            EDT_MODES,
        ),
    ]
}

/// Ordered candidate header paths and segment match modes for VFS resolution
/// (Designer first, then EDT).
pub fn header_candidates_for_root(root: &Path) -> [(PathBuf, &'static [SegmentMatch]); 2] {
    let [(_, d_path, d_modes), (_, e_path, e_modes)] = header_candidates_with_format(root);
    [(d_path, d_modes), (e_path, e_modes)]
}

/// Candidate path and segment match modes for a configuration application module
/// in a specific storage format (`Ext/<Module>.bsl` for Designer,
/// `Configuration/<Module>.bsl` for EDT).
pub fn application_module_candidate(
    root: &Path,
    format: SourceFormat,
    file_name: &str,
) -> (PathBuf, &'static [SegmentMatch]) {
    const MODES: &[SegmentMatch] = &[SegmentMatch::Ci, SegmentMatch::Ci];
    let dir = match format {
        SourceFormat::Designer => ConventionalName::Ext.canonical(),
        SourceFormat::Edt => ConventionalName::Configuration.canonical(),
    };
    (root.join(dir).join(file_name), MODES)
}

/// Canonical path of a [`crate::read_object::ReadObject`] under `root` in a
/// specific storage format (`<Collection>/<Name>.xml` for Designer,
/// `<Collection>/<Name>/<Name>.mdo` for EDT).
pub fn read_object_candidate(
    root: &Path,
    format: SourceFormat,
    collection: &str,
    name: &str,
) -> PathBuf {
    match format {
        SourceFormat::Designer => {
            root.join(collection).join(format!("{name}.{}", bsl_conventions::XML_EXTENSION))
        }
        SourceFormat::Edt => root
            .join(collection)
            .join(name)
            .join(format!("{name}.{}", bsl_conventions::MDO_EXTENSION)),
    }
}

/// Resolve a [`crate::read_object::ReadObject`] descriptor path under `root` in `tree`.
///
/// Prefers an exact object name (allowing ASCII case variation on the collection folder
/// and file extension) over Unicode case variants. In EDT, the `.mdo` stem must match its
/// parent directory name byte-exactly.
pub fn resolve_read_object_in(
    root: &Path,
    format: SourceFormat,
    collection: &str,
    name: &str,
    tree: &dyn DirTree,
) -> Option<PathBuf> {
    resolve_chain_pairs_in(root, format, &[(collection, name)], tree)
}

/// Whether `relative` (relative to a config root) has the valid file shape of a
/// [`crate::read_object::ReadObject`] for the given active `format`.
pub fn matches_read_object_rel_path(relative: &Path, format: SourceFormat) -> bool {
    let mut parts = relative.iter();
    let Some(_collection) = parts.next() else { return false };
    let Some(second) = parts.next() else { return false };
    match (format, parts.next(), parts.next()) {
        (SourceFormat::Designer, None, None) => {
            bsl_conventions::has_extension(second.as_ref(), bsl_conventions::XML_EXTENSION)
        }
        (SourceFormat::Edt, Some(third), None) => {
            bsl_conventions::has_extension(third.as_ref(), bsl_conventions::MDO_EXTENSION)
                && Path::new(third).file_stem().is_some_and(|stem| {
                    stem == second
                        || stem
                            .to_str()
                            .zip(second.to_str())
                            .is_some_and(|(a, b)| stdx::unicode::eq_nfc(a, b))
                })
        }
        _ => false,
    }
}

/// Canonical path of the subsystem chain `names` (e.g. `["Operations", "Rules"]`) under
/// `root` in a specific storage format.
pub fn subsystem_candidate(root: &Path, format: SourceFormat, names: &[&str]) -> Option<PathBuf> {
    let leaf = *names.last()?;
    let mut path = root.to_path_buf();
    for &seg in names {
        path.push("Subsystems");
        path.push(seg);
    }
    match format {
        SourceFormat::Designer => {
            path.set_file_name(format!("{leaf}.{}", bsl_conventions::XML_EXTENSION));
        }
        SourceFormat::Edt => {
            path.push(format!("{leaf}.{}", bsl_conventions::MDO_EXTENSION));
        }
    }
    Some(path)
}

/// Resolve a subsystem descriptor chain (e.g. `["Operations", "Rules"]`) under `root` in
/// `tree`, with the same exact-name precedence and EDT directory/stem consistency as
/// [`resolve_read_object_in`].
pub fn resolve_subsystem_in(
    root: &Path,
    format: SourceFormat,
    names: &[&str],
    tree: &dyn DirTree,
) -> Option<PathBuf> {
    if names.is_empty() {
        return None;
    }
    let pairs: Vec<(&str, &str)> = names.iter().map(|&name| ("Subsystems", name)).collect();
    resolve_chain_pairs_in(root, format, &pairs, tree)
}

fn resolve_chain_pairs_in(
    root: &Path,
    format: SourceFormat,
    pairs: &[(&str, &str)],
    tree: &dyn DirTree,
) -> Option<PathBuf> {
    let mut frontier: Vec<(PathBuf, Vec<bool>, Vec<bool>)> =
        vec![(root.to_path_buf(), Vec::new(), Vec::new())];
    let mut best: Option<(Vec<bool>, Vec<bool>, PathBuf)> = None;

    for (idx, &(collection, name)) in pairs.iter().enumerate() {
        let is_leaf = idx + 1 == pairs.len();
        let mut next_frontier = Vec::new();
        for (dir, name_miss, svc_miss) in frontier {
            for col_name in tree.child_names(&dir) {
                let Some(col_text) = col_name.to_str() else { continue };
                if !col_text.eq_ignore_ascii_case(collection) {
                    continue;
                }
                let col_dir = dir.join(&col_name);
                if tree.kind_of(&col_dir) != Some(EntryKind::Dir) {
                    continue;
                }
                let mut col_svc_miss = svc_miss.clone();
                col_svc_miss.push(col_text != collection);

                if is_leaf && format == SourceFormat::Designer {
                    for child in tree.child_names(&col_dir) {
                        let path = Path::new(&child);
                        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                            continue;
                        };
                        if !ext.eq_ignore_ascii_case(bsl_conventions::XML_EXTENSION) {
                            continue;
                        }
                        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                            continue;
                        };
                        if !stdx::unicode::eq_ignore_case_nfc(stem, name) {
                            continue;
                        }
                        let full = col_dir.join(&child);
                        if tree.kind_of(&full) != Some(EntryKind::File) {
                            continue;
                        }
                        let mut cand_name_miss = name_miss.clone();
                        cand_name_miss.push(stem != name);
                        let mut cand_svc_miss = col_svc_miss.clone();
                        cand_svc_miss.push(ext != bsl_conventions::XML_EXTENSION);
                        let candidate = (cand_name_miss, cand_svc_miss, full);
                        if best.as_ref().is_none_or(|cur| candidate < *cur) {
                            best = Some(candidate);
                        }
                    }
                    continue;
                }

                for obj_name in tree.child_names(&col_dir) {
                    let Some(obj_text) = obj_name.to_str() else { continue };
                    if !stdx::unicode::eq_ignore_case_nfc(obj_text, name) {
                        continue;
                    }
                    let obj_dir = col_dir.join(&obj_name);
                    if tree.kind_of(&obj_dir) != Some(EntryKind::Dir) {
                        continue;
                    }
                    let mut cand_name_miss = name_miss.clone();
                    cand_name_miss.push(obj_text != name);

                    if is_leaf {
                        for child in tree.child_names(&obj_dir) {
                            let path = Path::new(&child);
                            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                                continue;
                            };
                            if !ext.eq_ignore_ascii_case(bsl_conventions::MDO_EXTENSION) {
                                continue;
                            }
                            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                                continue;
                            };
                            if !stdx::unicode::eq_nfc(stem, obj_text) {
                                continue;
                            }
                            let full = obj_dir.join(&child);
                            if tree.kind_of(&full) != Some(EntryKind::File) {
                                continue;
                            }
                            let mut cand_svc_miss = col_svc_miss.clone();
                            cand_svc_miss.push(ext != bsl_conventions::MDO_EXTENSION);
                            let candidate = (cand_name_miss.clone(), cand_svc_miss, full);
                            if best.as_ref().is_none_or(|cur| candidate < *cur) {
                                best = Some(candidate);
                            }
                        }
                    } else {
                        next_frontier.push((obj_dir, cand_name_miss, col_svc_miss.clone()));
                    }
                }
            }
        }
        frontier = next_frontier;
    }
    best.map(|(_, _, path)| path)
}

/// Whether any root in `roots` is an EDT configuration root.
pub fn any_root_is_edt(roots: &[&Path], tree: &dyn DirTree) -> bool {
    roots.iter().any(|root| detect_root_format_in(root, tree) == SourceFormat::Edt)
}

/// Rebase a module path relative to one configuration root into the equivalent
/// relative path for `target_format` (Designer ↔ EDT).
///
/// Handles config modules (`Ext/*` ↔ `Configuration/*`), object/manager/recordset/
/// common-module bodies (`<Col>/<Obj>/Ext/<Mod>.bsl` ↔ `<Col>/<Obj>/<Mod>.bsl`),
/// common/object forms (`.../Ext/Form/Module.bsl` ↔ `.../Module.bsl`), and
/// common/object commands (`.../Ext/CommandModule.bsl` ↔ `.../CommandModule.bsl`).
/// Unrecognized paths pass through unchanged.
pub fn rebase_module_path_for_format(rel: &Path, target_format: SourceFormat) -> PathBuf {
    let normalized = rel.to_string_lossy().replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    let n = parts.len();
    if n < 2 {
        return rel.to_path_buf();
    }
    let last = parts[n - 1];
    let Some(last_conv) = conventional_of(last) else {
        return rel.to_path_buf();
    };

    // Configuration-level modules: Ext/<File> <-> Configuration/<File>
    if n == 2
        && matches!(
            conventional_of(parts[0]),
            Some(ConventionalName::Ext | ConventionalName::Configuration)
        )
        && matches!(
            last_conv,
            ConventionalName::ManagedApplicationModule
                | ConventionalName::OrdinaryApplicationModule
                | ConventionalName::ApplicationModule
                | ConventionalName::SessionModule
                | ConventionalName::ExternalConnectionModule
        )
    {
        let dir = match target_format {
            SourceFormat::Designer => ConventionalName::Ext.canonical(),
            SourceFormat::Edt => ConventionalName::Configuration.canonical(),
        };
        return PathBuf::from(dir).join(last);
    }

    // Form modules (common or object): .../Ext/Form/Module.bsl <-> .../Module.bsl
    if let Some(form) = crate::module_path::parse_form_module_path(&normalized) {
        let mut out = PathBuf::new();
        let tail_len = match form {
            crate::module_path::FormModulePath::Common { is_edt: false, .. } => 5,
            crate::module_path::FormModulePath::Common { is_edt: true, .. } => 3,
            crate::module_path::FormModulePath::Object { is_edt: false, .. } => 7,
            crate::module_path::FormModulePath::Object { is_edt: true, .. } => 5,
        };
        let prefix_len = n.saturating_sub(tail_len);
        for seg in &parts[..prefix_len] {
            out.push(seg);
        }
        match form {
            crate::module_path::FormModulePath::Common { form_name, .. } => {
                out.push(parts[prefix_len]);
                out.push(form_name);
            }
            crate::module_path::FormModulePath::Object {
                collection,
                object_name,
                form_name,
                ..
            } => {
                out.push(collection);
                out.push(object_name);
                out.push(parts[prefix_len + 2]);
                out.push(form_name);
            }
        }
        if target_format == SourceFormat::Designer {
            out.push(ConventionalName::Ext.canonical());
            out.push(ConventionalName::Form.canonical());
        }
        out.push(last);
        return out;
    }

    // Command modules: .../Ext/CommandModule.bsl <-> .../CommandModule.bsl
    if let Some(cmd) = crate::module_path::parse_command_module_path(&normalized) {
        let mut out = PathBuf::new();
        let tail_len = match cmd {
            crate::module_path::CommandModulePath::Common { is_edt: false, .. } => 4,
            crate::module_path::CommandModulePath::Common { is_edt: true, .. } => 3,
            crate::module_path::CommandModulePath::Object { is_edt: false, .. } => 6,
            crate::module_path::CommandModulePath::Object { is_edt: true, .. } => 5,
        };
        let prefix_len = n.saturating_sub(tail_len);
        for seg in &parts[..prefix_len] {
            out.push(seg);
        }
        match cmd {
            crate::module_path::CommandModulePath::Common { command_name, .. } => {
                out.push(parts[prefix_len]);
                out.push(command_name);
            }
            crate::module_path::CommandModulePath::Object {
                collection,
                object_name,
                command_name,
                ..
            } => {
                out.push(collection);
                out.push(object_name);
                out.push(parts[prefix_len + 2]);
                out.push(command_name);
            }
        }
        if target_format == SourceFormat::Designer {
            out.push(ConventionalName::Ext.canonical());
        }
        out.push(last);
        return out;
    }

    // Nested ExternalDataSources tables/cubes/dimension tables:
    // .../ExternalDataSources/<Src>/{Tables,Cubes}/<Name>(/DimensionTables/<Dim>)?/(Ext/)?<Module>.bsl
    if matches!(
        last_conv,
        ConventionalName::ObjectModule
            | ConventionalName::ManagerModule
            | ConventionalName::RecordSetModule
    ) {
        let is_eds = |seg: &str| {
            seg.eq_ignore_ascii_case("ExternalDataSources")
                || stdx::case::eq_ignore_case(seg, "ВнешниеИсточникиДанных")
        };
        let is_nested = |seg: &str| {
            seg.eq_ignore_ascii_case("Tables")
                || seg.eq_ignore_ascii_case("Cubes")
                || seg.eq_ignore_ascii_case("DimensionTables")
                || stdx::case::eq_ignore_case(seg, "Таблицы")
                || stdx::case::eq_ignore_case(seg, "Кубы")
                || stdx::case::eq_ignore_case(seg, "ТаблицыИзмерений")
        };
        let matches_eds_chain = |mut obj_idx: usize| -> bool {
            let mut depth = 0usize;
            while obj_idx >= 2 && is_nested(parts[obj_idx - 1]) {
                obj_idx -= 2;
                depth += 1;
            }
            depth > 0 && obj_idx >= 1 && is_eds(parts[obj_idx - 1])
        };
        let has_ext = n >= 6
            && conventional_of(parts[n - 2]) == Some(ConventionalName::Ext)
            && matches_eds_chain(n - 3);
        let is_edt_nested = !has_ext && n >= 5 && matches_eds_chain(n - 2);
        if has_ext || is_edt_nested {
            let stem_parts = if has_ext { &parts[..n - 2] } else { &parts[..n - 1] };
            let mut out = PathBuf::new();
            for seg in stem_parts {
                out.push(seg);
            }
            if target_format == SourceFormat::Designer {
                out.push(ConventionalName::Ext.canonical());
            }
            out.push(last);
            return out;
        }
    }

    // Standard object/manager/recordset/common/service modules:
    // ONLY rewrite when the path actually matches a known metadata collection
    // (leaving unrecognized paths like `tools/Module.bsl` untouched).
    if matches!(
        last_conv,
        ConventionalName::Module
            | ConventionalName::ObjectModule
            | ConventionalName::ManagerModule
            | ConventionalName::RecordSetModule
            | ConventionalName::ValueManagerModule
    ) {
        let is_valid_collection = |seg: &str| {
            crate::module_path::is_known_collection_dir(seg)
                || seg.eq_ignore_ascii_case("HTTPServices")
                || seg.eq_ignore_ascii_case("WebServices")
                || seg.eq_ignore_ascii_case("IntegrationServices")
                || stdx::case::eq_ignore_case(seg, "HTTPСервисы")
                || stdx::case::eq_ignore_case(seg, "WebСервисы")
                || stdx::case::eq_ignore_case(seg, "СервисыИнтеграции")
        };
        if let Some(split) =
            crate::module_path::split_module_path_with_edt_ext(&normalized, is_valid_collection)
        {
            let has_ext = n >= 4
                && conventional_of(parts[n - 2]) == Some(ConventionalName::Ext)
                && parts[n - 3] == split.object_name
                && parts[n - 4] == split.collection;
            let stem_parts = if has_ext { &parts[..n - 2] } else { &parts[..n - 1] };
            let mut out = PathBuf::new();
            for seg in stem_parts {
                out.push(seg);
            }
            if target_format == SourceFormat::Designer {
                out.push(ConventionalName::Ext.canonical());
            }
            out.push(last);
            return out;
        }
    }

    rel.to_path_buf()
}

/// A candidate descriptor file for form/template inspection.
/// When `inline_item` is `Some`, the descriptor lives inline inside an EDT owner `.mdo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectionDescriptorSource {
    pub relative: String,
    pub inline_item: Option<String>,
}

/// If `container` is an object's `Forms` or `Templates` container (e.g. `Catalogs/Orders/Forms`),
/// returns the EDT owner `.mdo` relative path and the inline item kind (`"Form"` or `"Template"`).
pub fn owner_mdo_relative_for_container(container: &str) -> Option<(String, &'static str)> {
    let (owner_dir, leaf) = container.rsplit_once('/')?;
    let kind = if leaf.eq_ignore_ascii_case(ConventionalName::Forms.canonical())
        || stdx::case::eq_ignore_case(leaf, "Формы")
    {
        "Form"
    } else if leaf.eq_ignore_ascii_case("Templates") || stdx::case::eq_ignore_case(leaf, "Макеты")
    {
        "Template"
    } else {
        return None;
    };
    let owner_name = owner_dir.rsplit('/').next().filter(|s| !s.is_empty())?;
    Some((format!("{owner_dir}/{owner_name}.{}", bsl_conventions::MDO_EXTENSION), kind))
}

/// If `container` is an object's `Forms` or `Templates` container (e.g. `Catalogs/Orders/Forms`
/// or `Справочники/Заказы/Формы`), returns the expected EDT owner `(kind_english, object_name)`.
pub fn owner_kind_and_name_for_container(container: &str) -> Option<(&'static str, &str)> {
    let (owner_dir, _) = container.rsplit_once('/')?;
    let (collection_path, owner_name) = owner_dir.rsplit_once('/')?;
    if owner_name.is_empty() {
        return None;
    }
    let collection = collection_path.rsplit('/').next()?;
    let kind = if let Some(mdo) = crate::module_path::collection_directory(collection) {
        mdo.english_name()
    } else if let Some(en) = english_collection_for_alias(collection) {
        match en {
            "DocumentJournals" => "DocumentJournal",
            "FilterCriteria" => "FilterCriterion",
            "SettingsStorages" => "SettingsStorage",
            "ExternalDataProcessors" => "ExternalDataProcessor",
            "ExternalReports" => "ExternalReport",
            _ => return None,
        }
    } else if collection.eq_ignore_ascii_case("Tables")
        || stdx::case::eq_ignore_case(collection, "Таблицы")
    {
        "Table"
    } else if collection.eq_ignore_ascii_case("Cubes")
        || stdx::case::eq_ignore_case(collection, "Кубы")
    {
        "Cube"
    } else if collection.eq_ignore_ascii_case("DimensionTables")
        || stdx::case::eq_ignore_case(collection, "ТаблицыИзмерений")
    {
        "DimensionTable"
    } else {
        return None;
    };
    Some((kind, owner_name))
}

/// Format-consistent paths for one form inspection layout (Designer or EDT).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormInspectionPaths {
    pub descriptor: InspectionDescriptorSource,
    pub managed: String,
    pub sidecar: String,
    pub binary: String,
    base_prefix: String,
    sidecar_is_nested_under_ext: bool,
}

impl FormInspectionPaths {
    /// Relative path beneath the descriptor's exact physical base directory
    /// (`<desc>.with_extension("")` for Designer `.xml`, `<desc>.parent()` for EDT `.mdo`).
    /// When `declared_name` is supplied for an inline EDT declaration, substitutes the
    /// declared case into the item directory segment so exact-case lookup prefers the
    /// declared directory over a case-variant leftover.
    pub fn relative_to_descriptor_dir_for(
        &self,
        path: &str,
        declared_name: Option<&str>,
    ) -> Option<String> {
        let tail = path.strip_prefix(&self.base_prefix)?;
        if self.descriptor.inline_item.is_some() {
            if let Some(declared) = declared_name.filter(|s| !s.is_empty()) {
                return Some(replace_inline_dir_segment(tail, declared));
            }
        }
        Some(tail.to_owned())
    }

    /// Exact physical directory and file name for the ordinary form binary paired with
    /// an already-resolved `sidecar_path` (`Ext/Form/Form.json` -> `Ext/Form.bin`,
    /// `Form.json` -> `Form.oform`).
    pub fn binary_dir_and_name_from_sidecar(
        &self,
        sidecar_path: &Path,
    ) -> Option<(PathBuf, &'static str)> {
        let parent = sidecar_path.parent()?;
        if self.sidecar_is_nested_under_ext {
            Some((parent.parent()?.to_path_buf(), ConventionalName::FormBin.canonical()))
        } else {
            Some((parent.to_path_buf(), ConventionalName::FormOform.canonical()))
        }
    }
}

/// Format-consistent paths for one template inspection layout (Designer or EDT).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateInspectionPaths {
    pub descriptor: InspectionDescriptorSource,
    dcs: String,
    mxlx: String,
    designer_content: Option<String>,
    base_prefix: String,
}

impl TemplateInspectionPaths {
    /// Return the content file path matching the declared `template_type`.
    /// Designer uses `Ext/Template.xml` for both DCS and SpreadsheetDocument;
    /// EDT strictly selects `Template.dcs` for DCS and `Template.mxlx` for SpreadsheetDocument.
    pub fn content_for_type(&self, template_type: Option<&str>) -> Option<&str> {
        if let Some(designer) = self.designer_content.as_deref() {
            return matches!(template_type, Some("DataCompositionSchema" | "SpreadsheetDocument"))
                .then_some(designer);
        }
        match template_type {
            Some("DataCompositionSchema") => Some(&self.dcs),
            Some("SpreadsheetDocument") => Some(&self.mxlx),
            _ => None,
        }
    }

    /// Relative path beneath the descriptor's exact physical base directory,
    /// substituting `declared_name` into the inline item directory segment when present.
    pub fn relative_to_descriptor_dir_for(
        &self,
        path: &str,
        declared_name: Option<&str>,
    ) -> Option<String> {
        let tail = path.strip_prefix(&self.base_prefix)?;
        if self.descriptor.inline_item.is_some() {
            if let Some(declared) = declared_name.filter(|s| !s.is_empty()) {
                return Some(replace_inline_dir_segment(tail, declared));
            }
        }
        Some(tail.to_owned())
    }
}

/// Format-consistent paths for one role inspection layout (Designer or EDT).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleInspectionPaths {
    pub descriptor: String,
    pub rights: String,
    base_prefix: String,
}

impl RoleInspectionPaths {
    /// Relative path beneath the descriptor's exact physical base directory.
    pub fn relative_to_descriptor_dir<'a>(&self, path: &'a str) -> Option<&'a str> {
        path.strip_prefix(&self.base_prefix)
    }
}

fn replace_inline_dir_segment(tail: &str, declared_name: &str) -> String {
    let mut parts = tail.splitn(3, '/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(leaf), Some(_), Some(rest)) => format!("{leaf}/{declared_name}/{rest}"),
        _ => tail.to_owned(),
    }
}

/// Whether `format` is EDT (keeps format enum matching inside `bsl-metadata`).
pub fn is_edt_format(format: SourceFormat) -> bool {
    format == SourceFormat::Edt
}

/// Exact physical base directory corresponding to a resolved descriptor file path:
/// `path.with_extension("")` for Designer `.xml`, `path.parent()` for EDT `.mdo`.
pub fn descriptor_base_dir(descriptor_path: &Path) -> Option<PathBuf> {
    if bsl_conventions::has_extension(descriptor_path, bsl_conventions::XML_EXTENSION) {
        Some(descriptor_path.with_extension(""))
    } else {
        descriptor_path.parent().map(Path::to_path_buf)
    }
}

pub fn is_common_forms_container(container: &str) -> bool {
    crate::module_path::is_common_forms_dir(container)
}

pub fn is_common_templates_container(container: &str) -> bool {
    container.eq_ignore_ascii_case("CommonTemplates")
        || stdx::case::eq_ignore_case(container, "ОбщиеМакеты")
}

/// Probe a root's active storage format using a caller-supplied existence check.
/// Returns `None` when neither `Configuration.xml` nor `Configuration/Configuration.mdo` is present.
pub fn active_root_format_with_probe(
    root: &Path,
    mut exists: impl FnMut(&Path, &[SegmentMatch]) -> bool,
) -> Option<SourceFormat> {
    header_candidates_with_format(root)
        .into_iter()
        .find_map(|(fmt, cand, modes)| exists(&cand, modes).then_some(fmt))
}

/// Whether a descriptor file extension (`.xml` vs `.mdo`) belongs to `active_format`.
/// Markerless roots (`None`) admit both formats.
pub fn inspection_accepts_descriptor(active_format: Option<SourceFormat>, is_xml: bool) -> bool {
    match active_format {
        Some(SourceFormat::Designer) => is_xml,
        Some(SourceFormat::Edt) => !is_xml,
        None => true,
    }
}

/// Whether `path` points to an EDT project manifest (`DT-INF/PROJECT.PMF`, case-insensitive).
pub fn is_edt_project_manifest_path(path: &Path) -> bool {
    let Some(file) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some(parent) = path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()) else {
        return false;
    };
    conventional_of(file) == Some(ConventionalName::ProjectPmf)
        && conventional_of(parent) == Some(ConventionalName::DtInf)
}

/// Read the `Base-Project` header from an EDT project's `DT-INF/PROJECT.PMF`,
/// respecting `tree` (e.g. `ScopedFs` exclusions) and rejecting path-traversal values.
pub fn read_edt_project_base_project_in(project_dir: &Path, tree: &dyn DirTree) -> Option<String> {
    use std::io::Read as _;
    const PMF_CAP: u64 = 64 * 1024;

    let dt_inf =
        bsl_conventions::find_child_ci_in(tree, project_dir, ConventionalName::DtInf.canonical())?;
    if tree.kind_of(&dt_inf) != Some(bsl_conventions::EntryKind::Dir) {
        return None;
    }
    let pmf_path =
        bsl_conventions::find_child_ci_in(tree, &dt_inf, ConventionalName::ProjectPmf.canonical())?;
    if tree.kind_of(&pmf_path) != Some(bsl_conventions::EntryKind::File) {
        return None;
    }
    let file = stdx::read_gate::open(&pmf_path).ok()?;
    let mut buf = Vec::new();
    file.take(PMF_CAP.saturating_add(1)).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > PMF_CAP {
        return None;
    }
    let text = std::str::from_utf8(&buf).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut found: Option<String> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix(' ') {
            if let Some(acc) = found.as_mut() {
                acc.push_str(rest);
            }
            continue;
        }
        if found.is_some() {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            if key.trim().eq_ignore_ascii_case("Base-Project") {
                found = Some(value.trim_start().to_owned());
            }
        }
    }
    let name = found?.trim().to_owned();
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
        return None;
    }
    Some(name)
}

/// Whether a metadata source file belongs to `active_format` for read-only XML reference scanning.
/// Prevents inactive leftover EDT files in a Designer root (or Designer `.xml` files in an EDT root)
/// and EDT historical `BaseForm/` snapshots from producing ghost reference hits. Markerless roots
/// (`None`) admit both formats.
pub fn is_active_metadata_xml_file(path: &Path, active_format: Option<SourceFormat>) -> bool {
    if crate::module_path::is_edt_base_form_path(path) {
        return false;
    }
    let Some(format) = active_format else {
        return true;
    };
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return true;
    };
    match format {
        SourceFormat::Designer => !is_edt_metadata_extension(ext),
        SourceFormat::Edt => !ext.eq_ignore_ascii_case(bsl_conventions::XML_EXTENSION),
    }
}

/// Candidate localized relative paths for an inspection container
/// (English canonical spelling first, then Russian equivalent when applicable).
pub fn inspection_container_aliases(container: &str) -> Vec<String> {
    if is_common_forms_container(container) {
        return vec!["CommonForms".into(), "ОбщиеФормы".into()];
    }
    if is_common_templates_container(container) {
        return vec!["CommonTemplates".into(), "ОбщиеМакеты".into()];
    }
    if container.eq_ignore_ascii_case("Roles") || stdx::case::eq_ignore_case(container, "Роли")
    {
        return vec!["Roles".into(), "Роли".into()];
    }
    let Some((owner_dir, leaf)) = container.rsplit_once('/') else {
        return vec![container.to_string()];
    };
    let leaves: &[&str] = if leaf.eq_ignore_ascii_case(ConventionalName::Forms.canonical())
        || stdx::case::eq_ignore_case(leaf, "Формы")
    {
        &[ConventionalName::Forms.canonical(), "Формы"]
    } else if leaf.eq_ignore_ascii_case("Templates") || stdx::case::eq_ignore_case(leaf, "Макеты")
    {
        &["Templates", "Макеты"]
    } else {
        return vec![container.to_string()];
    };
    let mut collections = Vec::new();
    let mut flat_owner: Option<&str> = None;
    let owner_parts = owner_dir.split_once('/');
    if let Some((col, rest)) = owner_parts {
        collections.push((col.to_string(), rest.to_string()));
        let canonical_en = english_collection_for_alias(col);
        if let Some(en) = canonical_en {
            if !en.eq_ignore_ascii_case(col) {
                collections.push((en.to_string(), rest.to_string()));
            }
            if matches!(en, "ExternalDataProcessors" | "ExternalReports") {
                flat_owner = Some(rest);
            }
        }
        for &ru in russian_collection_aliases(canonical_en.unwrap_or(col)) {
            if !stdx::case::eq_ignore_case(ru, col) {
                collections.push((ru.to_string(), rest.to_string()));
            }
        }
    } else {
        return vec![container.to_string()];
    }
    let mut out = Vec::new();
    for (col, rest) in collections {
        for &l in leaves {
            let candidate = format!("{col}/{rest}/{l}");
            if !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }
    if let Some(rest) = flat_owner {
        for &l in leaves {
            let candidate = format!("{rest}/{l}");
            if !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }
    out
}

const COLLECTION_ALIASES: &[(&str, &[&str])] = &[
    ("Catalogs", &["Справочники"]),
    ("Documents", &["Документы"]),
    ("DocumentJournals", &["ЖурналыДокументов"]),
    ("EventSubscriptions", &["ПодпискиНаСобытия"]),
    ("Constants", &["Константы"]),
    ("Enums", &["Перечисления"]),
    ("BusinessProcesses", &["БизнесПроцессы"]),
    ("Tasks", &["Задачи"]),
    ("ExchangePlans", &["ПланыОбмена"]),
    ("ChartsOfAccounts", &["ПланыСчетов"]),
    ("ChartsOfCharacteristicTypes", &["ПланыВидовХарактеристик"]),
    (
        "ChartsOfCalculationTypes",
        &["ПланыВидовРасчета", "ПланыВидовРасчёта", "ПланыВидовРасче\u{0308}та"],
    ),
    ("DataProcessors", &["Обработки"]),
    ("Reports", &["Отчеты", "Отчёты", "Отче\u{0308}ты"]),
    ("ExternalDataProcessors", &["ВнешниеОбработки"]),
    ("ExternalReports", &["ВнешниеОтчеты", "ВнешниеОтчёты", "ВнешниеОтче\u{0308}ты"]),
    ("InformationRegisters", &["РегистрыСведений", "РегистрыСведении\u{0306}"]),
    ("AccumulationRegisters", &["РегистрыНакопления"]),
    ("CalculationRegisters", &["РегистрыРасчета", "РегистрыРасчёта", "РегистрыРасче\u{0308}та"]),
    ("AccountingRegisters", &["РегистрыБухгалтерии"]),
    ("ExternalDataSources", &["ВнешниеИсточникиДанных"]),
    ("FilterCriteria", &["КритерииОтбора"]),
    ("SettingsStorages", &["ХранилищаНастроек"]),
];

/// Whether `root` is an EDT configuration root that may have sibling EDT projects
/// linked via `DT-INF/PROJECT.PMF` (`Base-Project`).
pub fn supports_edt_sibling_projects_in(root: &Path, tree: &dyn DirTree) -> bool {
    configuration_descriptor_in(root, tree).is_some_and(|desc| desc.format == SourceFormat::Edt)
}

/// 1C V8 compound container magic (`0x7FFFFFFF` LE + block size `0x00000200` LE).
/// EDT exports password-protected modules under `.bsl` filenames with this binary header
/// (the same payload Designer stores in `Module.bin`).
pub const V8_CONTAINER_MAGIC: [u8; 8] = [0xFF, 0xFF, 0xFF, 0x7F, 0x00, 0x02, 0x00, 0x00];

/// Whether `bytes` begins with the 1C V8 protected-module binary container magic.
pub fn is_protected_module_bytes(bytes: &[u8]) -> bool {
    bytes.starts_with(&V8_CONTAINER_MAGIC)
}

/// Whether `path` on disk is a password-protected binary module (V8 container header).
pub fn is_protected_module_file(path: &Path) -> bool {
    use std::io::Read as _;
    let Ok(mut file) = stdx::read_gate::open(path) else {
        return false;
    };
    let mut header = [0u8; 8];
    file.read_exact(&mut header).is_ok() && is_protected_module_bytes(&header)
}

/// Candidate `ManagerModule.bsl` paths for `mdo_type` / `mdo_name` under `root`.
///
/// When `root` carries an active configuration descriptor (`Configuration.xml` or
/// `Configuration/Configuration.mdo`), emits only that active format's layout so a
/// leftover file from the inactive format can never be picked or preferred. Falls back
/// to both layouts only when `root` has no descriptor on disk.
pub fn manager_module_candidates(
    root: &Path,
    mdo_type: crate::MdoType,
    mdo_name: &str,
) -> Vec<(PathBuf, &'static [SegmentMatch])> {
    manager_module_candidates_in(root, mdo_type, mdo_name, &bsl_conventions::RealFs)
}

/// One collection-bound candidate for an object's ManagerModule alongside the
/// exact descriptor path that must own it in that same collection directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagerModuleCandidate {
    pub module_path: PathBuf,
    pub module_modes: &'static [SegmentMatch],
    pub descriptor_path: PathBuf,
    pub descriptor_modes: &'static [SegmentMatch],
}

/// [`manager_module_candidates_for_header`] with each candidate paired to the
/// descriptor path in the same collection directory, so a stray manager body in
/// an alias collection without a descriptor cannot shadow an object declared elsewhere.
pub fn manager_module_candidates_with_descriptors_for_header(
    root: &Path,
    mdo_type: crate::MdoType,
    mdo_name: &str,
    snapshot_header: Option<&Path>,
    snapshot_is_authoritative: bool,
) -> Vec<ManagerModuleCandidate> {
    let active_format = match snapshot_header {
        Some(header) => {
            if bsl_conventions::has_extension(header, bsl_conventions::MDO_EXTENSION) {
                Some(SourceFormat::Edt)
            } else {
                Some(SourceFormat::Designer)
            }
        }
        None if snapshot_is_authoritative => None,
        None => configuration_descriptor_in(root, &bsl_conventions::RealFs).map(|d| d.format),
    };
    manager_module_candidates_with_descriptors_for_format(root, mdo_type, mdo_name, active_format)
}

/// [`manager_module_candidates`] constrained to the format of an already-resolved
/// snapshot header path (e.g. from `METADATA_SOURCE_ROOT`), avoiding live disk probes
/// when an analyzed snapshot is active. When `snapshot_header` is `None`:
/// - if `snapshot_is_authoritative` is `true` (an analyzed metadata snapshot is populated
///   without a configuration header), returns both layout candidates without touching live
///   disk so unpublished on-disk headers cannot leak into the snapshot;
/// - otherwise falls back to [`manager_module_candidates`].
pub fn manager_module_candidates_for_header(
    root: &Path,
    mdo_type: crate::MdoType,
    mdo_name: &str,
    snapshot_header: Option<&Path>,
    snapshot_is_authoritative: bool,
) -> Vec<(PathBuf, &'static [SegmentMatch])> {
    manager_module_candidates_with_descriptors_for_header(
        root,
        mdo_type,
        mdo_name,
        snapshot_header,
        snapshot_is_authoritative,
    )
    .into_iter()
    .map(|cand| (cand.module_path, cand.module_modes))
    .collect()
}

/// [`manager_module_candidates`] over an arbitrary [`DirTree`].
pub fn manager_module_candidates_in(
    root: &Path,
    mdo_type: crate::MdoType,
    mdo_name: &str,
    tree: &dyn DirTree,
) -> Vec<(PathBuf, &'static [SegmentMatch])> {
    let active_format = configuration_descriptor_in(root, tree).map(|d| d.format);
    manager_module_candidates_with_descriptors_for_format(root, mdo_type, mdo_name, active_format)
        .into_iter()
        .map(|cand| (cand.module_path, cand.module_modes))
        .collect()
}

fn manager_module_candidates_with_descriptors_for_format(
    root: &Path,
    mdo_type: crate::MdoType,
    mdo_name: &str,
    active_format: Option<SourceFormat>,
) -> Vec<ManagerModuleCandidate> {
    use SegmentMatch as M;
    let en = match mdo_type {
        crate::MdoType::Document => "Documents",
        crate::MdoType::Catalog => "Catalogs",
        crate::MdoType::InformationRegister => "InformationRegisters",
        crate::MdoType::AccumulationRegister => "AccumulationRegisters",
        crate::MdoType::AccountingRegister => "AccountingRegisters",
        crate::MdoType::CalculationRegister => "CalculationRegisters",
        crate::MdoType::ChartOfCharacteristicTypes => "ChartsOfCharacteristicTypes",
        crate::MdoType::ChartOfAccounts => "ChartsOfAccounts",
        crate::MdoType::ChartOfCalculationTypes => "ChartsOfCalculationTypes",
        crate::MdoType::BusinessProcess => "BusinessProcesses",
        crate::MdoType::Task => "Tasks",
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    let collections = std::iter::once(en).chain(russian_collection_aliases(en).iter().copied());
    for col in collections {
        if active_format != Some(SourceFormat::Edt) {
            out.push(ManagerModuleCandidate {
                module_path: root
                    .join(col)
                    .join(mdo_name)
                    .join(ConventionalName::Ext.canonical())
                    .join(ConventionalName::ManagerModule.canonical()),
                module_modes: &[M::Ci, M::Exact, M::Ci, M::Ci][..],
                descriptor_path: root
                    .join(col)
                    .join(format!("{mdo_name}.{}", bsl_conventions::XML_EXTENSION)),
                descriptor_modes: &[M::Ci, M::StemExactExtCi][..],
            });
        }
        if active_format != Some(SourceFormat::Designer) {
            out.push(ManagerModuleCandidate {
                module_path: root
                    .join(col)
                    .join(mdo_name)
                    .join(ConventionalName::ManagerModule.canonical()),
                module_modes: &[M::Ci, M::Exact, M::Ci][..],
                descriptor_path: root
                    .join(col)
                    .join(mdo_name)
                    .join(format!("{mdo_name}.{}", bsl_conventions::MDO_EXTENSION)),
                descriptor_modes: &[M::Ci, M::Exact, M::StemExactExtCi][..],
            });
        }
    }
    out
}

pub(crate) fn english_collection_for_alias(segment: &str) -> Option<&'static str> {
    COLLECTION_ALIASES.iter().find_map(|&(en, ru_list)| {
        (en.eq_ignore_ascii_case(segment)
            || ru_list.iter().any(|&ru| stdx::case::eq_ignore_case(ru, segment)))
        .then_some(en)
    })
}

pub(crate) fn russian_collection_aliases(english: &str) -> &'static [&'static str] {
    COLLECTION_ALIASES
        .iter()
        .find_map(|&(en, ru_list)| en.eq_ignore_ascii_case(english).then_some(ru_list))
        .unwrap_or(&[])
}

pub(crate) fn all_collection_alias_names() -> impl Iterator<Item = &'static str> {
    COLLECTION_ALIASES
        .iter()
        .flat_map(|&(en, ru_list)| std::iter::once(en).chain(ru_list.iter().copied()))
}

/// Format-consistent form inspection layouts for `container`/`name`, filtered to
/// `active_format` when the root carries a configuration descriptor (`Some(...)`).
/// Descriptor, managed content, ordinary sidecar, and binary fingerprint always belong
/// to the same layout so mixed-format leftovers never cross-pollinate.
pub fn form_inspection_layouts_for_format(
    container: &str,
    name: &str,
    active_format: Option<SourceFormat>,
) -> Vec<FormInspectionPaths> {
    let directory = format!("{container}/{name}");
    let mut out = Vec::new();
    if active_format != Some(SourceFormat::Edt) {
        out.push(FormInspectionPaths {
            descriptor: InspectionDescriptorSource {
                relative: format!("{directory}.{}", bsl_conventions::XML_EXTENSION),
                inline_item: None,
            },
            managed: format!(
                "{directory}/{}/{}",
                ConventionalName::Ext.canonical(),
                ConventionalName::FormXml.canonical()
            ),
            sidecar: format!(
                "{directory}/{}/{}/{}",
                ConventionalName::Ext.canonical(),
                ConventionalName::Form.canonical(),
                ConventionalName::FormJson.canonical()
            ),
            binary: format!(
                "{directory}/{}/{}",
                ConventionalName::Ext.canonical(),
                ConventionalName::FormBin.canonical()
            ),
            base_prefix: format!("{directory}/"),
            sidecar_is_nested_under_ext: true,
        });
    }
    if active_format != Some(SourceFormat::Designer) {
        let edt_descriptor = if is_common_forms_container(container) {
            Some((
                InspectionDescriptorSource {
                    relative: format!("{directory}/{name}.{}", bsl_conventions::MDO_EXTENSION),
                    inline_item: None,
                },
                format!("{directory}/"),
            ))
        } else {
            owner_mdo_relative_for_container(container).and_then(|(owner_mdo, _)| {
                let owner_dir = owner_mdo.rsplit_once('/')?.0;
                Some((
                    InspectionDescriptorSource {
                        relative: owner_mdo.clone(),
                        inline_item: Some(name.to_string()),
                    },
                    format!("{owner_dir}/"),
                ))
            })
        };
        if let Some((descriptor, base_prefix)) = edt_descriptor {
            out.push(FormInspectionPaths {
                descriptor,
                managed: format!("{directory}/{}", ConventionalName::FormForm.canonical()),
                sidecar: format!("{directory}/{}", ConventionalName::FormJson.canonical()),
                binary: format!("{directory}/{}", ConventionalName::FormOform.canonical()),
                base_prefix,
                sidecar_is_nested_under_ext: false,
            });
        }
    }
    out
}

/// Format-consistent template inspection layouts for `container`/`name`, filtered to
/// `active_format` when the root carries a configuration descriptor (`Some(...)`).
pub fn template_inspection_layouts_for_format(
    container: &str,
    name: &str,
    active_format: Option<SourceFormat>,
) -> Vec<TemplateInspectionPaths> {
    let directory = format!("{container}/{name}");
    let mut out = Vec::new();
    if active_format != Some(SourceFormat::Edt) {
        out.push(TemplateInspectionPaths {
            descriptor: InspectionDescriptorSource {
                relative: format!("{directory}.{}", bsl_conventions::XML_EXTENSION),
                inline_item: None,
            },
            dcs: String::new(),
            mxlx: String::new(),
            designer_content: Some(format!(
                "{directory}/{}/{}",
                ConventionalName::Ext.canonical(),
                ConventionalName::TemplateXml.canonical()
            )),
            base_prefix: format!("{directory}/"),
        });
    }
    if active_format != Some(SourceFormat::Designer) {
        let edt_descriptor = if is_common_templates_container(container) {
            Some((
                InspectionDescriptorSource {
                    relative: format!("{directory}/{name}.{}", bsl_conventions::MDO_EXTENSION),
                    inline_item: None,
                },
                format!("{directory}/"),
            ))
        } else {
            owner_mdo_relative_for_container(container).and_then(|(owner_mdo, _)| {
                let owner_dir = owner_mdo.rsplit_once('/')?.0;
                Some((
                    InspectionDescriptorSource {
                        relative: owner_mdo.clone(),
                        inline_item: Some(name.to_string()),
                    },
                    format!("{owner_dir}/"),
                ))
            })
        };
        if let Some((descriptor, base_prefix)) = edt_descriptor {
            out.push(TemplateInspectionPaths {
                descriptor,
                dcs: format!("{directory}/{}", ConventionalName::TemplateDcs.canonical()),
                mxlx: format!("{directory}/{}", ConventionalName::TemplateMxlx.canonical()),
                designer_content: None,
                base_prefix,
            });
        }
    }
    out
}

/// Format-consistent role inspection layouts for role `name` in `roles_dir` (`"Roles"` or `"Роли"`),
/// filtered to `active_format` when the root carries a configuration descriptor (`Some(...)`).
pub fn role_inspection_layouts_for_format(
    roles_dir: &str,
    name: &str,
    active_format: Option<SourceFormat>,
) -> Vec<RoleInspectionPaths> {
    let mut out = Vec::new();
    let base_prefix = format!("{roles_dir}/{name}/");
    if active_format != Some(SourceFormat::Edt) {
        out.push(RoleInspectionPaths {
            descriptor: format!("{roles_dir}/{name}.{}", bsl_conventions::XML_EXTENSION),
            rights: format!(
                "{roles_dir}/{name}/{}/{}",
                ConventionalName::Ext.canonical(),
                ConventionalName::RightsXml.canonical()
            ),
            base_prefix: base_prefix.clone(),
        });
    }
    if active_format != Some(SourceFormat::Designer) {
        out.push(RoleInspectionPaths {
            descriptor: format!("{roles_dir}/{name}/{name}.{}", bsl_conventions::MDO_EXTENSION),
            rights: format!("{roles_dir}/{name}/{}", ConventionalName::RightsRights.canonical()),
            base_prefix,
        });
    }
    out
}

/// Given a managed form content path (`.../Ext/Form.xml` or `.../Form.form`),
/// returns `(sibling_module_path, form_directory_depth_up)` where `form_directory`
/// is `parent().parent()` for Designer (`Ext/Form.xml`) and `parent()` for EDT (`Form.form`).
pub fn form_content_module_and_dir(path: &Path) -> Option<(PathBuf, PathBuf)> {
    if crate::module_path::is_edt_base_form_path(path) {
        return None;
    }
    let file_name = path.file_name()?.to_str()?;
    let parent = path.parent()?;
    match conventional_of(file_name)? {
        ConventionalName::FormXml => {
            let form_dir = parent.parent()?;
            let module = parent
                .join(ConventionalName::Form.canonical())
                .join(ConventionalName::Module.canonical());
            Some((module, form_dir.to_path_buf()))
        }
        ConventionalName::FormForm => {
            let module = parent.join(ConventionalName::Module.canonical());
            Some((module, parent.to_path_buf()))
        }
        _ => None,
    }
}

/// Given a form module path (`.../Ext/Form/Module.bsl` or EDT `.../Forms/<F>/Module.bsl` /
/// `.../CommonForms/<F>/Module.bsl`), returns its sibling managed form dialog path
/// (`.../Ext/Form.xml` or `.../Form.form`).
pub fn managed_form_dialog_path_for_module(module: &Path) -> Option<PathBuf> {
    let normalized = module.to_string_lossy().replace('\\', "/");
    match crate::module_path::parse_form_module_path(&normalized)? {
        crate::module_path::FormModulePath::Common { is_edt: true, .. }
        | crate::module_path::FormModulePath::Object { is_edt: true, .. } => {
            Some(module.parent()?.join(ConventionalName::FormForm.canonical()))
        }
        crate::module_path::FormModulePath::Common { is_edt: false, .. }
        | crate::module_path::FormModulePath::Object { is_edt: false, .. } => {
            Some(module.parent()?.parent()?.join(ConventionalName::FormXml.canonical()))
        }
    }
}

/// Whether `path` belongs to the nearest root in `roots` that is marked colliding
/// and lies at a canonical EDT body position beneath that root.
pub fn is_colliding_edt_body_in_roots(roots: &[(PathBuf, bool)], path: &Path) -> bool {
    let Some((nearest, is_colliding)) = roots
        .iter()
        .filter(|(root, _)| path.starts_with(root))
        .max_by_key(|(root, _)| root.components().count())
    else {
        return false;
    };
    *is_colliding && is_edt_body_under_root(nearest, path)
}

/// Whether `path` (under `root`) is an EDT-layout BSL body that should be excluded
/// when `root` has both Designer and EDT root markers (Designer precedence).
///
/// Only matches canonical EDT module placements relative to `root` without `Ext`:
/// - `Configuration/<ConfigModule>.bsl`
/// - `<Collection>/<Obj>/<Object|Manager|RecordSet|ValueManager|Module>.bsl`
/// - `CommonForms/<Form>/Module.bsl`
/// - `<Collection>/<Obj>/Forms/<Form>/Module.bsl`
/// - `CommonCommands/<Cmd>/CommandModule.bsl`
/// - `<Collection>/<Obj>/Commands/<Cmd>/CommandModule.bsl`
pub fn is_edt_body_under_root(root: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    // Preserve non-UTF-8 components as `None` instead of dropping them so an invalid
    // UTF-8 segment can never shift segment depth and misclassify the path shape.
    let parts: Vec<Option<&str>> = rel.iter().map(|p| p.to_str()).collect();
    match parts.as_slice() {
        [Some(dir), Some(file)] => {
            conventional_of(dir) == Some(ConventionalName::Configuration)
                && matches!(
                    conventional_of(file),
                    Some(
                        ConventionalName::SessionModule
                            | ConventionalName::ManagedApplicationModule
                            | ConventionalName::OrdinaryApplicationModule
                            | ConventionalName::ApplicationModule
                            | ConventionalName::ExternalConnectionModule
                    )
                )
        }
        [Some(collection), _name, Some(file)] => {
            let Some(file_conv) = conventional_of(file) else {
                return false;
            };
            if crate::module_path::is_common_forms_dir(collection) {
                return file_conv == ConventionalName::Module;
            }
            if crate::module_path::is_common_commands_dir(collection) {
                return file_conv == ConventionalName::CommandModule;
            }
            if collection.eq_ignore_ascii_case("HTTPServices")
                || collection.eq_ignore_ascii_case("WebServices")
                || collection.eq_ignore_ascii_case("IntegrationServices")
                || collection.eq_ignore_ascii_case("CommonModules")
                || stdx::case::eq_ignore_case(collection, "ОбщиеМодули")
                || stdx::case::eq_ignore_case(collection, "HTTPСервисы")
                || stdx::case::eq_ignore_case(collection, "WebСервисы")
                || stdx::case::eq_ignore_case(collection, "СервисыИнтеграции")
            {
                return file_conv == ConventionalName::Module;
            }
            match crate::module_path::collection_directory(collection) {
                Some(crate::MdoType::CommonModule) => file_conv == ConventionalName::Module,
                Some(crate::MdoType::Constant) => matches!(
                    file_conv,
                    ConventionalName::ValueManagerModule | ConventionalName::ManagerModule
                ),
                Some(
                    crate::MdoType::InformationRegister
                    | crate::MdoType::AccumulationRegister
                    | crate::MdoType::AccountingRegister
                    | crate::MdoType::CalculationRegister,
                ) => matches!(
                    file_conv,
                    ConventionalName::RecordSetModule | ConventionalName::ManagerModule
                ),
                Some(crate::MdoType::Enum | crate::MdoType::Queue) => {
                    file_conv == ConventionalName::ManagerModule
                }
                Some(
                    crate::MdoType::Catalog
                    | crate::MdoType::Document
                    | crate::MdoType::BusinessProcess
                    | crate::MdoType::Task
                    | crate::MdoType::ExchangePlan
                    | crate::MdoType::ChartOfCharacteristicTypes
                    | crate::MdoType::ChartOfAccounts
                    | crate::MdoType::ChartOfCalculationTypes
                    | crate::MdoType::DataProcessor
                    | crate::MdoType::Report
                    | crate::MdoType::ExternalDataProcessor
                    | crate::MdoType::ExternalReport,
                ) => matches!(
                    file_conv,
                    ConventionalName::ObjectModule | ConventionalName::ManagerModule
                ),
                Some(crate::MdoType::ExternalDataSource) => matches!(
                    file_conv,
                    ConventionalName::ObjectModule | ConventionalName::ManagerModule
                ),
                Some(_) => false,
                None => {
                    let folded = stdx::case::fold_lower_per_char(collection);
                    if matches!(
                        folded.as_str(),
                        "sequences"
                            | "последовательности"
                            | "recalculations"
                            | "перерасчеты"
                            | "перерасчёты"
                    ) {
                        matches!(
                            file_conv,
                            ConventionalName::RecordSetModule | ConventionalName::ManagerModule
                        )
                    } else if crate::module_path::is_known_collection_dir(collection) {
                        matches!(
                            file_conv,
                            ConventionalName::ManagerModule | ConventionalName::ObjectModule
                        )
                    } else {
                        false
                    }
                }
            }
        }
        [Some(collection), _obj, Some(kind_dir), _child, Some(file)] => {
            let Some(file_conv) = conventional_of(file) else {
                return false;
            };
            let kind_folded = stdx::case::fold_lower_per_char(kind_dir);
            if crate::module_path::collection_directory(collection)
                == Some(crate::MdoType::ExternalDataSource)
                && matches!(kind_folded.as_str(), "tables" | "таблицы" | "cubes" | "кубы")
            {
                return matches!(
                    file_conv,
                    ConventionalName::ObjectModule
                        | ConventionalName::ManagerModule
                        | ConventionalName::RecordSetModule
                );
            }
            crate::module_path::is_known_collection_dir(collection)
                && ((crate::module_path::is_forms_dir(kind_dir)
                    && file_conv == ConventionalName::Module)
                    || (crate::module_path::is_commands_dir(kind_dir)
                        && file_conv == ConventionalName::CommandModule)
                    || (matches!(
                        kind_folded.as_str(),
                        "recalculations" | "перерасчеты" | "перерасчёты"
                    ) && file_conv == ConventionalName::RecordSetModule))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bsl_conventions::PathSetTree;

    #[test]
    fn designer_wins_over_edt_when_both_markers_coexist() {
        let root = Path::new("/ws/src");
        let tree = PathSetTree::from_files([
            root.join("Configuration.xml"),
            root.join("Configuration/Configuration.mdo"),
        ]);
        let desc = configuration_descriptor_in(root, &tree).unwrap();
        assert_eq!(desc.format, SourceFormat::Designer);
        assert!(has_both_root_markers_in(root, &tree));
    }

    #[test]
    fn explicit_root_resolves_single_src_step_for_edt() {
        let proj = Path::new("/ws/demo");
        let tree = PathSetTree::from_files([proj.join("src/Configuration/Configuration.mdo")]);
        let (resolved, desc) = resolve_explicit_configuration_root(proj, &tree).unwrap();
        assert_eq!(resolved, proj.join("src"));
        assert_eq!(desc.format, SourceFormat::Edt);
    }

    #[test]
    fn explicit_root_resolves_src_with_both_markers_preferring_designer() {
        let proj = Path::new("/ws/app");
        let tree = PathSetTree::from_files([
            proj.join("src/Configuration.xml"),
            proj.join("src/Configuration/Configuration.mdo"),
        ]);
        let (resolved, desc) = resolve_explicit_configuration_root(proj, &tree).unwrap();
        assert_eq!(resolved, proj.join("src"));
        assert_eq!(desc.format, SourceFormat::Designer);

        // Plain Designer inside `src` without an EDT marker does NOT auto-descend.
        let designer_only = PathSetTree::from_files([proj.join("src/Configuration.xml")]);
        assert!(resolve_explicit_configuration_root(proj, &designer_only).is_none());
    }

    #[test]
    fn designer_head_scan_ignores_extension_tag_inside_long_comment_across_chunks() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let pad = "x".repeat(8300);
        let xml = format!(
            "<MetaDataObject><Configuration><Properties><!--{pad}<ConfigurationExtensionPurpose/> --><DefaultRunMode>OrdinaryApplication</DefaultRunMode></Properties></Configuration></MetaDataObject>"
        );
        std::fs::write(dir.path().join("Configuration.xml"), xml).unwrap();

        let settings = read_descriptor_settings(dir.path(), 8 * 1024 * 1024).unwrap();
        assert!(!settings.is_extension);
        assert_eq!(settings.default_run_mode.as_deref(), Some("OrdinaryApplication"));
    }

    #[test]
    fn descriptor_root_of_handles_both_formats() {
        assert_eq!(
            descriptor_root_of(Path::new("/a/b/Configuration.xml")),
            Some((SourceFormat::Designer, PathBuf::from("/a/b")))
        );
        assert_eq!(
            descriptor_root_of(Path::new("/a/b/Configuration/Configuration.mdo")),
            Some((SourceFormat::Edt, PathBuf::from("/a/b")))
        );
        assert_eq!(descriptor_root_of(Path::new("/a/b/Other/Configuration.mdo")), None);
    }

    #[test]
    fn collision_filter_matches_only_edt_bodies_not_designer_or_free_bsl() {
        let root = Path::new("/ws");
        assert!(is_edt_body_under_root(root, Path::new("/ws/Configuration/SessionModule.bsl")));
        assert!(is_edt_body_under_root(root, Path::new("/ws/CommonModules/Tools/Module.bsl")));
        assert!(is_edt_body_under_root(
            root,
            Path::new("/ws/Catalogs/Products/Forms/ItemForm/Module.bsl")
        ));
        assert!(is_edt_body_under_root(root, Path::new("/ws/CommonForms/Main/Module.bsl")));
        assert!(is_edt_body_under_root(root, Path::new("/ws/ОбщиеФормы/Главная/Module.bsl")));
        assert!(is_edt_body_under_root(
            root,
            Path::new("/ws/ОбщиеКоманды/Печать/CommandModule.bsl")
        ));
        assert!(is_edt_body_under_root(
            root,
            Path::new("/ws/Catalogs/Products/Commands/Print/CommandModule.bsl")
        ));
        // Free BSL under a collection with an invalid module kind for that collection stays visible.
        assert!(!is_edt_body_under_root(root, Path::new("/ws/Catalogs/Products/Module.bsl")));
        assert!(!is_edt_body_under_root(root, Path::new("/ws/CommonModules/Tools/Ext/Module.bsl")));
        assert!(!is_edt_body_under_root(
            root,
            Path::new("/ws/Catalogs/Products/Forms/ItemForm/Ext/Form/Module.bsl")
        ));
        assert!(!is_edt_body_under_root(root, Path::new("/ws/scripts/helper.bsl")));
    }

    #[test]
    fn rebase_module_path_preserves_prefix_and_leaves_free_scripts_alone() {
        assert_eq!(
            rebase_module_path_for_format(Path::new("tools/Module.bsl"), SourceFormat::Designer),
            PathBuf::from("tools/Module.bsl")
        );
        assert_eq!(
            rebase_module_path_for_format(Path::new("tools/Module.bsl"), SourceFormat::Edt),
            PathBuf::from("tools/Module.bsl")
        );
        assert_eq!(
            rebase_module_path_for_format(
                Path::new("archive/CommonForms/F/Ext/Form/Module.bsl"),
                SourceFormat::Edt
            ),
            PathBuf::from("archive/CommonForms/F/Module.bsl")
        );
        assert_eq!(
            rebase_module_path_for_format(
                Path::new("archive/CommonForms/F/Module.bsl"),
                SourceFormat::Designer
            ),
            PathBuf::from("archive/CommonForms/F/Ext/Form/Module.bsl")
        );
        assert_eq!(
            rebase_module_path_for_format(
                Path::new("archive/Catalogs/C/Commands/Cmd/CommandModule.bsl"),
                SourceFormat::Designer
            ),
            PathBuf::from("archive/Catalogs/C/Commands/Cmd/Ext/CommandModule.bsl")
        );
        assert_eq!(
            rebase_module_path_for_format(
                Path::new("ExternalDataSources/Db/Tables/Tbl/RecordSetModule.bsl"),
                SourceFormat::Designer
            ),
            PathBuf::from("ExternalDataSources/Db/Tables/Tbl/Ext/RecordSetModule.bsl")
        );
        assert_eq!(
            rebase_module_path_for_format(
                Path::new("ExternalDataSources/Db/Cubes/C1/Ext/ObjectModule.bsl"),
                SourceFormat::Edt
            ),
            PathBuf::from("ExternalDataSources/Db/Cubes/C1/ObjectModule.bsl")
        );
    }

    #[test]
    fn is_configuration_root_dir_rejects_catalog_named_configuration() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let catalog_dir = dir.path().join("Catalogs/Configuration");
        std::fs::create_dir_all(&catalog_dir).unwrap();
        std::fs::write(
            catalog_dir.join("Configuration.mdo"),
            r#"<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="1"><name>Configuration</name></mdclass:Catalog>"#,
        )
        .unwrap();
        assert!(!is_configuration_root_dir(&dir.path().join("Catalogs")));

        let cfg_dir = dir.path().join("Configuration");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="1"><name>App</name></mdclass:Configuration>"#,
        )
        .unwrap();
        assert!(is_configuration_root_dir(dir.path()));

        // A truncated/damaged Configuration.mdo still identifies an EDT root (Some(None)),
        // so root discovery does not skip past it into a nested extension.
        let damaged = dir.path().join("damaged");
        std::fs::create_dir_all(damaged.join("Configuration")).unwrap();
        std::fs::write(
            damaged.join("Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>C</name>"#,
        )
        .unwrap();
        assert!(matches!(
            inspect_configuration_root_in(&damaged, &RealFs, 8 * 1024 * 1024),
            Some(None)
        ));

        // CommonForms/Configuration.xml inside a configuration root is a form named
        // `Configuration`, NOT a nested configuration root.
        let root_cf = dir.path().join("cf_with_form");
        std::fs::create_dir_all(root_cf.join("CommonForms")).unwrap();
        std::fs::write(
            root_cf.join("Configuration.xml"),
            "<MetaDataObject><Configuration/></MetaDataObject>",
        )
        .unwrap();
        std::fs::write(
            root_cf.join("CommonForms/Configuration.xml"),
            "<MetaDataObject><CommonForm/></MetaDataObject>",
        )
        .unwrap();
        assert!(!is_configuration_root_dir(&root_cf.join("CommonForms")));

        // A directory named Form.xml / Form.form is NOT a managed form dialog file.
        let fake_dlg = dir.path().join("Catalogs/C/Forms/F/Ext/Form.xml");
        std::fs::create_dir_all(&fake_dlg).unwrap();
        let fake_bsl = dir.path().join("Catalogs/C/Forms/F/Ext/Form/Module.bsl");
        std::fs::create_dir_all(fake_bsl.parent().unwrap()).unwrap();
        std::fs::write(&fake_bsl, "").unwrap();
        assert!(!managed_form_dialog_exists(&fake_bsl));
    }

    #[cfg(unix)]
    #[test]
    fn collision_filter_does_not_shift_depth_on_non_utf8_segment() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let root = Path::new("/ws");
        let non_utf8 = OsStr::from_bytes(b"\xffbad");
        let p = root.join(non_utf8).join("CommonModules").join("Tools").join("Module.bsl");
        assert!(!is_edt_body_under_root(root, &p));
    }

    #[test]
    fn rebase_supports_nested_dimension_tables_in_both_directions() {
        let edt = Path::new("ExternalDataSources/Db/Cubes/C1/DimensionTables/T1/ObjectModule.bsl");
        let designer =
            Path::new("ExternalDataSources/Db/Cubes/C1/DimensionTables/T1/Ext/ObjectModule.bsl");
        assert_eq!(rebase_module_path_for_format(edt, SourceFormat::Designer), designer);
        assert_eq!(rebase_module_path_for_format(designer, SourceFormat::Edt), edt);
    }

    #[test]
    fn descriptor_name_range_handles_bom_char_refs_and_cdata() {
        let bom_des = "\u{feff}<MetaDataObject><Role><Properties><Name>Admin</Name></Properties></Role></MetaDataObject>";
        let i = bom_des.find("Admin").unwrap();
        assert_eq!(find_descriptor_name_byte_range(bom_des, "Admin"), Some((i, i + 5)));

        let bom_edt = "\u{feff}<mdclass:Role xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\"><name>Админ</name></mdclass:Role>";
        let j = bom_edt.find("Админ").unwrap();
        assert_eq!(find_descriptor_name_byte_range(bom_edt, "Админ"), Some((j, j + "Админ".len())));

        let char_ref = r#"<m:Role xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>&#x78;</name></m:Role>"#;
        let k = char_ref.find("&#x78;").unwrap();
        assert_eq!(find_descriptor_name_byte_range(char_ref, "x"), Some((k, k + 6)));

        let cdata = r#"<m:Role xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name> <![CDATA[Admin]]> </name></m:Role>"#;
        let c = cdata.find("Admin").unwrap();
        assert_eq!(find_descriptor_name_byte_range(cdata, "Admin"), Some((c, c + 5)));

        let mixed = r#"<m:Role xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Ad<![CDATA[min]]></name></m:Role>"#;
        let (ms, me) = find_descriptor_name_byte_range(mixed, "Admin").unwrap();
        assert_eq!(&mixed[ms..me], "Ad<![CDATA[min]]>");

        // BSL case-insensitivity matches declared Cyrillic casing.
        assert_eq!(find_descriptor_name_byte_range(bom_edt, "админ"), Some((j, j + "Админ".len())));

        // External and nested EDS collections return their EDT MdClass owner kind.
        assert_eq!(
            owner_kind_and_name_for_container("ExternalDataProcessors/EPF/Forms"),
            Some(("ExternalDataProcessor", "EPF"))
        );
        assert_eq!(
            owner_kind_and_name_for_container("ExternalReports/RPT/Templates"),
            Some(("ExternalReport", "RPT"))
        );
        assert_eq!(
            owner_kind_and_name_for_container("ExternalDataSources/Db/Tables/T1/Forms"),
            Some(("Table", "T1"))
        );
        assert_eq!(
            owner_kind_and_name_for_container(
                "ExternalDataSources/Db/Cubes/C1/DimensionTables/D1/Forms"
            ),
            Some(("DimensionTable", "D1"))
        );

        // EDT BaseForm snapshots are excluded from form content & active metadata XML,
        // while a legitimate form named BaseForm remains active.
        for historical in [
            "Catalogs/Orders/Forms/ItemForm/BaseForm/Form.form",
            "Catalogs/Orders/Формы/ФормаЭлемента/BaseForm/Form.form",
            "CommonForms/Shared/BaseForm/Form.form",
            "CommonForms/BaseForm/BaseForm/Form.form",
        ] {
            let p = Path::new(historical);
            assert!(crate::module_path::is_edt_base_form_path(p), "{historical}");
            assert!(form_content_module_and_dir(p).is_none(), "{historical}");
            assert!(!is_active_metadata_xml_file(p, Some(SourceFormat::Edt)), "{historical}");
        }
        for legitimate in [
            "Catalogs/Orders/Forms/BaseForm/Form.form",
            "CommonForms/BaseForm/Form.form",
            "Catalogs/Forms/Forms/BaseForm/Form.form",
            "Catalogs/Формы/Формы/BaseForm/Form.form",
            "Catalogs/CommonForms/Forms/BaseForm/Form.form",
        ] {
            let p = Path::new(legitimate);
            assert!(!crate::module_path::is_edt_base_form_path(p), "{legitimate}");
            assert!(form_content_module_and_dir(p).is_some(), "{legitimate}");
            assert!(is_active_metadata_xml_file(p, Some(SourceFormat::Edt)), "{legitimate}");
        }

        // DT-INF/PROJECT.PMF Base-Project parsing (BOM, CRLF, continuation, traversal guard).
        let dir = stdx::test_temp::tempdir().unwrap();
        let proj = dir.path().join("ext_a");
        std::fs::create_dir_all(proj.join("dt-inf")).unwrap();
        std::fs::write(
            proj.join("dt-inf/project.pmf"),
            "\u{feff}Manifest-Version: 1.0\r\nBase-Project: ERP \r\n CF\r\nRuntime-Version: 8.3.27\r\n",
        )
        .unwrap();
        assert_eq!(
            read_edt_project_base_project_in(&proj, &bsl_conventions::RealFs).as_deref(),
            Some("ERP CF")
        );
        // Continuation line of another header must not be misread as Base-Project.
        std::fs::write(
            proj.join("dt-inf/project.pmf"),
            "Manifest-Version: 1.0\r\nDescription: example\r\n Base-Project: erp_cf\r\n",
        )
        .unwrap();
        assert_eq!(read_edt_project_base_project_in(&proj, &bsl_conventions::RealFs), None);
        std::fs::write(proj.join("dt-inf/project.pmf"), "Base-Project: ../escape\n").unwrap();
        assert_eq!(read_edt_project_base_project_in(&proj, &bsl_conventions::RealFs), None);

        // EDT protected binary BSL detection (V8 container header) + manager module candidates.
        let bin_bsl = dir.path().join("Protected.bsl");
        let mut payload = V8_CONTAINER_MAGIC.to_vec();
        payload.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]);
        std::fs::write(&bin_bsl, &payload).unwrap();
        assert!(is_protected_module_file(&bin_bsl));
        let text_bsl = dir.path().join("Normal.bsl");
        std::fs::write(&text_bsl, "Процедура Тест() КонецПроцедуры").unwrap();
        assert!(!is_protected_module_file(&text_bsl));

        let mgr = manager_module_candidates(Path::new("/cf"), crate::MdoType::Document, "Заказ");
        assert!(mgr
            .iter()
            .any(|(p, _)| p == Path::new("/cf/Documents/Заказ/Ext/ManagerModule.bsl")));
        assert!(mgr.iter().any(|(p, _)| p == Path::new("/cf/Documents/Заказ/ManagerModule.bsl")));
        assert!(mgr.iter().any(|(p, _)| p == Path::new("/cf/Документы/Заказ/ManagerModule.bsl")));

        // Full EDT configuration load flags binary CommonModule `.bsl` as protected (parity with Module.bin).
        let edt_root = dir.path().join("edt_prot");
        std::fs::create_dir_all(edt_root.join("Configuration")).unwrap();
        std::fs::write(
            edt_root.join("Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>P</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(edt_root.join("CommonModules/Секрет")).unwrap();
        std::fs::write(
            edt_root.join("CommonModules/Секрет/Секрет.mdo"),
            r#"<mdclass:CommonModule xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000099"><name>Секрет</name><server>true</server></mdclass:CommonModule>"#,
        )
        .unwrap();
        std::fs::write(edt_root.join("CommonModules/Секрет/Module.bsl"), &payload).unwrap();
        let loaded = crate::load_from_directory(&edt_root).unwrap();
        let cm = loaded.find_common_module("Секрет").expect("common module loaded");
        use crate::traits::Module;
        assert!(cm.is_protected());
        assert!(cm.uri().is_none());
    }

    #[test]
    fn resolve_edt_rejects_dir_stem_mismatch_even_on_case_insensitive_tree() {
        struct CaseInsensitiveTree {
            files: Vec<PathBuf>,
            dirs: Vec<PathBuf>,
        }
        impl CaseInsensitiveTree {
            fn path_eq(a: &Path, b: &Path) -> bool {
                a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
            }
        }
        impl DirTree for CaseInsensitiveTree {
            fn kind_of(&self, path: &Path) -> Option<EntryKind> {
                if self.files.iter().any(|p| Self::path_eq(p, path)) {
                    return Some(EntryKind::File);
                }
                if self.dirs.iter().any(|p| Self::path_eq(p, path)) {
                    return Some(EntryKind::Dir);
                }
                None
            }
            fn child_names(&self, dir: &Path) -> Vec<std::ffi::OsString> {
                self.files
                    .iter()
                    .chain(&self.dirs)
                    .filter(|p| p.parent().is_some_and(|parent| Self::path_eq(parent, dir)))
                    .filter_map(|p| p.file_name().map(std::ffi::OsStr::to_os_string))
                    .collect()
            }
            fn entries(&self, dir: &Path) -> Vec<bsl_conventions::TreeEntry> {
                self.child_names(dir)
                    .into_iter()
                    .filter_map(|name| {
                        let path = dir.join(name);
                        Some(bsl_conventions::TreeEntry { kind: self.kind_of(&path)?, path })
                    })
                    .collect()
            }
        }

        let root = Path::new("/root");
        let tree = CaseInsensitiveTree {
            dirs: vec![
                root.to_path_buf(),
                root.join("CommonCommands"),
                root.join("CommonCommands/Reports"),
                root.join("CommonCommands/Orders"),
                root.join("Subsystems"),
                root.join("Subsystems/Sales"),
            ],
            files: vec![
                root.join("CommonCommands/Reports/reports.mdo"),
                root.join("CommonCommands/Orders/Orders.MDO"),
                root.join("Subsystems/Sales/sales.mdo"),
            ],
        };
        assert_eq!(
            resolve_read_object_in(root, SourceFormat::Edt, "CommonCommands", "Reports", &tree),
            None
        );
        assert_eq!(
            resolve_read_object_in(root, SourceFormat::Edt, "CommonCommands", "orders", &tree),
            Some(root.join("CommonCommands/Orders/Orders.MDO"))
        );
        assert_eq!(resolve_subsystem_in(root, SourceFormat::Edt, &["Sales"], &tree), None);
    }

    #[test]
    fn resolve_read_object_only_checks_kind_of_matching_files() {
        struct CountingTree {
            inner: bsl_conventions::PathSetTree,
            file_probes: std::cell::Cell<usize>,
        }
        impl DirTree for CountingTree {
            fn kind_of(&self, path: &Path) -> Option<EntryKind> {
                if path.extension().is_some() {
                    self.file_probes.set(self.file_probes.get() + 1);
                }
                self.inner.kind_of(path)
            }
            fn entries(&self, dir: &Path) -> Vec<bsl_conventions::TreeEntry> {
                self.inner.entries(dir)
            }
        }

        let root = Path::new("/r");
        let tree = CountingTree {
            inner: bsl_conventions::PathSetTree::from_files(
                ["A", "B", "C"].map(|s| root.join(format!("CommonCommands/{s}.xml"))),
            ),
            file_probes: std::cell::Cell::new(0),
        };
        assert_eq!(
            resolve_read_object_in(root, SourceFormat::Designer, "CommonCommands", "A", &tree),
            Some(root.join("CommonCommands/A.xml"))
        );
        assert_eq!(tree.file_probes.get(), 1);
    }
}
