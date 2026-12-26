//! Read-only source inspection uses the same file identities as semantic metadata.

use std::path::{Component, PathBuf};
use std::sync::Arc;

use base_db::SourceDatabase;

use crate::RootDatabaseImpl;

/// Binary freshness is separate from the source-text file universe.
pub type OrdinaryFormFingerprint =
    (PathBuf, Option<bsl_metadata::inspection_sources::BinaryFingerprint>);

fn fingerprint_heap((values,): &(Arc<Vec<OrdinaryFormFingerprint>>,)) -> usize {
    stdx::heap::vec_bytes::<OrdinaryFormFingerprint>(values.len())
        + values
            .iter()
            .map(|item| {
                item.0.capacity() + item.1.as_ref().map_or(0, |value| value.estimated_heap_size())
            })
            .sum::<usize>()
}

#[salsa::input(singleton,debug,heap_size=fingerprint_heap)]
pub struct OrdinaryFormFingerprintsInput {
    #[returns(clone)]
    pub values: Arc<Vec<OrdinaryFormFingerprint>>,
}

/// Canonical target -> logical symlinked directory or file aliases captured when
/// `METADATA_SOURCE_ROOT` was populated, so snapshot lookups never probe live
/// symlinks after capture.
pub type MetadataSymlinkAlias = (PathBuf, PathBuf);

fn symlink_aliases_heap((values,): &(Arc<Vec<MetadataSymlinkAlias>>,)) -> usize {
    stdx::heap::vec_bytes::<MetadataSymlinkAlias>(values.len())
        + values.iter().map(|(c, l)| c.capacity() + l.capacity()).sum::<usize>()
}

#[salsa::input(singleton,debug,heap_size=symlink_aliases_heap)]
pub struct MetadataSymlinkAliasesInput {
    #[returns(clone)]
    pub values: Arc<Vec<MetadataSymlinkAlias>>,
}

/// The exact selected root and its visible base/dependencies, in composition order.
impl RootDatabaseImpl {
    pub fn ordinary_form_fingerprints(&self) -> Arc<Vec<OrdinaryFormFingerprint>> {
        OrdinaryFormFingerprintsInput::try_get(self)
            .map(|input| input.values(self))
            .unwrap_or_default()
    }

    pub fn set_ordinary_form_fingerprints(&mut self, values: Arc<Vec<OrdinaryFormFingerprint>>) {
        use salsa::Setter;
        if let Some(input) = OrdinaryFormFingerprintsInput::try_get(self) {
            if input.values(self) != values {
                input.set_values(self).to(values);
            }
        } else {
            OrdinaryFormFingerprintsInput::new(self, values);
        }
    }

    pub fn metadata_symlink_aliases(&self) -> Arc<Vec<MetadataSymlinkAlias>> {
        MetadataSymlinkAliasesInput::try_get(self)
            .map(|input| input.values(self))
            .unwrap_or_default()
    }

    pub fn set_metadata_symlink_aliases(&mut self, values: Arc<Vec<MetadataSymlinkAlias>>) {
        use salsa::Setter;
        if let Some(input) = MetadataSymlinkAliasesInput::try_get(self) {
            if input.values(self) != values {
                input.set_values(self).to(values);
            }
        } else {
            MetadataSymlinkAliasesInput::new(self, values);
        }
    }

    pub fn ordinary_form_fingerprint(
        &self,
        root: &std::path::Path,
        relative: &str,
    ) -> Option<bsl_metadata::inspection_sources::BinaryFingerprint> {
        if !valid_relative(relative) {
            return None;
        }
        let path = root.join(relative);
        let path = path.to_string_lossy();
        #[cfg(windows)]
        let path = path.replace('\\', "/");
        self.ordinary_form_fingerprints()
            .iter()
            .find(|item| {
                let candidate = item.0.to_string_lossy();
                #[cfg(windows)]
                let candidate = candidate.replace('\\', "/");
                stdx::case::eq_ignore_case(&candidate, &path)
            })
            .and_then(|item| item.1.clone())
    }

    /// Look up an ordinary form binary fingerprint strictly beneath an exact physical `dir`
    /// (case-insensitive only on `relative_tail`), so sibling case-variant directories cannot mix.
    pub fn ordinary_form_fingerprint_in_exact_dir(
        &self,
        dir: &std::path::Path,
        relative_tail: &str,
    ) -> Option<bsl_metadata::inspection_sources::BinaryFingerprint> {
        if !valid_relative(relative_tail) {
            return None;
        }
        self.ordinary_form_fingerprints()
            .iter()
            .find(|item| {
                let Ok(rel) = item.0.strip_prefix(dir) else {
                    return false;
                };
                let rel = rel.to_string_lossy();
                #[cfg(windows)]
                let rel = rel.replace('\\', "/");
                stdx::case::eq_ignore_case(&rel, relative_tail)
            })
            .and_then(|item| item.1.clone())
    }

    pub fn inspection_roots(
        &self,
        root_id: Option<&str>,
    ) -> Result<Vec<(String, PathBuf)>, String> {
        self.inspection_roots_resolved(root_id, None)
    }

    pub fn inspection_roots_resolved(
        &self,
        root_id: Option<&str>,
        exact_path: Option<&std::path::Path>,
    ) -> Result<Vec<(String, PathBuf)>, String> {
        let db = self;
        let snapshot = db.workspace_configs_snapshot();
        let selected = if let Some(target_path) = exact_path {
            snapshot
                .paths
                .iter()
                .position(|(_, path)| path == target_path)
                .or_else(|| snapshot.walked_paths.iter().position(|path| path == target_path))
                .or_else(|| snapshot.canonical_paths.iter().position(|path| path == target_path))
        } else {
            match root_id {
                Some(id) => {
                    let mut matches = snapshot
                        .paths
                        .iter()
                        .enumerate()
                        .filter(|(_, (label, _))| label.as_deref().unwrap_or("") == id)
                        .map(|(i, _)| i);
                    match (matches.next(), matches.next()) {
                        (Some(idx), None) => Some(idx),
                        _ => None,
                    }
                }
                None => snapshot
                    .paths
                    .iter()
                    .position(|(label, _)| label.is_none())
                    .or_else(|| (snapshot.paths.len() == 1).then_some(0)),
            }
        }
        .ok_or_else(|| {
            let available: Vec<String> = snapshot
                .paths
                .iter()
                .map(|(label, _)| format!("\"{}\"", label.as_deref().unwrap_or("")))
                .collect();
            format!(
                "Selected metadata root is absent or ambiguous; specify root_id (available: {})",
                available.join(", ")
            )
        })?;
        let mut visible = Vec::new();
        if let Some(base) = snapshot.paths.iter().position(|(label, _)| label.is_none()) {
            visible.push(base);
        }
        if let Some(closure) = snapshot.closures.get(selected) {
            for index in closure {
                if !visible.contains(index) {
                    visible.push(*index);
                }
            }
        }
        if !visible.contains(&selected) {
            visible.push(selected);
        }
        let label_count = |target: Option<&str>| {
            snapshot.paths.iter().filter(|(label, _)| label.as_deref() == target).count()
        };
        Ok(visible
            .into_iter()
            .map(|index| {
                let (label, path) = &snapshot.paths[index];
                let emitted = if index == selected
                    && exact_path.is_some()
                    && label_count(label.as_deref()) > 1
                {
                    root_id.map(str::to_owned).unwrap_or_else(|| label.clone().unwrap_or_default())
                } else {
                    label.clone().unwrap_or_default()
                };
                (emitted, path.clone())
            })
            .collect())
    }
}

fn valid_relative(relative: &str) -> bool {
    !relative.contains('\\')
        && std::path::Path::new(relative)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn resolve_ci_in_snapshot_index(
    source_root: &base_db::SourceRoot,
    index: &super::SnapshotDirIndex,
    dir: &std::path::Path,
    segments: &[&str],
) -> Option<vfs::FileId> {
    let (&head, tail) = segments.split_first()?;
    let exact = dir.join(head);
    if tail.is_empty() {
        if let Some(id) = super::active_file_in_root(source_root, &exact) {
            return Some(id);
        }
        let children = index.children.get(dir)?;
        for child in children {
            if child.to_str().is_some_and(|s| stdx::unicode::eq_ignore_case_nfc(s, head)) {
                if let Some(id) = super::active_file_in_root(source_root, &dir.join(child)) {
                    return Some(id);
                }
            }
        }
        return None;
    }
    if index.dirs.contains(&exact) {
        if let Some(id) = resolve_ci_in_snapshot_index(source_root, index, &exact, tail) {
            return Some(id);
        }
    }
    let children = index.children.get(dir)?;
    for child in children {
        if child.to_str().is_some_and(|s| s != head && stdx::unicode::eq_ignore_case_nfc(s, head)) {
            let next = dir.join(child);
            if index.dirs.contains(&next) {
                if let Some(id) = resolve_ci_in_snapshot_index(source_root, index, &next, tail) {
                    return Some(id);
                }
            }
        }
    }
    None
}

fn edt_owner_inline_index_heap(
    index: &Arc<bsl_metadata::inspection_sources::EdtOwnerInlineIndex>,
) -> usize {
    index.estimated_heap_size()
}

#[salsa::tracked(lru = 512, returns(clone), heap_size = edt_owner_inline_index_heap)]
fn edt_owner_inline_inspection_index_query(
    db: &dyn crate::RootDatabase,
    file: base_db::FileIdInput<'_>,
) -> Arc<bsl_metadata::inspection_sources::EdtOwnerInlineIndex> {
    let id = file.file_id(db);
    if db.file_is_unread(id) {
        return Arc::default();
    }
    Arc::new(bsl_metadata::inspection_sources::EdtOwnerInlineIndex::parse(db.file_text_ref(id)))
}

/// The path comes only from a selected prepared root and declared relative segments.
impl RootDatabaseImpl {
    /// Salsa-cached inline `<forms>` / `<templates>` index of an EDT owner `.mdo`.
    pub fn edt_owner_inline_index(
        &self,
        file_id: vfs::FileId,
    ) -> Arc<bsl_metadata::inspection_sources::EdtOwnerInlineIndex> {
        edt_owner_inline_inspection_index_query(self, base_db::FileIdInput::new(self, file_id))
    }
    pub(crate) fn metadata_dir_index(
        &self,
        source: base_db::SourceRootInput,
    ) -> Arc<super::SnapshotDirIndex> {
        if let Some(cell) = &self.frozen_metadata_dir_index {
            return Arc::clone(
                cell.get_or_init(|| super::metadata_snapshot_dir_index_query(self, source)),
            );
        }
        super::metadata_snapshot_dir_index_query(self, source)
    }

    pub fn inspection_file_id(
        &self,
        root: &std::path::Path,
        relative: &str,
    ) -> Option<vfs::FileId> {
        let db = self;
        if !valid_relative(relative) {
            return None;
        }
        let source = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT)?;
        let source_root = source.root(db);
        let exact_full = root.join(relative);
        if let Some(id) = super::active_file_in_root(source_root, &exact_full) {
            return Some(id);
        }
        let index = db.metadata_dir_index(source);
        if index.dirs.contains(root) {
            let segments: Vec<&str> = std::path::Path::new(relative)
                .components()
                .filter_map(|c| c.as_os_str().to_str())
                .collect();
            return resolve_ci_in_snapshot_index(source_root, &index, root, &segments);
        }
        let candidate = exact_full.to_string_lossy().into_owned();
        let modes = vec![
            bsl_conventions::SegmentMatch::Ci;
            std::path::Path::new(relative).components().count()
        ];
        base_db::resolve_vfs_path_ci_query(db, source, candidate, &modes)
    }

    pub fn inspection_file(&self, root: &std::path::Path, relative: &str) -> Option<Arc<str>> {
        let id = self.inspection_file_id(root, relative)?;
        (!self.file_is_unread(id)).then(|| self.file_text_ref(id).clone())
    }

    pub fn inspection_file_path(&self, id: vfs::FileId) -> Option<PathBuf> {
        crate::vfs_helpers::get_file_path(self, id)
    }

    pub fn is_extension_root(&self, root: &std::path::Path) -> bool {
        let snapshot = self.workspace_configs_snapshot();
        snapshot
            .paths
            .iter()
            .position(|(_, path)| path == root)
            .is_some_and(|index| snapshot.kinds.get(index) == Some(&super::RootKind::Extension))
    }

    /// Resolve a file ID strictly beneath a known stored `dir` without backtracking into
    /// case-variant sibling directories of `dir`.
    pub fn inspection_file_id_in_exact_dir(
        &self,
        dir: &std::path::Path,
        relative_tail: &str,
    ) -> Option<vfs::FileId> {
        if !valid_relative(relative_tail) {
            return None;
        }
        let source = self.try_source_root_input(base_db::METADATA_SOURCE_ROOT)?;
        let source_root = source.root(self);
        let exact_full = dir.join(relative_tail);
        if let Some(id) = super::active_file_in_root(source_root, &exact_full) {
            return Some(id);
        }
        let index = self.metadata_dir_index(source);
        if !index.dirs.contains(dir) {
            return None;
        }
        let segments: Vec<&str> = std::path::Path::new(relative_tail)
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .collect();
        resolve_ci_in_snapshot_index(source_root, &index, dir, &segments)
    }

    /// Read a file strictly beneath a known stored `dir` without backtracking into
    /// case-variant sibling directories of `dir`.
    pub fn inspection_file_in_exact_dir(
        &self,
        dir: &std::path::Path,
        relative_tail: &str,
    ) -> Option<Arc<str>> {
        let id = self.inspection_file_id_in_exact_dir(dir, relative_tail)?;
        (!self.file_is_unread(id)).then(|| self.file_text_ref(id).clone())
    }

    /// Active storage format of `root` in the prepared metadata source root, or `None`
    /// when `root` carries neither `Configuration.xml` nor `Configuration/Configuration.mdo`.
    /// Checks exact `Configuration.xml` first (fast path with zero index allocation), then
    /// probes each format in canonical priority order (Designer before EDT, exact then CI) so
    /// a case-variant Designer marker always wins over an EDT marker.
    pub fn inspection_root_format(
        &self,
        root: &std::path::Path,
    ) -> Option<bsl_metadata::SourceFormat> {
        let source = self.try_source_root_input(base_db::METADATA_SOURCE_ROOT)?;
        let file_set = source.root(self).file_set();
        if file_set
            .file_for_path(&vfs::VfsPath::new(
                root.join(bsl_conventions::ConventionalName::ConfigurationXml.canonical()),
            ))
            .is_some()
        {
            return Some(bsl_metadata::SourceFormat::Designer);
        }
        bsl_metadata::source_layout::active_root_format_with_probe(root, |cand, _| {
            if file_set.file_for_path(&vfs::VfsPath::new(cand.to_path_buf())).is_some() {
                return true;
            }
            cand.strip_prefix(root)
                .ok()
                .and_then(|rel| rel.to_str())
                .map(|rel| rel.replace('\\', "/"))
                .is_some_and(|rel| self.inspection_file_id(root, &rel).is_some())
        })
    }

    fn resolve_inherited_inspection_type(
        &self,
        file_id: vfs::FileId,
        current_root: &std::path::Path,
        container: &str,
        name: &str,
        kind: &str,
        local: &bsl_metadata::inspection_sources::InspectionIdentity,
    ) -> Option<String> {
        let is_form = !matches!(kind, "Template" | "CommonTemplate");
        if local.object_belonging != bsl_metadata::ObjectBelonging::Adopted
            || local.extends.is_none()
        {
            return None;
        }
        let visible = self.visible_roots_for_file(file_id)?;
        let snapshot = self.workspace_configs_snapshot();
        let prepared = snapshot.prepared_roots();
        let ancestors = visible
            .main
            .into_iter()
            .chain(visible.chain.into_iter().map(|(_, root)| root))
            .take_while(|root| root != current_root);
        let aliases = bsl_metadata::source_layout::inspection_container_aliases(container);
        let mut proved: Option<bsl_metadata::inspection_sources::InspectionIdentity> = None;
        let mut inherited_type: Option<String> = None;
        for root in ancestors {
            let is_ext = self.is_extension_root(&root);
            let mut root_candidates = vec![root.clone()];
            if let Some((_, _, canonical)) =
                prepared.iter().find(|(_, configured, _)| configured == &root)
            {
                if canonical != &root {
                    root_candidates.push(canonical.clone());
                }
            }
            let active_format =
                root_candidates.iter().find_map(|cand| self.inspection_root_format(cand));
            let mut found = None;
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
                    .map(|l| l.descriptor)
                    .collect()
                } else {
                    bsl_metadata::source_layout::template_inspection_layouts_for_format(
                        alias,
                        name,
                        active_format,
                    )
                    .into_iter()
                    .map(|l| l.descriptor)
                    .collect()
                };
                for descriptor in descriptors {
                    let Some(id) = root_candidates
                        .iter()
                        .find_map(|cand| self.inspection_file_id(cand, &descriptor.relative))
                    else {
                        continue;
                    };
                    if self.file_is_unread(id) {
                        continue;
                    }
                    let parsed = if let Some(inline) = &descriptor.inline_item {
                        self.edt_owner_inline_index(id)
                            .lookup(kind, inline, is_ext, expected_owner)
                            .ok()
                            .flatten()
                    } else if is_ext {
                        bsl_metadata::inspection_sources::InspectionIdentity::from_extension_form_xml(
                            self.file_text_ref(id),
                            kind,
                        )
                        .ok()
                    } else {
                        bsl_metadata::inspection_sources::InspectionIdentity::from_xml(
                            self.file_text_ref(id),
                            kind,
                        )
                        .ok()
                    };
                    if let Some(identity) = parsed {
                        found = Some(identity);
                        break;
                    }
                }
                if found.is_some() {
                    break;
                }
            }
            let Some(identity) = found else {
                continue;
            };
            let declared =
                if is_form { identity.form_type.clone() } else { identity.template_type.clone() };
            if identity.object_belonging == bsl_metadata::ObjectBelonging::Adopted {
                if proved.as_ref().is_some_and(|base| identity.adopts(base)) {
                    if declared.is_some() {
                        inherited_type = declared;
                    }
                    proved = Some(identity);
                }
            } else {
                inherited_type = declared;
                proved = Some(identity);
            }
        }
        proved.filter(|base| local.adopts(base)).and(inherited_type)
    }

    /// Whether `file_id` belongs to its owning root's active storage format and is not an
    /// inactive representation contradicted by its own descriptor (e.g. a leftover `Form.form`
    /// on an `Ordinary` form or a leftover `Template.dcs` on a `SpreadsheetDocument`).
    pub fn is_active_metadata_xml_file(&self, file_id: vfs::FileId) -> bool {
        let Some(path) = crate::vfs_helpers::get_file_path(self, file_id) else {
            return true;
        };
        let snapshot = self.workspace_configs_snapshot();
        let prepared = snapshot.prepared_roots();
        let Some((configured_root, matched_root)) = prepared
            .iter()
            .filter_map(|(_, configured, canonical)| {
                [configured, canonical]
                    .into_iter()
                    .filter(|root| path.starts_with(root))
                    .max_by_key(|root| root.components().count())
                    .map(|matched| (configured, matched))
            })
            .max_by_key(|(_, matched)| matched.components().count())
        else {
            return true;
        };
        let is_extension = self.is_extension_root(configured_root);
        let active_format = self.inspection_root_format(matched_root).or_else(|| {
            (matched_root != configured_root)
                .then(|| self.inspection_root_format(configured_root))
                .flatten()
        });
        if !bsl_metadata::source_layout::is_active_metadata_xml_file(&path, active_format) {
            return false;
        }
        let Ok(relative) = path.strip_prefix(matched_root) else {
            return true;
        };
        let Some(file_name) = relative.file_name().and_then(|n| n.to_str()) else {
            return true;
        };
        let descriptor_file_id =
            |descriptor: &bsl_metadata::source_layout::InspectionDescriptorSource| {
                let id = if descriptor.inline_item.is_some() {
                    let (owner_dir, mdo_file) = descriptor.relative.rsplit_once('/')?;
                    self.inspection_file_id_in_exact_dir(&matched_root.join(owner_dir), mdo_file)?
                } else {
                    self.inspection_file_id(matched_root, &descriptor.relative)?
                };
                (!self.file_is_unread(id)).then_some(id)
            };
        let parse_standalone = |id: vfs::FileId, kind: &str| {
            let text = self.file_text_ref(id);
            if is_extension {
                bsl_metadata::inspection_sources::InspectionIdentity::from_extension_form_xml(
                    text, kind,
                )
            } else {
                bsl_metadata::inspection_sources::InspectionIdentity::from_xml(text, kind)
            }
        };
        match bsl_conventions::conventional_of(file_name) {
            Some(
                bsl_conventions::ConventionalName::FormForm
                | bsl_conventions::ConventionalName::FormXml,
            ) => {
                if let Some((_, form_dir)) =
                    bsl_metadata::source_layout::form_content_module_and_dir(relative)
                {
                    let dir_str = form_dir.to_string_lossy().replace('\\', "/");
                    if let Some((container, name)) = dir_str.rsplit_once('/') {
                        let kind =
                            if bsl_metadata::source_layout::is_common_forms_container(container) {
                                "CommonForm"
                            } else {
                                "Form"
                            };
                        let expected_owner =
                            bsl_metadata::source_layout::owner_kind_and_name_for_container(
                                container,
                            );
                        for layout in
                            bsl_metadata::source_layout::form_inspection_layouts_for_format(
                                container,
                                name,
                                active_format,
                            )
                        {
                            let Some(desc_id) = descriptor_file_id(&layout.descriptor) else {
                                continue;
                            };
                            if let Some(inline) = &layout.descriptor.inline_item {
                                let index = self.edt_owner_inline_index(desc_id);
                                match index.lookup(kind, inline, is_extension, expected_owner) {
                                    Ok(Some(id)) => {
                                        let effective = id.form_type.clone().or_else(|| {
                                            self.resolve_inherited_inspection_type(
                                                file_id,
                                                configured_root,
                                                container,
                                                name,
                                                kind,
                                                &id,
                                            )
                                        });
                                        if effective.as_deref() == Some("Ordinary") {
                                            return false;
                                        }
                                        let active_winner = self
                                            .inspection_file_path(desc_id)
                                            .and_then(|p| {
                                                bsl_metadata::source_layout::descriptor_base_dir(&p)
                                            })
                                            .and_then(|dir| {
                                                bsl_metadata::source_layout::inspection_container_aliases(
                                                    container,
                                                )
                                                .into_iter()
                                                .flat_map(|alias| {
                                                    bsl_metadata::source_layout::form_inspection_layouts_for_format(
                                                        &alias,
                                                        name,
                                                        active_format,
                                                    )
                                                })
                                                .filter(|cand| {
                                                    cand.descriptor.relative
                                                        == layout.descriptor.relative
                                                })
                                                .find_map(|cand| {
                                                    let tail = cand.relative_to_descriptor_dir_for(
                                                        &cand.managed,
                                                        Some(&id.name),
                                                    )?;
                                                    self.inspection_file_id_in_exact_dir(&dir, &tail)
                                                })
                                            });
                                        return active_winner
                                            .is_none_or(|winner| winner == file_id);
                                    }
                                    Ok(None) => return false,
                                    Err(_) => {}
                                }
                            } else if let Ok(id) = parse_standalone(desc_id, kind) {
                                let effective = id.form_type.clone().or_else(|| {
                                    self.resolve_inherited_inspection_type(
                                        file_id,
                                        configured_root,
                                        container,
                                        name,
                                        kind,
                                        &id,
                                    )
                                });
                                return effective.as_deref() != Some("Ordinary");
                            }
                        }
                    }
                }
            }
            Some(
                conv @ (bsl_conventions::ConventionalName::TemplateDcs
                | bsl_conventions::ConventionalName::TemplateMxlx),
            ) => {
                if let Some(template_dir) = relative.parent() {
                    let dir_str = template_dir.to_string_lossy().replace('\\', "/");
                    if let Some((container, name)) = dir_str.rsplit_once('/') {
                        let kind = if bsl_metadata::source_layout::is_common_templates_container(
                            container,
                        ) {
                            "CommonTemplate"
                        } else {
                            "Template"
                        };
                        let expected_owner =
                            bsl_metadata::source_layout::owner_kind_and_name_for_container(
                                container,
                            );
                        let expected_type = match conv {
                            bsl_conventions::ConventionalName::TemplateDcs => {
                                "DataCompositionSchema"
                            }
                            _ => "SpreadsheetDocument",
                        };
                        for layout in
                            bsl_metadata::source_layout::template_inspection_layouts_for_format(
                                container,
                                name,
                                active_format,
                            )
                        {
                            let Some(desc_id) = descriptor_file_id(&layout.descriptor) else {
                                continue;
                            };
                            if let Some(inline) = &layout.descriptor.inline_item {
                                let index = self.edt_owner_inline_index(desc_id);
                                match index.lookup(kind, inline, is_extension, expected_owner) {
                                    Ok(Some(id)) => {
                                        let effective = id.template_type.clone().or_else(|| {
                                            self.resolve_inherited_inspection_type(
                                                file_id,
                                                configured_root,
                                                container,
                                                name,
                                                kind,
                                                &id,
                                            )
                                        });
                                        if !effective.as_deref().is_none_or(|t| t == expected_type)
                                        {
                                            return false;
                                        }
                                        let active_winner = self
                                            .inspection_file_path(desc_id)
                                            .and_then(|p| {
                                                bsl_metadata::source_layout::descriptor_base_dir(&p)
                                            })
                                            .and_then(|dir| {
                                                bsl_metadata::source_layout::inspection_container_aliases(
                                                    container,
                                                )
                                                .into_iter()
                                                .flat_map(|alias| {
                                                    bsl_metadata::source_layout::template_inspection_layouts_for_format(
                                                        &alias,
                                                        name,
                                                        active_format,
                                                    )
                                                })
                                                .filter(|cand| {
                                                    cand.descriptor.relative
                                                        == layout.descriptor.relative
                                                })
                                                .find_map(|cand| {
                                                    let content =
                                                        cand.content_for_type(Some(expected_type))?;
                                                    let tail = cand.relative_to_descriptor_dir_for(
                                                        content,
                                                        Some(&id.name),
                                                    )?;
                                                    self.inspection_file_id_in_exact_dir(&dir, &tail)
                                                })
                                            });
                                        return active_winner
                                            .is_none_or(|winner| winner == file_id);
                                    }
                                    Ok(None) => return false,
                                    Err(_) => {}
                                }
                            } else if let Ok(id) = parse_standalone(desc_id, kind) {
                                let effective = id.template_type.clone().or_else(|| {
                                    self.resolve_inherited_inspection_type(
                                        file_id,
                                        configured_root,
                                        container,
                                        name,
                                        kind,
                                        &id,
                                    )
                                });
                                return effective.as_deref().is_none_or(|t| t == expected_type);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        true
    }

    /// Descriptor names in one container; a missing content file still leaves its identity.
    pub fn inspection_names(&self, root: &std::path::Path, container: &str) -> Vec<String> {
        self.inspection_names_with_status(root, container).0
    }

    /// Descriptor names in one container plus an optional completeness code when an EDT owner
    /// `.mdo` exists in the source set but is unread, malformed, or mismatched.
    pub fn inspection_names_with_status(
        &self,
        root: &std::path::Path,
        container: &str,
    ) -> (Vec<String>, Option<&'static str>) {
        let db = self;
        if !valid_relative(container) {
            return (Vec::new(), None);
        }
        let Some(source) = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT) else {
            return (Vec::new(), None);
        };
        let active_format = db.inspection_root_format(root);
        let accept_xml =
            bsl_metadata::source_layout::inspection_accepts_descriptor(active_format, true);
        let accept_mdo =
            bsl_metadata::source_layout::inspection_accepts_descriptor(active_format, false);
        let aliases = bsl_metadata::source_layout::inspection_container_aliases(container);
        let mut names = Vec::new();
        let files = source.root(db).file_set();
        for id in files.iter() {
            let Some(path) = files.path_for_file(&id) else { continue };
            let Ok(rel) = path.as_path().strip_prefix(root) else { continue };
            let Some(parent) = rel.parent() else { continue };
            let parent_str = parent.to_string_lossy().replace('\\', "/");
            if accept_xml
                && aliases.iter().any(|a| stdx::case::eq_ignore_case(&parent_str, a))
                && rel.extension().is_some_and(|ext| {
                    ext.to_string_lossy().eq_ignore_ascii_case(bsl_conventions::XML_EXTENSION)
                })
            {
                if let Some(name) = rel.file_stem().and_then(|s| s.to_str()) {
                    names.push(name.to_string());
                }
            } else if accept_mdo
                && rel.extension().is_some_and(|ext| {
                    ext.to_string_lossy().eq_ignore_ascii_case(bsl_conventions::MDO_EXTENSION)
                })
            {
                if let Some(grandparent) = parent.parent() {
                    let gp_str = grandparent.to_string_lossy().replace('\\', "/");
                    if aliases.iter().any(|a| stdx::case::eq_ignore_case(&gp_str, a))
                        && rel.file_stem() == parent.file_name()
                    {
                        if let Some(name) = rel.file_stem().and_then(|s| s.to_str()) {
                            names.push(name.to_string());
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use base_db::{SourceDatabase, SourceRoot};
    use vfs::{file_set::FileSet, FileId, VfsPath};

    #[cfg(windows)]
    #[test]
    fn ordinary_fingerprint_matches_mixed_native_separators() {
        let mut db = RootDatabaseImpl::default();
        let root = PathBuf::from(r"C:\Inspection\Владелец");
        let relative = "CommonForms/Dialog/Ext/Form.bin";
        let fingerprint = bsl_metadata::inspection_sources::BinaryFingerprint {
            sha256: "a".repeat(64),
            legacy_sidecar_stale: Some(false),
        };
        db.set_ordinary_form_fingerprints(Arc::new(vec![(
            PathBuf::from("c:/inspection/владелец/CommonForms/Dialog/Ext/Form.bin"),
            Some(fingerprint.clone()),
        )]));
        assert_eq!(db.ordinary_form_fingerprint(&root, relative), Some(fingerprint));
        assert!(db.ordinary_form_fingerprint(&root, "CommonForms/Other/Ext/Form.bin").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_fingerprint_keeps_literal_backslashes_distinct() {
        let mut db = RootDatabaseImpl::default();
        let root = PathBuf::from("/inspection/owner");
        let relative = "CommonForms/Dialog/Ext/Form.bin";
        let fingerprint = bsl_metadata::inspection_sources::BinaryFingerprint {
            sha256: "a".repeat(64),
            legacy_sidecar_stale: Some(false),
        };
        db.set_ordinary_form_fingerprints(Arc::new(vec![(
            root.join(r"CommonForms\Dialog\Ext\Form.bin"),
            Some(fingerprint.clone()),
        )]));
        assert!(db.ordinary_form_fingerprint(&root, relative).is_none());
        db.set_ordinary_form_fingerprints(Arc::new(vec![(
            root.join(relative),
            Some(fingerprint.clone()),
        )]));
        assert_eq!(db.ordinary_form_fingerprint(&root, relative), Some(fingerprint));
    }

    #[test]
    fn inspection_inputs_track_text_edits_deletions_and_empty_roots() {
        let mut db = RootDatabaseImpl::default();
        let root = PathBuf::from("/inspection");
        let relative = "CommonForms/Dialog/Ext/Form.xml";
        let id = FileId::from_raw(17);
        let other_id = FileId::from_raw(18);
        let other_root = PathBuf::from("/other-inspection");
        let mut files = FileSet::new();
        files.insert(id, VfsPath::new(root.join(relative)));
        files.insert(other_id, VfsPath::new(other_root.join(relative)));
        db.set_source_root(base_db::METADATA_SOURCE_ROOT, SourceRoot::new_metadata(files.clone()));
        db.set_file_source_root(id, base_db::METADATA_SOURCE_ROOT);
        db.set_file_source_root(other_id, base_db::METADATA_SOURCE_ROOT);
        db.set_file_text(other_id, "other-root");
        db.set_file_text(id, "first");
        assert_eq!(db.inspection_file(&root, relative).as_deref(), Some("first"));
        db.set_file_text(id, "second");
        assert_eq!(db.inspection_file(&root, relative).as_deref(), Some("second"));
        assert!(db.inspection_file(&root, "../outside").is_none());
        files.remove(id);
        db.set_source_root(base_db::METADATA_SOURCE_ROOT, SourceRoot::new_metadata(files));
        assert!(db.inspection_file(&root, relative).is_none());
        assert_eq!(db.inspection_file(&other_root, relative).as_deref(), Some("other-root"));
        db.set_source_root(base_db::METADATA_SOURCE_ROOT, SourceRoot::new_metadata(FileSet::new()));
        assert!(db.inspection_file(&root, relative).is_none());
        assert!(db.inspection_file(&other_root, relative).is_none());
    }

    #[test]
    fn adopted_edt_template_without_explicit_type_stays_active() {
        let mut db = RootDatabaseImpl::default();
        let root = PathBuf::from("/ext-tpl");
        let mut snapshot = crate::metadata::WorkspaceConfigsSnapshot::from_paths(vec![(
            Some("Ext".into()),
            root.clone(),
        )]);
        snapshot.kinds[0] = crate::metadata::RootKind::Extension;
        db.set_workspace_configs_snapshot(snapshot);
        let cfg_id = FileId::from_raw(1);
        let mdo_id = FileId::from_raw(2);
        let dcs_id = FileId::from_raw(3);
        let mut files = FileSet::new();
        files.insert(cfg_id, VfsPath::new(root.join("Configuration/Configuration.mdo")));
        files.insert(mdo_id, VfsPath::new(root.join("Catalogs/Orders/Orders.mdo")));
        files.insert(
            dcs_id,
            VfsPath::new(root.join("Catalogs/Orders/Templates/Print/Template.dcs")),
        );
        db.set_source_root(base_db::METADATA_SOURCE_ROOT, SourceRoot::new_metadata(files));
        for (id, text) in [
            (cfg_id, "<m:Configuration xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass'/>"),
            (
                mdo_id,
                "<m:Catalog xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='10000000-0000-0000-0000-000000000001'><name>Orders</name><templates uuid='10000000-0000-0000-0000-000000000002'><name>Print</name><objectBelonging>Adopted</objectBelonging><extendedConfigurationObject>10000000-0000-0000-0000-000000000009</extendedConfigurationObject></templates></m:Catalog>",
            ),
            (dcs_id, "<DataCompositionSchema xmlns='http://v8.1c.ru/8.1/data-composition-system/schema'/>"),
        ] {
            db.set_file_source_root(id, base_db::METADATA_SOURCE_ROOT);
            db.set_file_text(id, text);
        }
        assert!(db.is_active_metadata_xml_file(dcs_id));
    }
}
