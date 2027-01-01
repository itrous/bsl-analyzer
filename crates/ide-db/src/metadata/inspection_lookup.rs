//! Indexed container listing and point-lookup presence checks for source inspection.

use std::path::{Path, PathBuf};

use base_db::SourceDatabase as _;

use crate::RootDatabaseImpl;

/// Result of point-checking whether one inspection root declares a named form or template.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectionItemPresence {
    /// The root declares the item (standalone descriptor or EDT inline entry).
    Declared,
    /// An EDT owner `.mdo` exists in this root but could not be read or parsed, so absence
    /// cannot be proved.
    Unreadable(&'static str),
    /// Proven absent in this root.
    Absent,
}

fn collect_matching_dirs(
    index: &super::super::SnapshotDirIndex,
    dir: &Path,
    segments: &[&str],
    out: &mut Vec<PathBuf>,
) {
    let Some((&head, tail)) = segments.split_first() else {
        if index.dirs.contains(dir) {
            out.push(dir.to_path_buf());
        }
        return;
    };
    let Some(children) = index.children.get(dir) else {
        return;
    };
    for child in children {
        if child.to_str().is_some_and(|s| stdx::unicode::eq_ignore_case_nfc(s, head)) {
            let next = dir.join(child);
            if index.dirs.contains(&next) {
                collect_matching_dirs(index, &next, tail, out);
            }
        }
    }
}

impl RootDatabaseImpl {
    /// Descriptor names in one container; a missing content file still leaves its identity.
    pub fn inspection_names(&self, root: &Path, container: &str) -> Vec<String> {
        self.inspection_names_with_status(root, container).0
    }

    /// Descriptor names in one container plus an optional completeness code when an EDT owner
    /// `.mdo` exists in the source set but is unread, malformed, or mismatched.
    ///
    /// Uses `SnapshotDirIndex` to visit only the matching container directories beneath `root`
    /// instead of scanning every file in `METADATA_SOURCE_ROOT`.
    pub fn inspection_names_with_status(
        &self,
        root: &Path,
        container: &str,
    ) -> (Vec<String>, Option<&'static str>) {
        let db = self;
        if !super::valid_relative(container) {
            return (Vec::new(), None);
        }
        let Some(source) = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT) else {
            return (Vec::new(), None);
        };
        let source_root = source.root(db);
        let index = db.metadata_dir_index(source);
        let dir_root = index.map_to_snapshot(root);
        if !index.dirs.contains(dir_root.as_ref()) {
            return (Vec::new(), None);
        }
        let active_format = db.inspection_root_format(root);
        let accept_xml =
            bsl_metadata::source_layout::inspection_accepts_descriptor(active_format, true);
        let accept_mdo =
            bsl_metadata::source_layout::inspection_accepts_descriptor(active_format, false);
        let aliases = bsl_metadata::source_layout::inspection_container_aliases(container);
        let mut names = Vec::new();
        let mut matched_dirs = Vec::new();
        for alias in &aliases {
            let segments: Vec<&str> = alias.split('/').filter(|s| !s.is_empty()).collect();
            collect_matching_dirs(&index, &dir_root, &segments, &mut matched_dirs);
        }
        for dir in matched_dirs {
            let Some(children) = index.children.get(&dir) else { continue };
            for child in children {
                let child_path = Path::new(child);
                if accept_xml
                    && child_path.extension().is_some_and(|ext| {
                        ext.to_string_lossy().eq_ignore_ascii_case(bsl_conventions::XML_EXTENSION)
                    })
                    && super::super::active_file_in_root(source_root, &dir.join(child)).is_some()
                {
                    if let Some(name) = child_path.file_stem().and_then(|s| s.to_str()) {
                        names.push(name.to_string());
                    }
                } else if accept_mdo {
                    let sub = dir.join(child);
                    if !index.dirs.contains(&sub) {
                        continue;
                    }
                    let Some(entries) = index.children.get(&sub) else { continue };
                    for entry in entries {
                        let entry_path = Path::new(entry);
                        if entry_path.extension().is_some_and(|ext| {
                            ext.to_string_lossy()
                                .eq_ignore_ascii_case(bsl_conventions::MDO_EXTENSION)
                        }) && entry_path.file_stem() == Some(child.as_os_str())
                            && super::super::active_file_in_root(source_root, &sub.join(entry))
                                .is_some()
                        {
                            if let Some(name) = entry_path.file_stem().and_then(|s| s.to_str()) {
                                names.push(name.to_string());
                            }
                        }
                    }
                }
            }
        }
        let mut incomplete = None;
        if accept_mdo {
            for alias in &aliases {
                let Some((owner_mdo, kind)) =
                    bsl_metadata::source_layout::owner_mdo_relative_for_container(alias)
                else {
                    continue;
                };
                if let Some(id) = self.inspection_file_id(root, &owner_mdo) {
                    if self.file_is_unread(id) {
                        incomplete = Some("owner_descriptor_unread");
                    } else {
                        let expected_owner =
                            bsl_metadata::source_layout::owner_kind_and_name_for_container(alias);
                        match self.edt_owner_inline_index(id).names_checked(kind, expected_owner) {
                            Ok(inline) => names.extend(inline),
                            Err(_) => incomplete = Some("owner_descriptor_unread"),
                        }
                    }
                    break;
                }
            }
        }
        names.sort();
        names.dedup();
        (names, incomplete)
    }

    /// Point-check whether `root` declares a named form or template in `container`, using the
    /// same NFC-aware `inspection_file_id` and `EdtOwnerInlineIndex::lookup` rules as card
    /// inspection (never scanning the whole `FileSet` or failing on an unrelated sibling entry).
    pub fn inspection_item_presence(
        &self,
        root: &Path,
        container: &str,
        name: &str,
        is_form: bool,
    ) -> InspectionItemPresence {
        if !super::valid_relative(container) || !super::valid_relative(name) {
            return InspectionItemPresence::Absent;
        }
        let Some(source) = self.try_source_root_input(base_db::METADATA_SOURCE_ROOT) else {
            return InspectionItemPresence::Absent;
        };
        let index = self.metadata_dir_index(source);
        let dir_root = index.map_to_snapshot(root);
        if !index.dirs.contains(dir_root.as_ref()) {
            return InspectionItemPresence::Absent;
        }
        let is_extension = self.is_extension_root(root);
        let active_format = self.inspection_root_format(root);
        let aliases = bsl_metadata::source_layout::inspection_container_aliases(container);
        let kind = if is_form {
            if bsl_metadata::source_layout::is_common_forms_container(container) {
                "CommonForm"
            } else {
                bsl_conventions::ConventionalName::Form.canonical()
            }
        } else if bsl_metadata::source_layout::is_common_templates_container(container) {
            "CommonTemplate"
        } else {
            "Template"
        };
        let mut unreadable = None;
        for alias in &aliases {
            let expected_owner =
                bsl_metadata::source_layout::owner_kind_and_name_for_container(alias);
            let descriptors: Vec<_> = if is_form {
                bsl_metadata::source_layout::form_inspection_layouts_for_format(
                    alias,
                    name,
                    active_format,
                )
                .into_iter()
                .map(|layout| layout.descriptor)
                .collect()
            } else {
                bsl_metadata::source_layout::template_inspection_layouts_for_format(
                    alias,
                    name,
                    active_format,
                )
                .into_iter()
                .map(|layout| layout.descriptor)
                .collect()
            };
            for desc in descriptors {
                let Some(file) = self.inspection_file_id(root, &desc.relative) else {
                    continue;
                };
                if let Some(inline_name) = &desc.inline_item {
                    if self.file_is_unread(file) {
                        unreadable = Some("owner_descriptor_unread");
                        continue;
                    }
                    match self.edt_owner_inline_index(file).lookup(
                        kind,
                        inline_name,
                        is_extension,
                        expected_owner,
                    ) {
                        Ok(Some(_)) => return InspectionItemPresence::Declared,
                        Ok(None) => continue,
                        Err(_) => {
                            unreadable = Some("owner_descriptor_unread");
                            continue;
                        }
                    }
                }
                return InspectionItemPresence::Declared;
            }
        }
        unreadable.map_or(InspectionItemPresence::Absent, InspectionItemPresence::Unreadable)
    }
}
