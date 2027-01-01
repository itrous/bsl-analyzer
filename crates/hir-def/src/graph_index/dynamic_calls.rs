use rustc_hash::FxHashMap;
use stdx::case::CaseExt;

use super::GraphIndex;
use crate::{
    call_graph::GraphNode, configs::ConfigsDatabase, resolver::Resolver, BodySearch, MethodId,
    ModuleId,
};

pub(super) fn extract_scoped_unresolved_refs(
    db: &dyn ConfigsDatabase,
    module: ModuleId,
    summary: &crate::call_graph::ModuleCallSummary,
    index: &GraphIndex,
) -> Vec<(ModuleId, String, String)> {
    use crate::call_graph::CallTarget;

    let mut refs = super::idle_handlers::extract_idle_handler_refs(db, module, summary, index);
    if let Some(module_name_owner) = db.has_config_root(module.file_id).then_some(module.file_id) {
        let resolver = Resolver::with_workspace_scope(module);
        for edge in &summary.call_edges {
            let (scope, method_name) = match &edge.target {
                CallTarget::QualifiedModule { module_name, method_name } => {
                    if resolver.locate_common_module_candidates(db, module_name).is_ok()
                        || db
                            .resolve_common_module(module_name_owner, module_name.as_str())
                            .is_none()
                    {
                        continue;
                    }
                    (format!("common/{}", module_name.as_str().fold_lower()), method_name)
                }
                // Until the object gets a manager module, the call is an access to the object
                // itself, and nothing else tells which callers the new module takes over.
                CallTarget::ManagerAccess {
                    manager_type,
                    object_name,
                    method_name: Some(method_name),
                    ..
                } => {
                    if resolver.locate_manager_module(db, *manager_type, object_name).is_ok() {
                        continue;
                    }
                    let kind = manager_type.to_mdo_type().english_name();
                    (format!("manager/{kind}/{}", object_name.as_str().fold_lower()), method_name)
                }
                _ => continue,
            };
            refs.push((module, scope, stdx::case::fold_lower_per_char(method_name.as_str())));
        }
    }
    refs.sort_by(|a, b| (&a.1, &a.2).cmp(&(&b.1, &b.2)));
    refs.dedup();
    refs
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
