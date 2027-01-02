//! Integration tests of `bsl-analyzer` that share no process state, built and run as one
//! target: each file a module, so the crate links one test binary instead of one per file.

#[path = "../common/mod.rs"]
mod common;

mod analyze_author_filter_cli;
mod analyze_config_discovery_cli;
mod analyze_output_equivalence_cli;
mod analyze_platform_line_cli;
mod analyze_reporters_cli;
mod analyze_scope_cli;
mod borrowed_object_mismatch_cli;
mod builtin_function_name_lsp;
mod check_config_rule_parameters_cli;
mod closed_stdout;
mod compatibility_mode_cli;
mod config_extends_cli;
mod deep_expression_cli;
mod edt_parity_cli_lsp;
mod extension_live_metadata_contract;
mod external_connection_client_server_cli;
mod format_cli;
mod issue150_ext_directives_cli;
#[cfg(target_os = "linux")]
mod jemalloc_conf_cli;
mod log_file_cli;
mod lsp_code_action_assists;
mod lsp_diagnostic_tags;
#[cfg(target_os = "linux")]
mod lsp_harness_teardown;
mod lsp_live_vfs_g1;
mod lsp_semantic_tokens_refresh;
mod mcp_client_stderr;
mod mcp_install_cli;
mod mcp_paused_start_cli;
mod method_declaration_diagnostics_cli;
mod missing_form_event_handler_cli;
mod nfd_paths_cli;
mod object_modules_managed_thick_client_cli;
mod only_diagnostic_strict_cli;
mod ordinary_app_support_cli;
mod ordinary_client_common_modules_cli;
mod ordinary_form_environments_cli;
mod quiet_external_discovery_lsp;
mod read_gate_rule;
#[cfg(unix)]
mod search_baseline_config_cli;
mod semantic_tokens_directives_and_declarations;
mod shared_workspace_analysis;
mod shared_workspace_analysis_s10;
mod shared_workspace_analysis_s4;
mod shared_workspace_analysis_s5;
mod shared_workspace_analysis_s6;
mod source_exclude_cli;
mod source_exclude_globs_cli;
