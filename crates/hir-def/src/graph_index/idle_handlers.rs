//! Reverse references of `ПодключитьОбработчикОжидания` registrations.
//!
//! A handler the registering module does not declare is looked up in the global common modules,
//! and only a UNIQUE exporter answers (`resolve_callback_edges`). So the answer depends on every
//! global module — including every extension overlay body and any global module without a `.bsl`
//! file yet: adding or removing an export, or adding or removing a non-export declaration in a
//! higher-priority body, can change or drop the edge.
//!
//! Every entry is keyed by the folded common-module scope (`common/<folded>`) and per-char folded
//! method name (`fold_lower_per_char`, matching `intern::NormName` / `GraphIndex::find_method`),
//! so the reverse-index rows stay identical across body creation, directory case renames, and
//! multi-body extension overlays.

use stdx::case::fold_lower_per_char;

use super::{encode_folded_scope, GraphIndex};
use crate::{
    call_graph::ModuleCallSummary, configs::ConfigsDatabase, name::Name, resolver::Resolver,
    ModuleId, ModuleKey,
};

/// The handler names `module` attaches and does not declare itself, skipping impossible names
/// (empty or containing NUL, which cannot be a BSL identifier and cannot enter PostgreSQL TEXT).
fn names_left_to_global_modules<'a>(
    module: ModuleId,
    summary: &'a ModuleCallSummary,
    index: &'a GraphIndex,
) -> impl Iterator<Item = &'a Name> {
    summary
        .idle_handler_regs
        .iter()
        .map(|reg| &reg.handler_name)
        .filter(|name| !name.as_str().is_empty() && !name.as_str().contains('\0'))
        .filter(move |name| index.find_method(module, name).is_none())
}

/// Folded `(caller, "common/<folded>", method_norm)` reverse references for every global common
/// module visible to `module` that can affect an idle handler registration.
pub(super) fn extract_idle_handler_refs(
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
    let scopes: Vec<String> = resolver
        .global_common_module_names(db)
        .into_iter()
        .filter_map(|name| {
            encode_folded_scope(&ModuleKey::Common { name: name.as_str().to_owned() })
        })
        .collect();
    if scopes.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for name in names {
        let method = fold_lower_per_char(name.as_str());
        for scope in &scopes {
            out.push((module, scope.clone(), method.clone()));
        }
    }
    out
}
