//! Integration tests of `mcp-server` that share no process state, built and run as one
//! target: each file a module, so the crate links one test binary instead of one per file.

#[path = "../common/mod.rs"]
#[allow(dead_code, reason = "shared test harness helpers are used selectively across suites")]
mod common;

mod contract;
mod diagnostics_snippet_action;
mod diagnostics_workspace_action;
mod doc_examples;
mod graph_and_refs_accuracy;
mod graph_completeness_gate;
mod handshake;
mod incremental_freshness_gate;
mod location_contract;
mod metadata;
mod one_path_rule;
mod one_resolution_rule;
mod outline;
mod partitioned_baseline_reload;
mod partitioned_diagnostics_baseline;
mod query_validate;
mod read_gate_rule;
mod references;
mod selective_diagnostics_baseline;
#[cfg(unix)]
mod superseded_daemon_lifecycle;
mod symbol_info;
mod tool_gate;

pub(crate) fn is_test_only_attrs(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr.parse_args::<syn::Meta>().is_ok_and(|meta| meta_mentions_test(&meta))
    })
}

fn meta_mentions_test(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(path) => path.is_ident("test"),
        syn::Meta::List(list) => list
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .is_ok_and(|nested| nested.iter().any(meta_mentions_test)),
        syn::Meta::NameValue(_) => false,
    }
}

/// Visits `path` and every non-test out-of-line `mod <name>;` declared beneath it.
pub(crate) fn visit_production_module_tree(
    path: &std::path::Path,
    visit: &mut impl FnMut(&syn::File),
) {
    let source = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("{} is not readable: {error}", path.display()));
    let file = syn::parse_file(&source)
        .unwrap_or_else(|error| panic!("{} does not parse: {error}", path.display()));
    visit(&file);

    let sub_dir = match path.file_name().and_then(|n| n.to_str()) {
        Some("mod.rs" | "lib.rs" | "main.rs") => path.parent().expect("module dir").to_path_buf(),
        _ => path.with_extension(""),
    };
    for item in &file.items {
        let syn::Item::Mod(item_mod) = item else {
            continue;
        };
        if item_mod.content.is_some() || is_test_only_attrs(&item_mod.attrs) {
            continue;
        }
        let name = item_mod.ident.to_string();
        let file_candidate = sub_dir.join(format!("{name}.rs"));
        let dir_candidate = sub_dir.join(&name).join("mod.rs");
        if file_candidate.is_file() {
            visit_production_module_tree(&file_candidate, visit);
        } else if dir_candidate.is_file() {
            visit_production_module_tree(&dir_candidate, visit);
        }
    }
}
