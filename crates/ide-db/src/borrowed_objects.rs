//! Borrowed objects of an extension compared with the configuration they were borrowed from.
//!
//! The platform pairs a borrowed object and its children with the base by name, then requires
//! the same letter case and the recorded identity. `KeepMappingToExtendedConfigurationObjectsByIDs`
//! does not change the verdict (8.3.27.2490, `/CheckCanApplyConfigurationExtensions`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use base_db::{FileIdInput, SourceDatabase, SourceRootId, SourceRootInput};
use bsl_metadata::borrowed_declarations::{configuration_listed_objects, ChildKind, Declaration};
use bsl_metadata::{MdoType, ModuleType, ObjectBelonging};
use rustc_hash::FxHashSet;
use vfs::FileId;

use crate::metadata::{common_module_index, config_index, MetadataListingInput, RootKind};
use crate::{RootDatabase, RootDatabaseImpl};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BorrowedObjectProblem {
    /// The base has no declaration of this name. `renamed_to` is the sibling that carries the
    /// recorded identity.
    Missing { renamed_to: Option<String> },
    /// The base declares the name with another identity.
    AnotherObject,
    /// The base spells the name in another letter case.
    LetterCase { base_name: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BorrowedObjectMismatch {
    /// `Документ.Заявка.Реквизит.Сумма`.
    pub full_name: String,
    /// The extension descriptor with the borrowed declaration, from the extension root.
    pub descriptor: String,
    pub problem: BorrowedObjectProblem,
    /// The one module that carries the finding; `None` in an extension without modules.
    pub module: Option<FileId>,
}

/// The answer for one extension.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BorrowedObjects {
    pub mismatches: Vec<BorrowedObjectMismatch>,
    /// Borrowed objects that could not be compared: a descriptor on either side is unread, or
    /// the configuration lists the object and its sources are absent.
    pub unchecked: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ListedObjects {
    by_key: FxHashSet<(MdoType, String)>,
    entries: Vec<(MdoType, String)>,
}

impl ListedObjects {
    fn contains(&self, kind: MdoType, name: &str) -> bool {
        self.by_key.contains(&(kind, stdx::case::fold_lower_per_char(name)))
    }
}

fn borrowed_objects_heap(value: &Arc<BorrowedObjects>) -> usize {
    stdx::heap::vec_bytes::<BorrowedObjectMismatch>(value.mismatches.len())
        + stdx::heap::vec_bytes::<String>(value.unchecked.len())
        + value.unchecked.iter().map(String::capacity).sum::<usize>()
        + value
            .mismatches
            .iter()
            .map(|it| it.full_name.capacity() + it.descriptor.capacity())
            .sum::<usize>()
}

fn declaration_heap(value: &Option<Arc<Declaration>>) -> usize {
    value.as_ref().map_or(0, |it| std::mem::size_of::<Declaration>() + it.heap_bytes())
}

fn listed_objects_heap(value: &Option<Arc<ListedObjects>>) -> usize {
    value.as_ref().map_or(0, |it| {
        std::mem::size_of::<ListedObjects>()
            + stdx::heap::map_table_bytes::<(MdoType, String), ()>(it.by_key.len())
            + it.by_key.iter().map(|(_, name)| name.capacity()).sum::<usize>()
            + stdx::heap::vec_bytes::<(MdoType, String)>(it.entries.capacity())
            + it.entries.iter().map(|(_, name)| name.capacity()).sum::<usize>()
    })
}

/// `None` for a descriptor that could not be read.
#[salsa::tracked(lru = 2048, returns(clone), heap_size = declaration_heap)]
fn declaration_query(db: &dyn SourceDatabase, file: FileIdInput<'_>) -> Option<Arc<Declaration>> {
    let file = file.file_id(db);
    if db.file_is_unread(file) {
        return None;
    }
    Declaration::from_xml(db.file_text_ref(file)).map(Arc::new)
}

/// Objects listed in one `Configuration.xml` / `Configuration.mdo`, parsed once per file revision.
#[salsa::tracked(lru = 64, returns(clone), heap_size = listed_objects_heap)]
fn configuration_listed_objects_query(
    db: &dyn SourceDatabase,
    file: FileIdInput<'_>,
) -> Option<Arc<ListedObjects>> {
    let file = file.file_id(db);
    if db.file_is_unread(file) {
        return None;
    }
    let entries = configuration_listed_objects(db.file_text_ref(file))?;
    let by_key =
        entries.iter().map(|(kind, name)| (*kind, stdx::case::fold_lower_per_char(name))).collect();
    Some(Arc::new(ListedObjects { by_key, entries }))
}

/// One configuration the extension borrows from: its objects and its descriptor.
type BaseLayer = (MetadataListingInput, Option<FileId>);

/// Top-level kinds covered by `MetadataListingInput::entries` and `common_modules`.
///
/// shortcut: roles, subsystems, common attributes, defined types, services, event subscriptions,
/// and scheduled jobs are intentionally outside this check until their platform pairing rules are
/// verified.
fn is_compared_object_kind(kind: MdoType) -> bool {
    matches!(
        kind,
        MdoType::Catalog
            | MdoType::Document
            | MdoType::BusinessProcess
            | MdoType::Task
            | MdoType::ExchangePlan
            | MdoType::ChartOfCharacteristicTypes
            | MdoType::ChartOfCalculationTypes
            | MdoType::ChartOfAccounts
            | MdoType::DataProcessor
            | MdoType::Report
            | MdoType::Queue
            | MdoType::Enum
            | MdoType::Constant
            | MdoType::PaletteColor
            | MdoType::InformationRegister
            | MdoType::AccumulationRegister
            | MdoType::AccountingRegister
            | MdoType::CalculationRegister
            | MdoType::CommonModule
    )
}

/// Objects of the platform-verified scope (`entries` + `common_modules`).
fn listed_objects(
    db: &dyn RootDatabase,
    listing: MetadataListingInput,
) -> impl Iterator<Item = (MdoType, &str, FileId)> {
    let objects = listing.entries(db).iter().map(|it| (it.kind, it.name.as_str(), it.main));
    let modules = listing.common_modules(db).iter();
    objects.chain(modules.map(|it| (MdoType::CommonModule, it.name.as_str(), it.main)))
}

fn lookup_in_layer(
    db: &dyn RootDatabase,
    listing: MetadataListingInput,
    kind: MdoType,
    name: &str,
) -> Option<FileId> {
    if kind == MdoType::CommonModule {
        common_module_index(db, listing).lookup(name)
    } else {
        config_index(db, listing).lookup(kind, name).map(|ids| ids.main)
    }
}

#[allow(clippy::too_many_arguments, reason = "Salsa tracked query inputs for one extension root")]
#[salsa::tracked(lru = 16, returns(clone), heap_size = borrowed_objects_heap)]
fn borrowed_objects_query(
    db: &dyn RootDatabase,
    extension: MetadataListingInput,
    extension_descriptor: Option<FileId>,
    root: PathBuf,
    canonical_root: PathBuf,
    excluded_subroots: Vec<PathBuf>,
    layers: Vec<BaseLayer>,
    modules: SourceRootInput,
) -> Arc<BorrowedObjects> {
    let extension_roots = [root, canonical_root];
    let read = |file: FileId| declaration_query(db, FileIdInput::new(db, file));
    let listed_in = |descriptor: Option<FileId>| {
        descriptor
            .and_then(|file| configuration_listed_objects_query(db, FileIdInput::new(db, file)))
    };

    let mut result = BorrowedObjects::default();
    let mut found = Vec::new();
    let mut seen_in_extension: FxHashSet<(MdoType, String)> = FxHashSet::default();

    for (kind, name, main) in listed_objects(db, extension) {
        seen_in_extension.insert((kind, stdx::case::fold_lower_per_char(name)));
        let Some(borrowed) = read(main) else {
            result.unchecked.push(format!("{}.{name}", kind.russian_name()));
            continue;
        };
        seen_in_extension.insert((kind, stdx::case::fold_lower_per_char(&borrowed.name)));
        if borrowed.belonging != ObjectBelonging::Adopted {
            continue;
        }
        let full_name = format!("{}.{}", kind.russian_name(), borrowed.name);

        let mut declared = Vec::new();
        let mut incomplete = false;
        for (layer_listing, layer_descriptor) in &layers {
            if let Some(file) = lookup_in_layer(db, *layer_listing, kind, &borrowed.name) {
                match read(file) {
                    Some(decl) => declared.push(decl),
                    None => {
                        incomplete = true;
                        break;
                    }
                }
            } else if listed_in(*layer_descriptor)
                .is_none_or(|listed| listed.contains(kind, &borrowed.name))
            {
                incomplete = true;
                break;
            }
        }
        if incomplete {
            result.unchecked.push(full_name);
            continue;
        }

        let named: Vec<&Declaration> = declared
            .iter()
            .map(Arc::as_ref)
            .filter(|base| stdx::case::eq_ignore_case(&base.name, &borrowed.name))
            .collect();
        let renamed = named.is_empty().then(|| {
            declared
                .iter()
                .map(Arc::as_ref)
                .find(|base| {
                    base.belonging == ObjectBelonging::Own
                        && borrowed.extends.is_some()
                        && base.uuid == borrowed.extends
                })
                .map(|base| base.name.as_str())
        });
        let renamed = renamed.flatten();

        let mut problems = Vec::new();
        compare(&borrowed, &named, renamed, full_name, &mut problems);
        found.extend(problems.into_iter().map(|(name, problem)| (name, problem, main)));
    }

    if let Some(listed) = listed_in(extension_descriptor) {
        for (kind, name) in &listed.entries {
            if is_compared_object_kind(*kind)
                && !seen_in_extension.contains(&(*kind, stdx::case::fold_lower_per_char(name)))
            {
                result.unchecked.push(format!("{}.{name}", kind.russian_name()));
            }
        }
    }

    if !found.is_empty() {
        let bodies = extension_modules(db, &extension_roots, &excluded_subroots, modules);
        for (full_name, problem, main) in found {
            let descriptor = crate::get_file_path(db, main)
                .and_then(|path| relative_to(&path, &extension_roots))
                .unwrap_or_default();
            result.mismatches.push(BorrowedObjectMismatch {
                full_name,
                module: carrier(&bodies, &descriptor),
                descriptor: descriptor.to_string_lossy().replace('\\', "/"),
                problem,
            });
        }
    }
    result.unchecked.sort();
    result.unchecked.dedup();
    if !result.unchecked.is_empty() {
        tracing::warn!(
            extension = %extension_roots[0].display(),
            objects = ?result.unchecked,
            "borrowed objects were not compared with the base configuration",
        );
    }
    Arc::new(result)
}

/// Compare one borrowed declaration with the declarations of the same case-insensitive name across
/// the base configuration and dependency extensions, then its children with theirs.
///
/// Only `Own` declarations satisfy a borrowed declaration itself; `Adopted` declarations in
/// dependency extensions contribute their own added children only when they overlay a matched
/// target. Like the platform, a declaration that has no pair answers for its children.
fn compare(
    borrowed: &Declaration,
    declared: &[&Declaration],
    renamed_to: Option<&str>,
    full_name: String,
    problems: &mut Vec<(String, BorrowedObjectProblem)>,
) {
    let targets: Vec<&Declaration> =
        declared.iter().copied().filter(|base| base.belonging == ObjectBelonging::Own).collect();
    if targets.is_empty() {
        let renamed_to = renamed_to.map(str::to_owned);
        problems.push((full_name, BorrowedObjectProblem::Missing { renamed_to }));
        return;
    }
    let same_targets: Vec<&Declaration> = targets
        .into_iter()
        .filter(|base| match (borrowed.extends, base.uuid) {
            (Some(recorded), Some(actual)) => recorded == actual,
            _ => true,
        })
        .collect();
    let Some(first) = same_targets.first() else {
        problems.push((full_name, BorrowedObjectProblem::AnotherObject));
        return;
    };
    if same_targets.iter().all(|base| base.name != borrowed.name) {
        let base_name = first.name.clone();
        problems.push((full_name.clone(), BorrowedObjectProblem::LetterCase { base_name }));
    }

    let overlays = declared.iter().copied().filter(|candidate| {
        candidate.belonging == ObjectBelonging::Adopted
            && same_targets.iter().any(|target| match (candidate.extends, target.uuid) {
                (Some(ov), Some(tgt)) => ov == tgt,
                (None, _) => true,
                _ => false,
            })
    });
    let contributors: Vec<&Declaration> = same_targets.iter().copied().chain(overlays).collect();

    for (kind, child) in &borrowed.children {
        if child.belonging != ObjectBelonging::Adopted {
            continue;
        }
        let siblings = || {
            contributors
                .iter()
                .flat_map(|base| &base.children)
                .filter(|(other, _)| other == kind)
                .map(|(_, sibling)| sibling)
        };
        let named: Vec<_> = siblings()
            .filter(|sibling| stdx::case::eq_ignore_case(&sibling.name, &child.name))
            .collect();
        let renamed = siblings()
            .find(|sibling| {
                sibling.belonging == ObjectBelonging::Own
                    && child.extends.is_some()
                    && sibling.uuid == child.extends
            })
            .map(|sibling| sibling.name.as_str());
        let name = child_name(&full_name, *kind, &child.name);
        compare(child, &named, renamed, name, problems);
    }
}

fn child_name(owner: &str, kind: ChildKind, name: &str) -> String {
    format!("{owner}.{}.{name}", kind.russian_name())
}

fn relative_to(path: &Path, roots: &[PathBuf; 2]) -> Option<PathBuf> {
    roots.iter().find_map(|root| path.strip_prefix(root).ok()).map(Path::to_path_buf)
}

/// Readable modules owned directly by this extension (excluding nested registered roots), by their
/// path from its root.
fn extension_modules(
    db: &dyn RootDatabase,
    roots: &[PathBuf; 2],
    excluded_subroots: &[PathBuf],
    modules: SourceRootInput,
) -> Vec<(PathBuf, FileId)> {
    let files = modules.root(db).file_set();
    files
        .iter()
        .filter(|file| hir::is_bsl_source(files, *file) && !db.file_is_unread(*file))
        .filter_map(|file| {
            let path = files.path_for_file(&file)?;
            let raw = path.as_path();
            if excluded_subroots.iter().any(|sub| raw.starts_with(sub)) {
                return None;
            }
            Some((relative_to(raw, roots)?, file))
        })
        .collect()
}

/// The module that carries findings about `descriptor`: one of the object's own, its object
/// module first, otherwise the module closest to the extension root.
fn carrier(modules: &[(PathBuf, FileId)], descriptor: &Path) -> Option<FileId> {
    let edt = bsl_conventions::has_extension(descriptor, bsl_conventions::MDO_EXTENSION);
    let directory = match descriptor.parent() {
        Some(parent) if edt => parent.to_path_buf(),
        _ => descriptor.with_extension(""),
    };
    modules
        .iter()
        .min_by_key(|(path, _)| {
            let kind = crate::metadata::get_module_type_from_uri(&path.to_string_lossy());
            (
                !path.starts_with(&directory),
                path.components().count(),
                kind != Some(ModuleType::ObjectModule),
                path,
            )
        })
        .map(|(_, file)| *file)
}

impl RootDatabaseImpl {
    /// The comparison for the extension that owns `file_id`. `None` for a file of another root
    /// and for an extension opened without its base configuration.
    pub fn borrowed_objects_for_file(&self, file_id: FileId) -> Option<Arc<BorrowedObjects>> {
        let path = crate::get_file_path(self, file_id)?;
        let index = self.workspace_configs_snapshot().owner_of_path(&path)?;
        self.borrowed_objects_of(index, self.file_source_root_input(file_id).source_root_id(self))
    }

    /// The comparison for every extension of the project, by extension name.
    pub fn borrowed_objects(&self, modules: SourceRootId) -> Vec<(String, Arc<BorrowedObjects>)> {
        let snapshot = self.workspace_configs_snapshot();
        (0..snapshot.paths.len())
            .filter_map(|index| {
                let name = snapshot.paths[index].0.clone().unwrap_or_default();
                Some((name, self.borrowed_objects_of(index, modules)?))
            })
            .collect()
    }

    fn borrowed_objects_of(
        &self,
        index: usize,
        modules: SourceRootId,
    ) -> Option<Arc<BorrowedObjects>> {
        let snapshot = self.workspace_configs_snapshot();
        if snapshot.kinds.get(index) != Some(&RootKind::Extension)
            || !self.workspace_load_complete()
        {
            return None;
        }
        let base = snapshot.kinds.iter().position(|kind| *kind == RootKind::Base)?;
        let listing =
            |index: usize| self.metadata_listing(&snapshot.paths[index].1.to_string_lossy());
        let layers = std::iter::once(base)
            .chain(snapshot.closures[index].iter().copied())
            .map(|layer| {
                Some((listing(layer)?, self.configuration_descriptor(&snapshot.paths[layer].1)))
            })
            .collect::<Option<Vec<BaseLayer>>>()?;
        let root = snapshot.paths[index].1.clone();
        let canonical = snapshot.canonical_paths[index].clone();
        let mut excluded_subroots = Vec::new();
        for other in 0..snapshot.paths.len() {
            if other == index {
                continue;
            }
            for candidate in [&snapshot.paths[other].1, &snapshot.canonical_paths[other]] {
                if candidate != &root
                    && candidate != &canonical
                    && (candidate.starts_with(&root) || candidate.starts_with(&canonical))
                    && !excluded_subroots.contains(candidate)
                {
                    excluded_subroots.push(candidate.clone());
                }
            }
        }
        let extension_descriptor = self.configuration_descriptor(&root);
        let modules = self.try_source_root_input(modules)?;
        Some(borrowed_objects_query(
            self,
            listing(index)?,
            extension_descriptor,
            root,
            canonical,
            excluded_subroots,
            layers,
            modules,
        ))
    }

    fn configuration_descriptor(&self, root: &Path) -> Option<FileId> {
        let source = self.try_source_root_input(base_db::METADATA_SOURCE_ROOT)?;
        bsl_metadata::source_layout::header_candidates_for_root(root).into_iter().find_map(
            |(path, modes)| {
                let path = path.to_string_lossy().into_owned();
                base_db::resolve_vfs_path_ci_query(self, source, path, modes)
            },
        )
    }
}
