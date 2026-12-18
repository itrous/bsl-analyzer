//! Integration tests of `ide-diagnostics` that share no process state, built and run as one
//! target: each file a module, so the crate links one test binary instead of one per file.

mod alias_shadows_metadata_short_name;
mod ambiguous_field_in_query;
mod at_client_at_server_form_method;
mod bilingual_parity;
mod builtin_function_name_as_declaration;
mod common_attributes_in_query;
mod constructed_receiver_member_checks;
mod data_exchange_and_unused_method_fixes;
mod derived_table_outer_alias;
mod diagnostic_quick_fixes;
mod fields_from_joins_issue_773;
mod foreign_handler_bindings_scan;
mod handlers_bound_from_another_module;
mod inline_extension_directives;
mod lone_cr_ends_comment;
mod name_resolution_correctness;
mod notify_foreign_protected_index;
mod other_codes_on_bsl_fixtures;
mod platform_fact_characterization;
mod platform_membership_characterization;
mod platform_ui_fact_characterization;
mod preproc_symbol_docs;
mod query_keyword_alias;
mod query_nested_fields_routes;
mod query_nested_in_select_list;
mod register_recorder_field_in_query;
mod register_records_element_member_checks;
mod rewritten_query_text;
mod standalone_query_parity;
mod standards_rules_show_warning_in_editor;
mod unresolved_metadata_path;
mod value_table_member_checks;
