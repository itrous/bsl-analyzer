pub mod arg_diagnostics;
pub mod body_flow;
pub mod builtin;
pub mod calc_register_write_flow;
mod call_binding;
pub mod call_resolution;
pub mod catch_log_wrapper;
pub mod compat_mode;
pub mod db;
mod definite_init;
pub mod doc_see;
pub mod doc_type_validation;
mod documented_type;
pub mod field_enum;
pub mod field_lookup;
pub mod form_attr;
pub mod form_command_writes;
pub mod form_items;
pub mod form_self;
pub mod indexability;
pub mod infer;
pub mod iteration_lookup;
pub mod lower;
pub mod manager_lookup;
mod map_keys;
mod member_enum;
pub mod metadata_path;
pub mod metadata_symbol;
pub mod method_declarations;
mod method_environment;
pub mod method_graph;
pub mod method_lookup;
pub mod method_resolution;
pub mod min_platform;
pub mod module_code_locals;
pub mod module_implicit;
pub mod narrow;
mod narrow_queries;
pub(crate) mod notify_array;
pub mod notify_export_protection;
pub mod notify_targets;
pub mod object_resolver;
pub mod platform_global_lookup;
pub mod platform_manager_lookup;
pub mod platform_property_lookup;
pub mod platform_resolution;
pub mod platform_type_name;
mod possible_writes;
pub mod proc_signature;
pub mod proc_signature_lookup;
pub mod query_in_loop;
pub mod query_param_flow;
pub mod query_text_dataflow;
mod query_text_dataflow_scan;
mod query_text_dataflow_state;
mod query_text_executed;
pub mod query_unload_refinement;
pub mod sdbl_bridge;
pub mod static_string;
pub mod structure_keys;
pub mod structure_param_keys;
pub mod structure_returns;
pub mod subtype;
pub mod temp_file_wrapper;
pub mod this_object;
pub mod this_object_attr;
pub mod type_literal;
pub mod union_member;
mod user_call_candidates;
pub mod value_origin;

pub use body_flow::BodyFlow;
pub use bsl_config::VisibleConfig;
pub use call_resolution::{
    ArityFallback, BuiltinCallableId, CallCandidateSet, CallParam, CallParamMode, CallRejection,
    CallResolution, CallSelection, CallSignature, CandidateDisposition, CandidateFact, CandidateId,
    CandidateOrigin, CandidateProvenance, CandidateRejection, CandidateScore, DuplicateCandidateId,
    PlatformSignatureSlot, TypeFallback, UserMethodId,
};
pub use catch_log_wrapper::{catch_handlers_project_log, ProjectCatchLog};
pub use documented_type::platform_object_exprs;
pub use field_enum::{FieldInfo, FieldOrigin};
pub use field_lookup::lookup_field;
pub use form_command_writes::{form_command_main_attr_writes, FormCommandMainAttrWrite};
pub use form_items::{
    is_form_items_collection_ty, lower_form_element_for_file, FORM_ITEMS_TYPE_EN,
    FORM_ITEMS_TYPE_RU,
};
pub use form_self::managed_form_platform_type_names;
pub use hir_def::ty::{
    form_control_platform_type_chain, form_control_platform_type_name, form_element_kind_label,
    form_element_kind_sort_band, FormElementKind, FunctionSignature, MetadataKind,
};
pub use hir_def::type_ref::{BuiltinTypeRef, TypeRef};
pub use hir_def::ConfigsDatabase;
pub use indexability::{non_indexable_accesses, NonIndexableAccess};
pub use infer::weaving_owner_has_form_context;
pub use infer::{
    owner_compilation_modes, owner_possible_env_modes, routed_owner_compilation_modes,
    unshadowed_platform_global_calls, unshadowed_platform_global_calls_for_policy,
    ArgCountVersionLimit, BareNameGap, BareNameOrigin, BareNameResolution, BareNameUse,
    BodyInferenceResult, CallArgBinding, CandidateCallBinding, EnvCalleeKind, EnvMemberKind,
    FormDataMetadataCall, ImplicitDatabaseReadKind, ImplicitLocalAssignment, ImplicitLocalInfo,
    InferOwnerResult, InferenceContext, InferenceDiagnostic, InferenceResult,
    ModuleCodeInferenceResult, RefPresentationCause, UninitializedPath, UnresolvedMethodKind,
};
pub use lower::type_string::comment_declares_a_type;
pub use lower::TyLoweringContext;
pub use manager_lookup::{lookup_manager_field, ManagerMemberInfo};
pub use member_enum::enumerate_fields;
pub use method_environment::{
    method_has_form_context, notify_foreign_module_methods,
    notify_handler_availability_for_method_bodies_in_registration,
    notify_handler_availability_in_registration, notify_handler_methods, notify_handler_verdicts,
    notify_method_is_exported_in_registration, notify_methods_exported_in_registrations,
    owner_body_env, owner_has_form_context, NotifyHandlerAvailability, NotifyHandlerVerdict,
};
pub use method_lookup::{lookup_method, MethodInfo};
pub use method_resolution::{resolve_qualified_call, MethodResolution};
pub use module_code_locals::{
    is_implicit_local_write, module_code_locals_at, ModuleCodeClause, ModuleCodeCursor,
};
pub use module_implicit::module_implicit_fields;
pub use notify_export_protection::{
    command_module_export_protection, command_module_export_verdict, CommandModuleExportProtection,
    CommandModuleExportVerdict,
};
pub use object_resolver::{
    ConfigsObjectResolver, DbObjectResolver, MetadataResolution, ObjectResolver,
};
pub use platform_global_lookup::{
    bare_global_name_claim, manager_collection_env, nonlocal_common_module_receiver,
    resolve_platform_global_property_type, unassignable_global_property, BareGlobalClaim,
    BodyShadowScope,
};
pub use platform_manager_lookup::{
    lower_platform_metadata_return_type, platform_methods_for_manager,
    platform_methods_for_metadata_kind, resolve_platform_manager_method,
    resolve_platform_metadata_ref_method, PlatformMethodResolution,
};
pub use platform_property_lookup::{lookup_platform_property, PlatformPropertyResolution};
pub use platform_resolution::{
    resolve_method, PlatformMethodHandle, PlatformMethodOrigin, ResolvedPlatformMethod,
};
pub use static_string::{extract_language_entries, resolve_static_strings, StaticStringValue};
pub use subtype::{is_assignable, is_coercible_to, is_ref_ty};
pub use temp_file_wrapper::deleted_by_wrapper_calls;
pub use union_member::{union_member_issues, UnionMemberIssue};
