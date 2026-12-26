//! Bind semantic metadata paths to declarations in prepared, file-visible source sets.

mod form_bindings;
mod form_composition;

pub use form_composition::EffectiveFormComposition;

use base_db::SourceDatabase;
use bsl_metadata::declaration_identity::{
    metadata_declarations, DeclarationSegment, MetadataDeclaration,
};
use bsl_metadata::{ObjectBelonging, Uuid};
use hir::metadata_symbol::{
    MetadataIdentityError, MetadataIdentityResolver, MetadataSymbolIdentity, MetadataSymbolPath,
};
use std::sync::Arc;
use vfs::FileId;

use crate::metadata::MetadataListingInput;
use crate::RootDatabaseImpl;

fn named_listing_index_heap(
    map: &Arc<rustc_hash::FxHashMap<(bsl_metadata::MdoType, String), Option<FileId>>>,
) -> usize {
    map.len() * std::mem::size_of::<((bsl_metadata::MdoType, String), Option<FileId>)>()
        + map.keys().map(|(_, k)| k.capacity()).sum::<usize>()
}

#[salsa::tracked(lru = 64, returns(clone), heap_size = named_listing_index_heap)]
fn named_listing_index(
    db: &dyn crate::RootDatabase,
    listing: MetadataListingInput,
) -> Arc<rustc_hash::FxHashMap<(bsl_metadata::MdoType, String), Option<FileId>>> {
    let mut map: rustc_hash::FxHashMap<(bsl_metadata::MdoType, String), Option<FileId>> =
        rustc_hash::FxHashMap::default();
    let mut insert = |kind: bsl_metadata::MdoType, name: &str, main: FileId| {
        let key = (kind, stdx::case::fold_lower_per_char(name));
        map.entry(key).and_modify(|slot| *slot = None).or_insert(Some(main));
    };
    for e in listing.entries(db).iter() {
        insert(e.kind, &e.name, e.main);
    }
    for e in listing.roles(db).iter() {
        insert(bsl_metadata::MdoType::Role, &e.name, e.main);
    }
    for e in listing.common_modules(db).iter() {
        insert(bsl_metadata::MdoType::CommonModule, &e.name, e.main);
    }
    for e in listing.event_subscriptions(db).iter() {
        insert(bsl_metadata::MdoType::EventSubscription, &e.name, e.main);
    }
    for e in listing.scheduled_jobs(db).iter() {
        insert(bsl_metadata::MdoType::ScheduledJob, &e.name, e.main);
    }
    Arc::new(map)
}

fn subsystem_hierarchy_from_relative(rel: &std::path::Path) -> Option<Vec<String>> {
    let mut parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str().map(str::to_owned),
            _ => None,
        })
        .collect();
    let last = parts.last()?.clone();
    if let Some((stem, ext)) = last.rsplit_once('.') {
        if ext.eq_ignore_ascii_case(bsl_conventions::MDO_EXTENSION) {
            if parts.len() >= 2 && stdx::case::eq_ignore_case(&parts[parts.len() - 2], stem) {
                parts.pop();
            } else {
                return None;
            }
        } else if ext.eq_ignore_ascii_case(bsl_conventions::XML_EXTENSION) {
            *parts.last_mut().unwrap() = stem.to_owned();
        } else {
            return None;
        }
    } else {
        return None;
    }
    if parts.is_empty() || !parts.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(parts.len() / 2);
    for pair in parts.as_chunks::<2>().0 {
        if !(pair[0].eq_ignore_ascii_case("Subsystems")
            || stdx::case::eq_ignore_case(&pair[0], "Подсистемы"))
        {
            return None;
        }
        out.push(pair[1].clone());
    }
    Some(out)
}

fn subsystem_listing_index_heap(
    map: &Arc<rustc_hash::FxHashMap<Vec<String>, Option<FileId>>>,
) -> usize {
    map.len() * std::mem::size_of::<(Vec<String>, Option<FileId>)>()
        + map.keys().map(|k| k.iter().map(String::capacity).sum::<usize>()).sum::<usize>()
}

#[salsa::tracked(lru = 64, returns(clone), heap_size = subsystem_listing_index_heap)]
fn subsystem_listing_index(
    db: &dyn crate::RootDatabase,
    source: base_db::SourceRootInput,
    listing: MetadataListingInput,
    root: std::path::PathBuf,
    canonical_root: Option<std::path::PathBuf>,
) -> Arc<rustc_hash::FxHashMap<Vec<String>, Option<FileId>>> {
    let file_set = source.root(db).file_set();
    let mut map: rustc_hash::FxHashMap<Vec<String>, Option<FileId>> =
        rustc_hash::FxHashMap::default();
    for e in listing.subsystems(db).iter() {
        let chain = if let Some(p) = file_set.path_for_file(&e.main) {
            let rel = p.as_path().strip_prefix(&root).ok().or_else(|| {
                canonical_root.as_deref().and_then(|c| p.as_path().strip_prefix(c).ok())
            });
            let Some(segs) = rel.and_then(subsystem_hierarchy_from_relative) else {
                continue;
            };
            segs.into_iter().map(|s| stdx::case::fold_lower_per_char(&s)).collect::<Vec<_>>()
        } else {
            vec![stdx::case::fold_lower_per_char(&e.name)]
        };
        map.entry(chain).and_modify(|slot| *slot = None).or_insert(Some(e.main));
    }
    Arc::new(map)
}

type DeclarationPathKey = Vec<(String, String)>;
type DeclarationIndex = rustc_hash::FxHashMap<DeclarationPathKey, Option<MetadataDeclaration>>;

fn declaration_heap(value: &Result<Arc<DeclarationIndex>, MetadataIdentityError>) -> usize {
    value.as_ref().map_or(0, |declarations| {
        stdx::heap::map_table_bytes::<DeclarationPathKey, Option<MetadataDeclaration>>(
            declarations.len(),
        ) + declarations
            .iter()
            .map(|(key, decl)| {
                stdx::heap::vec_bytes::<(String, String)>(key.len())
                    + key.iter().map(|(k, n)| k.capacity() + n.capacity()).sum::<usize>()
                    + decl.as_ref().map_or(0, |d| {
                        stdx::heap::vec_bytes::<DeclarationSegment>(d.path.len())
                            + d.path
                                .iter()
                                .map(|s| s.kind.capacity() + s.name.capacity())
                                .sum::<usize>()
                    })
            })
            .sum::<usize>()
    })
}

#[salsa::tracked(lru=8192,returns(clone),heap_size=declaration_heap)]
fn declaration_sites(
    db: &dyn base_db::SourceDatabase,
    file: base_db::FileIdInput<'_>,
) -> Result<Arc<DeclarationIndex>, MetadataIdentityError> {
    let id = file.file_id(db);
    if db.file_is_unread(id) {
        return Err(MetadataIdentityError::UnreadSource);
    }
    let list = metadata_declarations(db.file_text_ref(id))
        .map_err(|_| MetadataIdentityError::UnreadSource)?;
    let mut index: DeclarationIndex =
        rustc_hash::FxHashMap::with_capacity_and_hasher(list.len(), Default::default());
    for decl in list {
        let key: DeclarationPathKey = decl
            .path
            .iter()
            .map(|s| (s.kind.clone(), stdx::case::fold_lower_per_char(&s.name)))
            .collect();
        index.entry(key).and_modify(|slot| *slot = None).or_insert(Some(decl));
    }
    Ok(Arc::new(index))
}

#[derive(Clone)]
struct BoundDeclaration {
    identity: MetadataSymbolIdentity,
    aliases: Vec<Uuid>,
    proven: Vec<(FileId, Uuid)>,
}

impl RootDatabaseImpl {
    /// Resolve `path` together with every `(FileId, Uuid)` pair that actually participated
    /// in its proven declaration/adoption chain.
    pub fn metadata_identity_with_proven(
        &self,
        file_id: FileId,
        path: &MetadataSymbolPath,
    ) -> Result<(MetadataSymbolIdentity, Vec<(FileId, Uuid)>), MetadataIdentityError> {
        self.resolve_metadata_bound(file_id, path).map(|bound| (bound.identity, bound.proven))
    }

    /// Return the hierarchical subsystem chain (e.g. `["A", "X"]`) for a subsystem descriptor file
    /// under its owning prepared root.
    pub fn subsystem_path_for_file(&self, file_id: FileId) -> Option<Vec<String>> {
        let path = crate::vfs_helpers::get_file_path(self, file_id)?;
        let snapshot = self.workspace_configs_snapshot();
        let matched_root = snapshot
            .prepared_roots()
            .into_iter()
            .flat_map(|(_, configured, canonical)| [configured, canonical])
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())?;
        let rel = path.strip_prefix(&matched_root).ok()?;
        subsystem_hierarchy_from_relative(rel)
    }

    fn resolve_metadata_bound(
        &self,
        file_id: FileId,
        path: &MetadataSymbolPath,
    ) -> Result<BoundDeclaration, MetadataIdentityError> {
        let roots =
            self.metadata_symbol_roots_for_file(file_id, path.owner_kind).ok_or_else(|| {
                if crate::vfs_helpers::get_file_path(self, file_id).is_some_and(|path| {
                    matches!(
                        self.workspace_configs_snapshot().owner_kind_of_path(&path),
                        Some(crate::metadata::RootKind::External(_))
                    )
                }) {
                    MetadataIdentityError::UnprovedExternalOwner
                } else {
                    MetadataIdentityError::NoVisibleSource
                }
            })?;
        let snapshot = self.workspace_configs_snapshot();
        let roots = roots.into_iter().map(|root| {
            let idx = snapshot.paths.iter().position(|(_, path)| path == &root);
            let is_extension = idx.is_some_and(|index| {
                snapshot.kinds.get(index) == Some(&crate::metadata::RootKind::Extension)
            });
            let canonical_root = idx
                .and_then(|index| snapshot.canonical_paths.get(index))
                .filter(|c| *c != &root)
                .cloned();
            (root, canonical_root, is_extension)
        });
        let is_subsystem = path.owner_kind == bsl_metadata::MdoType::Subsystem;
        if is_subsystem && !path.members.iter().all(|m| m.kind == "Subsystem") {
            return Err(MetadataIdentityError::MissingDeclaration);
        }
        let subsystem_chain: Option<Vec<String>> = is_subsystem.then(|| {
            std::iter::once(stdx::case::fold_lower_per_char(path.owner_name.as_str()))
                .chain(path.members.iter().map(|m| stdx::case::fold_lower_per_char(&m.name)))
                .collect()
        });
        let expected_root_name = if is_subsystem {
            path.members.last().map_or(path.owner_name.as_str(), |m| m.name.as_str())
        } else {
            path.owner_name.as_str()
        };
        let member_count = if is_subsystem { 0 } else { path.members.len() };
        let mut prefixes: Vec<Option<BoundDeclaration>> = vec![None; member_count + 1];
        let mut unproved = false;
        let meta_source = self.try_source_root_input(base_db::METADATA_SOURCE_ROOT);
        let owner_key = vec![(
            path.owner_kind.english_name().to_owned(),
            stdx::case::fold_lower_per_char(expected_root_name),
        )];
        for (root, canonical_root, is_extension) in roots {
            let listing = self
                .metadata_listing(&root.to_string_lossy())
                .ok_or(MetadataIdentityError::UnreadSource)?;
            let main_file = if let Some(chain) = subsystem_chain.as_ref() {
                let Some(source) = meta_source else {
                    return Err(MetadataIdentityError::UnreadSource);
                };
                let index =
                    subsystem_listing_index(self, source, listing, root.clone(), canonical_root);
                match index.get(chain) {
                    Some(Some(main)) => Some(*main),
                    Some(None) => return Err(MetadataIdentityError::AmbiguousDeclaration),
                    None => None,
                }
            } else {
                let index = named_listing_index(self, listing);
                let key =
                    (path.owner_kind, stdx::case::fold_lower_per_char(path.owner_name.as_str()));
                match index.get(&key) {
                    Some(Some(main)) => Some(*main),
                    Some(None) => return Err(MetadataIdentityError::AmbiguousDeclaration),
                    None => None,
                }
            };
            let Some(main_file) = main_file else {
                continue;
            };
            if self.file_is_unread(main_file) {
                return Err(MetadataIdentityError::UnreadSource);
            }
            let declarations = declaration_sites(self, base_db::FileIdInput::new(self, main_file))?;
            let owner = match declarations.get(&owner_key) {
                Some(Some(owner)) => owner,
                Some(None) => return Err(MetadataIdentityError::AmbiguousDeclaration),
                None => return Err(MetadataIdentityError::MissingDeclaration),
            };
            if is_extension && owner.object_belonging == ObjectBelonging::Unknown {
                return Err(MetadataIdentityError::UnprovedAdoption);
            }
            let adopted = owner.object_belonging == ObjectBelonging::Adopted;
            if adopted {
                let existing =
                    prefixes[0].as_mut().ok_or(MetadataIdentityError::UnprovedAdoption)?;
                if !owner.extends.is_some_and(|uuid| existing.aliases.contains(&uuid)) {
                    return Err(MetadataIdentityError::UnprovedAdoption);
                }
                if !existing.aliases.contains(&owner.uuid) {
                    existing.aliases.push(owner.uuid);
                }
                if !existing.proven.contains(&(main_file, owner.uuid)) {
                    existing.proven.push((main_file, owner.uuid));
                }
            } else {
                prefixes.fill(None);
                unproved = false;
                prefixes[0] = Some(BoundDeclaration {
                    identity: MetadataSymbolIdentity {
                        declaration_file: main_file,
                        owner_uuid: owner.uuid,
                        declaration_uuid: owner.uuid,
                    },
                    aliases: vec![owner.uuid],
                    proven: vec![(main_file, owner.uuid)],
                });
            }
            let mut member_key = owner_key.clone();
            for depth in 1..prefixes.len() {
                let seg = &path.members[depth - 1];
                member_key.push((seg.kind.clone(), stdx::case::fold_lower_per_char(&seg.name)));
                let declaration = match declarations.get(&member_key) {
                    Some(Some(decl)) => decl,
                    Some(None) => return Err(MetadataIdentityError::AmbiguousDeclaration),
                    None => continue,
                };
                if prefixes[depth - 1].is_none() {
                    unproved = true;
                    continue;
                }
                let owner_uuid = prefixes[0]
                    .as_ref()
                    .expect("owner bound before its members")
                    .identity
                    .owner_uuid;
                let inherited = prefixes[depth].as_mut();
                match (declaration.object_belonging, inherited) {
                    (ObjectBelonging::Adopted, Some(existing)) => {
                        if !declaration.extends.is_some_and(|uuid| existing.aliases.contains(&uuid))
                        {
                            unproved = true;
                            continue;
                        }
                        if !existing.aliases.contains(&declaration.uuid) {
                            existing.aliases.push(declaration.uuid);
                        }
                        if !existing.proven.contains(&(main_file, declaration.uuid)) {
                            existing.proven.push((main_file, declaration.uuid));
                        }
                    }
                    (ObjectBelonging::Adopted, None) => {
                        unproved = true;
                    }
                    (ObjectBelonging::Unknown, Some(existing))
                        if adopted && existing.aliases.contains(&declaration.uuid) =>
                    {
                        if !existing.proven.contains(&(main_file, declaration.uuid)) {
                            existing.proven.push((main_file, declaration.uuid));
                        }
                    }
                    (ObjectBelonging::Unknown, _) if adopted => {
                        unproved = true;
                    }
                    (_, _) => {
                        for descendant in &mut prefixes[depth..] {
                            *descendant = None;
                        }
                        prefixes[depth] = Some(BoundDeclaration {
                            identity: MetadataSymbolIdentity {
                                declaration_file: main_file,
                                owner_uuid,
                                declaration_uuid: declaration.uuid,
                            },
                            aliases: vec![declaration.uuid],
                            proven: vec![(main_file, declaration.uuid)],
                        });
                    }
                }
            }
        }
        if unproved {
            return Err(MetadataIdentityError::UnprovedAdoption);
        }
        prefixes
            .last()
            .and_then(Option::as_ref)
            .cloned()
            .ok_or(MetadataIdentityError::MissingDeclaration)
    }
}

impl MetadataIdentityResolver for RootDatabaseImpl {
    fn metadata_identity(
        &self,
        file_id: FileId,
        path: &MetadataSymbolPath,
    ) -> Result<MetadataSymbolIdentity, MetadataIdentityError> {
        self.resolve_metadata_bound(file_id, path).map(|bound| bound.identity)
    }
}
