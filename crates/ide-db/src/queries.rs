use std::sync::Arc;

use base_db::FileIdInput;
use bsl_metadata::traits::MdObject;
use hir::{MethodKey, ModuleId, NotifyCandidate};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    metadata::{intern_configuration_path, ConfigurationPathInput},
    RootDatabase,
};

pub use crate::metadata::load_configuration;

/// `heap_size` estimators wired into Salsa's `memory_usage` report. Each returns an
/// approximate live-heap byte count for the query's memoised output (hashbrown
/// table capacity derived from length at load factor 7/8, owned `Vec` payloads
/// summed). Accessor queries that return a clone of an `Arc` already owned by a
/// module-level query report zero, so the shared payload is counted exactly once.
pub(crate) mod heap_estimate {
    use std::sync::Arc;

    use super::{ModuleCyclomatic, ModuleHirMetrics};

    /// Heap of a `Vec` backing store holding `len` elements (spare capacity ignored).
    pub(crate) fn vec_bytes<T>(len: usize) -> usize {
        len * std::mem::size_of::<T>()
    }

    /// Approximate live bytes of an `FxHashMap`/hashbrown table with `len` entries
    /// of `(K, V)`: one control byte plus the `(K, V)` slot per bucket, bucket count
    /// grown to the next power of two above `len / (7/8)`.
    pub(crate) fn map_table_bytes<K, V>(len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        let cap = (len * 8 / 7 + 1).checked_next_power_of_two().unwrap_or(len);
        cap.saturating_mul(std::mem::size_of::<K>() + std::mem::size_of::<V>() + 1)
    }

    pub(super) fn cfg_heap(v: &Arc<hir::cfg::ControlFlowGraph>) -> usize {
        v.estimated_heap()
    }

    pub(super) fn module_level_cfg_heap(v: &Arc<hir::cfg::ControlFlowGraph>) -> usize {
        v.estimated_heap()
    }

    pub(super) fn body_events_heap(v: &Arc<hir::BodyEvents>) -> usize {
        v.estimated_heap()
    }

    pub(super) fn module_code_body_events_heap(v: &Option<Arc<hir::BodyEvents>>) -> usize {
        v.as_ref().map_or(0, |events| events.estimated_heap())
    }

    /// The result shares its `Body` with the lowering memo and its events with
    /// the events memo, and its own estimate leaves both out.
    pub(super) fn reaching_defs_heap(
        v: &Option<Arc<hir::dataflow::reaching_defs::ReachingDefsResult>>,
    ) -> usize {
        v.as_ref().map_or(0, |r| r.estimated_heap())
    }

    pub(super) fn path_terminates_heap(
        v: &Option<Arc<hir::dataflow::path_terminates::PathTerminatesResult>>,
    ) -> usize {
        v.as_ref().map_or(0, |r| r.estimated_heap())
    }

    pub(super) fn line_index_heap(v: &Arc<line_index::LineIndex>) -> usize {
        v.estimated_heap()
    }

    /// Per-method payloads are owned by `method_hir_metrics_query`; the file
    /// view counts its table and the module-code metrics it owns.
    pub(super) fn module_hir_metrics_heap(v: &Arc<ModuleHirMetrics>) -> usize {
        let mut bytes =
            map_table_bytes::<hir::MethodKey, Arc<hir::metrics::HirMethodMetrics>>(v.methods.len());
        if let Some(hm) = &v.module_code {
            bytes += std::mem::size_of::<hir::metrics::HirMethodMetrics>()
                + vec_bytes::<hir::metrics::ConditionMetrics>(hm.if_conditions.len())
                + vec_bytes::<hir::metrics::NestingLeafMetrics>(hm.nesting_leaves.len());
        }
        bytes
    }

    pub(super) fn hir_metrics_heap(v: &Arc<hir::metrics::HirMethodMetrics>) -> usize {
        std::mem::size_of::<hir::metrics::HirMethodMetrics>()
            + vec_bytes::<hir::metrics::ConditionMetrics>(v.if_conditions.len())
            + vec_bytes::<hir::metrics::NestingLeafMetrics>(v.nesting_leaves.len())
    }

    pub(super) fn recursive_methods_heap(v: &Arc<rustc_hash::FxHashSet<hir::MethodKey>>) -> usize {
        map_table_bytes::<hir::MethodKey, ()>(v.len())
    }

    pub(super) fn module_cyclomatic_heap(v: &Arc<ModuleCyclomatic>) -> usize {
        map_table_bytes::<hir::MethodKey, u32>(v.methods.len())
    }

    pub(super) fn module_metadata_heap(v: &Arc<hir::ModuleMetadata>) -> usize {
        std::mem::size_of::<hir::ModuleMetadata>() + v.estimated_heap_size()
    }

    pub(super) fn notify_foreign_methods_heap(v: &Arc<super::NotifyForeignMethods>) -> usize {
        std::mem::size_of::<super::NotifyForeignMethods>()
            + map_table_bytes::<vfs::FileId, Box<[hir::MethodKey]>>(v.by_target.len())
            + v.by_target
                .values()
                .map(|keys| vec_bytes::<hir::MethodKey>(keys.len()))
                .sum::<usize>()
    }

    pub(super) fn notify_foreign_protected_methods_heap(
        v: &Arc<super::NotifyForeignProtectedMethods>,
    ) -> usize {
        std::mem::size_of::<super::NotifyForeignProtectedMethods>()
            + vec_bytes::<hir::MethodKey>(v.keys.len())
    }
}

pub fn configuration_path_for_file<'db>(
    db: &'db dyn RootDatabase,
    file_id: vfs::FileId,
) -> Option<ConfigurationPathInput<'db>> {
    configuration_path_for_file_query(db, FileIdInput::new(db, file_id))
}

/// The configuration root of a file, found by walking its directory chain on
/// disk (`CommonModules/` or `Configuration.xml`). Memoised per file: the walk
/// lists directories — a common-modules folder of thousands of entries on a
/// large configuration — and the per-method diagnostics ask for it once per
/// body. The memo follows the file's source root and the configuration
/// revisions; a root that appears on disk without any registration is seen
/// on the next revision of those inputs, not on the next request.
#[salsa::tracked(heap_size = stdx::heap::zero, returns(copy))]
fn configuration_path_for_file_query<'db>(
    db: &'db dyn RootDatabase,
    file_id_input: FileIdInput<'db>,
) -> Option<ConfigurationPathInput<'db>> {
    let file_id = file_id_input.file_id(db);
    let file_path = crate::vfs_helpers::get_file_path(db, file_id)?;
    let config_root = crate::vfs_helpers::find_configuration_root(db, &file_path)?;
    Some(intern_configuration_path(
        db,
        &config_root.to_string_lossy(),
        db.config_root_revision_for_path(&file_path),
    ))
}

/// Resolve the constructed base-module candidate: exactly first, then with the
/// module-path grammar's per-component case policy — the candidate carries the
/// EXTENSION's spelling of the conventional segments, while the base file may
/// spell them differently. Name positions stay exact (НУ-2).
fn resolve_pair_candidate(
    db: &dyn RootDatabase,
    source_root: base_db::SourceRootId,
    roots: &[(Option<String>, std::path::PathBuf)],
    base_path: &std::path::Path,
) -> Option<vfs::FileId> {
    let candidate = base_path.to_string_lossy().into_owned();
    let base_root = roots.iter().find_map(|(label, p)| label.is_none().then_some(p))?;
    let modes = base_path
        .strip_prefix(base_root)
        .ok()
        .and_then(|rel| hir::module_path_segment_modes(&rel.to_string_lossy()))
        .unwrap_or_default();
    base_db::resolve_vfs_path_ci_query(db, db.source_root_input(source_root), candidate, &modes)
}

/// The effective `&ИзменениеИКонтроль` module identity for an extension module file, or
/// `None` when the file is not an extension module, has no resolvable base counterpart, or
/// carries no usable change-and-validate splice (in which case ordinary analysis applies).
///
/// Pairing is path-structural via [`hir::pair_base_module_path`] over `all_config_paths`
/// (base root is the unlabelled entry); the candidate base path is resolved to a `FileId`
/// in the extension file's own source root. The final gate is
/// [`hir::effective_module_text`] being `Some`, so callers can construct an
/// `EffectiveModuleId` from the result and trust it routes to merged data rather than
/// silently re-deriving the base module under an effective key.
pub fn effective_target<'db>(
    db: &'db dyn RootDatabase,
    ext_file: vfs::FileId,
) -> Option<hir::EffectiveModuleId<'db>> {
    let ext_path = crate::vfs_helpers::get_file_path(db, ext_file)?;
    // Pairing is a relation between an extension and the base; an external
    // object's file never pairs, whatever relative path it happens to have.
    let roots = db.designer_config_paths();
    let base_path = pair_base_module_path_for_db(db, &roots, &ext_path)?;

    let source_root = db.file_source_root_input(ext_file).source_root_id(db);
    let base_file = resolve_pair_candidate(db, source_root, &roots, &base_path)?;

    let eid = hir::EffectiveModuleId::new(db, base_file, ext_file);
    hir::effective_module_text(db, eid)?;
    Some(eid)
}

/// The *weaving* module identity for an extension module file, or `None` when the file
/// has no resolvable base counterpart. Unlike [`effective_target`] this does NOT require
/// an `&ИзменениеИКонтроль` splice: weaving (`&Вместо` / `&Перед` / `&После`) applies to
/// any extension module paired to an existing base, so the only gate is that a distinct
/// base file resolves.
///
/// Pairing is path-structural via [`hir::pair_base_module_path`] over `all_config_paths`
/// (base root is the unlabelled entry); the candidate base path is resolved to a `FileId`
/// in the extension file's own source root. Returns `None` when the resolved base file is
/// the extension file itself (no cross-module fallback to add).
pub fn weaving_target<'db>(
    db: &'db dyn RootDatabase,
    ext_file: vfs::FileId,
) -> Option<hir::WeavingModuleId<'db>> {
    let ext_path = crate::vfs_helpers::get_file_path(db, ext_file)?;
    let roots = db.designer_config_paths();
    let base_path = pair_base_module_path_for_db(db, &roots, &ext_path)?;

    let source_root = db.file_source_root_input(ext_file).source_root_id(db);
    let base_file = resolve_pair_candidate(db, source_root, &roots, &base_path)?;

    if base_file == ext_file {
        return None;
    }

    Some(hir::WeavingModuleId::new(db, ext_file, base_file))
}

/// Derive a canonical→walked prefix alias from the recorded walked spelling of a
/// module file, covering sibling metadata files (form XML, descriptors) reached by
/// building paths from the canonical module path.
fn walked_prefix_alias_for_file(
    db: &dyn RootDatabase,
    file_path: &std::path::Path,
) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let snapshot = db.frozen_file_content_snapshot()?;
    let walked =
        snapshot.disk_alias(file_path).or_else(|| snapshot.derived_disk_alias(file_path))?;
    if walked == file_path {
        return None;
    }
    let canonical_components: Vec<_> = file_path.components().collect();
    let walked_components: Vec<_> = walked.components().collect();
    let mut common = 0usize;
    while common < canonical_components.len().min(walked_components.len())
        && canonical_components[canonical_components.len() - 1 - common]
            == walked_components[walked_components.len() - 1 - common]
    {
        common += 1;
    }
    let (canonical_prefix, walked_prefix): (std::path::PathBuf, std::path::PathBuf) = if common == 0
    {
        (file_path.to_path_buf(), walked.clone())
    } else {
        (
            canonical_components[..canonical_components.len() - common].iter().collect(),
            walked_components[..walked_components.len() - common].iter().collect(),
        )
    };
    if canonical_prefix.as_os_str().is_empty()
        || walked_prefix.as_os_str().is_empty()
        || canonical_prefix == walked_prefix
    {
        return Some((file_path.to_path_buf(), walked));
    }
    Some((canonical_prefix, walked_prefix))
}

#[salsa::tracked(
    eviction(policy = sieve, capacity = 512),
    heap_size = heap_estimate::module_metadata_heap,
    returns(clone)
)]
pub fn module_metadata_query<'db>(
    db: &'db dyn RootDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<hir::ModuleMetadata> {
    let _span = tracing::info_span!("module_metadata", ?file_id_input).entered();
    crate::metadata::with_db_cancel_hook(db, || {
        let file_id = file_id_input.file_id(db);

        let file_path = match crate::vfs_helpers::get_file_path(db, file_id) {
            Some(path) => path,
            None => {
                tracing::debug!("Could not determine file path for metadata");
                return Arc::new(hir::ModuleMetadata::unknown(bsl_metadata::ModuleType::Unknown));
            }
        };

        let _walked_alias =
            base_db::with_thread_path_aliases(walked_prefix_alias_for_file(db, &file_path));
        let exclusions = crate::metadata::WorkspaceConfigsInput::try_get(db)
            .map(|input| input.snapshot(db).source_exclusions.clone())
            .unwrap_or_default();
        let scoped = bsl_metadata::ScopedFs::new(&exclusions);
        let fast_type = crate::metadata::get_module_type_from_uri(&file_path.to_string_lossy())
            .unwrap_or(bsl_metadata::ModuleType::Unknown);

        match fast_type {
            bsl_metadata::ModuleType::HTTPServiceModule => {
                if let Some(http_service) = db.http_service_for_file_id(file_id) {
                    let mut metadata = hir::ModuleMetadata::unknown(fast_type);
                    metadata.http_service = Some(http_service);
                    return Arc::new(metadata);
                }
            }
            bsl_metadata::ModuleType::WebServiceModule => {
                if let Some(web_service) = db.web_service_for_file_id(file_id) {
                    let mut metadata = hir::ModuleMetadata::unknown(fast_type);
                    metadata.web_service = Some(web_service);
                    return Arc::new(metadata);
                }
            }
            _ => {}
        }

        // Resolve via `get_configuration` (an object-safe `RootDatabase` method) rather
        // than the free `load_configuration` query, so the build-scoped config cache is
        // consulted and the configuration is not reloaded per batch database. The LSP
        // database has no cache attached and falls through to the salsa query.
        let (mut metadata, configuration) = if let Some(source) = db.source_module_metadata(file_id)
        {
            (source, None)
        } else {
            let configuration = db.get_configuration(file_id);
            let metadata = crate::metadata::build_module_metadata_for_db(
                db,
                &file_path,
                configuration.as_deref(),
                &scoped,
            );
            (metadata, configuration)
        };

        // `get_configuration` selects the raw config root that owns this path. For a
        // common module body in an extension that leaves the adopted metadata at its
        // overlay defaults (for example omitted ReturnValuesReuse). Resolve the owner
        // by its name through this file's visibility chain so module-level consumers
        // receive the same effective metadata as per-name lookups and object resolvers.
        if metadata.module_type == bsl_metadata::ModuleType::CommonModule {
            let raw_module =
                metadata.common_module.clone().or_else(|| db.common_module_for_file_id(file_id));
            if let Some(raw_module) = raw_module {
                if let Some(effective) = db.resolve_common_module(file_id, raw_module.name()) {
                    metadata.execution_context = Some(hir::compute_execution_context(&effective));
                    metadata.common_module = Some(effective);
                }
            }
        }

        if let (Some(config), Some((root, canonical, kind))) =
            (configuration.as_deref(), db.external_root_of_path(&file_path))
        {
            let exclusions = crate::metadata::WorkspaceConfigsInput::try_get(db)
                .map(|input| input.snapshot(db).source_exclusions.clone())
                .unwrap_or_default();
            let scoped = bsl_metadata::ScopedFs::new(&exclusions);
            crate::metadata::attach_external_owner(
                &mut metadata,
                &file_path,
                &root,
                &canonical,
                kind,
                config,
                &scoped,
            );
        }

        if matches!(metadata.module_type, bsl_metadata::ModuleType::IntegrationServiceModule)
            && metadata.integration_service.is_none()
        {
            metadata.integration_service = db.integration_service_for_file_id(file_id);
        }

        if let Some(merged) = borrowed_form_with_base_attributes(db, file_id, &file_path, &metadata)
        {
            metadata.form = Some(merged);
        }

        Arc::new(metadata)
    })
}

/// The form of an extension's borrowed form module with the attributes of the
/// same-named base form beneath its own, or `None` when the module keeps its
/// local form. The extension dumps a borrowed form with only the attributes it
/// adds, yet the module still addresses every base attribute.
///
/// Only a form whose owner the extension itself marks `Adopted` inherits; the
/// base is the single unlabelled designer root, so inheritance is one step deep.
/// The base form comes from the base module's own metadata query, which makes
/// this result follow the base configuration's revisions once a base file pairs.
fn borrowed_form_with_base_attributes(
    db: &dyn RootDatabase,
    file_id: vfs::FileId,
    file_path: &std::path::Path,
    metadata: &hir::ModuleMetadata,
) -> Option<Arc<bsl_metadata::Form>> {
    if metadata.module_type != bsl_metadata::ModuleType::FormModule {
        return None;
    }
    let overlay = metadata.form.as_ref()?;

    let roots = db.designer_config_paths();
    let (_, Some(label)) = db.config_root_rank_and_label(file_id)? else { return None };
    if db.external_root_of_path(file_path).is_some()
        || !roots.iter().any(|(root_label, _)| root_label.as_deref() == Some(label.as_str()))
    {
        return None;
    }

    let key = hir::parse_form_module_path(&file_path.to_string_lossy())?;
    let (owner_type, owner_name) = key.owner?;
    let owner = db.source_metadata_object(file_id, owner_type, &owner_name)?;
    if owner.object_belonging() != bsl_metadata::ObjectBelonging::Adopted {
        return None;
    }

    let base_path = pair_base_module_path_for_db(db, &roots, file_path)?;
    let source_root = db.file_source_root_input(file_id).source_root_id(db);
    let base_file = resolve_pair_candidate(db, source_root, &roots, &base_path)
        .or_else(|| resolve_borrowed_form_candidate(db, source_root, &roots, &base_path))?;
    if !matches!(db.config_root_rank_and_label(base_file), Some((_, None))) {
        return None;
    }

    // Queried before the dialog probes: a disk probe records no dependency, so
    // only this read makes a base-root revision re-run the extension's form.
    let base_metadata = module_metadata_query(db, FileIdInput::new(db, base_file));
    let base_file_path = crate::vfs_helpers::get_file_path(db, base_file)?;
    let base_form = base_metadata.form.as_deref()?;
    if base_form.form_type() != overlay.form_type()
        || !form_dialog_exists(db, file_path, overlay)
        || !form_dialog_exists(db, &base_file_path, base_form)
    {
        return None;
    }

    let mut merged = bsl_metadata::Form::clone(base_form);
    merged.apply_extension_overlay(overlay);
    Some(Arc::new(merged))
}

/// [`resolve_pair_candidate`] for a form module whose form name differs from
/// the base spelling beyond ASCII case (`ФормаЁж` / `формаёж`): every component
/// keeps the grammar's mode except the form name, which folds by Unicode case.
/// The base root prefix and the owner name stay exact. Reading the source root
/// records the file-set dependency.
fn resolve_borrowed_form_candidate(
    db: &dyn RootDatabase,
    source_root: base_db::SourceRootId,
    roots: &[(Option<String>, std::path::PathBuf)],
    base_path: &std::path::Path,
) -> Option<vfs::FileId> {
    const FORM_NAME: usize = 3;
    let base_root = roots.iter().find_map(|(label, p)| label.is_none().then_some(p))?;
    let rel = base_path.strip_prefix(base_root).ok()?.to_string_lossy().into_owned();
    hir::parse_form_module_path(&rel)?;
    let modes = hir::module_path_segment_modes(&rel)?;

    let candidate_str = base_path.to_string_lossy().replace('\\', "/");
    let candidate: Vec<&str> = candidate_str.split('/').collect();
    let head = candidate.len().checked_sub(modes.len())?;
    let source_root = db.source_root_input(source_root).root(db);
    let file_set = source_root.file_set();
    // Project members only: a detached member is not a base body of the project.
    source_root.iter().find(|file| {
        let Some(path) = file_set.path_for_file(file) else { return false };
        let real_str = path.as_path().to_string_lossy().replace('\\', "/");
        let real: Vec<&str> = real_str.split('/').collect();
        real.len() == candidate.len()
            && real[..head] == candidate[..head]
            && real[head..].iter().zip(&candidate[head..]).zip(&modes).enumerate().all(
                |(i, ((r, c), mode))| {
                    if i == FORM_NAME {
                        stdx::case::eq_ignore_case(r, c)
                    } else {
                        mode.matches(r, c)
                    }
                },
            )
    })
}

/// Resolve the base configuration's active storage format from the tracked
/// `METADATA_SOURCE_ROOT` snapshot (falling back to `ScopedFs` only when the
/// metadata source root was not populated in lightweight tests) and pair
/// `ext_path` against it.
fn pair_base_module_path_for_db(
    db: &dyn RootDatabase,
    roots: &[(Option<String>, std::path::PathBuf)],
    ext_path: &std::path::Path,
) -> Option<std::path::PathBuf> {
    let base_root = roots.iter().find_map(|(label, p)| label.is_none().then_some(p))?;
    let snapshot = crate::metadata::WorkspaceConfigsInput::try_get(db).map(|i| i.snapshot(db));
    let base_candidates = crate::vfs_helpers::root_path_candidates(snapshot.as_deref(), base_root);
    let base_format = db
        .try_source_root_input(base_db::METADATA_SOURCE_ROOT)
        .and_then(|meta_root| {
            base_candidates.iter().find_map(|cand_root| {
                bsl_metadata::source_layout::header_candidates_with_format(cand_root)
                    .into_iter()
                    .find_map(|(fmt, cand, modes)| {
                        base_db::resolve_vfs_path_ci_query(
                            db,
                            meta_root,
                            cand.to_string_lossy().into_owned(),
                            modes,
                        )
                        .map(|_| fmt)
                    })
            })
        })
        .unwrap_or_else(|| {
            let exclusions =
                snapshot.as_ref().map(|s| s.source_exclusions.clone()).unwrap_or_default();
            let scoped = bsl_metadata::ScopedFs::new(&exclusions);
            bsl_metadata::source_layout::detect_root_format_in(base_root, &scoped)
        });
    hir::pair_base_module_path_for_format(roots, ext_path, base_format)
}

/// Whether the parsed form has a readable dialog under its own source format,
/// respecting `[source].exclude`.
fn form_dialog_exists(
    db: &dyn RootDatabase,
    module_path: &std::path::Path,
    form: &bsl_metadata::Form,
) -> bool {
    if form.is_ordinary() {
        return form.ordinary_dialog_known();
    }
    crate::metadata::managed_form_dialog_exists(db, module_path)
}

#[salsa::tracked(eviction(policy = sieve, capacity = 512), returns(clone))]
pub fn application_module_files_query<'db>(
    db: &'db dyn RootDatabase,
    file_id_input: base_db::FileIdInput<'db>,
    kind: hir::ApplicationModuleKind,
) -> Option<hir::CommonModuleBodies> {
    db.resolve_application_module_files_uncached(file_id_input.file_id(db), kind)
}

// The per-method dataflow chain is computed from the method's own body and
// nothing file-wide, so a body edit re-runs it for the edited method only.
// Each link is retained at the cap of the inference that reads it (8192): a
// memo evicted below its reader has no old value to backdate against, and the
// reader above it re-runs — the LRU cascade of github#113. The sweep profile
// (`set_dataflow_lru_sweep_mode`) shrinks these caps together with the
// lowering chain.

#[salsa::tracked(lru = 8192, heap_size = heap_estimate::cfg_heap, returns(clone))]
pub fn method_cfg_query<'db>(
    db: &'db dyn RootDatabase,
    method_id_input: hir::MethodIdInput<'db>,
) -> Arc<hir::cfg::ControlFlowGraph> {
    let _span = tracing::info_span!("method_cfg", ?method_id_input).entered();
    let body = db.method_body_ref(method_id_input);
    Arc::new(hir::cfg::CfgBuilder::new().build_graph_from_hir(body.body_stmts_typed(), body))
}

#[salsa::tracked(lru = 8192, heap_size = heap_estimate::body_events_heap, returns(clone))]
pub fn method_body_events_query<'db>(
    db: &'db dyn RootDatabase,
    method_id_input: hir::MethodIdInput<'db>,
) -> Arc<hir::BodyEvents> {
    let _span = tracing::info_span!("method_body_events", ?method_id_input).entered();
    Arc::new(hir::BodyEvents::collect(db.method_body_ref(method_id_input)))
}

#[salsa::tracked(lru = 8192, heap_size = heap_estimate::reaching_defs_heap, returns(clone))]
pub fn reaching_definitions_query<'db>(
    db: &'db dyn RootDatabase,
    method_id_input: hir::MethodIdInput<'db>,
) -> Option<Arc<hir::dataflow::reaching_defs::ReachingDefsResult>> {
    let _span = tracing::info_span!("reaching_definitions", ?method_id_input).entered();
    let cfg = method_cfg_query(db, method_id_input);
    hir::dataflow::reaching_defs::solve_reaching_definitions(
        cfg,
        db.method_body_ref(method_id_input),
        method_body_events_query(db, method_id_input),
        true,
    )
}

#[salsa::tracked(lru = 128, heap_size = heap_estimate::reaching_defs_heap, returns(clone))]
pub fn module_code_reaching_definitions_query<'db>(
    db: &'db dyn RootDatabase,
    file_id_input: FileIdInput<'db>,
) -> Option<Arc<hir::dataflow::reaching_defs::ReachingDefsResult>> {
    let file_id = file_id_input.file_id(db);
    let _span = tracing::info_span!("module_code_reaching_definitions", ?file_id).entered();
    let module_bodies = db.module_bodies_ref(ModuleId::new(file_id));
    let body_arc = module_bodies.module_code_arc()?;
    let events = module_code_body_events_query(db, file_id_input)?;
    let cfg = module_level_cfg_query(db, file_id_input);
    hir::dataflow::reaching_defs::solve_reaching_definitions(cfg, body_arc, events, false)
}

#[salsa::tracked(lru = 128, heap_size = heap_estimate::module_code_body_events_heap, returns(clone))]
pub fn module_code_body_events_query<'db>(
    db: &'db dyn RootDatabase,
    file_id_input: FileIdInput<'db>,
) -> Option<Arc<hir::BodyEvents>> {
    let file_id = file_id_input.file_id(db);
    let _span = tracing::info_span!("module_code_body_events", ?file_id).entered();
    let module_bodies = db.module_bodies_ref(ModuleId::new(file_id));
    module_bodies.module_code().map(|body| Arc::new(hir::BodyEvents::collect(body)))
}

#[salsa::tracked(lru = 8192, heap_size = heap_estimate::path_terminates_heap, returns(clone))]
pub fn method_path_terminates_query<'db>(
    db: &'db dyn RootDatabase,
    method_id_input: hir::MethodIdInput<'db>,
) -> Option<Arc<hir::dataflow::path_terminates::PathTerminatesResult>> {
    let _span = tracing::info_span!("method_path_terminates", ?method_id_input).entered();
    let cfg = method_cfg_query(db, method_id_input);
    let body = db.method_body_ref(method_id_input);
    hir::dataflow::path_terminates::analyze_path_terminates(
        body,
        &cfg,
        hir::dataflow::path_terminates::PathTerminatesConfig::default(),
        hir::dataflow::DEFAULT_MAX_ITERATIONS,
    )
    .map(Arc::new)
}

#[salsa::tracked(lru = 128, heap_size = heap_estimate::module_level_cfg_heap, returns(clone))]
pub fn module_level_cfg_query<'db>(
    db: &'db dyn RootDatabase,
    file_id_input: base_db::FileIdInput<'db>,
) -> Arc<hir::cfg::ControlFlowGraph> {
    let _span = tracing::info_span!("module_level_cfg", ?file_id_input).entered();
    let file_id = file_id_input.file_id(db);
    let module_id = hir::ModuleId::new(file_id);

    let module_bodies = db.module_bodies_ref(module_id);

    let body = match module_bodies.module_code() {
        Some(body) => body,
        None => {
            tracing::debug!("No module-level code in module: {:?}", module_id);
            return Arc::new(hir::cfg::ControlFlowGraph::new());
        }
    };

    let cfg = hir::cfg::CfgBuilder::new().build_graph_from_hir(body.body_stmts_typed(), body);
    tracing::debug!("Built module-level CFG: {} vertices", cfg.vertices().count());

    Arc::new(cfg)
}

#[salsa::tracked(lru = 256, heap_size = heap_estimate::line_index_heap, returns(clone))]
pub fn line_index_query<'db>(
    db: &'db dyn RootDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<line_index::LineIndex> {
    let file_id = file_id_input.file_id(db);
    let _span = tracing::info_span!("line_index", ?file_id).entered();

    let file_text = db.file_text(file_id);

    Arc::new(line_index::LineIndex::new(file_text.as_ref()))
}

#[salsa::tracked(lru = 8192, heap_size = heap_estimate::line_index_heap, returns(clone))]
pub fn method_line_index_query<'db>(
    db: &'db dyn RootDatabase,
    method: hir::MethodIdInput<'db>,
) -> Arc<line_index::LineIndex> {
    let text = hir::method_syntax_query(db, method)
        .as_ref()
        .map(|syntax| syntax.detached_root().text().to_string())
        .unwrap_or_default();
    Arc::new(line_index::LineIndex::new(&text))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModuleHirMetrics {
    methods: rustc_hash::FxHashMap<hir::MethodKey, Arc<hir::metrics::HirMethodMetrics>>,
    module_code: Option<Arc<hir::metrics::HirMethodMetrics>>,
}

impl ModuleHirMetrics {
    pub fn get(&self, local_id: hir::MethodKey) -> Option<Arc<hir::metrics::HirMethodMetrics>> {
        self.methods.get(&local_id).cloned()
    }

    pub fn module_code(&self) -> Option<Arc<hir::metrics::HirMethodMetrics>> {
        self.module_code.clone()
    }

    pub fn len(&self) -> usize {
        self.methods.len()
    }

    pub fn is_empty(&self) -> bool {
        self.methods.is_empty() && self.module_code.is_none()
    }

    /// File-level cognitive complexity: the sum of every method's raw HIR
    /// cognitive score. Module-level code is excluded (to stay symmetric with
    /// [`ModuleCyclomatic::total`]), as is the per-method recursion bonus the
    /// `CognitiveComplexity` diagnostic adds on top — this is the structural
    /// cognitive complexity only.
    pub fn total_cognitive(&self) -> u32 {
        self.methods.values().map(|m| m.cognitive).sum()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModuleCyclomatic {
    methods: rustc_hash::FxHashMap<hir::MethodKey, u32>,
}

impl ModuleCyclomatic {
    pub fn get(&self, local_id: hir::MethodKey) -> u32 {
        self.methods.get(&local_id).copied().unwrap_or(1)
    }

    pub fn len(&self) -> usize {
        self.methods.len()
    }

    pub fn is_empty(&self) -> bool {
        self.methods.is_empty()
    }

    /// File-level cyclomatic complexity: the sum of every method's complexity.
    pub fn total(&self) -> u32 {
        self.methods.values().copied().sum()
    }
}

#[salsa::tracked(lru = 8192, heap_size = heap_estimate::hir_metrics_heap, returns(clone))]
pub fn method_hir_metrics_query<'db>(
    db: &'db dyn RootDatabase,
    method_id_input: hir::MethodIdInput<'db>,
) -> Arc<hir::metrics::HirMethodMetrics> {
    let _span = tracing::info_span!("method_hir_metrics", ?method_id_input).entered();
    // The line count lives on the lowering, not on the body.
    let Some(lower) = db.method_lower(method_id_input) else {
        return Arc::new(hir::metrics::HirMethodMetrics::default());
    };
    let mut metrics = hir::metrics::compute_hir_metrics(&lower.body);
    metrics.size_lines = lower.size_lines;
    Arc::new(metrics)
}

/// File view of the per-method metrics, for the batch reporter's per-file
/// aggregates; diagnostics read the method-keyed query directly.
#[salsa::tracked(lru = 128, heap_size = heap_estimate::module_hir_metrics_heap, returns(clone))]
pub fn module_hir_metrics_query<'db>(
    db: &'db dyn RootDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<ModuleHirMetrics> {
    let file_id = file_id_input.file_id(db);
    let module_id = ModuleId::new(file_id);
    let _span = tracing::info_span!("module_hir_metrics", ?module_id).entered();

    let mut methods = rustc_hash::FxHashMap::default();
    for decl in db.module_interface_ref(module_id).methods() {
        db.unwind_if_revision_cancelled();
        let method_id_input = hir::MethodIdInput::new(db, decl.id);
        methods.insert(decl.id.local_id, method_hir_metrics_query(db, method_id_input));
    }
    let module_code = db
        .module_bodies_ref(module_id)
        .module_code()
        .map(hir::metrics::compute_hir_metrics)
        .filter(|m| *m != hir::metrics::HirMethodMetrics::default())
        .map(Arc::new);
    Arc::new(ModuleHirMetrics { methods, module_code })
}

#[salsa::tracked(lru = 8192, heap_size = stdx::heap::zero, returns(copy))]
pub fn method_cyclomatic_query<'db>(
    db: &'db dyn RootDatabase,
    method_id_input: hir::MethodIdInput<'db>,
) -> u32 {
    let _span = tracing::info_span!("method_cyclomatic", ?method_id_input).entered();
    let cfg = method_cfg_query(db, method_id_input);
    let metrics = method_hir_metrics_query(db, method_id_input);
    hir::cfg::cyclomatic_complexity(&cfg) + metrics.boolean_ops_count + metrics.ternary_count
}

/// File view of the per-method cyclomatic complexity, for the batch reporter's
/// per-file total; diagnostics read the method-keyed query directly.
#[salsa::tracked(lru = 128, heap_size = heap_estimate::module_cyclomatic_heap, returns(clone))]
pub fn module_cyclomatic_query<'db>(
    db: &'db dyn RootDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<ModuleCyclomatic> {
    let file_id = file_id_input.file_id(db);
    let module_id = ModuleId::new(file_id);
    let _span = tracing::info_span!("module_cyclomatic", ?file_id).entered();

    let mut methods = rustc_hash::FxHashMap::default();
    for decl in db.module_interface_ref(module_id).methods() {
        db.unwind_if_revision_cancelled();
        let method_id_input = hir::MethodIdInput::new(db, decl.id);
        methods.insert(decl.id.local_id, method_cyclomatic_query(db, method_id_input));
    }
    Arc::new(ModuleCyclomatic { methods })
}

fn sdbl_tracked_spans(query: &syntax::SdblQuery) -> Vec<hir::TrackedQuerySpan> {
    let Some(ast) = &query.query_ast else {
        return Vec::new();
    };
    let mut spans = Vec::new();
    for node in ast.syntax_node().descendants() {
        match node.kind() {
            syntax::SyntaxKind::SDBL_LIKE_EXPR => {
                let diag = syntax::ast_utils::tight_text_range(&node);
                let like_kw = node
                    .children_with_tokens()
                    .filter_map(|el| el.into_token())
                    .find(|tok| {
                        !tok.kind().is_trivia()
                            && (tok.text().eq_ignore_ascii_case("LIKE")
                                || stdx::case::eq_ignore_case(tok.text(), "подобно"))
                    })
                    .map(|tok| tok.text_range())
                    .unwrap_or(diag);
                let mut children = node.children();
                let _lhs = children.next();
                let pattern = children
                    .next()
                    .map(|pat| syntax::ast_utils::tight_text_range(&pat))
                    .unwrap_or(like_kw);
                spans.push(hir::TrackedQuerySpan {
                    key_range: (u32::from(diag.start()), u32::from(diag.end())),
                    match_range: (u32::from(like_kw.start()), u32::from(pattern.end())),
                    match_kind: hir::SpanMatchKind::Overlap,
                });
            }
            syntax::SyntaxKind::SDBL_TABLE_REF => {
                let mut name_tokens = node
                    .children_with_tokens()
                    .filter_map(|el| el.into_token())
                    .filter(|tok| tok.kind().is_name_token());
                let (Some(first), Some(last)) = (name_tokens.next(), name_tokens.last()) else {
                    continue;
                };
                let key = node.text_range();
                spans.push(hir::TrackedQuerySpan {
                    key_range: (u32::from(key.start()), u32::from(key.end())),
                    match_range: (
                        u32::from(first.text_range().start()),
                        u32::from(last.text_range().end()),
                    ),
                    match_kind: hir::SpanMatchKind::WholeSegment,
                });
            }
            // `QueryForUpdateUnderManagedLocks` is keyed by the two keywords; a replacement
            // anywhere in the clause, its targets included, rewrites it.
            syntax::SyntaxKind::SDBL_FOR_UPDATE => {
                let Some(key) = sdbl_hir::for_update_keyword_range(&node) else { continue };
                let clause = syntax::ast_utils::tight_text_range(&node);
                spans.push(hir::TrackedQuerySpan {
                    key_range: (u32::from(key.start()), u32::from(key.end())),
                    match_range: (u32::from(clause.start()), u32::from(clause.end())),
                    match_kind: hir::SpanMatchKind::Overlap,
                });
            }
            _ => {}
        }
    }
    for range in sdbl_hir::chained_in_predicate_ranges(ast) {
        let span = (u32::from(range.start()), u32::from(range.end()));
        spans.push(hir::TrackedQuerySpan {
            key_range: span,
            match_range: span,
            match_kind: hir::SpanMatchKind::Overlap,
        });
    }
    spans
}

/// Memoised per-owner query-text flow facts so `file_diagnostics_result`, `apply_extension_merge`,
/// and `diagnostics_completeness` share one CFG solve per owner per revision.
///
/// Reads query literals directly from `owner`'s `Body::sdbl_exprs()` instead of scanning the
/// whole file's `all_sdbl`, keeping work O(owner literals) and independent of unrelated methods.
fn compute_query_literal_flow_facts<'db>(
    db: &'db dyn RootDatabase,
    file_id: vfs::FileId,
    owner: hir::DefWithBodyId,
    effective: Option<hir::EffectiveModuleId<'db>>,
    weaving: Option<hir::WeavingModuleId<'db>>,
) -> Option<Arc<FxHashMap<hir::ExprId, hir::QueryLiteralFlowFacts>>> {
    let body = if let Some(eid) = effective {
        let bodies = hir::module_bodies_effective(db, eid);
        match owner {
            hir::DefWithBodyId::Method(local_id) => bodies.body_arc(local_id).cloned(),
            hir::DefWithBodyId::ModuleCode => bodies.module_code_arc().cloned(),
        }?
    } else if weaving.is_some() {
        let bodies = db.module_bodies(ModuleId::new(file_id));
        match owner {
            hir::DefWithBodyId::Method(local_id) => bodies.body_arc(local_id).cloned(),
            hir::DefWithBodyId::ModuleCode => bodies.module_code_arc().cloned(),
        }?
    } else {
        let bodies = db.module_bodies_ref(ModuleId::new(file_id));
        match owner {
            hir::DefWithBodyId::Method(local_id) => bodies.body_arc(local_id).cloned(),
            hir::DefWithBodyId::ModuleCode => bodies.module_code_arc().cloned(),
        }?
    };

    let lit_owned: Vec<(hir::ExprId, &str, Vec<hir::TrackedQuerySpan>)> = body
        .sdbl_exprs()
        .map(|(expr_id, _, query)| (expr_id, query.query_text.as_str(), sdbl_tracked_spans(query)))
        .collect();
    if lit_owned.is_empty() {
        return Some(Arc::new(FxHashMap::default()));
    }
    let literals: Vec<(hir::ExprId, &str, &[hir::TrackedQuerySpan])> =
        lit_owned.iter().map(|(id, text, spans)| (*id, *text, spans.as_slice())).collect();

    let (flow, infer) = if let Some(eid) = effective {
        let infer = hir::infer_effective_owner(db, eid, owner, &body);
        let flow = hir::BodyFlow::detached(
            Arc::clone(&body),
            matches!(owner, hir::DefWithBodyId::Method(_)),
        );
        (flow, infer)
    } else if let Some(wid) = weaving {
        let infer = hir::infer_weaving_owner(db, wid, owner, &body);
        let flow = hir::BodyFlow::detached(
            Arc::clone(&body),
            matches!(owner, hir::DefWithBodyId::Method(_)),
        );
        (flow, infer)
    } else {
        let infer = hir::infer_owner(db, file_id, owner);
        let flow = match owner {
            hir::DefWithBodyId::Method(local_id) => {
                let method_id = hir::MethodId { module: ModuleId::new(file_id), local_id };
                hir::BodyFlow::for_method(db, hir::MethodIdInput::new(db, method_id), &body)
            }
            hir::DefWithBodyId::ModuleCode => hir::BodyFlow::for_module_code(db, file_id, &body),
        };
        (flow, infer)
    };

    let symbols = match effective {
        Some(eid) => hir::symbol_tree_effective(db, eid),
        None => db.symbol_tree(ModuleId::new(file_id)),
    };
    let base_symbols = weaving.map(|wid| db.symbol_tree(ModuleId::new(wid.base_file(db))));

    let mut referenced_module_vars: FxHashSet<String> = FxHashSet::default();
    for (_, expr) in flow.body().exprs_iter() {
        if let hir::Expr::Path(name) = expr {
            let is_mod_var = symbols.find_variable(name).is_some()
                || base_symbols.as_ref().is_some_and(|b| b.find_variable(name).is_some());
            if is_mod_var {
                referenced_module_vars.insert(stdx::case::fold_lower_per_char(name.as_str()));
            }
        }
    }

    hir::query_literal_flow_facts(
        db,
        &flow,
        &infer,
        matches!(owner, hir::DefWithBodyId::Method(_)),
        &referenced_module_vars,
        &literals,
    )
    .map(Arc::new)
}

#[salsa::tracked(lru = 512, returns(clone))]
pub fn query_literal_flow_facts_standalone_query<'db>(
    db: &'db dyn RootDatabase,
    file_id_input: FileIdInput<'db>,
    owner: hir::DefWithBodyId,
) -> Option<Arc<FxHashMap<hir::ExprId, hir::QueryLiteralFlowFacts>>> {
    compute_query_literal_flow_facts(db, file_id_input.file_id(db), owner, None, None)
}

#[salsa::tracked(lru = 512, returns(clone))]
pub fn query_literal_flow_facts_weaving_query<'db>(
    db: &'db dyn RootDatabase,
    wid: hir::WeavingModuleId<'db>,
    owner: hir::DefWithBodyId,
) -> Option<Arc<FxHashMap<hir::ExprId, hir::QueryLiteralFlowFacts>>> {
    compute_query_literal_flow_facts(db, wid.ext_file(db), owner, None, Some(wid))
}

#[salsa::tracked(lru = 512, returns(clone))]
pub fn query_literal_flow_facts_effective_query<'db>(
    db: &'db dyn RootDatabase,
    eid: hir::EffectiveModuleId<'db>,
    owner: hir::DefWithBodyId,
) -> Option<Arc<FxHashMap<hir::ExprId, hir::QueryLiteralFlowFacts>>> {
    compute_query_literal_flow_facts(db, eid.ext_file(db), owner, Some(eid), None)
}

/// Methods that call themselves, directly or through other methods of the
/// same module. Derived from the call summary, whose edges carry positions,
/// but position-free itself: an edit that moves calls without changing them
/// leaves this value equal, and its per-method readers valid.
#[salsa::tracked(lru = 128, heap_size = heap_estimate::recursive_methods_heap, returns(clone))]
pub fn module_recursive_methods_query<'db>(
    db: &'db dyn RootDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<rustc_hash::FxHashSet<hir::MethodKey>> {
    use hir::call_graph::{CallTarget, CallerId, EdgeKind};

    let file_id = file_id_input.file_id(db);
    let summary = db.module_call_summary(ModuleId::new(file_id));
    let mut graph: rustc_hash::FxHashMap<hir::MethodKey, Vec<hir::MethodKey>> =
        rustc_hash::FxHashMap::default();
    for edge in &summary.call_edges {
        if !matches!(edge.kind, EdgeKind::DirectLocal) {
            continue;
        }
        let CallerId::Method(caller_id) = edge.caller else { continue };
        let CallTarget::Local { callee_local_id } = edge.target else { continue };
        graph.entry(caller_id).or_default().push(callee_local_id);
    }

    let mut recursive = rustc_hash::FxHashSet::default();
    for &start in graph.keys() {
        let mut stack = graph.get(&start).cloned().unwrap_or_default();
        let mut visited = rustc_hash::FxHashSet::default();
        while let Some(node) = stack.pop() {
            if node == start {
                recursive.insert(start);
                break;
            }
            if !visited.insert(node) {
                continue;
            }
            if let Some(next) = graph.get(&node) {
                stack.extend(next.iter().copied());
            }
        }
    }
    Arc::new(recursive)
}

/// Switch the per-method dataflow memos' LRU caps between the interactive
/// profile and the sweep profile, in step with the lowering chain
/// (`hir::set_lowering_lru_sweep_mode`): a whole-workspace sweep needs a
/// closed file's dataflow only while its chunk is analyzed. The interactive
/// values must stay equal to the `lru` literals on the queries.
pub fn set_dataflow_lru_sweep_mode(db: &mut dyn RootDatabase, sweep: bool) {
    const METHOD_INTERACTIVE: usize = 8192;
    const METHOD_SWEEP: usize = 2048;
    const MODULE_INTERACTIVE: usize = 128;
    const MODULE_SWEEP: usize = 16;
    const LINE_INDEX_INTERACTIVE: usize = 256;
    const LINE_INDEX_SWEEP: usize = 32;
    let cap = if sweep { METHOD_SWEEP } else { METHOD_INTERACTIVE };
    let module_cap = if sweep { MODULE_SWEEP } else { MODULE_INTERACTIVE };
    method_cfg_query::set_lru_capacity(db, cap);
    method_body_events_query::set_lru_capacity(db, cap);
    reaching_definitions_query::set_lru_capacity(db, cap);
    method_path_terminates_query::set_lru_capacity(db, cap);
    method_hir_metrics_query::set_lru_capacity(db, cap);
    method_cyclomatic_query::set_lru_capacity(db, cap);
    method_line_index_query::set_lru_capacity(db, cap);
    module_code_reaching_definitions_query::set_lru_capacity(db, module_cap);
    module_code_body_events_query::set_lru_capacity(db, module_cap);
    module_level_cfg_query::set_lru_capacity(db, module_cap);
    module_hir_metrics_query::set_lru_capacity(db, module_cap);
    module_cyclomatic_query::set_lru_capacity(db, module_cap);
    module_recursive_methods_query::set_lru_capacity(db, module_cap);
    line_index_query::set_lru_capacity(
        db,
        if sweep { LINE_INDEX_SWEEP } else { LINE_INDEX_INTERACTIVE },
    );
    crate::effects::set_security_state_lru_capacity(db, cap, sweep);
    hir::set_arg_diagnostics_lru_capacity(db, cap);
    hir::set_narrow_lru_capacity(db, cap, module_cap);
}

/// Confirmed exported foreign-module callback targets of one registrator file, grouped
/// by the physical target file as compact [`hir::MethodKey`] lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotifyForeignMethods {
    by_target: FxHashMap<vfs::FileId, Box<[MethodKey]>>,
}

impl NotifyForeignMethods {
    pub fn keys_for_target(&self, file_id: vfs::FileId) -> &[MethodKey] {
        self.by_target.get(&file_id).map(Box::as_ref).unwrap_or(&[])
    }

    pub fn is_empty(&self) -> bool {
        self.by_target.is_empty()
    }
}

/// The protected method keys of one common-module owner file, sorted for stable
/// equality.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotifyForeignProtectedMethods {
    keys: Box<[MethodKey]>,
}

impl NotifyForeignProtectedMethods {
    pub fn contains(&self, key: MethodKey) -> bool {
        self.keys
            .binary_search_by(|left| {
                (left.name.as_str(), left.ordinal).cmp(&(key.name.as_str(), key.ordinal))
            })
            .is_ok()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }
}

fn range_start_inside(range: syntax::TextRange, container: syntax::TextRange) -> bool {
    let start = range.start();
    start >= container.start() && start < container.end()
}

fn range_start_inside_in(range: syntax::TextRange, containers: &[syntax::TextRange]) -> bool {
    containers.iter().any(|container| range_start_inside(range, *container))
}

/// Confirmed common-module callback targets registered by `file_id`. The raw or weaving
/// pass owns the extension's standalone registrations outside change-and-validate bodies;
/// the effective pass additionally owns registrations inside replaced method bodies.
#[salsa::tracked(
    heap_size = heap_estimate::notify_foreign_methods_heap,
    returns(clone)
)]
pub fn notify_foreign_methods_query<'db>(
    db: &'db dyn RootDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<NotifyForeignMethods> {
    let file_id = file_id_input.file_id(db);
    let _span = tracing::info_span!("notify_foreign_methods", ?file_id_input).entered();
    db.unwind_if_revision_cancelled();

    let cav_ranges = hir::cav_body_ranges(&db.parse(file_id).syntax_node());
    let weaving = weaving_target(db, file_id);
    let effective = effective_target(db, file_id);

    let mut methods: FxHashSet<hir::MethodId> = FxHashSet::default();

    let raw_candidates = match weaving {
        Some(wid) => hir::semantic_notify_candidates_weaving_query(db, wid),
        None => hir::semantic_notify_candidates_query(db, FileIdInput::new(db, file_id)),
    };
    methods.extend(hir::notify_foreign_module_methods(
        db,
        file_id,
        raw_candidates.iter().filter(|candidate: &&NotifyCandidate| {
            candidate
                .registration
                .as_ref()
                .is_none_or(|registration| !range_start_inside_in(registration.range, &cav_ranges))
        }),
    ));
    db.unwind_if_revision_cancelled();

    if let Some(eid) = effective {
        if let Some(effective_module) = hir::effective_module_text(db, eid) {
            let candidates = hir::semantic_notify_candidates_effective_query(db, eid);
            methods.extend(hir::notify_foreign_module_methods(
                db,
                file_id,
                candidates.iter().filter(|candidate: &&NotifyCandidate| {
                    candidate.registration.as_ref().is_some_and(|registration| {
                        effective_module.segments.iter().any(|segment| {
                            range_start_inside(registration.range, segment.effective)
                        })
                    })
                }),
            ));
        }
    }

    let mut by_target: FxHashMap<vfs::FileId, Vec<MethodKey>> = FxHashMap::default();
    for method in methods {
        if method.module.file_id == file_id {
            continue;
        }
        by_target.entry(method.module.file_id).or_default().push(method.local_id);
    }
    let by_target = by_target
        .into_iter()
        .map(|(target, mut keys)| {
            keys.sort_unstable_by(|left, right| {
                (left.name.as_str(), left.ordinal).cmp(&(right.name.as_str(), right.ordinal))
            });
            keys.dedup();
            (target, keys.into_boxed_slice())
        })
        .collect();
    Arc::new(NotifyForeignMethods { by_target })
}

/// Methods of `file_id` whose signatures a proven foreign-module notification registration
/// fixes. The query reads the registrator results even when the answer is empty, so an
/// edit that changes a callback name invalidates the owner result too.
#[salsa::tracked(
    heap_size = heap_estimate::notify_foreign_protected_methods_heap,
    returns(clone)
)]
pub fn notify_foreign_protected_methods_query<'db>(
    db: &'db dyn RootDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<NotifyForeignProtectedMethods> {
    let file_id = file_id_input.file_id(db);
    let _span = tracing::info_span!("notify_foreign_protected_methods", ?file_id_input).entered();
    db.unwind_if_revision_cancelled();

    let metadata = module_metadata_query(db, file_id_input);
    if metadata.module_type != bsl_metadata::ModuleType::CommonModule {
        return Arc::new(NotifyForeignProtectedMethods::default());
    }

    let source_root_id = db.file_source_root_input(file_id).source_root_id(db);
    let source_root_input = db.source_root_input(source_root_id);
    let module_index = hir::module_index_query(db, source_root_input);
    let owner_name = module_index.common_module_display_name_for_file(file_id).map(str::to_owned);
    let index = hir::notify_module_name_index_query(db, source_root_input);
    let registrators = match owner_name {
        Some(name) => index.candidates_for_module(&name),
        None => index.all_positive_candidates().to_vec(),
    };

    let mut keys: FxHashSet<MethodKey> = FxHashSet::default();
    for registrator in registrators {
        db.unwind_if_revision_cancelled();
        let methods = notify_foreign_methods_query(db, FileIdInput::new(db, registrator));
        keys.extend(methods.keys_for_target(file_id).iter().copied());
    }
    let mut keys: Vec<MethodKey> = keys.into_iter().collect();
    keys.sort_unstable_by(|left, right| {
        (left.name.as_str(), left.ordinal).cmp(&(right.name.as_str(), right.ordinal))
    });
    keys.dedup();
    Arc::new(NotifyForeignProtectedMethods { keys: keys.into_boxed_slice() })
}

#[cfg(test)]
mod salsa_backtrace_tests {
    use super::*;
    use crate::RootDatabaseImpl;
    use vfs::FileId;

    /// Exercises the condition the `main` panic hook relies on: inside a running
    /// query the database is attached to the thread, so `Backtrace::capture()`
    /// can resolve the query stack — impossible once `catch_unwind` has unwound.
    #[salsa::tracked(returns(clone))]
    fn capture_backtrace_in_query<'db>(
        db: &'db dyn RootDatabase,
        input: FileIdInput<'db>,
    ) -> Option<String> {
        let _ = input.file_id(db);
        salsa::Backtrace::capture().map(|bt| bt.to_string())
    }

    #[test]
    fn capture_inside_query_names_the_running_query() {
        let db = RootDatabaseImpl::new();
        let input = FileIdInput::new(&db, FileId(0));
        let rendered = capture_backtrace_in_query(&db, input)
            .expect("database is attached inside a tracked query");
        assert!(rendered.contains("query stacktrace"), "unexpected render: {rendered}");
        assert!(
            rendered.contains("capture_backtrace_in_query"),
            "backtrace should name the running query: {rendered}"
        );
    }

    #[test]
    fn capture_outside_any_query_is_none() {
        assert!(salsa::Backtrace::capture().is_none());
    }

    #[test]
    fn pair_base_module_path_supports_all_mixed_designer_edt_combinations_and_canonical_base() {
        use base_db::SourceDatabase;
        use std::path::PathBuf;
        use vfs::file_set::FileSet;

        let cases = [
            (
                "Designer+Designer",
                "Configuration.xml",
                "Catalogs/Orders/Forms/Dialog/Ext/Form/Module.bsl",
                "Catalogs/Orders/Forms/Dialog/Ext/Form/Module.bsl",
            ),
            (
                "EDT+EDT",
                "Configuration/Configuration.mdo",
                "Catalogs/Orders/Forms/Dialog/Module.bsl",
                "Catalogs/Orders/Forms/Dialog/Module.bsl",
            ),
            (
                "Designer+EDT",
                "Configuration.xml",
                "Catalogs/Orders/Forms/Dialog/Module.bsl",
                "Catalogs/Orders/Forms/Dialog/Ext/Form/Module.bsl",
            ),
            (
                "EDT+Designer",
                "Configuration/Configuration.mdo",
                "Catalogs/Orders/Forms/Dialog/Ext/Form/Module.bsl",
                "Catalogs/Orders/Forms/Dialog/Module.bsl",
            ),
        ];
        for (label, base_marker, ext_rel, expected_base_rel) in cases {
            let mut db = RootDatabaseImpl::new();
            let configured_base = PathBuf::from("/virtual/base-link");
            let canonical_base = PathBuf::from("/real/base");
            let ext_root = PathBuf::from("/real/ext");
            let mut snap = crate::metadata::WorkspaceConfigsSnapshot::from_paths(vec![
                (None, configured_base.clone()),
                (Some("Ext".into()), ext_root.clone()),
            ]);
            snap.canonical_paths[0] = canonical_base.clone();
            db.set_workspace_configs_snapshot(snap);

            let mut meta = FileSet::new();
            meta.insert(FileId(1), vfs::VfsPath::new(canonical_base.join(base_marker)));
            db.set_file_source_root(FileId(1), base_db::METADATA_SOURCE_ROOT);
            db.set_file_text(FileId(1), "");
            db.set_source_root(
                base_db::METADATA_SOURCE_ROOT,
                base_db::SourceRoot::new_metadata(meta),
            );

            let roots =
                vec![(None, configured_base.clone()), (Some("Ext".into()), ext_root.clone())];
            let paired = pair_base_module_path_for_db(&db, &roots, &ext_root.join(ext_rel));
            assert_eq!(paired, Some(configured_base.join(expected_base_rel)), "{label}");
        }
    }
}
