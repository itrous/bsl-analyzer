use rustc_hash::FxHashMap;
use stdx::case::{fold_lower_per_char, CaseExt};

use super::GraphIndex;
use crate::{
    call_graph::GraphNode, configs::ConfigsDatabase,
    intercepted_calls::unanswered_intercepted_calls, name::Name, resolver::Resolver, BodySearch,
    MethodId, ModuleId, ModuleKey,
};

/// Folded durable scope for a name-keyed common or manager module.
/// Normalizes Unicode to NFC before case folding so paths and BSL identifiers
/// produce identical keys, then delegates wire formatting to [`super::encode_scope`].
pub fn encode_folded_scope(key: &ModuleKey) -> Option<String> {
    match key {
        ModuleKey::Common { name } => {
            let folded = stdx::unicode::normalize_nfc(name).fold_lower();
            Some(super::encode_scope(&ModuleKey::Common { name: folded }))
        }
        ModuleKey::Manager { mdo_type, name } => {
            let folded = stdx::unicode::normalize_nfc(name).fold_lower();
            Some(super::encode_scope(&ModuleKey::Manager { mdo_type: *mdo_type, name: folded }))
        }
        _ => None,
    }
}

/// Result of single-pass unresolved reference extraction for a module:
/// - `located`: calls whose target module body exists (`(target_module, method_lower)`);
/// - `scoped`: calls targeting a missing body or global idle handler (`(caller, folded_scope, method_lower)`).
pub(super) struct ExtractedUnresolvedRefs {
    pub(super) located: Vec<(ModuleId, String)>,
    pub(super) scoped: Vec<(ModuleId, String, String)>,
}

/// Extract both body-located unresolved refs and scope-keyed unresolved refs for
/// modules without a body (or global idle handlers) in a single pass over
/// `summary.call_edges`, so each module lookup runs once.
pub(super) fn extract_all_unresolved_refs(
    db: &dyn ConfigsDatabase,
    module: ModuleId,
    summary: &crate::call_graph::ModuleCallSummary,
    index: &GraphIndex,
) -> ExtractedUnresolvedRefs {
    use crate::call_graph::{CallTarget, NotifyTarget};

    let resolver = Resolver::with_workspace_scope(module);
    let module_name_owner = db.has_config_root(module.file_id).then_some(module.file_id);
    let mut located = unanswered_intercepted_calls(db, module, summary, |extended, name| {
        index.find_method(extended, name).map(|m| m.local_id)
    });
    let mut scoped = super::idle_handlers::extract_idle_handler_refs(db, module, summary, index);

    let mut push_located = |candidates: crate::resolver::CommonModuleCandidates, name: &Name| {
        let candidates = candidates.reflagged(|m| index.is_unread(m));
        let targets = super::reference_targets(&candidates, |m| index.find_method(m, name));
        if targets.is_empty() {
            return;
        }
        let lower = fold_lower_per_char(name.as_str());
        for target in targets {
            located.push((target, lower.clone()));
        }
    };

    for edge in &summary.call_edges {
        match &edge.target {
            CallTarget::QualifiedModule { module_name, method_name } => {
                match resolver.locate_common_module_candidates(db, module_name) {
                    Ok(c) => push_located(c, method_name),
                    Err(_) => {
                        if let Some(owner) = module_name_owner {
                            if db.resolve_common_module(owner, module_name.as_str()).is_some() {
                                if let Some(scope) = encode_folded_scope(&ModuleKey::Common {
                                    name: module_name.as_str().to_owned(),
                                }) {
                                    scoped.push((
                                        module,
                                        scope,
                                        fold_lower_per_char(method_name.as_str()),
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            // Until the object gets a manager module, the call is an access to the object
            // itself, and nothing else tells which callers the new module takes over.
            // `locate_manager_module` resolves via `module_index` even without `Configuration.xml`,
            // so missing manager calls are tracked regardless of `has_config_root`.
            CallTarget::ManagerAccess {
                manager_type,
                object_name,
                method_name: Some(method_name),
                ..
            } => match resolver.locate_manager_module(db, *manager_type, object_name) {
                Ok(c) => push_located(c, method_name),
                Err(_) => {
                    if let Some(scope) = encode_folded_scope(&ModuleKey::Manager {
                        mdo_type: manager_type.to_mdo_type(),
                        name: object_name.as_str().to_owned(),
                    }) {
                        scoped.push((module, scope, fold_lower_per_char(method_name.as_str())));
                    }
                }
            },
            _ => {}
        }
    }

    // `Новый ОписаниеОповещения("Метод", ОбщийМодуль)` missing/non-exported handlers; `ЭтотОбъект`
    // is covered by the module's own summary, and global idle handlers use folded scopes.
    for reg in &summary.notify_regs {
        if reg.callback_name.as_str().is_empty() || reg.callback_name.as_str().contains('\0') {
            continue;
        }
        if let NotifyTarget::Module(module_name) = &reg.target {
            if let Ok(c) = resolver.locate_common_module_candidates(db, module_name) {
                push_located(c, &reg.callback_name);
            }
        }
    }

    scoped.sort_by(|a, b| (&a.1, &a.2).cmp(&(&b.1, &b.2)));
    scoped.dedup();
    ExtractedUnresolvedRefs { located, scoped }
}

pub(super) fn extract_dynamic_calls(
    db: &dyn ConfigsDatabase,
    module: ModuleId,
    summary: &crate::call_graph::ModuleCallSummary,
    index: &GraphIndex,
) -> Vec<(GraphNode, ModuleId, String, u32)> {
    use crate::call_graph::{CallTarget, CallerId};

    let resolver = Resolver::with_workspace_scope(module);
    let has_config = db.has_config_root(module.file_id);
    let mut counts: FxHashMap<(GraphNode, String), u32> = FxHashMap::default();
    for edge in &summary.call_edges {
        let method_name = match &edge.target {
            CallTarget::DynamicMethod { method_name, .. } => method_name,
            CallTarget::QualifiedModule { module_name, method_name } => {
                match resolver.locate_common_module_candidates(db, module_name) {
                    Ok(candidates) => {
                        // A local variable can share a common module's name: if the module's
                        // readable body has no exported method with that name (matching
                        // `resolve_summary_via_index`), treat the call as unresolved dynamic.
                        match candidates
                            .reflagged(|m| index.is_unread(m))
                            .search(|m| index.find_method(m, method_name))
                        {
                            BodySearch::Found(mref) if mref.is_export => continue,
                            BodySearch::Unread => continue,
                            BodySearch::Found(_) | BodySearch::Absent => method_name,
                        }
                    }
                    Err(_) => {
                        if has_config
                            && db
                                .resolve_common_module(module.file_id, module_name.as_str())
                                .is_some()
                        {
                            continue;
                        }
                        method_name
                    }
                }
            }
            _ => continue,
        };
        let caller = match edge.caller {
            CallerId::Method(local_id) => GraphNode::Method(MethodId { module, local_id }),
            CallerId::ModuleCode => GraphNode::ModuleCode(module),
        };
        *counts.entry((caller, method_name.as_str().fold_lower())).or_insert(0) += 1;
    }
    let mut out: Vec<_> = counts
        .into_iter()
        .map(|((caller, method), count)| (caller, module, method, count))
        .collect();
    out.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.3.cmp(&b.3)));
    out
}
