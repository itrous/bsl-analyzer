//! Reverse references of `ПодключитьОбработчикОжидания` registrations.
//!
//! A handler the registering module does not declare is looked up in the global common modules,
//! and only a UNIQUE exporter answers (`resolve_callback_edges`). So the answer depends on every
//! global module: another one that starts exporting the name takes the edge away, and one of two
//! exporters that stops gives it back.

use rustc_hash::FxHashSet;
use stdx::case::CaseExt;

use super::GraphIndex;
use crate::{
    call_graph::ModuleCallSummary, configs::ConfigsDatabase, name::Name, resolver::Resolver,
    BodySearch, MethodId, ModuleId,
};

/// The handler names `module` attaches and does not declare itself.
fn names_left_to_global_modules<'a>(
    module: ModuleId,
    summary: &'a ModuleCallSummary,
    index: &'a GraphIndex,
) -> impl Iterator<Item = &'a Name> {
    summary
        .idle_handler_regs
        .iter()
        .map(|reg| &reg.handler_name)
        .filter(move |name| index.find_method(module, name).is_none())
}

/// The bodies whose exports decide what an idle handler of `module` resolves to, except those
/// the stored edge already leads to.
pub(super) fn extract_idle_handler_refs(
    db: &dyn ConfigsDatabase,
    module: ModuleId,
    summary: &ModuleCallSummary,
    index: &GraphIndex,
) -> Vec<(ModuleId, String)> {
    let mut out = Vec::new();
    let mut names = names_left_to_global_modules(module, summary, index).peekable();
    if names.peek().is_none() {
        return out;
    }
    let resolver = Resolver::with_workspace_scope(module);
    let global_modules: Vec<_> = resolver
        .global_common_module_names(db)
        .iter()
        .filter_map(|name| resolver.locate_common_module_candidates(db, name).ok())
        .map(|candidates| candidates.reflagged(|m| index.is_unread(m)))
        .collect();
    for name in names {
        let answers: Vec<Option<MethodId>> = global_modules
            .iter()
            .map(|candidates| {
                match candidates.search(|m| index.find_method(m, name).map(|hit| (m, hit))) {
                    BodySearch::Found((target, hit)) if hit.is_export => {
                        Some(MethodId { module: target, local_id: hit.local_id })
                    }
                    _ => None,
                }
            })
            .collect();
        let resolved = answers.iter().flatten().collect::<FxHashSet<_>>().len() == 1;
        for (candidates, answer) in global_modules.iter().zip(&answers) {
            if resolved && answer.is_some() {
                continue;
            }
            out.extend(candidates.all_for_reference().map(|m| (m, name.as_str().fold_lower())));
        }
    }
    out
}

/// The global common modules an idle handler of `module` may come from once they get a body.
pub(super) fn extract_missing_idle_handler_refs(
    db: &dyn ConfigsDatabase,
    module: ModuleId,
    summary: &ModuleCallSummary,
    index: &GraphIndex,
) -> Vec<(ModuleId, String, String)> {
    let mut names = names_left_to_global_modules(module, summary, index).peekable();
    if names.peek().is_none() {
        return Vec::new();
    }
    let resolver = Resolver::with_workspace_scope(module);
    let without_body: Vec<_> = resolver
        .global_common_module_names(db)
        .into_iter()
        .filter(|name| {
            resolver.locate_common_module_candidates(db, name).is_err()
                && db.resolve_common_module(module.file_id, name.as_str()).is_some()
        })
        .map(|name| format!("common/{}", name.as_str().fold_lower()))
        .collect();
    names
        .flat_map(|name| {
            let method = name.as_str().fold_lower();
            without_body.iter().map(move |scope| (module, scope.clone(), method.clone()))
        })
        .collect()
}
