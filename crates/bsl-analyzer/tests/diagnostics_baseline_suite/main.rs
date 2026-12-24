//! Integration tests for diagnostics baselines (single-file, partitioned, selective,
//! migration, parity, and reporters), kept in their own target so CI shards run them in
//! parallel with the rest of `bsl_analyzer_suite`.

#[path = "../common/mod.rs"]
mod common;

mod diagnostics_baseline_cli;
mod diagnostics_baseline_lsp;
mod partitioned_diagnostics_baseline_cli;
mod partitioned_diagnostics_baseline_lsp;
mod partitioned_diagnostics_baseline_parity;
mod partitioned_diagnostics_baseline_reporters;
mod partitioned_diagnostics_baseline_semantics;
mod selective_diagnostics_baseline_cli;
mod selective_diagnostics_baseline_lsp;
mod selective_diagnostics_baseline_migration;
mod selective_diagnostics_baseline_parity;
mod selective_diagnostics_baseline_reporters;
mod selective_diagnostics_baseline_semantics;
