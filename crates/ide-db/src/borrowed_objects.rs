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
use rustc_hash::{FxHashMap, FxHashSet};
use vfs::FileId;

use crate::metadata::{MetadataListingInput, RootKind, WorkspaceConfigsSnapshot};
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

/// Per-layer `(kind, fold_lower_per_char(name)) -> FileId` index preserving colliding case
/// variants on case-sensitive file systems and matching `eq_ignore_case` normalization across all
/// object kinds including common modules.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct LayerFilesIndex {
    by_key: FxHashMap<(MdoType, String), Vec<FileId>>,
}

impl LayerFilesIndex {
    fn lookup(&self, kind: MdoType, name: &str) -> &[FileId] {
        self.by_key
            .get(&(kind, stdx::case::fold_lower_per_char(name)))
            .map_or(&[][..], Vec::as_slice)
    }
}

fn problem_heap(problem: &BorrowedObjectProblem) -> usize {
    match problem {
        BorrowedObjectProblem::Missing { renamed_to } => {
            renamed_to.as_ref().map_or(0, String::capacity)
        }
        BorrowedObjectProblem::AnotherObject => 0,
        BorrowedObjectProblem::LetterCase { base_name } => base_name.capacity(),
    }
}

fn borrowed_objects_heap(value: &Arc<BorrowedObjects>) -> usize {
    stdx::heap::vec_bytes::<BorrowedObjectMismatch>(value.mismatches.capacity())
        + stdx::heap::vec_bytes::<String>(value.unchecked.capacity())
        + value.unchecked.iter().map(String::capacity).sum::<usize>()
        + value
            .mismatches
            .iter()
            .map(|it| {
                it.full_name.capacity() + it.descriptor.capacity() + problem_heap(&it.problem)
            })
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

fn layer_files_index_heap(value: &Arc<LayerFilesIndex>) -> usize {
    stdx::heap::map_table_bytes::<(MdoType, String), Vec<FileId>>(value.by_key.len())
        + value
            .by_key
            .iter()
            .map(|((_, name), files)| {
                name.capacity() + stdx::heap::vec_bytes::<FileId>(files.capacity())
            })
            .sum::<usize>()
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

/// Structure-only per-layer file index tracked on `MetadataListingInput`, shared across all
/// extensions of the same base configuration and unaffected by XML content edits.
#[salsa::tracked(lru = 32, returns(ref), heap_size = layer_files_index_heap)]
fn layer_files_index_query(
    db: &dyn RootDatabase,
    listing: MetadataListingInput,
) -> Arc<LayerFilesIndex> {
    let mut by_key: FxHashMap<(MdoType, String), Vec<FileId>> = FxHashMap::default();
    for (kind, name, main) in listed_objects(db, listing) {
        by_key.entry((kind, stdx::case::fold_lower_per_char(name))).or_default().push(main);
    }
    Arc::new(LayerFilesIndex { by_key })
}

/// One configuration the extension borrows from: its objects, its descriptor, and the indices into
/// `layers` that this layer itself can borrow from (base plus its own transitive dependencies).
type BaseLayer = (MetadataListingInput, Option<FileId>, Vec<usize>);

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

    let layer_visible: Vec<&[usize]> =
        layers.iter().map(|(_, _, visible)| visible.as_slice()).collect();

    let mut result = BorrowedObjects::default();
    let mut found = Vec::new();
    let mut seen_in_extension: FxHashSet<(MdoType, String)> = FxHashSet::default();

    for (kind, name, main) in listed_objects(db, extension) {
        let Some(borrowed) = read(main) else {
            seen_in_extension.insert((kind, stdx::case::fold_lower_per_char(name)));
            result.unchecked.push(format!("{}.{name}", kind.russian_name()));
            continue;
        };
        seen_in_extension.insert((kind, stdx::case::fold_lower_per_char(&borrowed.name)));
        match borrowed.belonging {
            ObjectBelonging::Own => continue,
            ObjectBelonging::Unknown => {
                result.unchecked.push(format!("{}.{}", kind.russian_name(), borrowed.name));
                continue;
            }
            ObjectBelonging::Adopted => {}
        }
        let full_name = format!("{}.{}", kind.russian_name(), borrowed.name);

        let mut declared = Vec::new();
        let mut incomplete = false;
        for (layer_idx, (layer_listing, layer_descriptor, _)) in layers.iter().enumerate() {
            let files = layer_files_index_query(db, *layer_listing).lookup(kind, &borrowed.name);
            if !files.is_empty() {
                for &file in files {
                    match read(file) {
                        Some(decl) => declared.push((layer_idx, decl)),
                        None => {
                            incomplete = true;
                            break;
                        }
                    }
                }
                if incomplete {
                    break;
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

        let named: Vec<(usize, &Declaration)> = declared
            .iter()
            .filter(|(_, base)| stdx::case::eq_ignore_case(&base.name, &borrowed.name))
            .map(|(layer_idx, base)| (*layer_idx, base.as_ref()))
            .collect();
        let renamed = named.is_empty().then(|| {
            declared
                .iter()
                .map(|(_, base)| base.as_ref())
                .find(|base| {
                    base.belonging == ObjectBelonging::Own
                        && borrowed.extends.is_some()
                        && base.uuid == borrowed.extends
                })
                .map(|base| base.name.as_str())
        });
        let renamed = renamed.flatten();

        let mut problems = Vec::new();
        let mut unknown_belonging = false;
        compare(
            &borrowed,
            &named,
            &layer_visible,
            renamed,
            full_name.clone(),
            &mut problems,
            &mut unknown_belonging,
        );
        if unknown_belonging {
            result.unchecked.push(full_name);
        } else {
            found.extend(problems.into_iter().map(|(name, problem)| (name, problem, main)));
        }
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

#[derive(Clone, Copy)]
enum OverlayTarget {
    Unique(usize, usize),
    Ambiguous,
}

/// Resolution context scoped to one `declared` slice (so child comparisons under distinct
/// candidate parent targets never share memoized overlay resolutions).
struct SliceOverlayCtx<'a> {
    layer_visible: &'a [&'a [usize]],
    nameless_overlay_target: FxHashMap<(usize, usize), OverlayTarget>,
}

/// Compare one borrowed declaration with the declarations of the same case-insensitive name across
/// the base configuration and dependency extensions, then its children with theirs.
///
/// Only `Own` declarations satisfy a borrowed declaration itself; `Adopted` declarations in
/// dependency extensions contribute their own added children only when they overlay the specific
/// matched target. When multiple independent `Own` targets match by name (without a recorded
/// `ExtendedConfigurationObject`), each target is evaluated separately rather than merging their
/// children. Like the platform, a declaration that has no pair answers for its children.
fn compare(
    borrowed: &Declaration,
    declared: &[(usize, &Declaration)],
    layer_visible: &[&[usize]],
    renamed_to: Option<&str>,
    full_name: String,
    problems: &mut Vec<(String, BorrowedObjectProblem)>,
    unknown_belonging: &mut bool,
) {
    if declared.iter().any(|(_, base)| base.belonging == ObjectBelonging::Unknown) {
        *unknown_belonging = true;
        return;
    }
    let targets: Vec<(usize, &Declaration)> = declared
        .iter()
        .copied()
        .filter(|(_, base)| base.belonging == ObjectBelonging::Own)
        .collect();
    if targets.is_empty() {
        let renamed_to = renamed_to.map(str::to_owned);
        problems.push((full_name, BorrowedObjectProblem::Missing { renamed_to }));
        return;
    }
    let same_targets: Vec<(usize, &Declaration)> = targets
        .into_iter()
        .filter(|(_, base)| match (borrowed.extends, base.uuid) {
            (Some(recorded), Some(actual)) => recorded == actual,
            _ => true,
        })
        .collect();
    if same_targets.is_empty() {
        problems.push((full_name, BorrowedObjectProblem::AnotherObject));
        return;
    }

    let mut ctx = SliceOverlayCtx { layer_visible, nameless_overlay_target: FxHashMap::default() };

    if same_targets.len() == 1 {
        compare_against_target(
            borrowed,
            same_targets[0],
            declared,
            &mut ctx,
            full_name,
            problems,
            unknown_belonging,
        );
        return;
    }

    // Multiple independent `Own` targets matched by name without a disambiguating UUID:
    // evaluate each target with only its own overlays and keep the best single-target match.
    let mut best: Option<Vec<(String, BorrowedObjectProblem)>> = None;
    for target in same_targets {
        let mut candidate_problems = Vec::new();
        let mut candidate_unknown = false;
        compare_against_target(
            borrowed,
            target,
            declared,
            &mut ctx,
            full_name.clone(),
            &mut candidate_problems,
            &mut candidate_unknown,
        );
        if candidate_unknown {
            *unknown_belonging = true;
            return;
        }
        if candidate_problems.is_empty() {
            return;
        }
        if best.as_ref().is_none_or(|prev| candidate_problems.len() < prev.len()) {
            best = Some(candidate_problems);
        }
    }
    if let Some(best) = best {
        problems.extend(best);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OverlayMatch {
    Attach,
    Skip,
    Ambiguous,
}

fn resolve_nameless_overlay(
    (ov_layer, candidate): (usize, &Declaration),
    declared: &[(usize, &Declaration)],
    ctx: &mut SliceOverlayCtx<'_>,
) -> OverlayTarget {
    let key = (ov_layer, std::ptr::from_ref(candidate) as usize);
    if let Some(&cached) = ctx.nameless_overlay_target.get(&key) {
        return cached;
    }
    let visible_to_overlay = ctx.layer_visible[ov_layer];
    let visible_own: Vec<(usize, &Declaration)> = declared
        .iter()
        .copied()
        .filter(|&(decl_layer, decl)| {
            decl.belonging == ObjectBelonging::Own && visible_to_overlay.contains(&decl_layer)
        })
        .collect();
    let resolved = if visible_own.len() == 1 {
        OverlayTarget::Unique(visible_own[0].0, std::ptr::from_ref(visible_own[0].1) as usize)
    } else {
        // When the overlay omitted `ExtendedConfigurationObject` and its own layer sees
        // multiple same-named `Own` declarations, resolve it once against its own visible
        // layers: attach only if it uniquely matches one target, and otherwise mark ambiguous.
        let visible_declared: Vec<(usize, &Declaration)> = declared
            .iter()
            .copied()
            .filter(|&(decl_layer, _)| visible_to_overlay.contains(&decl_layer))
            .collect();
        let mut unique_match: Option<(usize, usize)> = None;
        let mut clean_matches = 0usize;
        let mut indeterminate = false;
        for &(vis_layer, vis_decl) in &visible_own {
            let mut problems = Vec::new();
            let mut unknown = false;
            compare_against_target(
                candidate,
                (vis_layer, vis_decl),
                &visible_declared,
                ctx,
                String::new(),
                &mut problems,
                &mut unknown,
            );
            if unknown {
                indeterminate = true;
                break;
            }
            if problems.is_empty() {
                clean_matches += 1;
                unique_match = Some((vis_layer, std::ptr::from_ref(vis_decl) as usize));
            }
        }
        match (indeterminate, clean_matches, unique_match) {
            (false, 1, Some((layer, ptr))) => OverlayTarget::Unique(layer, ptr),
            _ => OverlayTarget::Ambiguous,
        }
    };
    ctx.nameless_overlay_target.insert(key, resolved);
    resolved
}

fn overlay_matches_target(
    (ov_layer, candidate): (usize, &Declaration),
    (target_layer, target): (usize, &Declaration),
    declared: &[(usize, &Declaration)],
    ctx: &mut SliceOverlayCtx<'_>,
) -> OverlayMatch {
    match (candidate.extends, target.uuid) {
        (Some(ov), Some(tgt)) => {
            if ov == tgt {
                OverlayMatch::Attach
            } else {
                OverlayMatch::Skip
            }
        }
        (Some(_), None) => OverlayMatch::Skip,
        (None, _) => match resolve_nameless_overlay((ov_layer, candidate), declared, ctx) {
            OverlayTarget::Unique(layer, ptr)
                if layer == target_layer && ptr == std::ptr::from_ref(target) as usize =>
            {
                OverlayMatch::Attach
            }
            OverlayTarget::Unique(_, _) => OverlayMatch::Skip,
            OverlayTarget::Ambiguous => OverlayMatch::Ambiguous,
        },
    }
}

fn compare_children(
    borrowed: &Declaration,
    contributors: &[(usize, &Declaration)],
    layer_visible: &[&[usize]],
    full_name: &str,
    problems: &mut Vec<(String, BorrowedObjectProblem)>,
    unknown_belonging: &mut bool,
) {
    for (kind, child) in &borrowed.children {
        match child.belonging {
            ObjectBelonging::Own => continue,
            ObjectBelonging::Unknown => {
                *unknown_belonging = true;
                return;
            }
            ObjectBelonging::Adopted => {}
        }
        let siblings = || {
            contributors.iter().flat_map(|&(layer_idx, base)| {
                base.children
                    .iter()
                    .filter(|(other, _)| other == kind)
                    .map(move |(_, sibling)| (layer_idx, sibling))
            })
        };
        let named: Vec<_> = siblings()
            .filter(|(_, sibling)| stdx::case::eq_ignore_case(&sibling.name, &child.name))
            .collect();
        let renamed = siblings()
            .map(|(_, sibling)| sibling)
            .find(|sibling| {
                sibling.belonging == ObjectBelonging::Own
                    && child.extends.is_some()
                    && sibling.uuid == child.extends
            })
            .map(|sibling| sibling.name.as_str());
        let name = child_name(full_name, *kind, &child.name);
        compare(child, &named, layer_visible, renamed, name, problems, unknown_belonging);
        if *unknown_belonging {
            return;
        }
    }
}

fn compare_against_target(
    borrowed: &Declaration,
    (target_layer, target): (usize, &Declaration),
    declared: &[(usize, &Declaration)],
    ctx: &mut SliceOverlayCtx<'_>,
    full_name: String,
    problems: &mut Vec<(String, BorrowedObjectProblem)>,
    unknown_belonging: &mut bool,
) {
    if target.name != borrowed.name {
        let base_name = target.name.clone();
        problems.push((full_name.clone(), BorrowedObjectProblem::LetterCase { base_name }));
    }

    if !borrowed.children.iter().any(|(_, child)| child.belonging != ObjectBelonging::Own) {
        return;
    }

    let mut contributors: Vec<(usize, &Declaration)> = vec![(target_layer, target)];
    let mut ambiguous_overlays: Vec<(usize, &Declaration)> = Vec::new();
    for &(ov_layer, candidate) in declared {
        if candidate.belonging != ObjectBelonging::Adopted
            || candidate.children.is_empty()
            || !ctx.layer_visible[ov_layer].contains(&target_layer)
        {
            continue;
        }
        match overlay_matches_target((ov_layer, candidate), (target_layer, target), declared, ctx) {
            OverlayMatch::Attach => contributors.push((ov_layer, candidate)),
            OverlayMatch::Skip => {}
            OverlayMatch::Ambiguous => ambiguous_overlays.push((ov_layer, candidate)),
        }
    }

    let mut child_problems = Vec::new();
    compare_children(
        borrowed,
        &contributors,
        ctx.layer_visible,
        &full_name,
        &mut child_problems,
        unknown_belonging,
    );
    if *unknown_belonging {
        return;
    }
    if !child_problems.is_empty() && !ambiguous_overlays.is_empty() {
        // Re-evaluate children with ambiguous overlays provisionally attached: if that changes
        // the outcome (or becomes indeterminate), the missing declaration may actually come from
        // an ambiguous overlay, so report unchecked instead of a false mismatch.
        contributors.extend(ambiguous_overlays);
        let mut alt_problems = Vec::new();
        let mut alt_unknown = false;
        compare_children(
            borrowed,
            &contributors,
            ctx.layer_visible,
            &full_name,
            &mut alt_problems,
            &mut alt_unknown,
        );
        if alt_unknown || alt_problems != child_problems {
            *unknown_belonging = true;
            return;
        }
    }
    problems.extend(child_problems);
}

fn child_name(owner: &str, kind: ChildKind, name: &str) -> String {
    format!("{owner}.{}.{name}", kind.russian_name())
}

fn relative_to(path: &Path, roots: &[PathBuf; 2]) -> Option<PathBuf> {
    roots.iter().find_map(|root| path.strip_prefix(root).ok()).map(Path::to_path_buf)
}

/// Readable project modules owned directly by this extension (excluding detached editor buffers
/// and nested registered roots), by their path from its root. `excluded_subroots` holds nested
/// root paths relative to this extension's root or canonical root, so modules walked through a
/// root symlink alias are excluded consistently with `owner_of_path_resolving_root_aliases`.
fn extension_modules(
    db: &dyn RootDatabase,
    roots: &[PathBuf; 2],
    excluded_subroots: &[PathBuf],
    modules: SourceRootInput,
) -> Vec<(PathBuf, FileId)> {
    let source_root = modules.root(db);
    let files = source_root.file_set();
    source_root
        .iter()
        .filter(|file| hir::is_bsl_source(files, *file))
        .filter_map(|file| {
            let path = files.path_for_file(&file)?;
            let relative = relative_to(path.as_path(), roots)?;
            if excluded_subroots.iter().any(|sub| relative.starts_with(sub)) {
                return None;
            }
            // Check `file_is_unread` only for modules inside this extension so the query does not
            // depend on LOW-durability revisions of unrelated base-configuration BSL files.
            (!db.file_is_unread(file)).then_some((relative, file))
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

/// Resolve the owning root slot for `path`, re-spelling any matched symlinked root prefix to its
/// canonical root path so a path walked through an enclosing symlinked root (`alias/inner/M.bsl`)
/// still resolves to a nested registered root (`ext/inner`) without following symlinks inside the
/// target root (such as a symlinked `.bsl` file or subdirectory).
fn owner_of_path_resolving_root_aliases(
    snapshot: &WorkspaceConfigsSnapshot,
    path: &Path,
) -> Option<usize> {
    let mut current = std::borrow::Cow::Borrowed(path);
    let mut owner = snapshot.owner_of_path(&current)?;
    for _ in 0..snapshot.paths.len() {
        let configured = &snapshot.paths[owner].1;
        let canonical = &snapshot.canonical_paths[owner];
        if configured == canonical {
            break;
        }
        let Ok(suffix) = current.strip_prefix(configured) else {
            break;
        };
        let respelled = canonical.join(suffix);
        let Some(next) = snapshot.owner_of_path(&respelled) else {
            break;
        };
        if next == owner {
            break;
        }
        current = std::borrow::Cow::Owned(respelled);
        owner = next;
    }
    Some(owner)
}

impl RootDatabaseImpl {
    /// The comparison for the extension that owns `file_id`. `None` for a file of another root
    /// and for an extension opened without its base configuration.
    pub fn borrowed_objects_for_file(&self, file_id: FileId) -> Option<Arc<BorrowedObjects>> {
        let path = crate::get_file_path(self, file_id)?;
        let snapshot = self.workspace_configs_snapshot();
        let index = owner_of_path_resolving_root_aliases(&snapshot, &path)?;
        self.borrowed_objects_of(index, self.file_source_root_input(file_id).source_root_id(self))
    }

    /// The comparison for every extension of the project, by extension name.
    pub fn borrowed_objects(&self, modules: SourceRootId) -> Vec<(String, Arc<BorrowedObjects>)> {
        let snapshot = self.workspace_configs_snapshot();
        self.borrowed_objects_for_indices(&snapshot, 0..snapshot.paths.len(), modules)
    }

    /// The comparison for extensions owning any of `paths` (optionally intersected with
    /// `allowed_roots`), in workspace configuration order.
    pub fn borrowed_objects_for_paths<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a Path>,
        allowed_roots: Option<&[PathBuf]>,
        modules: SourceRootId,
    ) -> Vec<(String, Arc<BorrowedObjects>)> {
        let snapshot = self.workspace_configs_snapshot();
        let allowed = allowed_roots.map(|roots| {
            let mut mask = vec![false; snapshot.paths.len()];
            for root in roots {
                if let Some(index) = owner_of_path_resolving_root_aliases(&snapshot, root) {
                    if snapshot.kinds.get(index) == Some(&RootKind::Extension) {
                        mask[index] = true;
                    }
                }
            }
            mask
        });
        let mut selected = vec![false; snapshot.paths.len()];
        for path in paths {
            if let Some(index) = owner_of_path_resolving_root_aliases(&snapshot, path) {
                if snapshot.kinds.get(index) == Some(&RootKind::Extension)
                    && allowed.as_ref().is_none_or(|mask| mask[index])
                {
                    selected[index] = true;
                }
            }
        }
        self.borrowed_objects_for_indices(
            &snapshot,
            (0..snapshot.paths.len()).filter(|&index| selected[index]),
            modules,
        )
    }

    fn borrowed_objects_for_indices(
        &self,
        snapshot: &WorkspaceConfigsSnapshot,
        indices: impl IntoIterator<Item = usize>,
        modules: SourceRootId,
    ) -> Vec<(String, Arc<BorrowedObjects>)> {
        indices
            .into_iter()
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
        let layer_roots: Vec<usize> = std::iter::once(base)
            .chain(snapshot.closures[index].iter().copied().filter(|&dep| dep != base))
            .collect();
        let layers = layer_roots
            .iter()
            .enumerate()
            .map(|(layer_idx, &root_idx)| {
                let visible = if layer_idx == 0 {
                    Vec::new()
                } else {
                    let dep_closure = &snapshot.closures[root_idx];
                    layer_roots
                        .iter()
                        .enumerate()
                        .filter(|&(other_layer, &other_root)| {
                            other_layer != layer_idx
                                && (other_layer == 0 || dep_closure.contains(&other_root))
                        })
                        .map(|(other_layer, _)| other_layer)
                        .collect()
                };
                Some((
                    listing(root_idx)?,
                    self.configuration_descriptor(&snapshot, &snapshot.paths[root_idx].1),
                    visible,
                ))
            })
            .collect::<Option<Vec<BaseLayer>>>()?;
        let root = snapshot.paths[index].1.clone();
        let canonical = snapshot.canonical_paths[index].clone();
        let own_roots = [root.clone(), canonical.clone()];
        let mut excluded_subroots = Vec::new();
        for other in 0..snapshot.paths.len() {
            if other == index {
                continue;
            }
            for candidate in [&snapshot.paths[other].1, &snapshot.canonical_paths[other]] {
                if let Some(rel) = relative_to(candidate, &own_roots) {
                    if !rel.as_os_str().is_empty() && !excluded_subroots.contains(&rel) {
                        excluded_subroots.push(rel);
                    }
                }
            }
        }
        let extension_descriptor = self.configuration_descriptor(&snapshot, &root);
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

    fn configuration_descriptor(
        &self,
        snapshot: &WorkspaceConfigsSnapshot,
        root: &Path,
    ) -> Option<FileId> {
        let source = self.try_source_root_input(base_db::METADATA_SOURCE_ROOT)?;
        crate::vfs_helpers::root_path_candidates(Some(snapshot), root).into_iter().find_map(
            |candidate_root| {
                bsl_metadata::source_layout::header_candidates_for_root(candidate_root)
                    .into_iter()
                    .find_map(|(path, modes)| {
                        let path = path.to_string_lossy().into_owned();
                        base_db::resolve_vfs_path_ci_query(self, source, path, modes)
                    })
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_nameless_overlay_chain_stays_polynomial() {
        let id1 = bsl_metadata::Uuid::from_u128(1);
        let id2 = bsl_metadata::Uuid::from_u128(2);
        let attr = |name: &str, belonging, uuid, extends| Declaration {
            name: name.into(),
            uuid,
            belonging,
            extends,
            children: Vec::new(),
        };
        let parent = |name: &str, belonging, uuid, extends, children| Declaration {
            name: name.into(),
            uuid,
            belonging,
            extends,
            children,
        };

        // Leaf chain: 2 Own + 25 nameless Adopted overlays.
        let mut leaf_decls = vec![
            attr("Цена", ObjectBelonging::Own, Some(id1), None),
            attr("Цена", ObjectBelonging::Own, Some(id2), None),
        ];
        leaf_decls.extend((2..27).map(|_| attr("Цена", ObjectBelonging::Adopted, None, None)));
        let declared: Vec<_> = leaf_decls.iter().enumerate().collect();
        let vis: Vec<Vec<usize>> = (0..27).map(|i| (0..i).collect()).collect();
        let layers: Vec<_> = vis.iter().map(Vec::as_slice).collect();
        let mut problems = Vec::new();
        let mut unknown = false;
        compare(
            &attr("Цена", ObjectBelonging::Adopted, None, Some(id1)),
            &declared,
            &layers,
            None,
            "Цена".into(),
            &mut problems,
            &mut unknown,
        );
        assert!(problems.is_empty() && !unknown);

        // Non-leaf chain with borrowed child across 25 nameless Adopted overlays:
        // each overlay resolves at most once via `SliceOverlayCtx::nameless_overlay_target`.
        let mut nonleaf_decls = vec![
            parent(
                "Товары",
                ObjectBelonging::Own,
                Some(id1),
                None,
                vec![(ChildKind::Attribute, attr("Цена", ObjectBelonging::Own, Some(id1), None))],
            ),
            parent("Товары", ObjectBelonging::Own, Some(id2), None, Vec::new()),
        ];
        nonleaf_decls.extend((2..27).map(|i| {
            parent(
                "Товары",
                ObjectBelonging::Adopted,
                None,
                None,
                vec![
                    (ChildKind::Attribute, attr("Цена", ObjectBelonging::Adopted, None, Some(id1))),
                    (
                        ChildKind::Attribute,
                        attr(&format!("Доп{i}"), ObjectBelonging::Own, None, None),
                    ),
                ],
            )
        }));
        let declared: Vec<_> = nonleaf_decls.iter().enumerate().collect();
        let mut ctx = SliceOverlayCtx {
            layer_visible: &layers,
            nameless_overlay_target: FxHashMap::default(),
        };
        let borrowed = parent(
            "Товары",
            ObjectBelonging::Adopted,
            None,
            Some(id1),
            vec![(ChildKind::Attribute, attr("Цена", ObjectBelonging::Adopted, None, Some(id1)))],
        );
        compare_against_target(
            &borrowed,
            declared[0],
            &declared,
            &mut ctx,
            "Товары".into(),
            &mut problems,
            &mut unknown,
        );
        assert!(problems.is_empty() && !unknown);
        assert_eq!(ctx.nameless_overlay_target.len(), 25);

        // An ambiguous parent overlay that completes a non-first candidate child target must
        // yield `unknown_belonging` rather than committing to the first candidate's error.
        use ObjectBelonging::{Adopted, Own};
        let section = |belonging, attrs: &[(&str, ObjectBelonging)]| {
            parent(
                "Товары",
                belonging,
                None,
                None,
                attrs
                    .iter()
                    .map(|&(name, b)| (ChildKind::Attribute, attr(name, b, None, None)))
                    .collect(),
            )
        };
        let doc = |belonging, uuid, extends, ts| {
            parent("Заявка", belonging, uuid, extends, vec![(ChildKind::TabularSection, ts)])
        };
        let ds = [
            doc(Own, Some(id1), None, section(Own, &[("Цена", Own)])),
            doc(Adopted, None, Some(id1), section(Own, &[("Сумма", Own)])),
            doc(Own, Some(id2), None, section(Own, &[("Сумма", Own)])),
            doc(Adopted, None, None, section(Adopted, &[("Сумма", Adopted), ("Цена", Own)])),
        ];
        let req = doc(
            Adopted,
            None,
            Some(id1),
            section(Adopted, &[("Цена", Adopted), ("Сумма", Adopted)]),
        );
        let mut p = Vec::new();
        let mut unknown = false;
        compare(
            &req,
            &ds.iter().enumerate().collect::<Vec<_>>(),
            &[&[], &[0], &[0], &[0, 1, 2]],
            None,
            "Документ.Заявка".into(),
            &mut p,
            &mut unknown,
        );
        assert!(unknown && p.is_empty(), "{unknown} {p:?}");
    }
}
