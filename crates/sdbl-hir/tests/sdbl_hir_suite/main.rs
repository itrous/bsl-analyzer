//! Integration tests of `sdbl-hir` that share no process state, built and run as one
//! target: each file a module, so the crate links one test binary instead of one per file.

mod bidirectional_sdbl_gate;
mod cast_member_type;
mod clean_room_slice13_diagnostics;
mod comment_invariance;
mod derived_table_columns;
mod derived_table_outer_alias;
mod independent_hir_contracts;
mod inline_extension_position;
mod predicate_chain;
mod query_nested_fields_by_dot;
mod unknown_query_function;
