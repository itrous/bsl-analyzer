use std::sync::Arc;
use stdx::case::CaseExt;

use base_db::FileIdInput;
use bsl_metadata::MdoType;
use rustc_hash::{FxHashMap, FxHashSet};
use sdbl_hir::AttributeRead;

use vfs::FileId;

use crate::{
    body::ExternalRef,
    call_graph::{GraphNode, MethodDispatch, WorkspaceCallEdge},
    module_index::ModuleIndex,
    DefDatabase, ModuleBodies, ModuleData, ModuleId, WorkspaceMembers,
};

pub use crate::conditional_tree::conditional_tree_query;
pub use crate::item_tree::item_tree_query;
pub use crate::region_tree::region_tree_query;
pub use crate::symbol_tree::symbol_tree_query;
pub use crate::workspace_index::workspace_index_query;

/// `heap_size` estimators wired into Salsa's `memory_usage` report. Each returns an
/// approximate live-heap byte count for the query's memoised output: hashbrown
/// table capacity is derived from length (load factor 7/8), owned `String`/`Vec`
/// payloads are summed, and `Name`s contribute their non-inlined `SmolStr` length.
/// Over-approximate by design — the goal is a per-ingredient memory map.
mod heap_estimate {
    use super::*;
    use crate::call_graph::{CallTarget, ModuleCallSummary};
    use crate::heap_estimate::{name_bytes, vec_bytes};

    pub(super) fn module_data_heap(v: &Arc<ModuleData>) -> usize {
        let d = &**v;
        std::mem::size_of::<ModuleData>()
            + d.name.as_ref().map_or(0, name_bytes)
            + vec_bytes::<crate::MethodId>(d.procedures.len())
            + vec_bytes::<crate::MethodId>(d.functions.len())
            + vec_bytes::<crate::VariableId>(d.variables.len())
    }

    pub(super) fn module_bodies_heap(v: &Arc<ModuleBodies>) -> usize {
        v.estimated_heap()
    }

    pub(super) fn foreign_handler_bindings_heap(
        v: &Arc<crate::call_graph::ForeignHandlerBindings>,
    ) -> usize {
        std::mem::size_of::<crate::call_graph::ForeignHandlerBindings>()
            + crate::heap_estimate::map_table_bytes::<intern::NormName, ()>(v.len())
    }

    pub(super) fn file_foreign_handler_bindings_heap(
        v: &Arc<[crate::call_graph::ForeignHandlerBinding]>,
    ) -> usize {
        vec_bytes::<crate::call_graph::ForeignHandlerBinding>(v.len())
            + v.iter()
                .map(|b| {
                    name_bytes(&b.handler_name) + b.receiver_root.as_ref().map_or(0, name_bytes)
                })
                .sum::<usize>()
    }

    pub(super) fn file_notify_module_names_heap(v: &Arc<super::FileNotifyModuleNames>) -> usize {
        std::mem::size_of::<super::FileNotifyModuleNames>()
            + vec_bytes::<intern::NormName>(v.module_names.len())
    }

    pub(super) fn notify_module_spellings_heap(v: &Arc<super::NotifyModuleSpellings>) -> usize {
        std::mem::size_of::<super::NotifyModuleSpellings>()
            + crate::heap_estimate::map_table_bytes::<String, intern::NormName>(v.by_folded.len())
            + v.by_folded.keys().map(String::capacity).sum::<usize>()
    }

    pub(super) fn notify_module_name_index_heap(v: &Arc<super::NotifyModuleNameIndex>) -> usize {
        let mut bytes = std::mem::size_of::<super::NotifyModuleNameIndex>()
            + crate::heap_estimate::map_table_bytes::<intern::NormName, Box<[FileId]>>(
                v.by_name.len(),
            )
            + vec_bytes::<FileId>(v.change_and_validate.len())
            + vec_bytes::<FileId>(v.common_module_candidates.len());
        for files in v.by_name.values() {
            bytes += vec_bytes::<FileId>(files.len());
        }
        bytes
    }

    fn call_target_name_heap(target: &CallTarget) -> usize {
        match target {
            CallTarget::QualifiedModule { module_name, method_name } => {
                name_bytes(module_name) + name_bytes(method_name)
            }
            CallTarget::ManagerAccess { object_name, method_name, .. } => {
                name_bytes(object_name) + method_name.as_ref().map_or(0, name_bytes)
            }
            CallTarget::ThisObjectMethod { method_name }
            | CallTarget::DynamicMethod { method_name, .. } => name_bytes(method_name),
            CallTarget::RegisterMovement { register_name } => name_bytes(register_name),
            CallTarget::Local { .. } | CallTarget::Unresolved => 0,
        }
    }

    pub(super) fn module_call_summary_heap(v: &Arc<ModuleCallSummary>) -> usize {
        use crate::call_graph::{
            CallEdge, DynamicNotifySignatureAnalysisGap, DynamicNotifySignatureHandler,
            FormEventEntry, IdleReg, MethodSummary, NameLiteralRefSite, NotifyConstructorCandidate,
            NotifyReg, NotifyTarget, SetActionReg,
        };

        let s = &**v;
        let mut bytes = std::mem::size_of::<ModuleCallSummary>();

        bytes += vec_bytes::<MethodSummary>(s.methods.len());
        for m in &s.methods {
            bytes += name_bytes(&m.name);
        }
        bytes += vec_bytes::<CallEdge>(s.call_edges.len());
        for e in &s.call_edges {
            bytes += call_target_name_heap(&e.target);
        }
        bytes += vec_bytes::<NotifyConstructorCandidate>(s.notify_candidates.len());
        bytes += vec_bytes::<crate::name::Name>(s.notify_signature_handlers.len());
        for handler in &s.notify_signature_handlers {
            bytes += name_bytes(handler);
        }
        bytes += vec_bytes::<crate::name::Name>(s.notify_additional_signature_handlers.len());
        for handler in &s.notify_additional_signature_handlers {
            bytes += name_bytes(handler);
        }
        bytes += vec_bytes::<crate::name::Name>(s.notify_dynamic_signature_handlers.len());
        for handler in &s.notify_dynamic_signature_handlers {
            bytes += name_bytes(handler);
        }
        bytes += vec_bytes::<DynamicNotifySignatureHandler>(
            s.notify_dynamic_signature_handler_sites.len(),
        );
        for site in &s.notify_dynamic_signature_handler_sites {
            bytes += name_bytes(&site.handler_name);
        }
        bytes += vec_bytes::<DynamicNotifySignatureAnalysisGap>(
            s.notify_dynamic_signature_analysis_incomplete.len(),
        );
        for gap in &s.notify_dynamic_signature_analysis_incomplete {
            bytes += name_bytes(&gap.array_name);
        }
        bytes += vec_bytes::<NotifyReg>(s.notify_regs.len());
        for r in &s.notify_regs {
            bytes += name_bytes(&r.callback_name);
            if let NotifyTarget::Module(name) = &r.target {
                bytes += name_bytes(name);
            }
        }
        bytes += vec_bytes::<IdleReg>(s.idle_handler_regs.len());
        for r in &s.idle_handler_regs {
            bytes += name_bytes(&r.handler_name);
        }
        bytes += vec_bytes::<SetActionReg>(s.set_action_regs.len());
        for r in &s.set_action_regs {
            bytes += name_bytes(&r.handler_name);
        }
        bytes += vec_bytes::<u32>(s.name_literal_refs.len());
        bytes += vec_bytes::<NameLiteralRefSite>(s.name_literal_ref_sites.len());
        bytes += vec_bytes::<FormEventEntry>(s.form_entries.len());
        for f in &s.form_entries {
            bytes += f.event_type.capacity() + name_bytes(&f.handler_name);
        }
        bytes
    }

    pub(super) fn file_external_refs_heap(v: &Arc<Vec<ExternalRef>>) -> usize {
        let mut bytes = vec_bytes::<ExternalRef>(v.len());
        for ext in v.iter() {
            bytes += crate::external_ref_name_heap(ext);
        }
        bytes
    }

    fn resolved_target_name_heap(target: &crate::call_graph::ResolvedTarget) -> usize {
        use crate::call_graph::ResolvedTarget;
        match target {
            ResolvedTarget::Method(_) => 0,
            ResolvedTarget::Mdo { object_name, .. } => name_bytes(object_name),
            ResolvedTarget::Unresolved(t) => call_target_name_heap(t),
        }
    }

    pub(super) fn resolved_module_summary_heap(
        v: &Arc<crate::call_graph::ResolvedModuleSummary>,
    ) -> usize {
        use crate::call_graph::ResolvedCallEdge;

        let s = &**v;
        let mut bytes = std::mem::size_of::<crate::call_graph::ResolvedModuleSummary>();
        bytes += vec_bytes::<ResolvedCallEdge>(s.edges.len());
        for e in &s.edges {
            bytes += resolved_target_name_heap(&e.target);
        }
        bytes
    }

    pub(super) fn file_dependencies_heap(v: &Arc<Vec<FileId>>) -> usize {
        vec_bytes::<FileId>(v.len())
    }
}

/// Approximate heap owned by a module call summary for Salsa caches in dependent crates.
#[doc(hidden)]
pub fn module_call_summary_heap(summary: &Arc<crate::call_graph::ModuleCallSummary>) -> usize {
    heap_estimate::module_call_summary_heap(summary)
}

// Condensed per-module data (built from item_tree, no green-tree pin): on the
// cross-module resolution path. The cap holds a whole workspace, like `item_tree`'s,
// so a trim never costs a later request a re-derivation. (`module_bodies` below
// stays low — it is the heavy lowered HIR, needed only while a module's own file is
// analyzed.)
#[salsa::tracked(eviction(policy = sieve, capacity = 65536), heap_size = heap_estimate::module_data_heap, returns(ref))]
pub fn module_data_query<'db>(
    db: &'db dyn DefDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<ModuleData> {
    let _span = tracing::info_span!("module_data", ?file_id_input).entered();
    let file_id = file_id_input.file_id(db);
    let tree = db.item_tree(file_id);
    let module_id = ModuleId::new(file_id);
    Arc::new(ModuleData::from_item_tree(module_id, tree))
}

fn module_code_lower_heap(v: &Arc<crate::body::LowerResult>) -> usize {
    crate::body::lower_result_heap(&Some(Arc::clone(v)))
}

/// Module-level code (statements outside any method) lowered from the file
/// root with the file's own line index; its positions are file positions.
#[salsa::tracked(lru = 1024, heap_size = module_code_lower_heap, returns(ref))]
pub fn module_code_lower_query<'db>(
    db: &'db dyn DefDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<crate::body::LowerResult> {
    let file_id = file_id_input.file_id(db);
    let _span = tracing::info_span!("module_code_lower", ?file_id_input).entered();
    let parse = db.parse_ref(file_id);
    let text = db.file_text_ref(file_id);
    let line_index = Arc::new(line_index::LineIndex::new(text));
    Arc::new(crate::body::lower_module_code(&parse.syntax_node(), Some(line_index)))
}

#[salsa::tracked(lru = 128, heap_size = heap_estimate::module_bodies_heap, returns(ref))]
pub fn module_bodies_query<'db>(
    db: &'db dyn DefDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<ModuleBodies> {
    let _span = tracing::info_span!("module_bodies", ?file_id_input).entered();
    let file_id = file_id_input.file_id(db);
    let module_id = ModuleId::new(file_id);

    let result = crate::lower_module_bodies(db, module_id);

    Arc::new(result)
}

/// Switch the lowering memos' LRU caps between the interactive profile and a
/// small sweep profile. Lowered bodies are the second-largest retained value after
/// parse trees (megabytes per module), and during a chunked whole-workspace sweep a
/// closed file's bodies are needed only while its own chunk is analyzed — so the
/// sweep shrinks the caps and restores the interactive ones when it ends. The
/// interactive values must stay equal to the `lru` literals on the queries; the
/// per-method chain keeps its interactive retention order (`method_syntax` ≥
/// `method_lower` ≥ `method_body` ≥ `infer_method`), which a sweep, having no
/// edits to validate against, does not need. The new caps take effect at the next
/// LRU trim; they evict nothing by themselves. Like any salsa write, this cancels
/// in-flight snapshots — call it only from points that may already trim.
pub fn set_lowering_lru_sweep_mode(db: &mut dyn crate::ConfigsDatabase, sweep: bool) {
    const FILE_INTERACTIVE: usize = 128;
    const FILE_SWEEP: usize = 16;
    const FILE_WIDE_INTERACTIVE: usize = 256;
    const FILE_WIDE_SWEEP: usize = 32;
    const SDBL_FILE_INTERACTIVE: usize = 64;
    const SDBL_FILE_SWEEP: usize = 16;
    const MODULE_CODE_INTERACTIVE: usize = 1024;
    const NAME_OFFSETS_INTERACTIVE: usize = 1024;
    const NAME_OFFSETS_SWEEP: usize = 64;
    const METHOD_INTERACTIVE: usize = 8192;
    const METHOD_SWEEP: usize = 2048;
    let file_cap = if sweep { FILE_SWEEP } else { FILE_INTERACTIVE };
    let file_wide_cap = if sweep { FILE_WIDE_SWEEP } else { FILE_WIDE_INTERACTIVE };
    let sdbl_file_cap = if sweep { SDBL_FILE_SWEEP } else { SDBL_FILE_INTERACTIVE };
    let module_code_cap = if sweep { FILE_SWEEP } else { MODULE_CODE_INTERACTIVE };
    let name_offsets_cap = if sweep { NAME_OFFSETS_SWEEP } else { NAME_OFFSETS_INTERACTIVE };
    let method_cap = if sweep { METHOD_SWEEP } else { METHOD_INTERACTIVE };
    module_bodies_query::set_lru_capacity(db, file_cap);
    module_code_lower_query::set_lru_capacity(db, module_code_cap);
    module_call_summary_query::set_lru_capacity(db, file_wide_cap);
    resolved_module_summary_query::set_lru_capacity(db, file_wide_cap);
    crate::effective_module::set_lru_capacities(db, file_wide_cap, file_cap, sdbl_file_cap);
    crate::sdbl_cache::set_sdbl_lru_capacities(db, method_cap, file_cap, sdbl_file_cap);
    crate::conditional_tree::set_lru_capacity(db, file_wide_cap);
    crate::region_tree::set_lru_capacity(db, file_wide_cap);
    crate::name_usage_index::set_file_name_offsets_lru_capacity(db, name_offsets_cap);
    crate::method_syntax::set_lru_capacity(db, method_cap);
    crate::method_slab::set_lru_capacity(db, method_cap);
    crate::method_body::set_lru_capacity(db, method_cap);
}

#[salsa::tracked(lru = 16, heap_size = crate::workspace::module_members_heap, returns(clone))]
pub fn module_members_query(
    db: &dyn DefDatabase,
    source_root_input: base_db::SourceRootInput,
) -> Arc<WorkspaceMembers> {
    let source_root = source_root_input.root(db);
    let file_set = source_root.file_set();
    let files: Vec<_> = source_root
        .iter()
        .filter(|&file_id| crate::workspace::is_bsl_source(file_set, file_id))
        .collect();
    let _span = tracing::info_span!("module_members", file_count = files.len()).entered();
    Arc::new(crate::workspace::module_members(db, &files))
}

/// The handler bindings one file makes into other modules
/// ([`crate::call_graph::collect_foreign_handler_bindings`]), sorted and deduplicated.
/// Only the methods whose text holds a binding-method name token are lowered: the fold
/// below visits every candidate file of the source root, and lowering whole modules
/// there would cost a large configuration about as much as analysing it.
#[salsa::tracked(heap_size = heap_estimate::file_foreign_handler_bindings_heap, returns(clone))]
pub fn file_foreign_handler_bindings_query<'db>(
    db: &'db dyn DefDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<[crate::call_graph::ForeignHandlerBinding]> {
    let file_id = file_id_input.file_id(db);
    // The tree's own tokens rather than the file's name-offset index: building that
    // index for a candidate the batch never analyses would leave a memo of every name
    // of the file resident, for the sake of six.
    let offsets: Vec<u32> = db
        .parse_ref(file_id)
        .syntax_node()
        .descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .filter(|token| token.kind().is_name_token() && is_handler_binding_token(token.text()))
        .map(|token| u32::from(token.text_range().start()))
        .collect();
    if offsets.is_empty() {
        return Arc::from([]);
    }

    let module_id = ModuleId::new(file_id);
    let item_tree = db.item_tree_ref(file_id);
    let mut bindings = Vec::new();
    let mut outside_methods = offsets.clone();
    for item in item_tree.methods() {
        let range = item.source_range();
        if !offsets.iter().any(|&offset| range.contains(offset.into())) {
            continue;
        }
        outside_methods.retain(|&offset| !range.contains(offset.into()));
        let input = crate::MethodIdInput::new(
            db,
            crate::MethodId { module: module_id, local_id: item.key() },
        );
        if let Some(lowered) = crate::method_body::method_lower_query(db, input) {
            crate::call_graph::collect_foreign_handler_bindings(&lowered.body, &mut bindings);
        }
    }
    if !outside_methods.is_empty() {
        let module_code = module_code_lower_query(db, file_id_input);
        crate::call_graph::collect_foreign_handler_bindings(&module_code.body, &mut bindings);
    }
    bindings.sort_unstable();
    bindings.dedup();
    Arc::from(bindings)
}

/// Whether a name token spells one of [`HANDLER_BINDING_TOKENS`], in any letter case.
fn is_handler_binding_token(text: &str) -> bool {
    HANDLER_BINDING_TOKENS.iter().any(|token| stdx::case::starts_with_ignore_case(text, token))
        && HANDLER_BINDING_TOKENS.contains(&stdx::case::fold_lower_per_char(text).as_str())
}

/// Method names that can bind a handler collected by
/// [`crate::call_graph::collect_foreign_handler_bindings`].
const HANDLER_BINDING_TOKENS: &[&str] = &[
    "подключитьобработчикожидания",
    "attachidlehandler",
    "подключитьобработчикизмененияданных",
    "attachdatachangehandler",
    "установитьдействие",
    "setaction",
];

/// Every handler name bound by string to another module's object anywhere in the
/// source root - the fold of [`file_foreign_handler_bindings_query`] over the files
/// that call a binding method on a receiver, minus bindings whose receiver is a common
/// module (an exported method that merely shares the platform method's name).
/// A form module consults it to keep a procedure wired from ANOTHER module (a helper
/// handed the form) out of `UnusedLocalMethod`/`UnusedParameters`.
#[salsa::tracked(
    lru = 4,
    heap_size = heap_estimate::foreign_handler_bindings_heap,
    returns(clone)
)]
pub fn workspace_foreign_handler_bindings_query(
    db: &dyn DefDatabase,
    source_root_input: base_db::SourceRootInput,
) -> Arc<crate::call_graph::ForeignHandlerBindings> {
    let _span = tracing::info_span!("workspace_foreign_handler_bindings").entered();
    let started = std::time::Instant::now();
    let source_root = source_root_input.root(db);
    let file_set = source_root.file_set();
    // A text scan, not the source root's name-usage index: that index parses every
    // file of the root inside this one query, serially, while the fold needs only the
    // few files that call a binding method on a receiver.
    let files: Vec<FileId> = foreign_handler_binding_scan_files(db, source_root_input)
        .into_iter()
        .filter(|&file_id| {
            db.unwind_if_revision_cancelled();
            *file_mentions_handler_binding_query(db, FileIdInput::new(db, file_id))
        })
        .collect();

    let common_modules: FxHashSet<intern::NormName> = source_root
        .iter()
        .filter_map(|file_id| file_set.path_for_file(&file_id))
        .filter_map(|path| {
            crate::workspace::common_module_name_from_path(&path.as_path().to_string_lossy())
        })
        .map(|name| intern::NormName::intern(name.as_str()))
        .collect();

    let candidates = files.len();
    let mut names: FxHashSet<intern::NormName> = FxHashSet::default();
    for file_id in files {
        db.unwind_if_revision_cancelled();
        let input = FileIdInput::new(db, file_id);
        for binding in file_foreign_handler_bindings_query(db, input).iter() {
            let received_by_common_module = binding.receiver_root.as_ref().is_some_and(|root| {
                common_modules.contains(&intern::NormName::intern(root.as_str()))
            });
            if !received_by_common_module {
                names.insert(intern::NormName::intern(binding.handler_name.as_str()));
            }
        }
    }
    tracing::info!(
        candidates = candidates,
        names = names.len(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "ForeignHandlerBindings built"
    );
    Arc::new(crate::call_graph::ForeignHandlerBindings::new(names))
}

/// The files [`workspace_foreign_handler_bindings_query`] scans: every BSL source of
/// the root.
pub fn foreign_handler_binding_scan_files(
    db: &dyn DefDatabase,
    source_root_input: base_db::SourceRootInput,
) -> Vec<FileId> {
    let source_root = source_root_input.root(db);
    let file_set = source_root.file_set();
    source_root
        .iter()
        .filter(|&file_id| crate::workspace::is_bsl_source(file_set, file_id))
        .collect()
}

/// One file's share of [`workspace_foreign_handler_bindings_query`]: its pre-filter and,
/// for a candidate, its bindings. The fold runs these one file after another; a batch
/// computes them across its worker pool first, so that the fold only reads memos.
pub fn prime_file_foreign_handler_bindings(db: &dyn DefDatabase, file_id: FileId) {
    let input = FileIdInput::new(db, file_id);
    if *file_mentions_handler_binding_query(db, input) {
        let _ = file_foreign_handler_bindings_query(db, input);
    }
}

/// Whether the file's text calls a [`HANDLER_BINDING_TOKENS`] method on a receiver
/// (`.ПодключитьОбработчикОжидания`, any letter case) - a pre-filter that reads the
/// text without parsing it. A bare call binds the current module, which the
/// same-module summary facts already cover, so it does not make a file a candidate.
/// The text is read unmemoised: the fold scans every file of the root, and only the
/// few candidates need their text again.
#[salsa::tracked]
pub fn file_mentions_handler_binding_query<'db>(
    db: &'db dyn DefDatabase,
    file_id_input: FileIdInput<'db>,
) -> bool {
    let _span = tracing::info_span!("file_mentions_handler_binding").entered();
    mentions_handler_binding(&base_db::file_text_unmemoized(db, file_id_input.file_id(db)))
}

/// The text test behind [`file_mentions_handler_binding_query`], folding case one char at
/// a time at each dot rather than lowering a copy of the whole text: the scan visits
/// every file of the root, and nearly every file fails it.
fn mentions_handler_binding(text: &str) -> bool {
    text.match_indices('.').any(|(dot, _)| {
        let after = skip_trivia(&text[dot + 1..]);
        HANDLER_BINDING_TOKENS.iter().any(|token| stdx::case::starts_with_ignore_case(after, token))
    })
}

/// `text` past leading whitespace and `//` comments: the parser joins a member access
/// across both, so the pre-filter must too.
fn skip_trivia(mut text: &str) -> &str {
    loop {
        text = text.trim_start();
        match text.strip_prefix("//") {
            Some(comment) => text = comment.find('\n').map_or("", |eol| &comment[eol..]),
            None => return text,
        }
    }
}

/// Whether the file's text names a callback-description constructor type in any letter
/// case. `Новый <spelling>(…)` and `Новый("<spelling>", …)` are the only shapes that can
/// become a notify candidate, so a file that names no spelling holds none - and without
/// one the semantic notify projection produces no registrations and cannot report
/// incompleteness (it only clears `name_literal_ref_sites`). The graph build's completeness
/// screen uses this to skip the whole body-lowering projection for most modules of a
/// workspace.
///
/// shortcut: the soundness of the skip rests on every candidate naming one of the
/// spellings [`bsl_platform::callback_description_type_spelling_keys`] lists, because
/// the text scan runs before the bodies the candidate detection walks. A candidate
/// source with a different spelling — or one recovered without a name in the text —
/// must extend that fact list, or this prefilter has to move to a structural check.
#[salsa::tracked]
pub fn file_mentions_notify_constructor_query<'db>(
    db: &'db dyn DefDatabase,
    file_id_input: FileIdInput<'db>,
) -> bool {
    let text = base_db::file_text_unmemoized(db, file_id_input.file_id(db));
    mentions_notify_constructor(&text)
}

/// The text test behind [`file_mentions_notify_constructor_query`]: the spellings come
/// from the same facts [`crate::call_graph::is_notify_constructor_candidate`] matches
/// against, folded once, and the text is folded on the fly so no per-file copy is made.
pub fn mentions_notify_constructor(text: &str) -> bool {
    bsl_platform::callback_description_type_spelling_keys()
        .iter()
        .any(|key| stdx::case::contains_ignore_case(text, key))
}

/// The compact lexical share of one file for common-module notification targets:
/// which canonical common-module names its standalone name tokens mention, and whether
/// the file carries a change-and-validate annotation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileNotifyModuleNames {
    positive: bool,
    module_names: Box<[intern::NormName]>,
    has_change_and_validate: bool,
}

impl FileNotifyModuleNames {
    pub fn is_positive(&self) -> bool {
        self.positive
    }

    pub fn module_names(&self) -> &[intern::NormName] {
        &self.module_names
    }

    pub fn has_change_and_validate(&self) -> bool {
        self.has_change_and_validate
    }
}

/// The source root's common-module spellings, built once per index. Its value changes
/// only when the set of common-module names changes, so adding or removing an ordinary
/// module file backdates it and retains the per-file lexical shares.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotifyModuleSpellings {
    by_folded: FxHashMap<String, intern::NormName>,
}

#[salsa::tracked(
    lru = 16,
    heap_size = heap_estimate::notify_module_spellings_heap,
    returns(clone)
)]
pub fn notify_module_spellings_query(
    db: &dyn DefDatabase,
    source_root_input: base_db::SourceRootInput,
) -> Arc<NotifyModuleSpellings> {
    let index = module_index_query(db, source_root_input);
    let mut by_folded = FxHashMap::default();
    for spelling in index.common_module_display_names() {
        by_folded.insert(spelling.fold_lower(), intern::NormName::intern(spelling));
    }
    Arc::new(NotifyModuleSpellings { by_folded })
}

/// One positive file's lexical module-name share. Non-positive and unreadable files
/// short-circuit to the empty value without lexing.
#[salsa::tracked(
    heap_size = heap_estimate::file_notify_module_names_heap,
    returns(clone)
)]
pub fn file_notify_module_names_query<'db>(
    db: &'db dyn DefDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<FileNotifyModuleNames> {
    let file_id = file_id_input.file_id(db);
    db.unwind_if_revision_cancelled();
    if db.file_is_unread(file_id) || !file_mentions_notify_constructor_query(db, file_id_input) {
        return Arc::new(FileNotifyModuleNames::default());
    }
    let source_root_id = db.file_source_root_input(file_id).source_root_id(db);
    let spellings = notify_module_spellings_query(db, db.source_root_input(source_root_id));
    let text = base_db::file_text_unmemoized(db, file_id);
    let tokens: Vec<syntax::LineToken> =
        parser::line_tokens(&text).into_iter().filter(|token| !token.kind.is_trivia()).collect();
    let mut names: Vec<intern::NormName> = Vec::new();
    let mut has_change_and_validate = false;
    let mut folded = String::new();
    for (index, token) in tokens.iter().enumerate() {
        if index & 0xfff == 0 {
            db.unwind_if_revision_cancelled();
        }
        if token.kind == syntax::SyntaxKind::ANN_CHANGE_AND_VALIDATE {
            has_change_and_validate = true;
            continue;
        }
        if !token.kind.is_name_token() {
            continue;
        }
        if tokens.get(index + 1).is_some_and(|next| next.kind == syntax::SyntaxKind::DOT) {
            continue;
        }
        let start = usize::from(token.range.start());
        let end = usize::from(token.range.end());
        let Some(slice) = text.get(start..end) else { continue };
        stdx::case::fold_lower_into(slice, &mut folded);
        if let Some(&name) = spellings.by_folded.get(folded.as_str()) {
            names.push(name);
        }
    }
    names.sort_unstable_by_key(|name| name.as_str());
    names.dedup();
    Arc::new(FileNotifyModuleNames {
        positive: true,
        module_names: names.into_boxed_slice(),
        has_change_and_validate,
    })
}

/// The source root's reverse lexical index: for every canonical common-module name the
/// readable positive files that mention it as a standalone name token, plus the files
/// with change-and-validate annotations and all positive files as the fallback for an
/// owner the path index cannot name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotifyModuleNameIndex {
    by_name: FxHashMap<intern::NormName, Box<[FileId]>>,
    change_and_validate: Box<[FileId]>,
    common_module_candidates: Box<[FileId]>,
}

impl NotifyModuleNameIndex {
    /// Registrator files that may name this module: lexical mentions plus
    /// change-and-validate files, whose spliced local context may change.
    pub fn candidates_for_module(&self, module_name: &str) -> Vec<FileId> {
        let key = intern::NormName::intern(module_name);
        let mut files = Vec::new();
        if let Some(by_name) = self.by_name.get(&key) {
            files.extend_from_slice(by_name);
        }
        files.extend_from_slice(&self.change_and_validate);
        files.sort_unstable();
        files.dedup();
        files
    }

    /// Every positive file of the root, kept for an owner whose path does not map to a
    /// module name — the path index does not prove such invisibility.
    pub fn all_positive_candidates(&self) -> &[FileId] {
        &self.common_module_candidates
    }
}

#[salsa::tracked(
    lru = 8,
    heap_size = heap_estimate::notify_module_name_index_heap,
    returns(clone)
)]
pub fn notify_module_name_index_query(
    db: &dyn DefDatabase,
    source_root_input: base_db::SourceRootInput,
) -> Arc<NotifyModuleNameIndex> {
    let _span = tracing::info_span!("notify_module_name_index").entered();
    let mut by_name: FxHashMap<intern::NormName, Vec<FileId>> = FxHashMap::default();
    let mut change_and_validate = Vec::new();
    let mut all_positive = Vec::new();
    for file_id in foreign_handler_binding_scan_files(db, source_root_input) {
        db.unwind_if_revision_cancelled();
        if db.file_is_unread(file_id) {
            continue;
        }
        let input = FileIdInput::new(db, file_id);
        let share = file_notify_module_names_query(db, input);
        if !share.is_positive() {
            continue;
        }
        all_positive.push(file_id);
        if share.has_change_and_validate() {
            change_and_validate.push(file_id);
        }
        for &name in share.module_names() {
            by_name.entry(name).or_default().push(file_id);
        }
    }
    let by_name = by_name
        .into_iter()
        .map(|(name, mut files)| {
            files.sort_unstable();
            files.dedup();
            (name, files.into_boxed_slice())
        })
        .collect();
    all_positive.sort_unstable();
    all_positive.dedup();
    change_and_validate.sort_unstable();
    change_and_validate.dedup();
    Arc::new(NotifyModuleNameIndex {
        by_name,
        change_and_validate: change_and_validate.into_boxed_slice(),
        common_module_candidates: all_positive.into_boxed_slice(),
    })
}

/// One file's share of [`notify_module_name_index_query`].
pub fn prime_file_notify_module_names(db: &dyn DefDatabase, file_id: FileId) {
    let _ = file_notify_module_names_query(db, FileIdInput::new(db, file_id));
}

#[salsa::tracked(lru = 256, heap_size = heap_estimate::module_call_summary_heap, returns(clone))]
pub fn module_call_summary_query<'db>(
    db: &'db dyn DefDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<crate::call_graph::ModuleCallSummary> {
    let _span = tracing::info_span!("module_call_summary", ?file_id_input).entered();
    let file_id = file_id_input.file_id(db);
    let module_id = ModuleId::new(file_id);

    let item_tree = db.item_tree_ref(file_id);
    let module_bodies = db.module_bodies_ref(module_id);
    let module_metadata = db.module_metadata(module_id);

    let form_handlers: &[bsl_metadata::FormEventHandler] =
        module_metadata.form.as_ref().map(|f| f.event_handlers.as_slice()).unwrap_or(&[]);

    Arc::new(crate::call_graph::extract_call_summary_with_cancellation(
        item_tree,
        module_bodies,
        form_handlers,
        Some(&module_metadata),
        &mut || db.unwind_if_revision_cancelled(),
    ))
}

/// Manager-collection names (exact normalized spellings) shadowed by the typed main
/// attribute's owner object or register on an ordinary form (`FormType::Ordinary`),
/// resolved lazily via `ConfigsDatabase`.
///
/// Ordinary forms expose their main object/register visible fields as bare names (without
/// `independent_separators`, which belong only to the object's own module), while
/// `ModuleMetadata.mdo` is intentionally empty for `FormModule`.
pub(crate) fn ordinary_form_main_manager_shadows(
    db: &dyn crate::configs::ConfigsDatabase,
    module_id: ModuleId,
) -> FxHashSet<intern::NormName> {
    let mut shadows = FxHashSet::default();
    let meta = db.module_metadata(module_id);
    if meta.module_type != bsl_metadata::ModuleType::FormModule {
        return shadows;
    }
    let Some(form) = meta.form.as_deref().filter(|form| form.is_ordinary()) else {
        return shadows;
    };
    let Some(main_attr) = form.main_attribute() else {
        return shadows;
    };
    let record = |name: &str| {
        if crate::body::ManagerType::from_name(name).is_some() {
            shadows.insert(intern::NormName::intern(name));
        }
    };
    match &main_attr.attr_type {
        bsl_metadata::AttributeType::Ref { mdo_type, name }
            if crate::ty::MetadataKind::object_kind_for(*mdo_type).is_some() =>
        {
            if let Some(mdo) = db.resolve_metadata_object(module_id.file_id, *mdo_type, name) {
                crate::call_graph::for_each_mdo_member_name(&mdo, false, record);
            }
        }
        bsl_metadata::AttributeType::Ref { mdo_type, name }
            if crate::ty::MetadataKind::record_set_kind_for(*mdo_type).is_some() =>
        {
            if let Some(reg) = db.resolve_register(module_id.file_id, *mdo_type, name) {
                crate::call_graph::for_each_register_member_name(&reg, record);
            }
        }
        bsl_metadata::AttributeType::InformationRegisterRecordManager { name } => {
            if let Some(reg) =
                db.resolve_register(module_id.file_id, MdoType::InformationRegister, name)
            {
                crate::call_graph::for_each_register_member_name(&reg, record);
            }
        }
        _ => {}
    }
    shadows
}

#[salsa::tracked(
    lru = 256,
    heap_size = heap_estimate::resolved_module_summary_heap,
    returns(clone)
)]
pub fn resolved_module_summary_query<'db>(
    db: &'db dyn crate::configs::ConfigsDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<crate::call_graph::ResolvedModuleSummary> {
    use crate::call_graph::{
        CallTarget, EdgeKind, EdgeProvenance, ResolvedCallEdge, ResolvedTarget,
    };

    let _span = tracing::info_span!("resolved_module_summary", ?file_id_input).entered();
    let file_id = file_id_input.file_id(db);
    let module_id = ModuleId::new(file_id);

    let summary = db.module_call_summary(module_id);
    let resolver = crate::resolver::Resolver::with_workspace_scope(module_id);
    let mut ordinary_shadows: Option<FxHashSet<intern::NormName>> = None;

    let mut edges = Vec::with_capacity(summary.call_edges.len());
    for edge in &summary.call_edges {
        // Each branch yields the resolved target, its provenance, and the edge
        // kind. The kind defaults to the extraction-time kind, but manager
        // accesses that land on a metadata object override it with
        // `ManagerCreates`/`ManagerAccess` (create-vs-touch is a semantic call).
        let (target, provenance, kind) = match &edge.target {
            CallTarget::Local { callee_local_id } => (
                ResolvedTarget::Method(crate::MethodId {
                    module: module_id,
                    local_id: *callee_local_id,
                }),
                EdgeProvenance::Resolved,
                edge.kind,
            ),
            CallTarget::QualifiedModule { module_name, method_name } => {
                match resolver.resolve_qualified_method(db, module_name, method_name) {
                    Ok(r) if r.is_export => {
                        (ResolvedTarget::Method(r.method_id), EdgeProvenance::Resolved, edge.kind)
                    }
                    Ok(_) => (
                        ResolvedTarget::Unresolved(edge.target.clone()),
                        EdgeProvenance::VisibilityBlocked,
                        edge.kind,
                    ),
                    Err(_) => (
                        ResolvedTarget::Unresolved(edge.target.clone()),
                        EdgeProvenance::Unresolved,
                        edge.kind,
                    ),
                }
            }
            CallTarget::ManagerAccess {
                manager_type,
                object_name,
                method_name: Some(method_name),
                ..
            } => match resolver.resolve_manager_method(db, *manager_type, object_name, method_name)
            {
                // A user manager-module method on a fully-literal `Коллекция.Объект.Метод()`
                // path: the object name is a token and its manager module is uniquely
                // determined, so locating the exported method is a direct lookup — as
                // trustworthy as a qualified `Модуль.Метод()` call. The edge is about the method.
                Ok(r) if r.is_export => {
                    (ResolvedTarget::Method(r.method_id), EdgeProvenance::Resolved, edge.kind)
                }
                Ok(_) => (
                    ResolvedTarget::Unresolved(edge.target.clone()),
                    EdgeProvenance::VisibilityBlocked,
                    edge.kind,
                ),
                // A platform manager method (create/find/…): the edge is about
                // the metadata object it touches, not a user node.
                Err(_) => (
                    ResolvedTarget::Mdo {
                        mdo_type: manager_type.to_mdo_type(),
                        object_name: object_name.clone(),
                    },
                    EdgeProvenance::Inferred,
                    manager_edge_kind(*manager_type, method_name.as_str()),
                ),
            },
            // A bare `Справочники.X` reference (no method) touches the object, unless
            // shadowed by the typed main attribute's owner on an ordinary form.
            CallTarget::ManagerAccess {
                manager_type,
                object_name,
                method_name: None,
                collection_name,
            } => {
                let shadows = ordinary_shadows
                    .get_or_insert_with(|| ordinary_form_main_manager_shadows(db, module_id));
                if collection_name.is_some_and(|name| shadows.contains(&name)) {
                    continue;
                }
                (
                    ResolvedTarget::Mdo {
                        mdo_type: manager_type.to_mdo_type(),
                        object_name: object_name.clone(),
                    },
                    EdgeProvenance::Inferred,
                    EdgeKind::ManagerAccess,
                )
            }
            // A `Движения.<Регистр>` movement touch: resolve the register name to its
            // metadata type from config. The edge is about the register object it touches.
            CallTarget::RegisterMovement { register_name } => {
                match resolver.resolve_register_by_name(db, register_name) {
                    Some((mdo_type, object_name)) => (
                        ResolvedTarget::Mdo { mdo_type, object_name },
                        EdgeProvenance::Inferred,
                        EdgeKind::RegisterMovement,
                    ),
                    None => (
                        ResolvedTarget::Unresolved(edge.target.clone()),
                        EdgeProvenance::Unresolved,
                        edge.kind,
                    ),
                }
            }
            // A `ЭтотОбъект` call that reached here is a platform object method
            // (local user methods were already resolved at extraction time).
            CallTarget::ThisObjectMethod { .. }
            | CallTarget::DynamicMethod { .. }
            | CallTarget::Unresolved => (
                ResolvedTarget::Unresolved(edge.target.clone()),
                EdgeProvenance::Unresolved,
                edge.kind,
            ),
        };

        edges.push(ResolvedCallEdge {
            caller: edge.caller,
            target,
            kind,
            range: edge.range,
            provenance,
        });
    }

    let find_local = |name: &crate::name::Name| resolver.resolve_module_method(db, name);
    let find_qualified =
        |module_name: &crate::name::Name, method_name: &crate::name::Name| match resolver
            .resolve_qualified_method(db, module_name, method_name)
        {
            Ok(r) if r.is_export => QualifiedLookup::Resolved(r.method_id),
            Ok(_) => QualifiedLookup::VisibilityBlocked,
            Err(_) => QualifiedLookup::Absent,
        };
    let global_modules = resolver.global_common_module_names(db);
    edges.extend(resolve_callback_edges(&summary, find_local, find_qualified, &global_modules));

    Arc::new(crate::call_graph::ResolvedModuleSummary {
        module: module_id,
        edges,
        notify_projection_incomplete: summary.notify_projection_incomplete,
    })
}

/// Outcome of resolving a callback handler named by a string literal to a method in a
/// (common) module: exported method found, found-but-not-exported, or absent.
pub(crate) enum QualifiedLookup {
    Resolved(crate::MethodId),
    VisibilityBlocked,
    Absent,
}

/// Project a module's string-dispatched callback registrations (`Новый
/// ОписаниеОповещения`, `ПодключитьОбработчикОжидания`) into resolved graph edges.
///
/// The two callers (the Salsa fold and the resident-index build) resolve methods by
/// different mechanisms but must produce byte-identical edges, so the lookup strategy
/// is injected: `find_local` resolves a handler in the current module, `find_qualified`
/// resolves a handler in a named common module. `global_module_names` lists the
/// configuration's global common modules (shared by both callers), used to resolve a
/// global-context idle handler that names no module. An absent handler yields no edge;
/// a visibility-blocked handler is retained as an unresolved edge. Inventing edges for
/// unknown receivers is worse than omitting them.
///
/// Every notify-graph publication path converges here — the Salsa
/// `workspace_call_graph_query` fold, the batched full build, and the incremental
/// reprojection — so this is where a projection that stopped at its work budget is
/// withheld: `notify_projection_incomplete` means only a prefix of the module's
/// registrations was read, and a resolved prefix is indistinguishable from a complete
/// projection. Publishing it would serve speculative `notify_ref` edges to every
/// consumer, so the whole notify projection stays unpublished instead — the same
/// contract [`crate::call_graph::ModuleCallSummary::method_pair_subset`] applies to
/// the incoming index. Idle handlers are collected outside the notify projection's
/// budget and are not affected by the flag.
pub(crate) fn resolve_callback_edges(
    summary: &crate::call_graph::ModuleCallSummary,
    find_local: impl Fn(&crate::name::Name) -> Option<crate::MethodId>,
    find_qualified: impl Fn(&crate::name::Name, &crate::name::Name) -> QualifiedLookup,
    global_module_names: &[crate::name::Name],
) -> Vec<crate::call_graph::ResolvedCallEdge> {
    use crate::call_graph::{
        CallTarget, EdgeKind, EdgeProvenance, NotifyTarget, ResolvedCallEdge, ResolvedTarget,
    };

    let mut out = Vec::new();

    let notify_regs =
        if summary.notify_projection_incomplete { &[][..] } else { &summary.notify_regs[..] };
    for reg in notify_regs {
        let resolved = match &reg.target {
            NotifyTarget::ThisObject => find_local(&reg.callback_name)
                .map(|m| (ResolvedTarget::Method(m), EdgeProvenance::StringResolved)),
            NotifyTarget::Module(module_name) => {
                match find_qualified(module_name, &reg.callback_name) {
                    QualifiedLookup::Resolved(m) => {
                        Some((ResolvedTarget::Method(m), EdgeProvenance::StringResolved))
                    }
                    // Surfaced as a visible-but-unreachable gap, mirroring qualified
                    // calls; the projection drops it, so no workspace edge appears.
                    QualifiedLookup::VisibilityBlocked => Some((
                        ResolvedTarget::Unresolved(CallTarget::QualifiedModule {
                            module_name: module_name.clone(),
                            method_name: reg.callback_name.clone(),
                        }),
                        EdgeProvenance::VisibilityBlocked,
                    )),
                    QualifiedLookup::Absent => None,
                }
            }
            NotifyTarget::NotCompiled { .. }
            | NotifyTarget::Unsupported
            | NotifyTarget::LocalBinding => None,
        };
        if let Some((target, provenance)) = resolved {
            out.push(ResolvedCallEdge {
                caller: reg.caller,
                target,
                kind: EdgeKind::NotifyRef,
                range: reg.range,
                provenance,
            });
        }
    }

    for reg in &summary.idle_handler_regs {
        // `ПодключитьОбработчикОжидания` names an exported procedure of the current module
        // (a form/object module) OR — in the global context — of a global common module.
        // The current module wins; otherwise resolve across the global common modules and
        // accept only a UNIQUE match, since the name carries no module qualifier.
        let target = find_local(&reg.handler_name).or_else(|| {
            unique_global_handler(global_module_names, &find_qualified, &reg.handler_name)
        });
        if let Some(m) = target {
            out.push(ResolvedCallEdge {
                caller: reg.caller,
                target: ResolvedTarget::Method(m),
                kind: EdgeKind::IdleHandler,
                range: reg.range,
                provenance: EdgeProvenance::StringResolved,
            });
        }
    }

    out
}

/// Resolve an unqualified idle-handler name across the configuration's global common
/// modules, returning the method only when EXACTLY ONE global module exports it. The name
/// has no module qualifier, so an ambiguous match (two distinct exporting modules) is left
/// unresolved rather than guessed — consistent with the "don't invent edges" rule.
fn unique_global_handler(
    global_module_names: &[crate::name::Name],
    find_qualified: &impl Fn(&crate::name::Name, &crate::name::Name) -> QualifiedLookup,
    handler: &crate::name::Name,
) -> Option<crate::MethodId> {
    let mut found: Option<crate::MethodId> = None;
    for module_name in global_module_names {
        if let QualifiedLookup::Resolved(m) = find_qualified(module_name, handler) {
            match found {
                Some(prev) if prev != m => return None,
                _ => found = Some(m),
            }
        }
    }
    found
}

/// Classify a platform manager method into a metadata-object edge kind. A register
/// record-set creator (`СоздатьНаборЗаписей`/`СоздатьМенеджерЗаписи` or English
/// `CreateRecordSet`/`CreateRecordManager`) on a register manager produces a
/// `RegisterRecordSet` edge — register write-capable access, kept out of the generic
/// `ManagerCreates` bucket. Other creation methods (`СоздатьЭлемент`/`СоздатьГруппу`/…
/// or English `Create…`) produce a `ManagerCreates` edge; everything else (find/select/…)
/// a `ManagerAccess` edge. Only platform methods reach here — user manager-module methods
/// resolve to a `Method` node earlier — so the name prefix is a reliable creation signal.
pub(crate) fn manager_edge_kind(
    manager_type: crate::body::ManagerType,
    method_name: &str,
) -> crate::call_graph::EdgeKind {
    use crate::call_graph::EdgeKind;
    let lower = method_name.fold_lower();
    if manager_type.is_register() && is_record_set_creator(&lower) {
        EdgeKind::RegisterRecordSet
    } else if lower.starts_with("создать") || lower.starts_with("create") {
        EdgeKind::ManagerCreates
    } else {
        EdgeKind::ManagerAccess
    }
}

/// A register manager method that builds the record-set write engine: `СоздатьНаборЗаписей`
/// (record set) or `СоздатьМенеджерЗаписи` (single-record manager), in either language.
fn is_record_set_creator(method_lower: &str) -> bool {
    matches!(
        method_lower,
        "создатьнаборзаписей" | "createrecordset" | "создатьменеджерзаписи" | "createrecordmanager"
    )
}

/// Canonical-spelling map for metadata objects. BSL identifiers are
/// case-insensitive, so different spellings of the same object across call sites
/// and query texts must collapse to a single `Mdo`/`Attribute` node. First-seen
/// spelling wins; shared between the call-edge and query-ref projections.
/// First-seen canonical object spelling per `(type, lowercased object)`, plus the
/// objects seen with more than one casing. The canonical spelling (first-seen in the
/// build's deterministic order) becomes part of the durable node id; a casing variant
/// (a later, case-insensitively-equal but exact-different spelling) is recorded so an
/// incremental rebuild can refuse the body-only fast path for that object — the fast
/// path cannot reproduce the cross-module first-seen ordering for inconsistently-cased
/// objects.
#[derive(Default)]
pub(crate) struct MdoCanonical {
    map: FxHashMap<(MdoType, String), crate::name::Name>,
    ts_map: FxHashMap<(MdoType, String, String), crate::name::Name>,
    ts_attr_map: FxHashMap<(MdoType, String, String, String), crate::name::Name>,
    variants: FxHashSet<(MdoType, String)>,
}

impl MdoCanonical {
    /// The canonical spelling for `spelling`'s object: the first one seen wins; a
    /// later differently-cased spelling of the same object is recorded as a variant
    /// and the first-seen spelling is returned (matching the build's first-wins rule).
    pub(crate) fn canonical(&mut self, mdo_type: MdoType, spelling: &str) -> crate::name::Name {
        let key = (mdo_type, spelling.fold_lower());
        match self.map.get(&key) {
            Some(existing) => {
                if existing.as_str() != spelling {
                    self.variants.insert(key);
                }
                existing.clone()
            }
            None => {
                let name = crate::name::Name::new(spelling);
                self.map.insert(key, name.clone());
                name
            }
        }
    }

    /// The canonical spelling for a tabular section under `(mdo_type, obj_lower)`:
    /// first-seen wins across query and catalog passes, and a casing mismatch records
    /// `(mdo_type, obj_lower)` as a variant so incremental builds fall back to a full rebuild.
    pub(crate) fn canonical_ts(
        &mut self,
        mdo_type: MdoType,
        obj_lower: &str,
        spelling: &str,
    ) -> crate::name::Name {
        let key = (mdo_type, obj_lower.to_string(), spelling.fold_lower());
        match self.ts_map.get(&key) {
            Some(existing) => {
                if existing.as_str() != spelling {
                    self.variants.insert((mdo_type, obj_lower.to_string()));
                }
                existing.clone()
            }
            None => {
                let name = crate::name::Name::new(spelling);
                self.ts_map.insert(key, name.clone());
                name
            }
        }
    }

    /// The canonical spelling for a tabular-section column under
    /// `(mdo_type, obj_lower, section_lower)`: first-seen wins across query and catalog
    /// passes, and a casing mismatch records `(mdo_type, obj_lower)` as a variant.
    pub(crate) fn canonical_ts_attr(
        &mut self,
        mdo_type: MdoType,
        obj_lower: &str,
        section_lower: &str,
        spelling: &str,
    ) -> crate::name::Name {
        let key =
            (mdo_type, obj_lower.to_string(), section_lower.to_string(), spelling.fold_lower());
        match self.ts_attr_map.get(&key) {
            Some(existing) => {
                if existing.as_str() != spelling {
                    self.variants.insert((mdo_type, obj_lower.to_string()));
                }
                existing.clone()
            }
            None => {
                let name = crate::name::Name::new(spelling);
                self.ts_attr_map.insert(key, name.clone());
                name
            }
        }
    }

    /// Objects (`type`, lowercased object) seen with more than one casing.
    pub(crate) fn casing_variants(&self) -> impl Iterator<Item = &(MdoType, String)> + '_ {
        self.variants.iter()
    }
}

/// Project a module's resolved call/manager edges (`summary`) into workspace
/// graph edges. `dispatch` supplies per-node client/server capability — including
/// callees in other modules — so the client→server boundary flag can be set
/// without the whole graph being materialised. `mdo_canonical` is updated as new
/// metadata-object spellings are seen and is shared with
/// [`project_module_query_edges`].
///
/// Takes the summary by reference rather than fetching it, so the same projection
/// serves both the Salsa fold (`db.resolved_module_summary`) and the graph-index
/// build (a summary resolved against the resident `GraphIndex`).
pub(crate) fn project_module_call_edges(
    summary: &crate::call_graph::ResolvedModuleSummary,
    dispatch: &dyn Fn(&GraphNode) -> Option<MethodDispatch>,
    mdo_canonical: &mut MdoCanonical,
) -> Vec<WorkspaceCallEdge> {
    use crate::call_graph::{CallerId, ResolvedTarget};

    let module = summary.module;
    let mut edges = Vec::with_capacity(summary.edges.len());
    for edge in &summary.edges {
        let to = match &edge.target {
            ResolvedTarget::Method(method_id) => GraphNode::Method(*method_id),
            ResolvedTarget::Mdo { mdo_type, object_name } => {
                let canon = mdo_canonical.canonical(*mdo_type, object_name.as_str());
                GraphNode::Mdo { mdo_type: *mdo_type, object_name: canon }
            }
            ResolvedTarget::Unresolved(_) => continue,
        };
        let from = match edge.caller {
            CallerId::Method(local_id) => GraphNode::Method(crate::MethodId { module, local_id }),
            CallerId::ModuleCode => GraphNode::ModuleCode(module),
        };
        // Mdo nodes have no dispatch, so the boundary flag falls out `false`.
        let crosses_client_to_server = dispatch(&from).is_some_and(|d| d.can_run_on_client)
            && dispatch(&to).is_some_and(|d| d.is_server_only());
        // An empty span is what `extract_from_body` writes when the source map had no range
        // for the call expression; a real call expression is never empty. Reading the state
        // off the span itself keeps the classification out of reach of `EdgeKind`, which is
        // reassigned below this point for manager, notify and idle edges.
        let call_site = if edge.range.is_empty() {
            crate::call_graph::CallSite::NotRecorded
        } else {
            crate::call_graph::CallSite::Recorded(edge.range)
        };
        edges.push(WorkspaceCallEdge {
            from,
            to,
            kind: edge.kind,
            provenance: edge.provenance,
            call_site,
            crosses_client_to_server,
        });
    }
    edges
}

/// Project one module's SDBL query references into `query_ref` graph edges: a
/// method (or module body) that runs a query reading a metadata object links to
/// that object's `Mdo` node (coarse) and to each read attribute's `Attribute` or
/// `TabularSectionAttribute` node (precise). `mdo_canonical` is shared with
/// [`project_module_call_edges`] so query- and call-derived `Mdo` nodes are the same
/// node. The `seen_*` sets dedup across the whole workspace ("this method reads Catalog X"
/// once), so they are threaded through every module's projection rather than reset per
/// module.
pub(crate) fn project_module_query_edges(
    db: &dyn crate::configs::ConfigsDatabase,
    module: ModuleId,
    mdo_canonical: &mut MdoCanonical,
    seen_query_ref: &mut FxHashSet<(GraphNode, MdoType, String)>,
    seen_query_attr: &mut FxHashSet<(GraphNode, AttributeRead)>,
) -> Vec<WorkspaceCallEdge> {
    let refs = collect_module_query_refs(db, module);
    project_collected_query_edges(&refs, mdo_canonical, seen_query_ref, seen_query_attr)
}

/// One query-reading site's metadata reads, lifted out of the SDBL HIR without
/// touching any cross-module canonicalization or dedup state. This is the
/// parallel-safe half of query-edge projection: it only reads the database, so a
/// streaming build can collect it for many modules concurrently, then feed the
/// results to [`project_collected_query_edges`] sequentially to assign canonical
/// `Mdo`/`Attribute` spellings in a deterministic order.
pub(crate) struct ModuleQueryRefs {
    sites: Vec<QueryRefSite>,
    pub(crate) dynamic_query_nodes: Vec<GraphNode>,
}

struct QueryRefSite {
    from: GraphNode,
    /// Coarse reads: object X is read (survives unresolved columns, e.g. `ВЫБРАТЬ *`).
    tables: Vec<(MdoType, String)>,
    /// Precise reads: attribute Y of object X, or of its tabular section, is read.
    attrs: Vec<AttributeRead>,
}

/// Whether a BSL source slice can possibly contain an SDBL query literal or a dynamic
/// `Query` / `Запрос` construction.
///
/// [`crate::body::lower::utils::looks_like_sdbl`] only accepts string literals whose
/// first word is `ВЫБРАТЬ`, `SELECT`, `УНИЧТОЖИТЬ`, or `DROP`, while
/// [`crate::dynamic_query::body_has_dynamic_query`] also inspects `Запрос`/`Query`
/// constructors and `.Текст`/`.Text` assignments. Any slice naming `запрос`/`query`, or
/// holding `"` alongside `+`/`#`/one of the four SDBL verbs, passes through.
fn slice_may_contain_sdbl(slice: &str) -> bool {
    if stdx::case::contains_ignore_case(slice, "запрос")
        || stdx::case::contains_ignore_case(slice, "query")
    {
        return true;
    }
    if !slice.contains('"') {
        return false;
    }
    if slice.contains('+') || slice.contains('#') {
        return true;
    }
    stdx::case::contains_ignore_case(slice, "выбрать")
        || stdx::case::contains_ignore_case(slice, "select")
        || stdx::case::contains_ignore_case(slice, "уничтожить")
        || stdx::case::contains_ignore_case(slice, "drop")
}

fn push_package_query_refs(
    db: &dyn crate::configs::ConfigsDatabase,
    module: ModuleId,
    from: GraphNode,
    package: &sdbl_hir::SdblPackage,
    sites: &mut Vec<QueryRefSite>,
) {
    let mut resolved = Vec::new();
    let mut attrs = Vec::new();
    let mut chains = Vec::new();
    let mut referenced = Vec::new();
    for query in package.queries() {
        query.hir.collect_resolved_tables(&mut resolved);
        query.hir.collect_resolved_attributes(&mut attrs);
        query.hir.collect_dereference_chains(&mut chains);
        query.hir.collect_referenced_objects(&mut referenced);
    }
    let dereferenced = resolve_dereference_chains(db, module.file_id, chains, &mut attrs);
    let has_config = db.file_has_visible_config(module.file_id);
    // An object named by `ЗНАЧЕНИЕ`/`ВЫРАЗИТЬ`/`ССЫЛКА` is a read when the configuration
    // declares it, or directly when analysing an external object with no visible configuration.
    let named = referenced.into_iter().filter_map(|(mdo_type, name)| {
        if has_config {
            db.resolve_metadata_object(module.file_id, mdo_type, &name)
                .map(|object| (mdo_type, object.name.clone()))
        } else {
            Some((mdo_type, name))
        }
    });
    let tables = resolved
        .into_iter()
        .filter_map(|table| match table {
            sdbl_hir::ResolvedTable::Metadata { mdo_type, name, .. }
            | sdbl_hir::ResolvedTable::Register { mdo_type, name, .. } => {
                Some((*mdo_type, name.clone()))
            }
            sdbl_hir::ResolvedTable::TempTable { .. } => None,
        })
        .chain(dereferenced)
        .chain(named)
        .collect();
    sites.push(QueryRefSite { from, tables, attrs });
}

/// Collect a module's query reads from its SDBL HIR. Database reads only — no
/// shared graph-build state — so it is safe to run for many modules in parallel.
///
/// Only methods (and module-code gaps) whose source slice can hold an SDBL query
/// are lowered, and SDBL lowering uses the graph-only mode (skipping IDE semantic
/// tokens, metadata-column source maps, and diagnostic passes) while preserving the
/// exact same `SdblHir` tables, attributes, dereference chains, and referenced objects.
pub(crate) fn collect_module_query_refs(
    db: &dyn crate::configs::ConfigsDatabase,
    module: ModuleId,
) -> ModuleQueryRefs {
    let file_id = module.file_id;
    let text = base_db::file_text_unmemoized(db, file_id);
    if !slice_may_contain_sdbl(&text) {
        return ModuleQueryRefs { sites: Vec::new(), dynamic_query_nodes: Vec::new() };
    }

    let item_tree = db.item_tree_ref(file_id);
    let mut method_spans: Vec<(usize, usize)> = Vec::new();
    let mut sites = Vec::new();
    let mut dynamic_query_nodes = Vec::new();

    for item in item_tree.methods() {
        let range = item.source_range();
        let start = usize::from(range.start());
        let end = usize::from(range.end());
        method_spans.push((start, end));
        let may_have_sdbl = text.get(start..end).is_none_or(slice_may_contain_sdbl);
        if !may_have_sdbl {
            continue;
        }
        let method_input =
            crate::MethodIdInput::new(db, crate::MethodId { module, local_id: item.key() });
        let body = db.method_body_ref(method_input);
        let from = GraphNode::Method(crate::MethodId { module, local_id: item.key() });
        if crate::dynamic_query::body_has_dynamic_query(
            body,
            crate::common_module_ref::EnvScope::all(),
        ) {
            dynamic_query_nodes.push(from.clone());
        }
        let packages = crate::sdbl_cache::lower_body_queries_for_graph(db, file_id, body);
        if packages.is_empty() {
            continue;
        }
        for package in &packages {
            push_package_query_refs(db, module, from.clone(), package, &mut sites);
        }
    }

    // Check module-level code outside every method's source range.
    method_spans.sort_unstable_by_key(|&(start, _)| start);
    let mut module_code_may_have_sdbl = false;
    let mut cursor = 0usize;
    for (start, end) in method_spans {
        if start > cursor && text.get(cursor..start).is_none_or(slice_may_contain_sdbl) {
            module_code_may_have_sdbl = true;
            break;
        }
        cursor = cursor.max(end);
    }
    if !module_code_may_have_sdbl
        && cursor < text.len()
        && text.get(cursor..).is_none_or(slice_may_contain_sdbl)
    {
        module_code_may_have_sdbl = true;
    }
    if module_code_may_have_sdbl {
        let file_id_input = base_db::FileIdInput::new(db, file_id);
        let lower = module_code_lower_query(db, file_id_input);
        if crate::dynamic_query::body_has_dynamic_query(
            &lower.body,
            crate::common_module_ref::EnvScope::all(),
        ) {
            dynamic_query_nodes.push(GraphNode::ModuleCode(module));
        }
        let packages = crate::sdbl_cache::lower_body_queries_for_graph(db, file_id, &lower.body);
        for package in &packages {
            push_package_query_refs(db, module, GraphNode::ModuleCode(module), package, &mut sites);
        }
    }

    ModuleQueryRefs { sites, dynamic_query_nodes }
}

/// Collect a module's query reads directly from its already-lowered `module_bodies_ref`
/// memo (a cache hit immediately after `module_call_summary_query` in the same batch
/// database). Uses graph-only SDBL lowering and skips every body without query literals.
pub(crate) fn collect_module_query_refs_from_loaded_bodies(
    db: &dyn crate::configs::ConfigsDatabase,
    module: ModuleId,
) -> ModuleQueryRefs {
    let file_id = module.file_id;
    let module_bodies = db.module_bodies_ref(module);
    let mut sites = Vec::new();
    let mut dynamic_query_nodes = Vec::new();
    for (local_id, body) in module_bodies.iter_bodies() {
        let from = GraphNode::Method(crate::MethodId { module, local_id });
        if crate::dynamic_query::body_has_dynamic_query(
            body,
            module_bodies.method_env_scope(local_id),
        ) {
            dynamic_query_nodes.push(from.clone());
        }
        if body.sdbl_exprs().next().is_none() {
            continue;
        }
        let packages = crate::sdbl_cache::lower_body_queries_for_graph(db, file_id, body);
        if packages.is_empty() {
            continue;
        }
        for package in &packages {
            push_package_query_refs(db, module, from.clone(), package, &mut sites);
        }
    }
    if let Some(module_code) = module_bodies.module_code() {
        if crate::dynamic_query::body_has_dynamic_query(
            module_code,
            crate::common_module_ref::EnvScope::all(),
        ) {
            dynamic_query_nodes.push(GraphNode::ModuleCode(module));
        }
        if module_code.sdbl_exprs().next().is_some() {
            let packages =
                crate::sdbl_cache::lower_body_queries_for_graph(db, file_id, module_code);
            for package in &packages {
                push_package_query_refs(
                    db,
                    module,
                    GraphNode::ModuleCode(module),
                    package,
                    &mut sites,
                );
            }
        }
    }
    ModuleQueryRefs { sites, dynamic_query_nodes }
}

/// Follow each dereference chain through the configuration: every object it passes is
/// read, and every declared attribute it names is read. A standard attribute (`Код`,
/// `Ссылка`, `Родитель`) is not a declared read, the same as on the first hop, but a
/// standard reference still leads on. A hop stops the chain when the object is not
/// declared, when the name is none of its attributes (a tabular section), or when the
/// attribute is not a single reference type, directly or through a defined type, the
/// next name could belong to.
fn resolve_dereference_chains(
    db: &dyn crate::configs::ConfigsDatabase,
    file_id: FileId,
    chains: Vec<(MdoType, String, Vec<String>)>,
    attrs: &mut Vec<AttributeRead>,
) -> Vec<(MdoType, String)> {
    use bsl_metadata::{is_standard_attribute_for, AttributeType};

    let resolver = crate::sdbl_cache::DbSdblResolver::new(db, file_id);
    let mut tables = Vec::new();
    for (mut mdo_type, mut name, hops) in chains {
        for hop in hops {
            let Some(object) = db.resolve_metadata_object(file_id, mdo_type, &name) else {
                break;
            };
            tables.push((mdo_type, object.name.clone()));
            let Some(attribute) = object.attributes.iter().find(|attribute| {
                stdx::case::eq_ignore_case(&attribute.name, &hop)
                    || attribute
                        .name_en
                        .as_deref()
                        .is_some_and(|name_en| stdx::case::eq_ignore_case(name_en, &hop))
            }) else {
                break;
            };
            let is_standard = is_standard_attribute_for(mdo_type, &attribute.name)
                || attribute
                    .name_en
                    .as_deref()
                    .is_some_and(|name_en| is_standard_attribute_for(mdo_type, name_en));
            if !is_standard {
                attrs.push(AttributeRead {
                    mdo_type,
                    object_name: object.name.clone(),
                    section_name: None,
                    attr_name: attribute.name.clone(),
                });
            }
            let next = match &attribute.attr_type {
                AttributeType::DefinedType { name } => bsl_metadata::resolve_defined_type_terminal(
                    &resolver,
                    name,
                    &mut std::collections::HashSet::new(),
                ),
                other => Some(other.clone()),
            };
            match next.and_then(next_reference_hop) {
                Some((next_type, next_name)) => {
                    mdo_type = next_type;
                    name = next_name;
                }
                None => break,
            }
        }
    }
    tables
}

/// The object a dereference chain continues into, when the attribute's type names it.
/// A characteristic value does not: its type is decided by the data through the chart's
/// `ТипЗначения`, so the attributes the next name could belong to are unknown.
fn next_reference_hop(attribute_type: bsl_metadata::AttributeType) -> Option<(MdoType, String)> {
    match attribute_type {
        bsl_metadata::AttributeType::Ref { mdo_type, name } => Some((mdo_type, name)),
        _ => None,
    }
}

/// Project collected query reads ([`collect_module_query_refs`]) into `query_ref`
/// graph edges, assigning canonical `Mdo`/`Attribute` spellings and deduping across
/// the workspace. This is the order-sensitive, sequential half: `mdo_canonical` and
/// the `seen_*` sets are shared across modules and the first-seen spelling wins, so
/// it must run in a deterministic module order to match the fold byte-for-byte.
pub(crate) fn project_collected_query_edges(
    refs: &ModuleQueryRefs,
    mdo_canonical: &mut MdoCanonical,
    seen_query_ref: &mut FxHashSet<(GraphNode, MdoType, String)>,
    seen_query_attr: &mut FxHashSet<(GraphNode, AttributeRead)>,
) -> Vec<WorkspaceCallEdge> {
    use crate::call_graph::{EdgeKind, EdgeProvenance};

    let mut edges = Vec::new();
    for site in &refs.sites {
        let from = &site.from;
        for (mdo_type, name) in &site.tables {
            let name_lower = name.fold_lower();
            if !seen_query_ref.insert((from.clone(), *mdo_type, name_lower)) {
                continue;
            }
            let canon = mdo_canonical.canonical(*mdo_type, name);
            edges.push(WorkspaceCallEdge {
                from: from.clone(),
                to: GraphNode::Mdo { mdo_type: *mdo_type, object_name: canon },
                kind: EdgeKind::QueryRef,
                provenance: EdgeProvenance::Inferred,
                // The read is written in a query, and this pass keeps no span for it: the
                // SDBL facts it folds carry none, and one edge stands for every read of the
                // object in the module.
                call_site: crate::call_graph::CallSite::NotRecorded,
                crosses_client_to_server: false,
            });
        }
        for read in &site.attrs {
            if !seen_query_attr.insert((from.clone(), read.case_folded())) {
                continue;
            }
            let mdo_type = read.mdo_type;
            let object_name = mdo_canonical.canonical(mdo_type, &read.object_name);
            let to = match &read.section_name {
                Some(section) => {
                    let obj_lower = object_name.as_str().fold_lower();
                    let section_name = mdo_canonical.canonical_ts(mdo_type, &obj_lower, section);
                    let section_lower = section_name.as_str().fold_lower();
                    let attr_name = mdo_canonical.canonical_ts_attr(
                        mdo_type,
                        &obj_lower,
                        &section_lower,
                        &read.attr_name,
                    );
                    GraphNode::TabularSectionAttribute {
                        mdo_type,
                        object_name,
                        section_name,
                        attr_name,
                    }
                }
                None => GraphNode::Attribute {
                    mdo_type,
                    object_name,
                    attr_name: crate::name::Name::new(&read.attr_name),
                },
            };
            edges.push(WorkspaceCallEdge {
                from: from.clone(),
                to,
                kind: EdgeKind::QueryRef,
                provenance: EdgeProvenance::Inferred,
                call_site: crate::call_graph::CallSite::NotRecorded,
                crosses_client_to_server: false,
            });
        }
    }
    edges
}

/// A metadata object a method touches through a manager (creation / find /
/// bare reference), as resolved by the call graph. `creates` marks a
/// `СоздатьЭлемент`-style call apart from plain access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagerRef {
    pub mdo_type: MdoType,
    pub object_name: String,
    pub creates: bool,
}

/// A method's OUTBOUND graph facts — everything derivable from the method's own
/// module summaries, with no whole-config fold. This is the per-method projection
/// the call graph would emit for one node: what it calls, what it touches through a
/// manager, and what metadata it reads via SDBL queries. Because every fact comes
/// from `resolved_module_summary` + the module's query refs, the result invalidates
/// exactly when those do (the method's own body and its callees' export tables),
/// not when the rest of the workspace changes — the property that makes it safe to
/// fold into an embedding cache key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodOutboundFacts {
    /// Client/server dispatch, by the same rule the fold seeds (module execution
    /// context wins, else the method's own annotation).
    pub dispatch: MethodDispatch,
    /// The module's semantic notify projection stopped at its work budget. The
    /// notify edges are withheld from `callees`, so an empty or short list is not
    /// evidence that the method calls nothing.
    pub notify_projection_incomplete: bool,
    /// Resolved user-method calls.
    pub callees: Vec<crate::MethodId>,
    /// Metadata objects touched through a manager.
    pub manager_refs: Vec<ManagerRef>,
    /// Metadata objects read by an SDBL query (coarse — survives `ВЫБРАТЬ *`).
    pub query_reads: Vec<(MdoType, String)>,
    /// Metadata attributes read by an SDBL query (precise), tabular-section columns included.
    pub query_attr_reads: Vec<AttributeRead>,
}

/// Project one method's outbound graph facts for embedding enrichment. Pure per
/// the method's module summaries; performs no whole-config fold and no inbound
/// (caller) lookup. See [`MethodOutboundFacts`].
pub fn method_outbound_facts(
    db: &dyn crate::configs::ConfigsDatabase,
    method: crate::MethodId,
) -> MethodOutboundFacts {
    use crate::call_graph::{CallerId, EdgeKind, ResolvedTarget};

    let module = method.module;
    let local_id = method.local_id;

    // Dispatch — the fold's Pass-1 rule: module execution context wins, else the
    // method's own annotation (`graph_index::extract_module_data`/`insert_module_data`).
    let item_tree = db.item_tree(module.file_id);
    let entries = crate::call_graph::extract_graph_methods(&item_tree);
    let module_dispatch = db
        .module_metadata(module)
        .execution_context
        .and_then(MethodDispatch::from_execution_context);
    let dispatch = entries
        .iter()
        .find(|e| e.local_id == local_id)
        .map(|e| module_dispatch.unwrap_or(e.dispatch))
        .or(module_dispatch)
        .unwrap_or(MethodDispatch {
            can_run_on_client: true,
            can_run_on_server: true,
            no_context: false,
        });

    // Calls + manager refs — from the resolved module summary, filtered to this method.
    let file_id_input = FileIdInput::new(db, module.file_id);
    let summary = resolved_module_summary_query(db, file_id_input);
    let mut callees = Vec::new();
    let mut manager_refs = Vec::new();
    for edge in &summary.edges {
        if edge.caller != CallerId::Method(local_id) {
            continue;
        }
        match &edge.target {
            ResolvedTarget::Method(callee) => callees.push(*callee),
            ResolvedTarget::Mdo { mdo_type, object_name } => manager_refs.push(ManagerRef {
                mdo_type: *mdo_type,
                object_name: object_name.as_str().to_string(),
                creates: edge.kind == EdgeKind::ManagerCreates,
            }),
            ResolvedTarget::Unresolved(_) => {}
        }
    }

    // SDBL reads — from the per-module query refs, the site owned by this method.
    let refs = collect_module_query_refs(db, module);
    let mut query_reads = Vec::new();
    let mut query_attr_reads = Vec::new();
    let owner = GraphNode::Method(method);
    for site in refs.sites.iter().filter(|s| s.from == owner) {
        for (ty, name) in &site.tables {
            query_reads.push((*ty, name.clone()));
        }
        query_attr_reads.extend(site.attrs.iter().cloned());
    }

    // Deterministic order + dedup — the embedding cache key must be run-stable.
    callees.sort_by_key(|m| (m.module.file_id, m.local_id));
    callees.dedup();
    manager_refs.sort_by(|a, b| {
        (a.mdo_type.english_name(), &a.object_name, a.creates).cmp(&(
            b.mdo_type.english_name(),
            &b.object_name,
            b.creates,
        ))
    });
    let mut seen_managers = FxHashSet::default();
    manager_refs
        .retain(|m| seen_managers.insert((m.mdo_type, m.object_name.fold_lower(), m.creates)));
    query_reads.sort_by(|a, b| (a.0.english_name(), &a.1).cmp(&(b.0.english_name(), &b.1)));
    query_attr_reads.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
    // Names are case-insensitive, and one object reaches here under both its written and its
    // declared spelling; the first spelling in the order above stands for it.
    let mut seen_reads = FxHashSet::default();
    query_reads.retain(|(ty, name)| seen_reads.insert((*ty, name.fold_lower())));
    let mut seen_attr_reads = FxHashSet::default();
    query_attr_reads.retain(|read| seen_attr_reads.insert(read.case_folded()));

    MethodOutboundFacts {
        dispatch,
        notify_projection_incomplete: summary.notify_projection_incomplete,
        callees,
        manager_refs,
        query_reads,
        query_attr_reads,
    }
}

#[salsa::tracked(
    lru = 16,
    heap_size = crate::call_graph::workspace_call_graph_heap,
    returns(clone)
)]
pub fn workspace_call_graph_query(
    db: &dyn crate::configs::ConfigsDatabase,
    source_root_input: base_db::SourceRootInput,
) -> Arc<crate::call_graph::WorkspaceCallGraph> {
    use crate::call_graph::WorkspaceCallGraph;

    let source_root = source_root_input.root(db);
    let file_set = source_root.file_set();
    let modules: Vec<ModuleId> = source_root
        .iter()
        .filter(|&file_id| crate::workspace::is_bsl_source(file_set, file_id))
        .map(ModuleId::new)
        .collect();
    let _span = tracing::info_span!("workspace_call_graph", module_count = modules.len()).entered();

    let mut graph = WorkspaceCallGraph::default();
    let mut mdo_canonical = MdoCanonical::default();

    // Pass 1: per-method client/server dispatch, needed before edges so the
    // boundary flag can consult a callee that lives in another module. Common
    // modules dispatch at the module level (execution context); method-level
    // `&НаКлиенте`/`&НаСервере` annotations only apply where the module context
    // is unknown (form/command modules).
    for &module in &modules {
        let summary = db.module_call_summary(module);
        graph.incomplete |= summary.notify_projection_incomplete;
        let module_dispatch = db
            .module_metadata(module)
            .execution_context
            .and_then(MethodDispatch::from_execution_context);
        for method in &summary.methods {
            graph.set_dispatch(
                GraphNode::Method(crate::MethodId { module, local_id: method.local_id }),
                module_dispatch.unwrap_or(method.dispatch),
            );
        }
    }

    // Pass 2: resolved call/manager edges, projected per module.
    for &module in &modules {
        let summary = db.resolved_module_summary(module);
        let edges = {
            let dispatch = |node: &GraphNode| graph.dispatch(node);
            project_module_call_edges(&summary, &dispatch, &mut mdo_canonical)
        };
        for edge in edges {
            graph.insert(edge);
        }
    }

    // Pass 3: SDBL query_ref edges, projected per module. Built after the call
    // edges so it shares the populated `mdo_canonical`; the `seen_*` sets dedup
    // across the whole workspace.
    let mut seen_query_ref: FxHashSet<(GraphNode, MdoType, String)> = FxHashSet::default();
    let mut seen_query_attr: FxHashSet<(GraphNode, AttributeRead)> = FxHashSet::default();
    for &module in &modules {
        let edges = project_module_query_edges(
            db,
            module,
            &mut mdo_canonical,
            &mut seen_query_ref,
            &mut seen_query_attr,
        );
        for edge in edges {
            graph.insert(edge);
        }
    }

    Arc::new(graph)
}

#[salsa::tracked(lru = 512, heap_size = heap_estimate::file_external_refs_heap, returns(clone))]
pub fn file_external_refs_query<'db>(
    db: &'db dyn DefDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<Vec<ExternalRef>> {
    let _span = tracing::info_span!("file_external_refs", ?file_id_input).entered();
    let file_id = file_id_input.file_id(db);
    let module_id = ModuleId::new(file_id);

    tracing::debug!(file_id = file_id.0, "file_external_refs: calling module_bodies");
    let bodies = db.module_bodies(module_id);

    let method_count = bodies.iter_lower_results().count();
    tracing::debug!(file_id = file_id.0, method_count, "file_external_refs: got module_bodies");

    let mut refs = Vec::new();
    for (method_id, lower_result) in bodies.iter_lower_results() {
        let ref_count = lower_result.result.external_refs.len();
        if ref_count > 0 {
            tracing::debug!(
                file_id = file_id.0,
                method_id = ?method_id,
                ref_count,
                "file_external_refs: found refs in method"
            );
        }
        refs.extend(lower_result.external_refs());
    }

    if let Some(module_code) = bodies.module_code_result() {
        let ref_count = module_code.result.external_refs.len();
        if ref_count > 0 {
            tracing::debug!(
                file_id = file_id.0,
                ref_count,
                "file_external_refs: found refs in module code"
            );
        }
        refs.extend(module_code.external_refs());
    }

    tracing::debug!(file_id = file_id.0, total_refs = refs.len(), "file_external_refs: done");
    Arc::new(refs)
}

#[salsa::tracked(lru = 16, heap_size = crate::module_index::module_index_heap, returns(clone))]
pub fn module_index_query(
    _db: &dyn DefDatabase,
    source_root_input: base_db::SourceRootInput,
) -> Arc<ModuleIndex> {
    let source_root = source_root_input.root(_db);
    let _span =
        tracing::info_span!("module_index", file_count = source_root.iter().count()).entered();

    let file_set = source_root.file_set();
    // `iter` yields the project's members only: a detached member is analysed against
    // the project but must not answer for a module name, or join a module's bodies.
    let paths: Vec<(FileId, String)> = source_root
        .iter()
        .filter_map(|file_id| {
            let vfs_path = file_set.path_for_file(&file_id)?;
            let path = vfs_path.as_path();
            let path_str = path.to_str()?;
            Some((file_id, path_str.to_string()))
        })
        .collect();

    let index = ModuleIndex::build_from_paths(paths.iter().map(|(id, p)| (*id, p.as_str())));

    Arc::new(index)
}

#[salsa::tracked(lru = 512, heap_size = heap_estimate::file_dependencies_heap, returns(clone))]
pub fn file_dependencies_query<'db>(
    db: &'db dyn DefDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<Vec<FileId>> {
    let _span = tracing::info_span!("file_dependencies", ?file_id_input).entered();
    let file_id = file_id_input.file_id(db);

    let source_root_id = db.file_source_root_input(file_id).source_root_id(db);
    let source_root_input = db.source_root_input(source_root_id);

    let index = module_index_query(db, source_root_input);
    tracing::debug!(
        file_id = file_id.0,
        common_modules = index.common_module_count(),
        managers = index.manager_count(),
        "file_dependencies: got module_index"
    );

    let file_id_input = base_db::FileIdInput::new(db, file_id);
    let refs = file_external_refs_query(db, file_id_input);
    tracing::debug!(
        file_id = file_id.0,
        refs_count = refs.len(),
        "file_dependencies: got external_refs"
    );

    let mut deps: Vec<FileId> = refs.iter().filter_map(|r| index.resolve(r)).collect();
    tracing::debug!(
        file_id = file_id.0,
        resolved = deps.len(),
        unresolved = refs.len() - deps.len(),
        "file_dependencies: resolved refs"
    );

    deps.sort_by_key(|f| f.index());
    deps.dedup();

    Arc::new(deps)
}

#[cfg(test)]
mod tests {
    use super::{unique_global_handler, QualifiedLookup};
    use crate::name::Name;
    use crate::{MethodId, ModuleId};
    use bsl_metadata::MdoType;
    use vfs::FileId;

    /// A dereference chain continues only into an object the attribute type names: a
    /// characteristic value is constrained by a chart but is not that chart's reference,
    /// so the attributes the next name could belong to are unknown.
    #[test]
    fn dereference_chain_continues_through_a_reference_and_not_a_characteristic_value() {
        use super::next_reference_hop;
        use bsl_metadata::AttributeType;

        let chart = MdoType::ChartOfCharacteristicTypes;
        assert_eq!(
            next_reference_hop(AttributeType::Ref {
                mdo_type: chart, name: "Виды".to_string()
            }),
            Some((chart, "Виды".to_string())),
        );
        assert_eq!(
            next_reference_hop(AttributeType::CharacteristicValue { name: "Виды".to_string() }),
            None,
        );
    }

    /// The unqualified idle-handler name has no module, so a name exported by two distinct
    /// global common modules is ambiguous and must NOT be guessed; a single exporter resolves.
    #[test]
    fn unique_global_handler_resolves_only_an_unambiguous_match() {
        let names = [Name::new("МодульА"), Name::new("МодульБ")];
        let m_a =
            MethodId { module: ModuleId::new(FileId(1)), local_id: crate::MethodKey::first("М0") };
        let m_b =
            MethodId { module: ModuleId::new(FileId(2)), local_id: crate::MethodKey::first("М0") };

        let both = |module: &Name, _h: &Name| {
            if module.as_str() == "МодульА" {
                QualifiedLookup::Resolved(m_a)
            } else {
                QualifiedLookup::Resolved(m_b)
            }
        };
        assert_eq!(
            unique_global_handler(&names, &both, &Name::new("Обработчик")),
            None,
            "two distinct global exporters → ambiguous → no edge"
        );

        let one = |module: &Name, _h: &Name| {
            if module.as_str() == "МодульА" {
                QualifiedLookup::Resolved(m_a)
            } else {
                QualifiedLookup::Absent
            }
        };
        assert_eq!(
            unique_global_handler(&names, &one, &Name::new("Обработчик")),
            Some(m_a),
            "a single global exporter resolves"
        );

        // Non-exported (visibility-blocked) candidates are not matches.
        let blocked = |_m: &Name, _h: &Name| QualifiedLookup::VisibilityBlocked;
        assert_eq!(unique_global_handler(&names, &blocked, &Name::new("Обработчик")), None);

        // The SAME method seen via two module names (e.g. an extension overlay listing the
        // module twice) is not ambiguous — dedup by MethodId keeps it resolved.
        let same = |_m: &Name, _h: &Name| QualifiedLookup::Resolved(m_a);
        assert_eq!(
            unique_global_handler(&names, &same, &Name::new("Обработчик")),
            Some(m_a),
            "the same method via two names is one method, not an ambiguous pair"
        );
    }
}

#[cfg(test)]
mod handler_binding_prefilter_tests {
    use super::{mentions_handler_binding, skip_trivia, HANDLER_BINDING_TOKENS};

    /// The pre-filter over a lowercased copy of the whole text.
    fn over_folded_copy(text: &str) -> bool {
        let text = stdx::case::fold_lower_per_char(text);
        text.match_indices('.').any(|(dot, _)| {
            let after = skip_trivia(&text[dot + 1..]);
            HANDLER_BINDING_TOKENS.iter().any(|token| after.starts_with(token))
        })
    }

    #[test]
    fn folding_at_each_dot_answers_what_the_folded_copy_answers() {
        for text in [
            "Форма.ПодключитьОбработчикОжидания(\"Имя\", 1);",
            "Форма.ПОДКЛЮЧИТЬОБРАБОТЧИКОЖИДАНИЯ(\"Имя\", 1);",
            "Form.AttachIdleHandler(\"Name\", 1);",
            "Элементы.Поле.\n    // поле\n    УстановитьДействие(\"ПриИзменении\", \"Имя\");",
            "Форма .\tПодключитьОбработчикИзмененияДанных(\"Р\", \"Имя\");",
            "ПодключитьОбработчикОжидания(\"Имя\", 1);",
            "// Форма.ПодключитьОбработчикОжидания\nСообщить(\"УстановитьДействие\");",
            "Сообщить(\"Форма.УстановитьДействие\");",
            "А.Б.В.Подключить(1);",
            "İ.SETACTİON(1); К.Setaction",
            "Объект.SetActİon(1);",
            "Конец.",
            "",
        ] {
            assert_eq!(mentions_handler_binding(text), over_folded_copy(text), "{text:?}");
        }
    }
}

#[cfg(test)]
mod notify_constructor_prefilter_tests {
    use super::mentions_notify_constructor;

    /// The pre-filter over a lowercased copy of the whole text.
    fn over_folded_copy(text: &str) -> bool {
        let text = stdx::case::fold_lower_per_char(text);
        bsl_platform::callback_description_type_spelling_keys()
            .iter()
            .any(|key| text.contains(key.as_str()))
    }

    #[test]
    fn folding_on_the_fly_answers_what_the_folded_copy_answers() {
        for text in [
            "Описание = Новый ОписаниеОповещения(\"Обработчик\", ЭтотОбъект);",
            "Описание = Новый описаниеОПОВЕЩЕНИЯ(\"Обработчик\", ЭтотОбъект);",
            "Описание = Новый(\"CallbackDescription\", Параметры);",
            "Описание = Новый callbackdescription(\"Обработчик\", ЭтотОбъект);",
            "Описание = Новый NotifyDescription(\"Обработчик\", ЭтотОбъект);",
            "// Про ОписаниеОповещения здесь только комментарий.",
            "Процедура Тест()\nКонецПроцедуры\n",
            "Сообщить(\"Описание оповещения\");",
            "İ.ОПИСАНИЕОПОВЕЩЕНИЯ(1);",
        ] {
            assert_eq!(mentions_notify_constructor(text), over_folded_copy(text), "{text:?}");
        }
    }

    /// Every spelling the candidate detection accepts must be found by the scan; a
    /// comment is the only over-approximation (the screen then reads the semantic
    /// summary, which sees no candidate), a real constructor must never be missed.
    #[test]
    fn every_accepted_spelling_is_mentioned() {
        for key in bsl_platform::callback_description_type_spelling_keys() {
            assert!(
                bsl_platform::is_callback_description_type_name(key),
                "the scan key {key:?} is not an accepted spelling"
            );
            let text = format!("Описание = Новый {key}(\"Обработчик\", ЭтотОбъект);");
            assert!(mentions_notify_constructor(&text), "{key:?}");
        }
    }
}
