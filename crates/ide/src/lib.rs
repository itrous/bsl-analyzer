pub mod batch_fixes;
mod call_hierarchy;
mod call_hierarchy_index;
mod completion;
mod convert_method;
mod declarations;
pub mod diagnostics_baseline;
pub mod diagnostics_catalog;
mod document_highlight;
mod document_symbols;
mod folding;
pub mod formatting;
mod goto_definition;
pub mod graph;
mod hover;
mod inlay_hints;
pub mod jsonl;
pub mod metadata_rename;
pub mod metadata_rename_plan;
mod name_lookup;
pub mod partitioned_diagnostics_baseline;
mod reference_kind;
mod references;
mod rename;
mod selection_range;
mod signature_help;
pub mod snippet;
pub mod symbol_info;
mod syntax_highlighting;
mod type_definition;

pub use call_hierarchy::{CallHierarchyCall, CallHierarchyItem};
pub use call_hierarchy_index::{
    build_call_hierarchy_index, reproject_call_hierarchy_index_modules, CallHierarchyBatchEvent,
    CallHierarchyBatchEventKind, CallHierarchyBatchPhase, CallHierarchyIndexBuildError,
    CallHierarchyIndexBuildRequest, CallHierarchyIndexBuildResult,
    CallHierarchyIndexModuleProjection, CallHierarchyRssSample,
};
pub use completion::{CompletionItem, CompletionItemKind};
pub use declarations::{
    classify_unreferenceable, graph_id_of_declaration, resolve_declarations, Declaration,
    DeclarationKind, UnsupportedCategory,
};
pub use diagnostics_catalog::{catalog_entry, diagnostic_catalog, CatalogEntry, SeverityBucket};
pub use document_highlight::{DocumentHighlight, DocumentHighlightKind};
pub use folding::{FoldingRange, FoldingRangeKind};
pub use formatting::{FormattingConfig, FormattingResult};
pub use graph::completeness::reference_scope_for_path;
pub use graph::{
    build_workspace_graph_rows, call_site_absence_reason, classify_graph_id, confidence_label,
    folded_scope_for_path, form_key_for_path, method_graph_id, method_graph_id_in_extension,
    method_id_for_path, method_id_for_path_in_extension, module_id_of_method,
    rank_resolve_candidates, reproject_changed_modules, reproject_metadata_owners,
    reproject_with_index, resolve_name_segment, scope_for_path, split_resolve_prefix,
    warm_batch_config_roots, write_module_id_of_method, BatchDbOpener, BatchPurpose, ChunkRow,
    Direction, EdgeRef, FusedChunkSink, GraphBuildSummary, GraphBuildTicker, GraphContext,
    GraphDetail, GraphError, GraphIdKind, GraphOverview, GraphRowSink, IndexPass, ModuleMethod,
    NeighborsParams, NeighborsResult, NodeRef, NodeResult, ReprojectedRows, ResolveCandidate,
    ResolveRanker, ResolveResult, SourceItem, SourceResult, StripRoot, CALL_SITE_NOT_RECORDED,
    MAX_DROPPED_SAMPLE, NO_CALL_SITE, NO_SOURCE_LOCATION, ROOTS_UNAVAILABLE, SOURCE_DRIFTED,
};
pub use hir::graph_index;
pub use hir::AnnotationKind;
pub use hir::ModuleId;
pub use hir::{call_hierarchy_method_digest, MethodCallDigest};
pub use ide_assists::{Assist, AssistId, SourceChange};
pub use ide_db::base_db::Locale;
pub use ide_db::metadata::inspection::InspectionItemPresence;
pub use ide_db::metadata::{
    get_module_type_from_uri, MetadataListingInput, ReadObjectEntry, RootKind as WorkspaceRootKind,
    RootSupplementalListing, WorkspaceConfigsSnapshot,
};
pub use ide_db::query_resolver::AcrossRootsQueryResolver;
pub use ide_db::{
    CommonModuleBodies, DirConfigRootCache, GraphConfigCache, RootDatabase, RootDatabaseImpl,
    SymbolKind, TextRange,
};
pub use ide_db::{FairMutex, RayonBatchExecutor};
pub use ide_diagnostics::{
    all_diagnostic_codes, apply_extension_merge, apply_extension_merge_with_suppressed,
    diagnostic_in_scope, diagnostics as compute_diagnostics, diagnostics_completeness, docs,
    file_diagnostics, file_diagnostics_query, file_diagnostics_result_query, get_metadata,
    load_vendor_support, load_vendor_support_scoped, message_with_standards,
    slab_verify_mismatches, standard_url, standards, validate_query_text, CleanCodeAttribute,
    Diagnostic, DiagnosticCode, DiagnosticOutput, DiagnosticSeverityLevel, DiagnosticTag,
    DiagnosticType, DiagnosticsCompleteness, DiagnosticsConfig, DiagnosticsContext,
    DiagnosticsIncompleteReason, DiagnosticsResult, Fix, ImpactSeverity, MergedDiagnostics,
    MetadataTag, Severity, SoftwareQuality, TextEdit, FOREIGN_HANDLER_BINDINGS_READERS,
    METADATA_DEPENDENT_CODES,
};
pub use inlay_hints::{InlayHint, InlayHintKind};
pub use name_lookup::{
    line_text, line_with_context, lookup_names, match_tier, resolve_file_range, resolve_place,
    ExternalNameSource, NameCandidate, NameCategory, NameLookupResult, NameMatchTier, NamePlace,
    NameQuery, PlatformRef, ProviderHits, ProviderId, ProviderReport, ProviderState, ResolvedPlace,
    WORKSPACE_SYMBOL_LIMIT,
};
pub use reference_kind::{classify_reference_token, ReferenceKind};
pub use references::{
    anchor_references, find_references_by_name, finish_references, walk_reference_file, AnchorSite,
    AnchorStaleReason, Anchored, BodySource, FileIdSet, ReferenceAnchor, ReferenceArea,
    ReferenceCoordinates, ReferenceHit, ReferenceWalk, ReferencesOutcome, ReferencesRequest,
    ReferencesResult,
};
pub use rename::{prepare_rename, rename, RenameError, RenameTarget};
pub use signature_help::{ParameterInfo, SignatureHelp, SignatureInformation};
pub use symbol_info::{
    is_well_formed_symbol, symbol_info, DefinitionRole, SymbolContainer, SymbolDefinition,
    SymbolDefinitionSite, SymbolInfoCard, SymbolInfoRequest, SymbolInfoSections, SymbolMember,
    SymbolMemberAvailability, SymbolMemberContextStatus, SymbolMemberOrigin, SymbolMemberSignature,
    SymbolPosition, SymbolTypeVariant, SYMBOL_KINDS,
};
pub use syntax_highlighting::{highlight, HighlightResult, HlMod, HlRange, HlTag};

use ide_db::base_db::DiagnosticsConfigInput;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use stdx::case::CaseExt;
use syntax::TextSize;
use vfs::FileId;

/// Collect lowercased BSL identifier token texts from source text.
pub fn collect_identifier_names(content: &str) -> HashSet<String> {
    let tokens = lexer::tokenize(content);
    let mut names = HashSet::new();
    for token in &tokens {
        if token.kind == lexer::TokenKind::Ident {
            names.insert(token.text.as_str().fold_lower());
        }
    }
    names
}

/// One deep eviction pass on the small sweep caps of every per-method
/// chain — lowering, dataflow and diagnostics — then back to the interactive
/// caps. The diagnostics memos live above `ide_db`, so their cap is switched
/// here, around the database's own switch.
pub fn sweep_lru_deep(db: &mut RootDatabaseImpl) {
    ide_diagnostics::set_diagnostics_lru_sweep_mode(db, true);
    db.enforce_lru_deep();
    ide_diagnostics::set_diagnostics_lru_sweep_mode(db, false);
}

pub struct Analysis {
    db: RootDatabaseImpl,
}

impl Analysis {
    pub fn new() -> Self {
        Self { db: RootDatabaseImpl::default() }
    }

    pub fn from_database(db: RootDatabaseImpl) -> Self {
        Self { db }
    }

    pub fn database(&self) -> &RootDatabaseImpl {
        &self.db
    }

    /// Run `f` with this handle attached to the current thread for the whole call,
    /// so a cancellation of the handle's token survives until a checkpoint sees it.
    ///
    /// Salsa keeps a handle's local cancellation token only for the OUTERMOST attach
    /// scope on a thread and resets it when that scope exits. Every tracked-fn body is
    /// an attach scope, so a query called from plain code is its own outermost one: a
    /// cancel that lands while it runs is wiped on its way out unless a nested checkpoint
    /// saw it first, and the next `unwind_if_revision_cancelled` reads a clear token.
    /// Held around the whole unit of cancellation — an LSP request, an MCP call — this
    /// scope makes every query inside a nested one, and the cancel keeps from the moment
    /// it arrives until a checkpoint unwinds with `Cancelled::Local`.
    ///
    /// Inside `f` the thread may query only THIS handle: a second database handle on
    /// the same thread makes salsa panic with «Cannot change database mid-query».
    /// Nesting on the same handle is free.
    pub fn attached<T>(&self, f: impl FnOnce(&Analysis) -> T) -> T {
        salsa::attach(&self.db, || f(self))
    }

    /// A file's findings under `config`, without their completeness metadata.
    /// Call [`Self::diagnostics_result`] when callers must distinguish a full empty list
    /// from a partial one. With `config.defer_scope_line_gate`, findings outside the
    /// scope's line gate remain present for baseline classification.
    pub fn diagnostics(&self, file_id: FileId, config: &DiagnosticsConfig) -> Vec<Diagnostic> {
        self.diagnostics_result(file_id, config).diagnostics
    }

    /// Return findings and whether every enabled diagnostic rule completed.
    pub fn diagnostics_result(
        &self,
        file_id: FileId,
        config: &DiagnosticsConfig,
    ) -> ide_diagnostics::DiagnosticsResult {
        ide_diagnostics::file_diagnostics_result(&self.db, file_id, config)
    }

    pub fn goto_definition(&self, file_id: FileId, offset: u32) -> Option<NavigationTarget> {
        let offset = TextSize::from(offset);
        goto_definition::goto_definition(&self.db, file_id, offset)
    }

    pub fn find_references(&self, file_id: FileId, offset: u32) -> Vec<Location> {
        let offset = TextSize::from(offset);
        references::find_references(&self.db, file_id, offset)
    }

    pub fn find_references_rich(
        &self,
        file_id: FileId,
        offset: u32,
        include_declaration: bool,
        max_files: usize,
    ) -> ReferencesResult {
        references::find_references_at_rich(
            &self.db,
            file_id,
            TextSize::from(offset),
            include_declaration,
            max_files,
        )
    }

    /// Resolve one metadata declaration from a BSL, SDBL or supported XML name span.
    pub fn metadata_target_at(
        &self,
        file_id: FileId,
        offset: u32,
    ) -> Result<hir::metadata_symbol::MetadataUse, metadata_rename::MetadataPreviewError> {
        metadata_rename::metadata_target_at(&self.db, file_id, TextSize::from(offset))
    }

    pub fn type_definition(&self, file_id: FileId, offset: u32) -> Option<NavigationTarget> {
        let offset = TextSize::from(offset);
        type_definition::type_definition(&self.db, file_id, offset)
    }

    pub fn prepare_call_hierarchy(
        &self,
        file_id: FileId,
        offset: u32,
    ) -> Option<CallHierarchyItem> {
        let offset = TextSize::from(offset);
        call_hierarchy::prepare_call_hierarchy(&self.db, file_id, offset)
    }

    pub fn call_hierarchy_incoming_from_index(
        &self,
        file_id: FileId,
        offset: u32,
        index: Arc<hir::CallHierarchyReverseIndex>,
    ) -> Option<Vec<CallHierarchyCall>> {
        let offset = TextSize::from(offset);
        call_hierarchy::incoming_calls(&self.db, file_id, offset, &index)
    }

    pub fn call_hierarchy_outgoing(
        &self,
        file_id: FileId,
        offset: u32,
    ) -> Option<Vec<CallHierarchyCall>> {
        let offset = TextSize::from(offset);
        call_hierarchy::outgoing_calls(&self.db, file_id, offset)
    }

    pub fn prepare_rename(&self, file_id: FileId, offset: u32) -> Option<RenameTarget> {
        let offset = TextSize::from(offset);
        rename::prepare_rename(&self.db, file_id, offset)
    }

    pub fn rename(
        &self,
        file_id: FileId,
        offset: u32,
        new_name: &str,
    ) -> Result<Vec<Location>, RenameError> {
        let offset = TextSize::from(offset);
        rename::rename(&self.db, file_id, offset, new_name)
    }

    pub fn document_highlights(&self, file_id: FileId, offset: u32) -> Vec<DocumentHighlight> {
        let offset = TextSize::from(offset);
        document_highlight::document_highlights(&self.db, file_id, offset)
    }

    pub fn folding_ranges(&self, file_id: FileId) -> Vec<FoldingRange> {
        folding::folding_ranges(&self.db, file_id)
    }

    pub fn inlay_hints(&self, file_id: FileId, range: TextRange) -> Vec<InlayHint> {
        inlay_hints::inlay_hints(&self.db, file_id, range)
    }

    /// Symbols for `workspace/symbol`: dictionary candidates that have a place
    /// in a file.
    ///
    /// The narrowing is part of the QUESTION — an editor offers what it can jump
    /// to — so it happens where the answer is assembled, not as a filter in the
    /// handler that would drop rows without saying so.
    pub fn workspace_symbols(&self, query: &str) -> NameLookupResult {
        let query = NameQuery::new(query, name_lookup::WORKSPACE_SYMBOL_LIMIT).requiring_location();
        name_lookup::lookup_names(&self.db, &query, &[])
    }

    pub fn selection_ranges(&self, file_id: FileId, offsets: &[TextSize]) -> Vec<Vec<TextRange>> {
        selection_range::selection_ranges(&self.db, file_id, offsets)
    }

    pub fn completions(
        &self,
        file_id: FileId,
        offset: u32,
        workspace_root: Option<PathBuf>,
        locale: Locale,
    ) -> Vec<CompletionItem> {
        let offset = TextSize::from(offset);
        let position = completion::CompletionPosition { file_id, offset, workspace_root, locale };
        completion::completions(&self.db, position)
    }

    pub fn hover(&self, file_id: FileId, offset: u32, locale: Locale) -> Option<HoverResult> {
        let offset = TextSize::from(offset);
        hover::hover(&self.db, file_id, offset, locale)
    }

    pub fn document_symbols(&self, file_id: FileId) -> Vec<DocumentSymbol> {
        document_symbols::document_symbols(&self.db, file_id)
    }

    /// The file's map, whole or narrowed to its regions.
    ///
    /// [`OutlineMode::RegionsOnly`] answers "how is this module laid out" for a module too
    /// big to read method by method. It is a narrower QUESTION, not a trimmed answer: the
    /// caller asked for less, so nothing about the result is incomplete.
    pub fn file_outline(&self, file_id: FileId, mode: OutlineMode) -> Vec<DocumentSymbol> {
        document_symbols::file_outline(&self.db, file_id, mode)
    }

    /// The regions opened inside method bodies, in file order. They mark up a body rather than
    /// the module, so [`Self::document_symbols`] and [`Self::file_outline`] leave them out.
    pub fn body_regions(&self, file_id: FileId) -> Vec<BodyRegion> {
        document_symbols::body_regions(&self.db, file_id)
    }

    /// Refactorings offered at the cursor, independent of any diagnostic.
    pub fn code_actions(&self, file_id: FileId, range: TextRange) -> Vec<Assist> {
        convert_method::convert_method_assists(&self.db, file_id, range)
    }

    pub fn file_dependencies(&self, file_id: FileId) -> Arc<Vec<FileId>> {
        use hir::{DefDatabase, ModuleId};
        let module_id = ModuleId::new(file_id);
        self.db.file_dependencies(module_id)
    }

    pub fn file_text(&self, file_id: FileId) -> String {
        use ide_db::base_db::SourceDatabase;
        self.db.file_text(file_id).to_string()
    }

    /// A file's source text as the shared `Arc<str>` the database holds, without a `String`
    /// copy. Reads the disk-backed text under the same LRU/revision contract as any query.
    pub fn file_text_arc(&self, file_id: FileId) -> Arc<str> {
        use ide_db::base_db::SourceDatabase;
        self.db.file_text(file_id)
    }

    /// The file's parsed syntax tree, memoized in the database. Shares the one parse the rest
    /// of the analysis rides, so a consumer can chunk it without re-parsing the source.
    pub fn parse(&self, file_id: FileId) -> syntax::Parse<syntax::SyntaxNode> {
        use ide_db::base_db::RootQueryDb;
        self.db.parse(file_id)
    }

    pub fn file_diagnostics_cached(
        &self,
        file_id: FileId,
        config: DiagnosticsConfigInput,
    ) -> Arc<Vec<Diagnostic>> {
        use ide_db::base_db::{DiagnosticsConfigId, FileIdInput};
        let file_id_input = FileIdInput::new(&self.db, file_id);
        let config_id = DiagnosticsConfigId::new(&self.db, config);
        ide_diagnostics::file_diagnostics_query(&self.db, file_id_input, config_id)
    }

    pub fn file_diagnostics_result_cached(
        &self,
        file_id: FileId,
        config: DiagnosticsConfigInput,
    ) -> Arc<ide_diagnostics::DiagnosticsResult> {
        use ide_db::base_db::{DiagnosticsConfigId, FileIdInput};
        let file_id_input = FileIdInput::new(&self.db, file_id);
        let config_id = DiagnosticsConfigId::new(&self.db, config);
        ide_diagnostics::file_diagnostics_result_query(&self.db, file_id_input, config_id)
    }

    /// Diagnostics for a whole set of files (the LSP `workspace/diagnostic` sweep).
    ///
    /// A thin loop over the per-file query: each file rides the same Salsa-memoized
    /// `file_diagnostics_result_query` as push and single-document pull, so results are
    /// identical and already-computed files are free. Each entry preserves whether its
    /// diagnostics are complete. Peak memory is bounded by the
    /// queries' own LRU caps (which evict at revision boundaries) — the caller must not
    /// force LRU eviction from a background worker, which would contend with the live
    /// database. Cancellation is automatic: a concurrent edit bumps the revision and the
    /// in-flight query unwinds, so the caller's `salsa::Cancelled::catch` aborts the sweep.
    /// A file changed on disk under the sweep unwinds the same way, as
    /// `Cancelled::PendingWrite`, and the sweep is retried once the change is applied.
    pub fn workspace_diagnostics(
        &self,
        file_ids: &[FileId],
        config: DiagnosticsConfigInput,
    ) -> Vec<(FileId, Arc<ide_diagnostics::DiagnosticsResult>)> {
        file_ids
            .iter()
            .filter_map(|&file_id| {
                // One file must not sink the whole sweep. A file deleted or made unreadable under
                // analysis makes `file_text_query` panic; catch it and skip that file. A
                // `salsa::Cancelled` — a revision-bump abort, or a file changed on disk under
                // analysis (`PendingWrite`) — is not a per-file fault: it must keep unwinding so
                // the caller's `Cancelled::catch` aborts the request and retries it.
                let computed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.file_diagnostics_result_cached(file_id, config.clone())
                }));
                match computed {
                    Ok(diagnostics) => Some((file_id, diagnostics)),
                    Err(payload) if payload.is::<salsa::Cancelled>() => {
                        std::panic::resume_unwind(payload)
                    }
                    Err(_) => {
                        tracing::warn!(
                            file_id = file_id.0,
                            "workspace diagnostics: skipping file after a compute panic"
                        );
                        None
                    }
                }
            })
            .collect()
    }

    /// Compatibility alias for [`Self::workspace_diagnostics`].
    pub fn workspace_diagnostics_result(
        &self,
        file_ids: &[FileId],
        config: DiagnosticsConfigInput,
    ) -> Vec<(FileId, Arc<ide_diagnostics::DiagnosticsResult>)> {
        self.workspace_diagnostics(file_ids, config)
    }

    /// Load every configuration root ON THIS THREAD, before a parallel region opens.
    ///
    /// The configuration loader fans out over its own rayon scope. Warmed here, the
    /// parallel jobs find it memoised and never open that nested scope — where a stolen
    /// sibling job carrying a different `db` clone would attach a second database to a
    /// thread mid-query, which salsa forbids.
    ///
    /// The INVENTORY is what closes the window: it loads every root (base plus all
    /// extensions), while a per-file `configurations` would warm only that file's visible
    /// chain and still let an unrelated root first-load inside a worker. Call it per
    /// chunk — a prior chunk's between-chunk LRU trim can leave it cold again.
    pub fn warm_configuration_inventory(&self) {
        use hir::ConfigsDatabase;
        let _ = self.db.configurations_inventory();
    }

    /// Warm the editor's visible global exports without materialising unrelated
    /// metadata objects. Explicit inventory consumers keep their full warm-up.
    pub fn warm_semantic_metadata(&self) {
        use hir::ConfigsDatabase;
        use ide_db::base_db::{SourceDatabase, BSL_SOURCE_ROOT};
        let Some(source) = self.db.try_source_root_input(BSL_SOURCE_ROOT) else { return };
        let root = source.root(&self.db);
        if let Some(anchor) = root.iter().find(|&file| self.db.file_has_visible_config(file)) {
            let _ = hir::Resolver::with_workspace_scope(hir::ModuleId::new(anchor))
                .global_common_module_exports(&self.db);
        }
    }

    /// Memoise the exported-member summaries `module_members` folds, for `files`.
    /// Each file is scanned with the zero-CST lexer fast path (falling back to
    /// `item_tree` only on malformed or ambiguous syntax), so warming a 30k-file
    /// workspace avoids building syntax trees for valid modules.
    pub fn warm_module_members(&self, files: &[FileId]) {
        use ide_db::base_db::FileIdInput;
        for &file_id in files {
            let _ = hir::file_exported_members_query(&self.db, FileIdInput::new(&self.db, file_id));
        }
    }

    /// Memoise the per-file halves of the workspace-wide name indexes for `files`:
    /// the symbol trees `module_members` folds ([`Self::warm_module_members`]) and the
    /// name sets `name_usage_index` folds. Each aggregate is one query over every file,
    /// so a cold one builds with every file's syntax tree live until it answers; warmed
    /// in chunks with a trim between them, the aggregates assemble from memos and no
    /// tree outlives its chunk.
    pub fn warm_name_indexes(&self, files: &[FileId]) {
        use ide_db::base_db::FileIdInput;
        self.warm_module_members(files);
        for &file_id in files {
            let _ = hir::file_name_usage_query(&self.db, FileIdInput::new(&self.db, file_id));
        }
    }

    /// Parallel variant of [`Self::workspace_diagnostics`] for the deferred whole-project
    /// batch. Each file's Salsa-memoised `file_diagnostics_result_query` runs on the caller's
    /// bounded `pool`, each rayon worker on its own `db` snapshot (`db.clone()` shares the
    /// memo tables, so already-computed files stay free and interactive stays warm). The
    /// pool is the caller's — sized below the core count — so the batch never saturates the
    /// cores interactive requests need. Results are identical to the serial sweep.
    ///
    /// Cancellation and per-file panic handling match [`Self::workspace_diagnostics`]: a
    /// `salsa::Cancelled` (including a file changed on disk under analysis) unwinds out of
    /// the pool to abort the chunk, a per-file compute panic skips just that file.
    pub fn workspace_diagnostics_parallel(
        &self,
        file_ids: &[FileId],
        config: DiagnosticsConfigInput,
        pool: &rayon::ThreadPool,
    ) -> Vec<(FileId, Arc<ide_diagnostics::DiagnosticsResult>)> {
        self.workspace_diagnostics_parallel_with_cancellation(file_ids, config, pool, |_| {})
    }

    /// Register each parallel database handle before it can read disk-backed inputs.
    pub fn workspace_diagnostics_parallel_with_cancellation(
        &self,
        file_ids: &[FileId],
        config: DiagnosticsConfigInput,
        pool: &rayon::ThreadPool,
        register: impl Fn(salsa::CancellationToken) + Send + Sync,
    ) -> Vec<(FileId, Arc<ide_diagnostics::DiagnosticsResult>)> {
        use ide_db::base_db::{DiagnosticsConfigId, FileIdInput};
        use rayon::prelude::*;
        use salsa::Database as _;

        if !file_ids.is_empty() {
            self.warm_configuration_inventory();
        }

        // Move an owned db clone into the pool (Salsa handles are `Send` but `&Analysis`
        // is not, so `install` cannot borrow `self`); each worker gets its own clone from it.
        let seed = self.db.clone();
        register(seed.cancellation_token());
        pool.install(move || {
            file_ids
                .par_iter()
                .map_with(seed, |db, &file_id| {
                    register(db.cancellation_token());
                    // Belt-and-suspenders: if a diagnostic still reaches an internally
                    // parallel query despite the warm-up, this makes it run serially rather
                    // than steal a sibling job onto this pool and attach a second database.
                    let _guard = stdx::par_guard::enter_no_nested_parallelism();
                    let computed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let file_id_input = FileIdInput::new(&*db, file_id);
                        let config_id = DiagnosticsConfigId::new(&*db, config.clone());
                        ide_diagnostics::file_diagnostics_result_query(
                            &*db,
                            file_id_input,
                            config_id,
                        )
                    }));
                    match computed {
                        Ok(diagnostics) => Some((file_id, diagnostics)),
                        Err(payload) if payload.is::<salsa::Cancelled>() => {
                            std::panic::resume_unwind(payload)
                        }
                        Err(_) => {
                            tracing::warn!(
                                file_id = file_id.0,
                                "workspace diagnostics: skipping file after a compute panic"
                            );
                            None
                        }
                    }
                })
                .filter_map(|result| result)
                .collect()
        })
    }

    /// Compatibility alias for [`Self::workspace_diagnostics_parallel`].
    pub fn workspace_diagnostics_result_parallel(
        &self,
        file_ids: &[FileId],
        config: DiagnosticsConfigInput,
        pool: &rayon::ThreadPool,
    ) -> Vec<(FileId, Arc<ide_diagnostics::DiagnosticsResult>)> {
        self.workspace_diagnostics_parallel(file_ids, config, pool)
    }

    pub fn warm_caches_task(&self, file_ids: &[FileId]) -> WarmCachesTask {
        WarmCachesTask { db: self.db.clone(), file_ids: file_ids.to_vec() }
    }

    /// Dependency discovery and cache warming as one job: the discovery query runs
    /// wherever the warming runs, not on the caller's thread. `retain` drops the
    /// dependencies the caller no longer wants warmed — an exclusion added since the id
    /// was issued — and is handed the whole batch, because resolving one directory
    /// serves every path under it.
    pub fn warm_dependencies_task<F>(&self, file_id: FileId, retain: F) -> WarmDependenciesTask<F>
    where
        F: FnOnce(Vec<FileId>) -> Vec<FileId>,
    {
        WarmDependenciesTask { db: self.db.clone(), file_id, retain }
    }

    pub fn highlight(&self, file_id: FileId) -> HighlightResult {
        syntax_highlighting::highlight(&self.db, file_id)
    }

    pub fn signature_help(&self, file_id: FileId, offset: u32) -> Option<SignatureHelp> {
        let offset = TextSize::from(offset);
        signature_help::signature_help(&self.db, file_id, offset)
    }

    pub fn format_file(&self, file_id: FileId, config: &FormattingConfig) -> FormattingResult {
        use ide_db::base_db::RootQueryDb;
        let parse = self.db.parse(file_id);
        let root = parse.syntax_node();
        formatting::format_file(&root, config)
    }

    pub fn format_range(
        &self,
        file_id: FileId,
        range: TextRange,
        config: &FormattingConfig,
    ) -> FormattingResult {
        use ide_db::base_db::RootQueryDb;
        let parse = self.db.parse(file_id);
        let root = parse.syntax_node();
        formatting::format_range(&root, range, config)
    }

    pub fn on_type_formatting(
        &self,
        file_id: FileId,
        offset: u32,
        char_typed: char,
        config: &FormattingConfig,
    ) -> Option<Vec<formatting::TextEdit>> {
        use ide_db::base_db::RootQueryDb;
        let parse = self.db.parse(file_id);
        let root = parse.syntax_node();
        let offset = TextSize::from(offset);
        formatting::on_char_typed(&root, offset, char_typed, config).map(|r| r.edits)
    }
}

impl Default for Analysis {
    fn default() -> Self {
        Self::new()
    }
}

pub struct WarmCachesTask {
    db: RootDatabaseImpl,
    file_ids: Vec<FileId>,
}

impl WarmCachesTask {
    pub fn cancellation_token(&self) -> salsa::CancellationToken {
        salsa::Database::cancellation_token(&self.db)
    }

    /// Runs as one attach scope, so a cancel of the token that lands inside one query
    /// stops the warming at the next instead of being wiped on that query's way out
    /// (see [`Analysis::attached`]).
    pub fn run(self) -> usize {
        salsa::attach(&self.db, || warm_files(&self.db, &self.file_ids));
        self.file_ids.len()
    }
}

fn warm_files(db: &RootDatabaseImpl, file_ids: &[FileId]) {
    use hir::{DefDatabase, ModuleId};

    for file_id in file_ids {
        let module_id = ModuleId::new(*file_id);
        let _ = db.symbol_tree(module_id);
        let _ = db.module_bodies(module_id);
    }
}

/// What a [`WarmDependenciesTask`] did. Discovery is timed apart from warming because
/// the point of the task is that the caller stops paying the discovery cost itself: a
/// caller that cannot see where the time went cannot tell whether it moved.
pub struct WarmedDependencies {
    pub discover_ms: u64,
    pub warmed: usize,
}

/// Discovery and declaration warming of one file's dependencies, off the caller's thread.
pub struct WarmDependenciesTask<F> {
    db: RootDatabaseImpl,
    file_id: FileId,
    retain: F,
}

impl<F> WarmDependenciesTask<F>
where
    F: FnOnce(Vec<FileId>) -> Vec<FileId>,
{
    pub fn cancellation_token(&self) -> salsa::CancellationToken {
        salsa::Database::cancellation_token(&self.db)
    }

    /// Runs as one attach scope from discovery to the last warmed file, so a cancel of
    /// the token that lands inside one query stops the job at the next instead of being
    /// wiped on that query's way out (see [`Analysis::attached`]).
    pub fn run(self) -> WarmedDependencies {
        use hir::{DefDatabase, ModuleId};

        let Self { db, file_id, retain } = self;
        salsa::attach(&db, || {
            let discover_start = std::time::Instant::now();
            let discovered = db.file_dependencies(ModuleId::new(file_id));
            let deps = retain(discovered.as_ref().clone());
            let discover_ms = discover_start.elapsed().as_millis() as u64;

            // External calls need declarations; lowering every method here retains
            // unrelated bodies. A requested body follows the ordinary query path.
            for dependency in &deps {
                let _ = db.symbol_tree(ModuleId::new(*dependency));
            }

            WarmedDependencies { discover_ms, warmed: deps.len() }
        })
    }
}

#[derive(Debug, Clone)]
pub struct NavigationTarget {
    pub file_id: FileId,
    pub range: TextRange,
    pub name: String,
    pub kind: SymbolKind,
}

#[derive(Debug, Clone)]
pub struct Location {
    pub file_id: FileId,
    pub range: TextRange,
}

#[derive(Debug, Clone)]
pub struct HoverResult {
    pub markup: String,
    pub range: Option<TextRange>,
}

/// How much of a file's map to build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutlineMode {
    /// Every declaration the module makes.
    Full,
    /// Only the region skeleton, without the methods and variables inside it.
    RegionsOnly,
}

/// One node of a file's map: what it is called, where it is, and what it is.
///
/// The kind is not a field of its own — it is read off [`SymbolDetail`] through
/// [`DocumentSymbol::kind`]. A separate field would be a second source of truth for the
/// same fact, free to say `Procedure` beside a `Variable`'s details.
#[derive(Debug, Clone)]
pub struct DocumentSymbol {
    pub name: String,
    pub range: TextRange,
    pub selection_range: TextRange,
    pub detail: SymbolDetail,
    pub children: Vec<DocumentSymbol>,
}

impl DocumentSymbol {
    pub fn kind(&self) -> SymbolKind {
        self.detail.kind()
    }
}

/// A region opened inside a method body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyRegion {
    /// The method whose body opens the region.
    pub method: Arc<str>,
    pub name: String,
    /// Paired by the markers alone, so an unbalanced region can reach past its method.
    pub range: TextRange,
    pub name_range: TextRange,
}

/// What a map node is, together with everything the parsed item already knows about it.
///
/// This is where a file map stops being a list of names: a consumer that has to open the
/// file again to learn whether a method is exported, which compilation directives it
/// carries and what its parameters are would be better off reading the file itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SymbolDetail {
    Procedure(MethodDetail),
    Function(MethodDetail),
    Variable(VariableDetail),
    Region,
}

impl SymbolDetail {
    pub fn kind(&self) -> SymbolKind {
        match self {
            Self::Procedure(_) => SymbolKind::Procedure,
            Self::Function(_) => SymbolKind::Function,
            Self::Variable(_) => SymbolKind::Variable,
            Self::Region => SymbolKind::Region,
        }
    }
}

/// A method's declaration, minus its body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodDetail {
    pub is_export: bool,
    /// Compilation directives in declaration order (`&НаКлиенте`, `&Вместо`, …).
    pub directives: Vec<AnnotationKind>,
    pub params: Vec<ParamDetail>,
}

/// A module variable's declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariableDetail {
    pub is_export: bool,
    pub directives: Vec<AnnotationKind>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamDetail {
    pub name: String,
    /// `Знач` / `Val`: the parameter is passed by value.
    pub by_value: bool,
    pub default: ParamDefault,
}

/// Whether a parameter has a default value, and whether its text could be named.
///
/// Three states rather than an `Option<String>`, because two of them are NOT the same
/// answer to "is this parameter optional": a declaration whose default expression cannot
/// be read is still optional, and reporting it as required changes the arity a consumer
/// derives from the signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamDefault {
    /// No `=` in the declaration: the caller must pass this argument.
    Required,
    /// Optional, and the default expression's text was recovered.
    Value(String),
    /// Optional — there is an `=` — but the expression's text could not be named.
    Unknown,
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<Analysis>();
    assert_send::<WarmCachesTask>();
};

/// In-code suppression directives must be honoured by the two entry points the LSP server and
/// the MCP server use — both route through `ide_diagnostics::file_diagnostics`, one directly and
/// one through the salsa-tracked `file_diagnostics_query`.
#[cfg(test)]
mod attached_scope_tests {
    use super::Analysis;
    use salsa::Database as _;
    use std::panic::AssertUnwindSafe;

    /// Salsa's own contract, stated so the door's test below is known to measure the
    /// door and not a changed salsa: a cancel that lands inside an OUTERMOST attach
    /// scope — which is what every tracked-fn body called from plain code is — is
    /// wiped when that scope exits.
    #[test]
    fn salsa_wipes_a_cancel_on_the_way_out_of_an_outermost_scope() {
        let analysis = Analysis::new();
        let token = analysis.database().cancellation_token();
        analysis.database().attach(|_| token.cancel());
        assert!(!token.is_cancelled(), "a cancel survived the exit of an outermost scope");
    }

    /// The same cancel, landing inside a query body that returns normally, is still
    /// there for the next checkpoint when the whole call is one attach scope.
    #[test]
    fn a_cancel_landing_inside_a_query_survives_to_the_next_checkpoint_under_the_door() {
        let analysis = Analysis::new();
        let token = analysis.database().cancellation_token();
        let outcome = salsa::Cancelled::catch(AssertUnwindSafe(|| {
            analysis.attached(|analysis| {
                let db = analysis.database();
                // The notification lands while a query body is on the stack.
                db.attach(|_| token.cancel());
                db.unwind_if_revision_cancelled();
                "walked to the end"
            })
        }));
        assert!(
            matches!(outcome, Err(salsa::Cancelled::Local)),
            "the cancel was wiped before the checkpoint: {outcome:?}"
        );
    }

    /// A dependency-warming job is one attach scope from discovery to the last warmed
    /// file. Input: `retain` lands a cancel inside a nested scope on the job's own
    /// handle, the way a cancel lands inside a query body, and hands back a file whose
    /// warming is the next checkpoint. Outside one scope there is no handle attached to
    /// land it on, and the job would warm on.
    #[test]
    fn a_cancel_landing_inside_the_dependency_job_stops_it() {
        use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
        use ide_db::vfs::{file_set::FileSet, VfsPath};
        use std::{cell::OnceCell, rc::Rc};

        let mut db = ide_db::RootDatabaseImpl::new();
        let file_id = super::FileId(0);
        let mut file_set = FileSet::new();
        file_set.insert(file_id, VfsPath::new("/test.bsl"));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
        db.set_file_source_root(file_id, SourceRootId(0));
        db.set_file_text(file_id, "Процедура Тест()\nКонецПроцедуры\n");
        let analysis = Analysis::from_database(db);

        let token = Rc::new(OnceCell::<salsa::CancellationToken>::new());
        let job_token = Rc::clone(&token);
        let task = analysis.warm_dependencies_task(file_id, move |_| {
            salsa::with_attached_database(|db| {
                salsa::attach(db, || job_token.get().expect("token set before run").cancel())
            });
            vec![file_id]
        });
        assert!(token.set(task.cancellation_token()).is_ok(), "token set once");

        let outcome = salsa::Cancelled::catch(AssertUnwindSafe(|| task.run().warmed));
        assert!(
            matches!(outcome, Err(salsa::Cancelled::Local)),
            "the job warmed past a cancel that landed inside it: {outcome:?}"
        );
    }

    #[test]
    fn dependency_warming_keeps_unrequested_method_bodies_cold() {
        use hir::{DefDatabase, MethodId, MethodIdInput, ModuleId};
        use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
        use ide_db::vfs::{file_set::FileSet, VfsPath};

        let mut db = ide_db::RootDatabaseImpl::new_with_salsa_events();
        let caller = super::FileId(0);
        let dependency = super::FileId(1);
        let mut files = FileSet::new();
        files.insert(caller, VfsPath::new("/root/CommonModules/Caller/Ext/Module.bsl"));
        files.insert(dependency, VfsPath::new("/root/CommonModules/Dependency/Ext/Module.bsl"));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(files));
        for file in [caller, dependency] {
            db.set_file_source_root(file, SourceRootId(0));
        }
        db.set_file_text(caller, "Процедура Caller()\nDependency.Target();\nКонецПроцедуры\n");
        db.set_file_text(
            dependency,
            "Процедура Target() Экспорт\nА = 1;\nКонецПроцедуры\n\
             Процедура Unrelated() Экспорт\nБ = 2;\nКонецПроцедуры\n",
        );
        let analysis = Analysis::from_database(db);
        let db = analysis.database();
        let warmed = analysis
            .warm_dependencies_task(caller, |deps| {
                assert_eq!(deps, vec![dependency], "use normal dependency discovery");
                assert!(db.salsa_events_reset());
                deps
            })
            .run();
        assert_eq!(warmed.warmed, 1);
        assert_eq!(db.salsa_family_churn("symbol_tree_query").unwrap().0, 1);
        assert_eq!(db.salsa_family_churn("module_bodies_query").unwrap().0, 0);
        assert_eq!(db.salsa_family_churn("method_lower_query").unwrap().0, 0);

        let module = ModuleId::new(dependency);
        let target = db.item_tree_ref(dependency).methods().next().unwrap().key();
        let method = MethodId { module, local_id: target };
        assert!(db.method_lower(MethodIdInput::new(db, method)).is_some());
        assert_eq!(db.salsa_family_churn("method_lower_query").unwrap().0, 1);

        // The explicit full warming command still prepares every body.
        assert_eq!(analysis.warm_caches_task(&[dependency]).run(), 1);
        assert_eq!(db.salsa_family_churn("module_bodies_query").unwrap().0, 1);
        assert_eq!(db.salsa_family_churn("method_lower_query").unwrap().0, 2);
    }

    #[test]
    fn the_door_nests_on_the_same_handle() {
        let analysis = Analysis::new();
        assert_eq!(analysis.attached(|outer| outer.attached(|_| 7)), 7);
    }

    /// The contract the door imposes on its body: one database per thread.
    #[test]
    #[should_panic(expected = "Cannot change database mid-query")]
    fn a_second_handle_inside_the_door_is_refused() {
        let analysis = Analysis::new();
        let other = Analysis::new();
        analysis.attached(|_| other.attached(|_| ()));
    }
}

#[cfg(test)]
mod suppression_surface_tests {
    use super::*;
    use ide_db::base_db::{
        DiagnosticsConfigInput, Locale, SourceDatabase, SourceRoot, SourceRootId,
    };
    use ide_db::vfs::{file_set::FileSet, VfsPath};
    use ide_db::RootDatabaseImpl;

    const PLAIN: &str = "Процедура Тест()\n    А = А;\nКонецПроцедуры\n";
    const SUPPRESSED: &str =
        "Процедура Тест()\n    // bsl-analyzer:off SelfAssign\n    А = А;\nКонецПроцедуры\n";

    fn analysis_for(code: &str) -> (Analysis, FileId) {
        let mut db = RootDatabaseImpl::new();
        let file_id = FileId(0);
        let mut file_set = FileSet::new();
        file_set.insert(file_id, VfsPath::new("/test.bsl"));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
        db.set_file_source_root(file_id, SourceRootId(0));
        db.set_file_text(file_id, code);
        (Analysis::from_database(db), file_id)
    }

    fn has_self_assign(diags: &[Diagnostic]) -> bool {
        diags.iter().any(|d| d.code == ide_diagnostics::DiagnosticCode::SelfAssign)
    }

    #[test]
    fn mcp_diagnostics_honours_suppression() {
        let config = DiagnosticsConfig::all_enabled();
        let (plain, fid) = analysis_for(PLAIN);
        assert!(has_self_assign(&plain.diagnostics(fid, &config)), "baseline must fire");
        let (supp, fid) = analysis_for(SUPPRESSED);
        assert!(!has_self_assign(&supp.diagnostics(fid, &config)), "directive must suppress");
    }

    #[test]
    fn lsp_cached_diagnostics_honour_suppression() {
        let input = DiagnosticsConfigInput::from_raw(
            Vec::<String>::new(),
            Vec::<String>::new(),
            Vec::<(String, String)>::new(),
            false,
            hir::dataflow::DEFAULT_MAX_ITERATIONS,
            Locale::default(),
            false,
        );
        let (plain, fid) = analysis_for(PLAIN);
        assert!(
            has_self_assign(&plain.file_diagnostics_cached(fid, input.clone())),
            "baseline must fire"
        );
        let (supp, fid) = analysis_for(SUPPRESSED);
        assert!(
            !has_self_assign(&supp.file_diagnostics_cached(fid, input)),
            "directive must suppress through the salsa-tracked query"
        );
    }
}

#[cfg(test)]
mod workspace_diagnostics_drift_tests {
    use super::*;
    use ide_db::base_db::{content_revision, SourceDatabase, SourceRoot, SourceRootId};
    use ide_db::vfs::{file_set::FileSet, VfsPath};
    use ide_db::RootDatabaseImpl;

    const BODY: &str = "Процедура Тест()\n    А = 1;\nКонецПроцедуры\n";

    const BEFORE_THE_EDIT: &str = "a text before the edit";

    /// Two disk files of one local root, both holding `BODY`: `FileId(1)` is recorded right,
    /// `FileId(0)` with the revision of `first_recorded`.
    fn two_file_analysis(dir: &std::path::Path, first_recorded: &str) -> Analysis {
        let mut db = RootDatabaseImpl::default();
        let mut file_set = FileSet::new();
        for (id, name) in [(0, "Drifted.bsl"), (1, "Steady.bsl")] {
            let path = dir.join(name);
            std::fs::write(&path, BODY).unwrap();
            file_set.insert(FileId(id), VfsPath::new(path));
        }
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
        for id in [0, 1] {
            db.set_file_source_root(FileId(id), SourceRootId(0));
        }
        db.set_file_revision_from_disk(FileId(0), content_revision(first_recorded));
        db.set_file_revision_from_disk(FileId(1), content_revision(BODY));
        Analysis::from_database(db)
    }

    #[test]
    fn workspace_diagnostics_aborts_on_a_file_changed_under_analysis() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let analysis = two_file_analysis(dir.path(), BEFORE_THE_EDIT);
        let swept = salsa::Cancelled::catch(std::panic::AssertUnwindSafe(|| {
            analysis.workspace_diagnostics(
                &[FileId(0), FileId(1)],
                DiagnosticsConfig::all_enabled().to_input(),
            )
        }));
        assert!(
            matches!(swept, Err(salsa::Cancelled::PendingWrite)),
            "a file changed under the sweep aborts it instead of being skipped: {:?}",
            swept.map(|files| files.len())
        );
    }

    #[test]
    fn workspace_diagnostics_parallel_aborts_on_a_file_changed_under_analysis() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let analysis = two_file_analysis(dir.path(), BEFORE_THE_EDIT);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let swept = salsa::Cancelled::catch(std::panic::AssertUnwindSafe(|| {
            analysis.workspace_diagnostics_parallel(
                &[FileId(0), FileId(1)],
                DiagnosticsConfig::all_enabled().to_input(),
                &pool,
            )
        }));
        assert!(
            matches!(swept, Err(salsa::Cancelled::PendingWrite)),
            "a file changed under the parallel sweep aborts it instead of being skipped: {:?}",
            swept.map(|files| files.len())
        );
    }

    #[test]
    fn workspace_diagnostics_parallel_registered_derivative_can_be_cancelled() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = stdx::test_temp::tempdir().unwrap();
        let analysis = two_file_analysis(dir.path(), BODY);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let registered = AtomicUsize::new(0);
        let result = salsa::Cancelled::catch(std::panic::AssertUnwindSafe(|| {
            analysis.workspace_diagnostics_parallel_with_cancellation(
                &[FileId(0), FileId(1)],
                DiagnosticsConfig::all_enabled().to_input(),
                &pool,
                |token| {
                    if registered.fetch_add(1, Ordering::SeqCst) > 0 {
                        token.cancel();
                    }
                },
            )
        }));
        assert!(registered.load(Ordering::SeqCst) >= 2);
        assert!(matches!(result, Err(salsa::Cancelled::Local | salsa::Cancelled::PropagatedPanic)));
    }

    #[test]
    fn workspace_diagnostics_parallel_registration_preserves_serial_results() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = stdx::test_temp::tempdir().unwrap();
        let analysis = two_file_analysis(dir.path(), BODY);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let files = [FileId(0), FileId(1)];
        let config = DiagnosticsConfig::all_enabled().to_input();
        let serial = analysis.workspace_diagnostics(&files, config.clone());
        let registered = AtomicUsize::new(0);
        let parallel = analysis.workspace_diagnostics_parallel_with_cancellation(
            &files,
            config,
            &pool,
            |_| {
                registered.fetch_add(1, Ordering::SeqCst);
            },
        );
        assert_eq!(parallel, serial);
        assert!(registered.load(Ordering::SeqCst) >= 3);
    }

    /// The same stand with `FileId(0)` recorded right and then deleted from disk.
    fn first_file_deleted(dir: &std::path::Path) -> Analysis {
        let analysis = two_file_analysis(dir, BODY);
        std::fs::remove_file(dir.join("Drifted.bsl")).unwrap();
        analysis
    }

    /// A file that is gone is not a write waiting to be applied: it costs the sweep its own
    /// entry, and the readable neighbour is still swept. The neighbour is what keeps this from
    /// passing on a sweep that skips everything.
    #[test]
    fn workspace_diagnostics_skips_a_file_deleted_under_analysis() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let analysis = first_file_deleted(dir.path());
        let swept = analysis.workspace_diagnostics(
            &[FileId(0), FileId(1)],
            DiagnosticsConfig::all_enabled().to_input(),
        );
        let swept_ids: Vec<FileId> = swept.iter().map(|(file_id, _)| *file_id).collect();
        assert_eq!(swept_ids, [FileId(1)], "only the deleted file is skipped");
    }

    #[test]
    fn workspace_diagnostics_parallel_skips_a_file_deleted_under_analysis() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let analysis = first_file_deleted(dir.path());
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let swept = analysis.workspace_diagnostics_parallel(
            &[FileId(0), FileId(1)],
            DiagnosticsConfig::all_enabled().to_input(),
            &pool,
        );
        let swept_ids: Vec<FileId> = swept.iter().map(|(file_id, _)| *file_id).collect();
        assert_eq!(swept_ids, [FileId(1)], "only the deleted file is skipped");
    }
}
