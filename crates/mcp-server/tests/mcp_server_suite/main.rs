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
