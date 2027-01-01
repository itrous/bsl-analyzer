pub mod bare_root;
mod definition;
pub mod metadata_symbol;
pub mod name_classify;
pub mod platform_facts;
mod semantic_symbol;
pub mod type_facade;

pub use bsl_types::intern::TypeKernelDb;
pub use bsl_types::kind::{MetadataReferenceKind, TypeId, TypeKind};
pub use definition::{Definition, ReferenceScope};
pub use hir_ty::builtin::builtin_functions;
pub use hir_ty::infer::{
    platform_call_effects, replacement_applicability, CandidateCallBinding,
    ReplacementApplicability,
};
pub use hir_ty::metadata_path::{
    parse_metadata_path_refs, MetadataPathFunction, MissingMetadata, StringMetadataRef,
};
pub use hir_ty::method_declarations::{
    method_declaration_conflicts, InterceptionDeclarationConflict, MethodDeclarationConflict,
    MethodDeclarationConflicts,
};
pub use hir_ty::method_lookup::platform_type_key_id;
pub use hir_ty::subtype::type_sets_overlap;
pub use hir_ty::this_object::coerce_to_metadata_ref_id;
pub use hir_ty::{
    bare_global_name_claim, manager_collection_env, resolve_platform_global_property_type,
    BareGlobalClaim, BodyShadowScope,
};
pub use hir_ty::{
    catch_handlers_project_log, deleted_by_wrapper_calls, extract_language_entries,
    non_indexable_accesses, owner_compilation_modes, owner_possible_env_modes,
    resolve_static_strings, routed_owner_compilation_modes, union_member_issues,
    unshadowed_platform_global_calls, unshadowed_platform_global_calls_for_policy, BodyFlow,
    NonIndexableAccess, ProjectCatchLog, StaticStringValue, TyLoweringContext, UnionMemberIssue,
};
pub use hir_ty::{comment_declares_a_type, compat_mode, min_platform};
pub use hir_ty::{is_form_items_collection_ty, FORM_ITEMS_TYPE_EN, FORM_ITEMS_TYPE_RU};
pub use hir_ty::{
    method_has_form_context, notify_foreign_module_methods,
    notify_handler_availability_for_method_bodies_in_registration,
    notify_handler_availability_in_registration, notify_handler_methods, notify_handler_verdicts,
    notify_method_is_exported_in_registration, notify_methods_exported_in_registrations,
    owner_has_form_context, NotifyHandlerAvailability, NotifyHandlerVerdict,
};
pub use hir_ty::{PlatformMethodHandle, PlatformMethodOrigin};
pub use name_classify::{classify_token, NameClass};
pub use platform_facts::{PlatformVersion, SecurityCategory};
pub use semantic_symbol::{
    FileSymbolCtx, MemberReceiver, SemanticSymbol, SemanticSymbolKey, SemanticSymbolKind,
    SymbolDeclaration,
};
pub use type_facade::{
    execution_environment_at, form_element_type, kernel_type_includes_undefined,
    kernel_type_is_boolean, kernel_type_is_fixed_structure, kernel_type_is_metadata_reference,
    kernel_type_is_structure, kernel_type_label, kernel_union_member_labels,
    module_implicit_field_names, module_implicit_fields, platform_help_available,
    platform_name_entries, root_metadata_object_type, root_metadata_ref_type,
    root_object_manager_type, Field, HirFieldOrigin, PlatformNameEntry, PlatformNameKind, Type,
};

/// The owning configuration and execution model selected for a source file.
pub use hir_def::compilation_context::{CompilationContextOrigin, FileCompilationContext};
pub use hir_def::execution_env;
pub use hir_def::sdbl_cache::DbSdblResolver;
pub use hir_def::{
    all_sdbl_in_file_query, method_sdbl_hir_query, sdbl_hir_for_file_query, MethodSdblHir,
    SdblHirEntries, SdblInFile,
};
pub use hir_def::{
    BindingId, DefWithBodyId, ExprId, IdConversion, ModuleMetadata, Name, PathResolution, StmtId,
};
pub use hir_def::{
    CallHierarchyReverseIndex, MethodCallPair, MethodId, ModuleData, ModuleId, VariableId,
};
pub use hir_def::{ExecutionContext, QualifiedName, RedundantAccessKind, SdblExprId};

pub use hir_def::body::events::{
    for_each_expr_child, for_each_stmt_expr_root, hir_suppressed, BodyEvents,
};
pub use hir_def::body::SourceMapAt;
pub use hir_def::body::{
    DeprecatedKind8312, ExistingBindingKind, ExternalRef, MagicNumberContext, ManagerType,
};
pub use hir_def::{
    Body, BodyDiagnostic, BodySourceMap, LocalOffset, LocalRange, LowerResult, LowerResultAt,
    MethodOffset, ModuleBodies,
};

pub use hir_def::hir::{
    BinaryOp, Expr, ExprIdx, HirPreBranch, HirPreBranchKind, IfStmt, Literal, Stmt, StmtIdx,
    UnaryOp,
};

pub use hir_def::item_tree::{Annotation, AnnotationKind, Function, ModItem, Param, Procedure};

pub use hir_def::region_tree::{RegionIdx, RegionTree};
pub use hir_def::symbol_tree::{MethodSymbol, VariableSymbol};
pub use hir_def::{
    file_exported_members_query, is_bsl_source, module_key_for_path, module_path_segment_modes,
    module_structure, parse_form_module_path, ConditionalTree, FileExportedMembers, FormKey,
    ItemTree, ModuleIndex, ModuleKey, SymbolTree, TornGroups, WorkspaceMembers,
};

pub use hir_def::resolver::{
    AssignmentResolution, GlobalExportCapabilities, GlobalExportDefinition, GlobalExportEntry,
    GlobalExportHost, GlobalExports, GlobalSurfaceGap, QualifiedMethodDeclarations,
    QualifiedMethodError, Resolver,
};
pub use hir_def::scope::{ExprScopes, ScopeDef};
pub use hir_def::DefDatabase;

pub use hir_def::call_graph::{
    CallSite, EdgeProvenance, ForeignHandlerBindings, GraphNode, ModuleCallSummary, NotifyTarget,
    ResolvedCallEdge, ResolvedModuleSummary, ResolvedTarget, WorkspaceCallEdge, WorkspaceCallGraph,
    CALL_SITE_NOT_RECORDED, NO_CALL_SITE,
};
pub use hir_def::docs::{
    doc_comment_tokens, doc_lines_reshaped_by_replacement, is_dotted_type_reference,
    DocCommentToken, DocCommentTokenKind, MethodDocStructure, MethodDocs, ModuleDocStructures,
    ParameterDoc, TypeDoc, VariableDocs,
};
pub use hir_def::graph_index::{call_hierarchy_method_digest, MethodCallDigest};
pub use hir_def::{call_graph, docs, graph_index};
pub use hir_def::{
    method_outbound_facts, resolved_module_summary_query, workspace_call_graph_query, ManagerRef,
    MethodOutboundFacts,
};

pub use hir_def::{catch_class, metrics};

pub mod cfg {
    pub use ::cfg::{
        cyclomatic_complexity, BasicBlockVertex, CfgBuilder, CfgEdgeType, CfgVertex,
        ConditionalVertex, ControlFlowGraph, ForEachHeaderVertex, ForHeaderVertex, LoopEntryVertex,
        NodeIndex, PreprocConditionVertex, WhileHeaderVertex,
    };
}

pub mod dataflow {
    pub use ::dataflow::{DataflowResult, DataflowSolver, Direction, DEFAULT_MAX_ITERATIONS};

    pub mod catch_outcome {
        pub use ::dataflow::catch_outcome::{observable_catch_results, CallEffect};
    }

    pub mod path_terminates {
        pub use ::dataflow::path_terminates::{
            analyze_path_terminates, analyze_path_terminates_default, MayFallthrough,
            PathTerminatesConfig, PathTerminatesResult, PathTerminatesTransfer,
        };
    }

    pub mod reaching_defs {
        pub use ::dataflow::reaching_defs::{
            solve_reaching_definitions, DefSite, Definition, DefinitionIndex, ReachingDefs,
            ReachingDefsResult, ReachingDefsTransfer,
        };
    }

    pub mod temp_resource {
        pub use ::dataflow::temp_resource::{
            address, analyze_open_resources, OpenResourcesResult, OpenSet, ResourceEvent,
            ResourceProvider,
        };
    }

    pub mod effect_summary {
        pub use ::dataflow::effect_summary::{analyze_method_effects, CalleeKey, EffectSummary};
    }

    pub mod security_state {
        pub use ::dataflow::security_state::{
            analyze, open_events, Category, OpenEvent, PrivilegeCounter, SaturatingCount,
            SecurityCounters, SecurityModeState, SecurityStateProvider, K_MAX,
        };
    }

    pub mod guard_predicates {
        pub use ::dataflow::guard_predicates::{
            default_registry, is_stmt_guarded, GuardPredicate, GuardRegistry, GuardSemantics,
        };
    }
}

pub use hir_def::method_slab::{
    method_slab_query, module_slab_layout_query, slab_of, LeadingContext, MethodSlab,
    RemainderBlock, Rules, SlabLayout, SlabSpan,
};
pub use hir_def::method_syntax::{detach, method_syntax_query, MethodSyntax};
pub use hir_def::name_usage_index::{
    normalize_match_name, normalize_name as normalize_usage_name, FileNameOffsets, FileNameUsage,
    SourceRootNameUsage,
};
pub use hir_def::region_tree::lower_regions;
pub use hir_def::resolver::Resolution;
pub use hir_def::workspace_index::WorkspaceIndex;
pub use hir_def::{compute_execution_context, default_execution_context};
pub use hir_def::{
    interface_method_named, interface_variable_named, module_declares_method_query,
    module_method_names_query, module_misses_read_name_set_query, module_variable_names_query,
    MethodIdInput, ModuleNameInput, NAME_SET_METHOD_LIMIT,
};
pub use hir_def::{MethodDecl, MethodKey, ModuleInterface, VariableDecl};

pub use hir_def::{
    conditional_tree_query, file_dependencies_query, file_external_refs_query,
    file_name_offsets_query, file_name_usage_query, file_notify_module_names_query,
    foreign_handler_binding_scan_files, interface_method_query, interface_variable_named_query,
    item_tree_query, method_body_query, method_lower_query, module_bodies_query,
    module_call_summary_query, module_code_lower_query, module_data_query, module_index_query,
    module_interface_query, module_members_query, notify_module_name_index_query,
    notify_module_spellings_query, prime_file_foreign_handler_bindings,
    prime_file_notify_module_names, region_tree_query, set_lowering_lru_sweep_mode,
    source_root_name_usage_query, symbol_tree_query, workspace_foreign_handler_bindings_query,
    workspace_index_query, FileNotifyModuleNames, NotifyModuleNameIndex, NotifyModuleSpellings,
};

pub use bsl_config::VisibleConfig;
pub use bsl_types::facet::{FormBindingFacet, FormBindingTargetFacet, MdoRefFacet};
pub use hir_def::effective_module::{
    all_sdbl_in_effective_file, effective_module_text, item_tree_effective,
    module_bodies_effective, module_call_summary_effective, module_interface_effective,
    parse_effective, sdbl_hir_for_effective_file, symbol_tree_effective, EffectiveModule,
    EffectiveModuleId,
};
pub use hir_def::extension_merge::{
    cav_body_ranges, extension_module_pairs_with_base, extract_change_and_validate,
    pair_base_module_path, pair_base_module_path_for_format, pair_base_module_path_in,
    unquote_bsl_string, Origin, Segment,
};
pub use hir_def::weaving::{
    interception_applicable, interception_effective, interceptor_target, is_proceed_with_call,
    signature_mismatch, Interception, InterceptionKind, SignatureMismatch, WeavingModuleId,
};
pub use hir_def::{
    module_variable_scopes_query, ApplicationModuleKind, BodySearch, CommonModuleBodies,
    CommonModuleBody, ConfigsDatabase, EnvScope, MdoModuleRole,
};
pub use hir_ty::arg_diagnostics::{
    file_arg_diagnostics, method_arg_diagnostics_query, module_code_arg_diagnostics_query,
    routed_body_arg_diagnostics, set_arg_diagnostics_lru_capacity,
};
pub use hir_ty::calc_register_write_flow::{
    calculation_register_repeated_full_writes, RepeatedCalculationRegisterWrite,
};
pub use hir_ty::call_resolution::{
    BuiltinCallableId, CallCandidateSet, CallParam, CallParamMode, CallResolution, CallSelection,
    CallSignature, CandidateId, CandidateOrigin, CandidateProvenance, PlatformSignatureSlot,
    UserMethodId,
};
pub use hir_ty::doc_see::*;
pub use hir_ty::doc_type_validation::*;
pub use hir_ty::form_self::{
    is_form_self_property_name, managed_form_platform_type_names, FORM_TYPE_NAME,
};
pub use hir_ty::infer::{
    infer_effective, infer_effective_owner, infer_module_code_query, infer_owner, infer_query,
    infer_weaving, infer_weaving_owner, type_of_expr_query,
};
pub use hir_ty::method_graph::{
    infer_method_query, method_return_type_query, set_infer_method_lru_sweep_mode,
};
pub use hir_ty::method_resolution::{resolve_qualified_call, MethodResolution};
pub use hir_ty::module_code_locals::*;
pub use hir_ty::narrow::{
    method_narrow_query, module_code_narrow_query, narrow_or_base, narrow_query, narrowed_type_at,
    set_narrow_lru_capacity, NarrowExprIndex, NarrowSolution, NarrowState,
};
pub use hir_ty::notify_export_protection::{
    command_module_export_protection, command_module_export_verdict, CommandModuleExportProtection,
    CommandModuleExportVerdict,
};
pub use hir_ty::notify_targets::{
    screen_module_notify_projection, semantic_module_call_summary_effective_query,
    semantic_module_call_summary_query, semantic_module_call_summary_weaving_query,
    semantic_notify_candidates_effective_query, semantic_notify_candidates_query,
    semantic_notify_candidates_weaving_query, semantic_notify_facts_effective_query,
    semantic_notify_facts_weaving_query, semantic_notify_facts_weaving_with_work_limit,
    semantic_notify_facts_with_work_limit, NotifyCallbackSlot, NotifyCandidate,
    NotifyCandidateKind, NotifyCandidateReceiver, NotifySignatureProtection,
};
pub use hir_ty::query_in_loop::{
    query_in_loop_candidates, BodyQueryFacts, LocalQueryCall, QueryCallKey, QueryExecutionKind,
    QueryExecutionSite, QueryInLoopCandidate,
};
pub use hir_ty::query_param_flow::{executed_query_parameter_facts, ExecutedQueryParameterFacts};
pub use hir_ty::query_text_dataflow::{
    executed_query_texts, executed_query_texts_effective, query_literal_flow_facts,
    ExecutedQueryText, QueryLiteralFlowFacts, SpanMatchKind, TrackedQuerySpan,
};
pub use hir_ty::value_origin::{
    text_comparison_facts, value_origin_of, TextFact, Unproven, ValueOrigin,
};
pub use hir_ty::{
    db::HirDatabase, form_control_platform_type_chain, form_control_platform_type_name,
    form_element_kind_label, form_element_kind_sort_band, platform_object_exprs, proc_signature,
    ArgCountVersionLimit, BareNameGap, BareNameOrigin, BareNameResolution, BareNameUse,
    BodyInferenceResult, CallArgBinding, EnvCalleeKind, EnvMemberKind, FormElementKind,
    ImplicitDatabaseReadKind, InferOwnerResult, InferenceContext, InferenceDiagnostic,
    InferenceResult, MetadataKind, ModuleCodeInferenceResult, RefPresentationCause,
    UninitializedPath, UnresolvedMethodKind,
};

pub use bsl_types::builders::Builders;
pub use bsl_types::facet::FormDataFacet;
use syntax::{ast::AstNode, TextRange, TextSize};
use vfs::FileId;

#[derive(Debug, Clone, Copy)]
pub struct Module<'db, DB> {
    db: &'db DB,
    id: ModuleId,
}

impl<'db, DB: DefDatabase> Module<'db, DB> {
    pub(crate) fn new(db: &'db DB, id: ModuleId) -> Self {
        Self { db, id }
    }

    pub fn id(&self) -> ModuleId {
        self.id
    }

    pub fn procedures(&self) -> Vec<Method<'db, DB>> {
        let data = self.db.module_data(self.id);
        data.procedures.iter().map(|&id| Method::new(self.db, id)).collect()
    }

    pub fn functions(&self) -> Vec<Method<'db, DB>> {
        let data = self.db.module_data(self.id);
        data.functions.iter().map(|&id| Method::new(self.db, id)).collect()
    }

    pub fn variables(&self) -> Vec<Variable<'db, DB>> {
        let data = self.db.module_data(self.id);
        data.variables.iter().map(|&id| Variable::new(self.db, id)).collect()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Method<'db, DB> {
    db: &'db DB,
    id: MethodId,
}

pub(crate) struct MethodInfo {
    pub(crate) name: Name,
    pub(crate) is_export: bool,
    pub(crate) is_function: bool,
    pub(crate) source_range: TextRange,
    pub(crate) name_range: TextRange,
    pub(crate) sig_end: TextSize,
}

pub(crate) fn get_method_info(id: &MethodId, db: &dyn DefDatabase) -> Option<MethodInfo> {
    let tree = db.item_tree_ref(id.module.file_id);
    let method = tree.method(id.local_id)?;
    Some(MethodInfo {
        name: method.name().clone(),
        is_export: method.is_export(),
        is_function: method.is_function(),
        source_range: method.source_range(),
        name_range: method.name_range(),
        sig_end: method.sig_end(),
    })
}

impl<'db, DB: DefDatabase> Method<'db, DB> {
    pub fn new(db: &'db DB, id: MethodId) -> Self {
        Self { db, id }
    }

    pub fn id(&self) -> MethodId {
        self.id
    }

    fn method_info(&self) -> Option<MethodInfo> {
        get_method_info(&self.id, self.db)
    }

    pub fn name(&self) -> Name {
        self.method_info().map_or_else(Name::missing, |i| i.name)
    }

    pub fn is_export(&self) -> bool {
        self.method_info().is_some_and(|i| i.is_export)
    }

    pub fn is_function(&self) -> bool {
        self.method_info().is_some_and(|i| i.is_function)
    }

    pub fn source_range(&self) -> Option<TextRange> {
        self.method_info().map(|i| i.source_range)
    }

    pub fn name_range(&self) -> Option<TextRange> {
        self.method_info().map(|i| i.name_range)
    }

    /// End of the declaration header (closing `)` or export keyword) — the end of
    /// the full, possibly multi-line, signature that starts at [`name_range`](Self::name_range).
    pub fn sig_end(&self) -> Option<TextSize> {
        self.method_info().map(|i| i.sig_end)
    }

    pub fn docs(&self) -> Option<std::sync::Arc<hir_def::docs::MethodDocs>> {
        self.db.method_docs(self.id)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Variable<'db, DB> {
    db: &'db DB,
    id: VariableId,
}

pub(crate) struct VariableInfo {
    pub(crate) name: Name,
    pub(crate) is_export: bool,
    pub(crate) source_range: TextRange,
}

pub(crate) fn get_variable_info(id: &VariableId, db: &dyn DefDatabase) -> Option<VariableInfo> {
    let tree = db.item_tree_ref(id.module.file_id);
    let item = tree.top_level_items().get(id.local_id as usize)?;
    if let hir_def::item_tree::ModItem::Variable(var_idx) = item {
        let var = tree.variable(*var_idx);
        Some(VariableInfo {
            name: var.name.clone(),
            is_export: var.is_export,
            source_range: var.source_range,
        })
    } else {
        None
    }
}

impl<'db, DB: DefDatabase> Variable<'db, DB> {
    pub(crate) fn new(db: &'db DB, id: VariableId) -> Self {
        Self { db, id }
    }

    pub fn id(&self) -> VariableId {
        self.id
    }

    fn variable_info(&self) -> Option<VariableInfo> {
        get_variable_info(&self.id, self.db)
    }

    pub fn name(&self) -> Name {
        self.variable_info().map_or_else(Name::missing, |i| i.name)
    }

    pub fn is_export(&self) -> bool {
        self.variable_info().is_some_and(|i| i.is_export)
    }

    pub fn source_range(&self) -> Option<TextRange> {
        self.variable_info().map(|i| i.source_range)
    }
}

#[derive(Debug)]
pub struct Semantics<'db, DB> {
    db: &'db DB,
}

impl<'db, DB: ConfigsDatabase + base_db::RootQueryDb> Semantics<'db, DB> {
    pub fn new(db: &'db DB) -> Self {
        Self { db }
    }

    pub fn form(&self, file_id: FileId) -> Option<std::sync::Arc<bsl_metadata::Form>> {
        let module_id = ModuleId::new(file_id);
        self.db.module_metadata(module_id).form.clone()
    }

    pub fn classify_at(&self, file_id: FileId, offset: syntax::TextSize) -> NameClass {
        let parse = self.db.parse(file_id);
        let root = parse.syntax_node();
        match root.token_at_offset(offset).right_biased() {
            Some(token) => classify_token(&token),
            None => NameClass::Other,
        }
    }

    pub fn module_from_file(&self, file_id: vfs::FileId) -> Module<'db, DB> {
        let module_id = ModuleId::new(file_id);
        Module::new(self.db, module_id)
    }

    /// The first declaration of `name` in the module, whichever kinds its namesakes are.
    pub fn find_method(&self, file_id: vfs::FileId, name: &str) -> Option<Method<'db, DB>> {
        self.db
            .interface_method_named(ModuleId::new(file_id), &Name::new(name))
            .map(|method| Method::new(self.db, method.id))
    }

    pub(crate) fn try_resolve_qualified_name_for_token(
        &self,
        file_id: FileId,
        token: &syntax::SyntaxToken,
    ) -> Option<crate::definition::Definition> {
        use crate::definition::Definition;

        let parent = token.parent()?;

        for ancestor in parent.ancestors() {
            if let Some(field_expr) = syntax::ast::FieldExpr::cast(ancestor.clone()) {
                let qualified_name = match self.extract_qualified_name_from_field_expr(field_expr) {
                    Some(qn) => qn,
                    None => continue,
                };
                tracing::debug!(?qualified_name, "extracted qualified name from field expr");

                let module_id = ModuleId::new(file_id);
                let resolver = hir_def::resolver::Resolver::with_workspace_scope(module_id);
                let resolution = resolver.resolve_path(self.db, &qualified_name);

                tracing::debug!(?resolution, "resolved path");

                return match resolution {
                    PathResolution::Method(method_id) => Some(Definition::Method(method_id)),
                    PathResolution::Variable(var_id) => Some(Definition::Variable(var_id)),
                    PathResolution::Builtin(name) => Some(Definition::BuiltinFunction(name)),
                    PathResolution::Unresolved(_) => None,
                };
            }

            match ancestor.kind() {
                syntax::SyntaxKind::STMT_LIST
                | syntax::SyntaxKind::SOURCE_FILE
                | syntax::SyntaxKind::PROCEDURE_DEF
                | syntax::SyntaxKind::FUNCTION_DEF => break,
                _ => {}
            }
        }

        None
    }

    fn extract_qualified_name_from_field_expr(
        &self,
        field_expr: syntax::ast::FieldExpr,
    ) -> Option<QualifiedName> {
        let mut segments = Vec::new();

        let field_token = syntax::ast_utils::field_tail_name_token(field_expr.syntax())?;
        segments.push(Name::new(field_token.text()));

        let base = field_expr.syntax().children().next()?;
        extract_segments_from_expr(&base, &mut segments)?;

        segments.reverse();

        Some(QualifiedName::from_segments(segments))
    }
}

impl<'db, DB: HirDatabase + base_db::RootQueryDb> Semantics<'db, DB> {
    pub(crate) fn try_resolve_builtin(&self, name: &str) -> Option<crate::definition::Definition> {
        if self.db.platform_data().get_global_function(name).is_some() {
            return Some(Definition::BuiltinFunction(Name::new(name)));
        }

        None
    }

    pub fn type_of_expr(&self, file_id: FileId, node: &syntax::SyntaxNode) -> TypeId {
        let module_id = ModuleId::new(file_id);
        let module_bodies = self.db.module_bodies_ref(module_id);
        let range = node.text_range();

        if let Some(result) = module_bodies.module_code_result() {
            if let Some(expr_id) = result.source_map().expr_at_range(range) {
                let owner = DefWithBodyId::ModuleCode;
                let routed = infer_owner(self.db, file_id, owner);
                let base_id = routed.type_id_of_expr(expr_id).unwrap_or_else(|| self.db.unknown());
                return narrow_or_base(self.db, file_id, owner, result.body(), expr_id, base_id);
            }
        }

        for (local_id, body, source_map) in module_bodies.method_bodies() {
            if let Some(expr_id) = source_map.expr_at_range(range) {
                let owner = DefWithBodyId::Method(local_id);
                let routed = infer_owner(self.db, file_id, owner);
                let base_id = routed.type_id_of_expr(expr_id).unwrap_or_else(|| self.db.unknown());
                return narrow_or_base(self.db, file_id, owner, body, expr_id, base_id);
            }
        }

        self.db.unknown()
    }

    /// Infer the type of a free-standing expression given as *text*, in the
    /// metadata/config context of `file_id`. Powers the `//: Имя = Выражение`
    /// type-hint: the right-hand side is typed by the real inference engine, so it
    /// covers configuration objects (`Документы.X.СоздатьДокумент()`) and platform
    /// types (`Новый ТаблицаЗначений`) alike. The expression is lowered and
    /// inferred in a throwaway body, so neither the real body nor its source map is
    /// touched. Returns `None` when the text does not parse or its type is unknown.
    ///
    /// Limitation: the expression is evaluated in isolation, so a right-hand side
    /// referencing other locals of the real method is not resolved.
    pub fn type_of_expr_text(&self, file_id: FileId, expr_text: &str) -> Option<TypeId> {
        // Lowercase target name: the engine keys local variable types in
        // `var_types` by `fold_lower`, and this name folds to itself.
        const TARGET: &str = "__результатподсказки__";
        let body = hir_def::body::lower_expr_text(expr_text, TARGET)?;

        let mut ctx =
            hir_ty::InferenceContext::new(self.db, file_id, DefWithBodyId::ModuleCode, &body);
        ctx.infer_all();
        let result = ctx.finish();

        let ty = result.var_types.get(TARGET).copied()?;
        if ty == self.db.unknown() {
            return None;
        }
        Some(ty)
    }

    pub fn type_of_binding_at(&self, file_id: FileId, range: TextRange) -> Option<TypeId> {
        let module_id = ModuleId::new(file_id);
        let module_bodies = self.db.module_bodies_ref(module_id);

        if let Some(result) = module_bodies.module_code_result() {
            if let Some(binding_id) = result.source_map().binding_at_range(range) {
                let routed = infer_owner(self.db, file_id, DefWithBodyId::ModuleCode);
                return routed.type_id_of_binding(binding_id);
            }
        }

        for (local_id, _body, source_map) in module_bodies.method_bodies() {
            if let Some(binding_id) = source_map.binding_at_range(range) {
                let routed = infer_owner(self.db, file_id, DefWithBodyId::Method(local_id));
                return routed.type_id_of_binding(binding_id);
            }
        }

        None
    }

    /// Expected type(s) at a completion position, used to boost candidates whose
    /// type matches. Resolves the most specific context: a call argument, then an
    /// assignment right-hand side, then a `Возврат` value. `Unknown` types are
    /// dropped so a candidate is never boosted on a bogus expectation.
    ///
    /// When the cursor is syntactically inside a call argument list, only the
    /// call-argument expectation is used (possibly empty) — assignment/return are
    /// not consulted, so an unresolved callee never leaks the outer context into
    /// its argument slot.
    pub fn expected_types_at(&self, file_id: FileId, offset: TextSize) -> Vec<TypeId> {
        let parse = self.db.parse(file_id);
        let root = parse.syntax_node();

        // Any argument list (call OR constructor) blocks the assignment/return
        // fallthrough — an unresolved callee/constructor must not leak the outer
        // expected type into its argument slot. `expected_arg_types_at` yields the
        // real parameter types for resolved calls and empty for constructors.
        let raw = if in_arg_list(&root, offset) {
            self.expected_arg_types_at(file_id, offset)
        } else if let Some(ty) = self.expected_assignment_type_at(file_id, offset) {
            vec![ty]
        } else if let Some(ty) = self.expected_return_type_at(file_id, offset) {
            vec![ty]
        } else {
            Vec::new()
        };

        raw.into_iter()
            .filter(|ty| !matches!(self.db.lookup_type(*ty), TypeKind::Unknown))
            .collect()
    }

    /// Expected type of an assignment right-hand side = the type of the assignment
    /// target. `None` unless the cursor sits past the `=` of an `ASSIGN_STMT`.
    fn expected_assignment_type_at(&self, file_id: FileId, offset: TextSize) -> Option<TypeId> {
        let parse = self.db.parse(file_id);
        let root = parse.syntax_node();
        let token = root.token_at_offset(offset).left_biased()?;
        let assign =
            token.parent_ancestors().find(|n| n.kind() == syntax::SyntaxKind::ASSIGN_STMT)?;
        let eq = assign.children_with_tokens().find(|c| c.kind() == syntax::SyntaxKind::EQ)?;
        if offset < eq.text_range().end() {
            return None;
        }
        let target = assign.children().next()?;
        Some(self.type_of_expr(file_id, &target))
    }

    /// Expected type of a `Возврат` value = the enclosing function's inferred
    /// return type. `None` outside a `RETURN_STMT` or inside a procedure.
    fn expected_return_type_at(&self, file_id: FileId, offset: TextSize) -> Option<TypeId> {
        let parse = self.db.parse(file_id);
        let root = parse.syntax_node();
        let token = root.token_at_offset(offset).left_biased()?;
        token.parent_ancestors().find(|n| n.kind() == syntax::SyntaxKind::RETURN_STMT)?;

        let method_id = self.enclosing_method_id(file_id, offset)?;
        if !Method::new(self.db, method_id).is_function() {
            return None;
        }
        Some(method_return_type(self.db, method_id))
    }

    /// The `MethodId` of the procedure/function whose source range contains
    /// `offset` (BSL has no nested methods, so at most one matches).
    fn enclosing_method_id(&self, file_id: FileId, offset: TextSize) -> Option<MethodId> {
        let tree = self.db.item_tree_ref(file_id);
        let module_id = ModuleId::new(file_id);
        tree.methods()
            .find(|method| method.source_range().contains(offset))
            .map(|method| MethodId { module: module_id, local_id: method.key() })
    }

    /// Resolves the call whose argument list contains `offset`.
    pub fn call_resolution_at(&self, file_id: FileId, offset: TextSize) -> Option<CallResolution> {
        self.call_binding_at(file_id, offset).map(|binding| binding.resolution)
    }

    /// Returns the stored candidate binding for the call whose argument list contains `offset`.
    pub fn call_binding_at(
        &self,
        file_id: FileId,
        offset: TextSize,
    ) -> Option<CandidateCallBinding> {
        let parse = self.db.parse(file_id);
        let (callee, _) = call_arg_at_offset(&parse.syntax_node(), offset)?;
        let callee_range = callee.text_range();
        let call_range = callee
            .ancestors()
            .find(|node| {
                matches!(node.kind(), syntax::SyntaxKind::CALL_EXPR | syntax::SyntaxKind::NEW_EXPR)
            })
            .map(|call| call.text_range());

        let module_id = ModuleId::new(file_id);
        let module_bodies = self.db.module_bodies(module_id);

        if let Some(result) = module_bodies.module_code_result() {
            let routed = infer_owner(self.db, file_id, DefWithBodyId::ModuleCode);
            if let Some(binding) = routed.call_arg_bindings().iter().find(|binding| {
                result.source_map().expr_range(binding.call_expr).is_some_and(|range| {
                    [Some(callee_range), call_range]
                        .into_iter()
                        .flatten()
                        .any(|target| target == range)
                })
            }) {
                return Some(binding.candidate.clone());
            }
        }
        for (local_id, _body, source_map) in module_bodies.method_bodies() {
            let routed = infer_owner(self.db, file_id, DefWithBodyId::Method(local_id));
            if let Some(binding) = routed.call_arg_bindings().iter().find(|binding| {
                source_map.expr_range(binding.call_expr).is_some_and(|range| {
                    [Some(callee_range), call_range]
                        .into_iter()
                        .flatten()
                        .any(|target| target == range)
                })
            }) {
                return Some(binding.candidate.clone());
            }
        }
        None
    }

    /// Every recorded call-argument binding in the file, keyed by the source
    /// range its binding expression was lowered from.
    ///
    /// One pass over the module's bodies, for callers that walk a whole range:
    /// [`call_binding_at`](Self::call_binding_at) rescans every body per
    /// position, which turns such a walk quadratic. The key is the callee's
    /// range for ordinary calls and the whole call's range for the shapes
    /// lowered as a qualified path, so look up both — same as `call_binding_at`
    /// matches either.
    pub fn call_bindings(&self, file_id: FileId) -> Vec<(syntax::TextRange, CandidateCallBinding)> {
        let module_id = ModuleId::new(file_id);
        let module_bodies = self.db.module_bodies(module_id);
        let mut bindings = Vec::new();

        if let Some(result) = module_bodies.module_code_result() {
            let routed = infer_owner(self.db, file_id, DefWithBodyId::ModuleCode);
            for binding in routed.call_arg_bindings() {
                if let Some(range) = result.source_map().expr_range(binding.call_expr) {
                    bindings.push((range, binding.candidate.clone()));
                }
            }
        }
        for (local_id, _body, source_map) in module_bodies.method_bodies() {
            let routed = infer_owner(self.db, file_id, DefWithBodyId::Method(local_id));
            for binding in routed.call_arg_bindings() {
                if let Some(range) = source_map.expr_range(binding.call_expr) {
                    bindings.push((range, binding.candidate.clone()));
                }
            }
        }
        bindings
    }

    /// Expected parameter type(s) at a call-argument completion position.
    ///
    /// Locates the innermost call argument list around `offset` and the active
    /// argument index by counting commas (robust to the empty/trailing slot the
    /// cursor sits in while typing, which has no lowered expression of its own),
    /// maps the call to its recorded argument bindings, and returns the parameter
    /// type(s) at that index. Several types are returned for overloaded calls — a
    /// candidate is a match if assignable to any of them. Empty when the cursor is
    /// not inside a resolvable call argument.
    fn expected_arg_types_at(&self, file_id: FileId, offset: TextSize) -> Vec<TypeId> {
        let parse = self.db.parse(file_id);
        let Some((callee, active)) = call_arg_at_offset(&parse.syntax_node(), offset) else {
            return Vec::new();
        };
        let callee_range = callee.text_range();

        let module_id = ModuleId::new(file_id);
        let module_bodies = self.db.module_bodies_ref(module_id);

        let mut found: Option<(DefWithBodyId, ExprId)> = None;
        if let Some(result) = module_bodies.module_code_result() {
            if let Some(expr_id) = result.source_map().expr_at_range(callee_range) {
                found = Some((DefWithBodyId::ModuleCode, expr_id));
            }
        }
        if found.is_none() {
            for (local_id, _body, source_map) in module_bodies.method_bodies() {
                if let Some(expr_id) = source_map.expr_at_range(callee_range) {
                    found = Some((DefWithBodyId::Method(local_id), expr_id));
                    break;
                }
            }
        }
        let Some((owner, callee_id)) = found else {
            return Vec::new();
        };

        let routed = infer_owner(self.db, file_id, owner);
        let Some(binding) = routed.call_arg_bindings().iter().find(|b| b.call_expr == callee_id)
        else {
            return Vec::new();
        };

        binding
            .candidate
            .candidates
            .as_slice()
            .iter()
            .filter_map(|candidate| candidate.params.get(active).map(|param| param.ty))
            .collect()
    }

    pub fn resolve_method_call_to_definition(
        &self,
        file_id: FileId,
        token: &syntax::SyntaxToken,
    ) -> Option<crate::definition::Definition> {
        crate::FileSymbolCtx::new(self.db, file_id).resolve_method_call_to_definition(token)
    }

    pub fn resolve_name_to_definition(
        &self,
        file_id: FileId,
        token: &syntax::SyntaxToken,
    ) -> Option<crate::definition::Definition> {
        crate::FileSymbolCtx::new(self.db, file_id).resolve_name_to_definition(token)
    }
}

/// True if a value of type `from` may be passed where `to` is expected.
pub fn type_assignable<DB: HirDatabase>(db: &DB, from: TypeId, to: TypeId) -> bool {
    hir_ty::is_assignable(db, from, to)
}

/// The inferred return type of a method (union of its `Возврат` expression types).
pub fn method_return_type<DB: HirDatabase>(db: &DB, method_id: MethodId) -> TypeId {
    method_return_type_query(db, MethodIdInput::new(db, method_id))
}

/// Whether `offset` sits inside any argument list — a call's or a constructor's
/// (`NEW_EXPR`). Used to stop the assignment/return fallthrough so an unresolved
/// callee never inherits the outer context's expected type in its argument slot.
fn in_arg_list(root: &syntax::SyntaxNode, offset: TextSize) -> bool {
    use syntax::{SyntaxKind, TokenAtOffset};

    let token = match root.token_at_offset(offset) {
        TokenAtOffset::None => return false,
        TokenAtOffset::Single(t) => t,
        TokenAtOffset::Between(left, right) => {
            if left.parent_ancestors().any(|n| n.kind() == SyntaxKind::ARG_LIST) {
                left
            } else {
                right
            }
        }
    };
    token.parent_ancestors().any(|n| n.kind() == SyntaxKind::ARG_LIST)
}

/// Find the innermost call argument list around `offset` and return the call's
/// callee expression node plus the active (zero-based) argument index. The index
/// is derived by counting commas before the cursor, so it is correct even when
/// the cursor sits in an empty or trailing argument slot that has no expression.
/// The callee node (not the whole call) is returned because argument bindings are
/// keyed by the callee expression.
fn call_arg_at_offset(
    root: &syntax::SyntaxNode,
    offset: TextSize,
) -> Option<(syntax::SyntaxNode, usize)> {
    use syntax::{SyntaxKind, TokenAtOffset};

    let token = match root.token_at_offset(offset) {
        TokenAtOffset::None => return None,
        TokenAtOffset::Single(t) => t,
        TokenAtOffset::Between(left, right) => {
            if left.parent_ancestors().any(|n| n.kind() == SyntaxKind::ARG_LIST) {
                left
            } else {
                right
            }
        }
    };

    let arg_list = token.parent_ancestors().find(|node| node.kind() == SyntaxKind::ARG_LIST)?;
    let call_expr = arg_list
        .parent()
        .filter(|p| p.kind() == SyntaxKind::CALL_EXPR || p.kind() == SyntaxKind::NEW_EXPR)?;
    let callee = match call_expr.kind() {
        SyntaxKind::CALL_EXPR => call_expr.children().next()?,
        SyntaxKind::NEW_EXPR => call_expr.clone(),
        _ => unreachable!(),
    };

    let mut active = 0usize;
    for child in arg_list.children_with_tokens() {
        if child.text_range().start() >= offset {
            break;
        }
        if child.kind() == SyntaxKind::COMMA {
            active += 1;
        }
    }

    Some((callee, active))
}

fn field_name_receiver(token: &syntax::SyntaxToken) -> Option<syntax::SyntaxNode> {
    use syntax::SyntaxKind;

    let parent = token.parent()?;
    if parent.kind() != SyntaxKind::FIELD_EXPR {
        return None;
    }
    let receiver = parent.children().next()?;
    if receiver.text_range().contains_range(token.text_range()) {
        return None;
    }
    Some(receiver)
}

fn extract_segments_from_expr(
    expr_node: &syntax::SyntaxNode,
    segments: &mut Vec<Name>,
) -> Option<()> {
    use syntax::SyntaxKind;

    match expr_node.kind() {
        SyntaxKind::FIELD_EXPR => {
            let field_expr = syntax::ast::FieldExpr::cast(expr_node.clone())?;
            let field_token = syntax::ast_utils::field_tail_name_token(field_expr.syntax())?;
            segments.push(Name::new(field_token.text()));

            let base = field_expr.syntax().children().next()?;
            extract_segments_from_expr(&base, segments)
        }
        SyntaxKind::IDENT | SyntaxKind::EXPR => {
            let name_token = expr_node
                .children_with_tokens()
                .filter_map(|it| it.into_token())
                .find(|it| it.kind().is_name_token())?;
            segments.push(Name::new(name_token.text()));
            Some(())
        }
        _ => {
            let name_token = expr_node
                .children_with_tokens()
                .filter_map(|it| it.into_token())
                .find(|it| it.kind().is_name_token())?;
            segments.push(Name::new(name_token.text()));
            Some(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base_db::{SourceDatabase, SourceRoot, SourceRootId};
    use ide_db::RootDatabaseImpl;
    use vfs::{file_set::FileSet, FileId, VfsPath};

    fn create_db_with_file(source: &str) -> (RootDatabaseImpl, FileId) {
        let mut db = RootDatabaseImpl::default();
        let file_id = FileId(0);

        let mut file_set = FileSet::new();
        file_set.insert(file_id, VfsPath::new("/test.bsl"));
        let source_root = SourceRoot::new_local(file_set);
        db.set_source_root(SourceRootId(0), source_root);
        db.set_file_source_root(file_id, SourceRootId(0));

        db.set_file_text(file_id, source);

        (db, file_id)
    }

    #[test]
    fn conditional_range_sort_charges_the_budget_before_an_uncancelled_sort() {
        const REGIONS: usize = 4096;
        let mut source = String::from("&НаКлиенте\nПроцедура Зарегистрировать()\n");
        for _ in 0..REGIONS {
            source.push_str("#Если Сервер Тогда\n#КонецЕсли\n");
        }
        source.push_str(
            "    Описание = Новый ОписаниеОповещения(\"Обработчик\", ЭтотОбъект);\n\n\
             КонецПроцедуры\n\n&НаКлиенте\nПроцедура Обработчик(Параметр)\nКонецПроцедуры\n",
        );
        let (db, file_id) = create_db_with_file(&source);

        // The filter (one candidate) and the index entries (one per region) leave
        // sort_work(REGIONS) − 1: the log-linear charge must exhaust exactly there,
        // before the sort runs, while the uncharged linear passes would still fit.
        let sort_charge = REGIONS * 12; // ceil(log2(REGIONS)) merge levels
        let exhausted = semantic_notify_facts_with_work_limit(
            &db,
            base_db::FileIdInput::new(&db, file_id),
            REGIONS + sort_charge,
        );
        assert!(exhausted.summary.notify_projection_incomplete);

        // The same module finishes inside the default work limit.
        let complete = semantic_notify_facts_with_work_limit(
            &db,
            base_db::FileIdInput::new(&db, file_id),
            131_072,
        );
        assert!(!complete.summary.notify_projection_incomplete);
    }

    #[test]
    fn notify_projection_with_zero_budget_does_not_mark_a_module_without_candidates_incomplete() {
        let source = r#"
Процедура Первый()
    Значение = 1;
КонецПроцедуры
Процедура Второй()
    Значение = 2;
КонецПроцедуры
Процедура Третий()
    Значение = 3;
КонецПроцедуры
"#;
        let (db, file_id) = create_db_with_file(source);
        let facts =
            semantic_notify_facts_with_work_limit(&db, base_db::FileIdInput::new(&db, file_id), 0);
        assert!(!facts.summary.notify_projection_incomplete);
        assert!(facts.summary.notify_regs.is_empty());
        assert!(facts.notify_candidates.is_empty());
    }

    #[test]
    fn notify_constructor_mention_prefilter_covers_every_candidate_and_absence_rules_out_stops() {
        // The graph build's index screen skips the semantic projection for a module whose
        // text names no callback-description constructor. The skip is sound only if such
        // a module can carry neither a syntactic candidate nor a semantic stop, so both
        // directions are pinned here: a candidate module is always mentioned (the screen
        // must not skip it), and a module that is not mentioned completes under a zero
        // work budget — no source of semantic incompleteness may live outside the
        // candidate-driven pass.
        let cases = [
            ("Процедура Тест()\nКонецПроцедуры\n", false),
            (
                "// Про ОписаниеОповещения здесь только комментарий.\nПроцедура Тест()\nКонецПроцедуры\n",
                false,
            ),
            (
                "Процедура Тест()\nО = Новый ОписаниеОповещения(\"Обработчик\", ЭтотОбъект);\nКонецПроцедуры\n",
                true,
            ),
            (
                "Процедура Тест()\nО = Новый(\"CallbackDescription\", Параметры);\nКонецПроцедуры\n",
                true,
            ),
            (
                "Процедура Тест()\nО = Новый NotifyDescription(\"Обработчик\", ЭтотОбъект);\nКонецПроцедуры\n",
                true,
            ),
        ];
        for (source, has_candidate) in cases {
            let (db, file_id) = create_db_with_file(source);
            let input = base_db::FileIdInput::new(&db, file_id);
            let syntactic = module_call_summary_query(&db, input);
            assert_eq!(
                !syntactic.notify_candidates.is_empty() || syntactic.notify_projection_incomplete,
                has_candidate,
                "the fixture's syntactic summary: {source}"
            );
            let mentions = hir_def::queries::file_mentions_notify_constructor_query(&db, input);
            if has_candidate {
                assert!(
                    mentions,
                    "the prefilter must not skip a module that holds a candidate: {source}"
                );
            }
            if !mentions {
                let facts = semantic_notify_facts_with_work_limit(&db, input, 0);
                assert!(
                    !facts.summary.notify_projection_incomplete,
                    "a module the prefilter skips must not be able to stop the projection: {source}"
                );
            }
        }
    }

    #[test]
    fn candidate_free_semantic_projection_only_clears_name_literal_sites() {
        // The skip in `needs_semantic_notify_projection` is justified by the fields the
        // edge projection reads, not by whole-summary equality: a candidate-free module
        // loses its `name_literal_ref_sites` in the semantic pass while its call edges,
        // idle handlers and completeness stay the same.
        let source = r#"
Процедура Обработчик()
КонецПроцедуры

Процедура Тест()
Х = "Обработчик";
КонецПроцедуры
"#;
        let (db, file_id) = create_db_with_file(source);
        let input = base_db::FileIdInput::new(&db, file_id);
        let syntactic = module_call_summary_query(&db, input);
        assert!(syntactic.notify_candidates.is_empty());
        assert!(!syntactic.notify_projection_incomplete);
        assert!(!syntactic.needs_semantic_notify_projection());
        assert_eq!(syntactic.name_literal_ref_sites.len(), 1, "the literal names a local method");

        let semantic = semantic_module_call_summary_query(&db, input);
        assert!(!semantic.notify_projection_incomplete);
        assert!(semantic.notify_regs.is_empty());
        assert_eq!(semantic.name_literal_ref_sites.len(), 0);
        assert_eq!(semantic.call_edges, syntactic.call_edges);
        assert_eq!(semantic.idle_handler_regs, syntactic.idle_handler_regs);
    }

    #[test]
    fn screen_module_notify_projection_matches_full_semantic_summary_across_shapes() {
        let cases = [
            // Unshadowed self receiver + silent sibling methods.
            r#"
Процедура Молчаливая1()
    Х = 1 + 2;
КонецПроцедуры

&НаКлиенте
Процедура Регистрация()
    О = Новый ОписаниеОповещения("Обработчик", ЭтотОбъект, , "ОбработчикОшибки", ЭтотОбъект);
КонецПроцедуры

Процедура Обработчик(Результат, ДопПараметры)
КонецПроцедуры

Процедура ОбработчикОшибки(Инфо, ДопПараметры)
КонецПроцедуры
"#,
            // Shadowed self receiver (assignment + param).
            r#"
Процедура ЗатененПараметром(ЭтотОбъект)
    О = Новый ОписаниеОповещения("Обработчик", ЭтотОбъект);
КонецПроцедуры

Процедура ЗатененПрисваиванием()
    ЭтотОбъект = 123;
    О = Новый ОписаниеОповещения("Обработчик", ЭтотОбъект);
КонецПроцедуры
"#,
            // Unassigned parameter receiver vs assigned local vs compound receiver.
            r#"
Процедура Параметр(Приемник)
    О = Новый ОписаниеОповещения("Обработчик", Приемник);
КонецПроцедуры

Процедура Локальная()
    Приемник = Новый Структура("А", 1);
    О = Новый ОписаниеОповещения("Обработчик", Приемник);
КонецПроцедуры

Процедура СоставнойПриемник()
    О = Новый ОписаниеОповещения("Обработчик", ЭтотОбъект.Форма);
КонецПроцедуры
"#,
            // Dead preprocessor branch + module-level code constructor.
            r#"
&НаСервере
Процедура Серверная()
#Если Клиент Тогда
    О = Новый ОписаниеОповещения("НеКомпилируется", ЭтотОбъект);
#КонецЕсли
КонецПроцедуры

ОМодуля = Новый ОписаниеОповещения("ИзКодаМодуля", ЭтотОбъект);
"#,
            // Dynamic array constructor falls back cleanly to the full summary.
            r#"
Процедура Динамический()
    Параметры = Новый Массив;
    Параметры.Добавить("Обработчик");
    Параметры.Добавить(ЭтотОбъект);
    О = Новый("CallbackDescription", Параметры);
КонецПроцедуры
"#,
            // Comment-only mention produces empty projection.
            "// ОписаниеОповещения только в комментарии\nПроцедура Пустая()\nКонецПроцедуры\n",
        ];

        for source in cases {
            let (db, file_id) = create_db_with_file(source);
            let input = base_db::FileIdInput::new(&db, file_id);
            let full = semantic_module_call_summary_query(&db, input);
            let screened = screen_module_notify_projection(&db, file_id)
                .expect("every fixture mentions a callback constructor spelling");
            assert_eq!(
                screened.notify_regs, full.notify_regs,
                "screened notify_regs must match full semantic summary:\n{source}"
            );
            assert_eq!(
                screened.notify_projection_incomplete, full.notify_projection_incomplete,
                "screened completeness must match full semantic summary:\n{source}"
            );
        }
    }

    #[test]
    fn named_dynamic_array_gap_does_not_mark_budget_exhaustion() {
        let source = r#"
Процедура Зарегистрировать(Параметры, Флаг)
    Параметры.Добавить("Обработчик");
    Параметры.Добавить(ЭтотОбъект);
    Если Флаг Тогда
        Параметры = Новый Массив;
        Параметры.Добавить("Другой");
        Параметры.Добавить(ЭтотОбъект);
    КонецЕсли;
    Описание = Новый("CallbackDescription", Параметры);
КонецПроцедуры
"#;
        let (db, file_id) = create_db_with_file(source);
        let facts = semantic_notify_facts_with_work_limit(
            &db,
            base_db::FileIdInput::new(&db, file_id),
            100_000,
        );
        assert!(!facts.summary.notify_projection_incomplete);
        assert!(
            !facts.summary.notify_dynamic_signature_analysis_incomplete.is_empty(),
            "the source-level unknown array is still reported as a named gap"
        );
    }

    #[test]
    fn notify_projection_budget_exhaustion_is_distinct_from_named_array_gaps() {
        let source = r#"
Процедура Зарегистрировать()
    Описание = Новый ОписаниеОповещения("Обработчик", ЭтотОбъект);
КонецПроцедуры
"#;
        let (db, file_id) = create_db_with_file(source);
        let facts =
            semantic_notify_facts_with_work_limit(&db, base_db::FileIdInput::new(&db, file_id), 0);
        assert!(facts.summary.notify_projection_incomplete);
        assert!(facts.summary.notify_regs.is_empty());
        assert!(facts.notify_candidates.iter().any(|candidate| {
            candidate.analysis_incomplete
                && candidate.signature_protection() == NotifySignatureProtection::Indeterminate
        }));
    }

    #[test]
    fn static_notify_projection_does_not_solve_reaching_definitions() {
        // The executable solution is only needed to prove a dynamic array's handler.
        // A static registration in a body whose write index would cost more than this
        // budget must still complete: an eager solve would exhaust it before the
        // registration is normalized.
        let mut source = String::from("Процедура Зарегистрировать()\n");
        for index in 0..1_000 {
            source.push_str(&format!("    Перем A{index};\n"));
        }
        source.push_str("    Описание = Новый ОписаниеОповещения(\"Обработчик\", ЭтотОбъект);\n");
        for _ in 0..200 {
            source.push_str("    Выполнить(\"A0 = 1\");\n");
        }
        source.push_str("КонецПроцедуры\n");
        let (db, file_id) = create_db_with_file(&source);
        let facts = semantic_notify_facts_with_work_limit(
            &db,
            base_db::FileIdInput::new(&db, file_id),
            100_000,
        );
        assert!(
            !facts.summary.notify_projection_incomplete,
            "a static-only projection must not spend the budget on an unused executable solve"
        );
        assert_eq!(facts.summary.notify_regs.len(), 1);
    }

    #[test]
    fn notify_signature_protection_distinguishes_alternative_and_impossible_builds() {
        let source = r#"
&НаКлиенте
Процедура Зарегистрировать()
#Если МобильныйКлиент Тогда
    Описание = Новый ОписаниеОповещения("Возможный", ЭтотОбъект);
#КонецЕсли
#Если Сервер И Не Сервер Тогда
    Описание = Новый ОписаниеОповещения("Невозможный", ЭтотОбъект);
#КонецЕсли
КонецПроцедуры

&НаКлиенте
Процедура Возможный(Параметр)
КонецПроцедуры

&НаКлиенте
Процедура Невозможный(Параметр)
КонецПроцедуры
"#;
        let (db, file_id) = create_db_with_file(source);
        let facts = semantic_notify_facts_with_work_limit(
            &db,
            base_db::FileIdInput::new(&db, file_id),
            100_000,
        );
        let possible = facts
            .notify_candidates
            .iter()
            .find(|candidate| candidate.callback_name.as_str() == "Возможный")
            .expect("the alternate mobile build retains the callback candidate");
        assert!(possible.site_reachable, "another valid build compiles this branch: {possible:#?}");
        assert_eq!(possible.signature_protection(), NotifySignatureProtection::Protected);

        let impossible = facts
            .notify_candidates
            .iter()
            .find(|candidate| candidate.callback_name.as_str() == "Невозможный")
            .expect("the semantically contradictory branch remains visible for the verdict");
        assert!(!impossible.site_reachable, "no environment compiles this branch: {impossible:#?}");
        assert_eq!(impossible.signature_protection(), NotifySignatureProtection::NotProtected);
    }

    #[test]
    fn test_find_method_by_name() {
        let source = r#"
Процедура ПерваяПроцедура()
КонецПроцедуры

Функция ВтораяФункция() Экспорт
КонецФункции
        "#;

        let (db, file_id) = create_db_with_file(source);
        let sema = Semantics::new(&db);

        let method = sema.find_method(file_id, "ПерваяПроцедура");
        assert!(method.is_some());
        let method = method.unwrap();
        assert_eq!(method.name().as_str(), "ПерваяПроцедура");
        assert!(!method.is_function());
        assert!(!method.is_export());

        let method = sema.find_method(file_id, "ВтораяФункция");
        assert!(method.is_some());
        let method = method.unwrap();
        assert_eq!(method.name().as_str(), "ВтораяФункция");
        assert!(method.is_function());
        assert!(method.is_export());

        let method = sema.find_method(file_id, "НесуществующаяФункция");
        assert!(method.is_none());
    }

    #[test]
    fn type_of_expr_text_types_literal_and_rejects_unknown() {
        // Exercises the //: type-hint engine end to end (synthetic lower + infer +
        // binding-type extraction) without needing platform/config data.
        let (db, file_id) = create_db_with_file("Процедура П()\nКонецПроцедуры\n");
        let sema = Semantics::new(&db);

        // A literal types to a known type.
        assert!(sema.type_of_expr_text(file_id, "42").is_some(), "number literal should type");
        // An undefined bare name has no resolvable type.
        assert!(sema.type_of_expr_text(file_id, "НетТакойПеременной").is_none());
        // Garbage that does not parse as an expression must not panic.
        let _ = sema.type_of_expr_text(file_id, ")(");
    }

    #[test]
    fn test_case_insensitive_search() {
        let source = r#"
Процедура МояПроцедура()
КонецПроцедуры
        "#;

        let (db, file_id) = create_db_with_file(source);
        let sema = Semantics::new(&db);

        assert!(sema.find_method(file_id, "мояпроцедура").is_some());
        assert!(sema.find_method(file_id, "МОЯПРОЦЕДУРА").is_some());
        assert!(sema.find_method(file_id, "МоЯпРоЦеДуРа").is_some());
    }

    #[test]
    fn test_list_all_procedures() {
        let source = r#"
Процедура Первая()
КонецПроцедуры

Процедура Вторая() Экспорт
КонецПроцедуры

Функция Третья()
КонецФункции
        "#;

        let (db, file_id) = create_db_with_file(source);
        let sema = Semantics::new(&db);
        let module = sema.module_from_file(file_id);

        let procedures = module.procedures();
        assert_eq!(procedures.len(), 2);

        let functions = module.functions();
        assert_eq!(functions.len(), 1);

        assert_eq!(procedures[0].name().as_str(), "Первая");
        assert!(!procedures[0].is_export());

        assert_eq!(procedures[1].name().as_str(), "Вторая");
        assert!(procedures[1].is_export());

        assert_eq!(functions[0].name().as_str(), "Третья");
        assert!(!functions[0].is_export());
    }

    #[test]
    fn test_module_variables() {
        let source = r#"
Перем ПерваяПеременная;
Перем ВтораяПеременная Экспорт;

Процедура Тест()
КонецПроцедуры
        "#;

        let (db, file_id) = create_db_with_file(source);
        let sema = Semantics::new(&db);
        let module = sema.module_from_file(file_id);

        let variables = module.variables();
        assert_eq!(variables.len(), 2);

        assert_eq!(variables[0].name().as_str(), "ПерваяПеременная");
        assert!(!variables[0].is_export());

        assert_eq!(variables[1].name().as_str(), "ВтораяПеременная");
        assert!(variables[1].is_export());
    }

    #[test]
    fn test_empty_module() {
        let source = "// Пустой модуль\n";

        let (db, file_id) = create_db_with_file(source);
        let sema = Semantics::new(&db);
        let module = sema.module_from_file(file_id);

        assert_eq!(module.procedures().len(), 0);
        assert_eq!(module.functions().len(), 0);
        assert_eq!(module.variables().len(), 0);
    }

    #[test]
    fn reference_scope_distinguishes_export_methods() {
        let source = r#"
Процедура НеЭкспорт()
КонецПроцедуры

Процедура Экспортная() Экспорт
КонецПроцедуры
        "#;

        let (db, file_id) = create_db_with_file(source);
        let sema = Semantics::new(&db);

        let private = sema.find_method(file_id, "НеЭкспорт").unwrap();
        let exported = sema.find_method(file_id, "Экспортная").unwrap();

        assert_eq!(
            Definition::Method(private.id()).reference_scope(&db),
            ReferenceScope::FileLocal,
            "non-export procedure must stay file-local"
        );
        assert_eq!(
            Definition::Method(exported.id()).reference_scope(&db),
            ReferenceScope::ModuleSymbolWorkspace,
            "Экспорт procedure must reach the whole source root"
        );
    }

    #[test]
    fn reference_scope_distinguishes_export_variables() {
        let source = r#"
Перем НеЭкспорт;
Перем Экспортная Экспорт;
        "#;

        let (db, file_id) = create_db_with_file(source);
        let sema = Semantics::new(&db);
        let module = sema.module_from_file(file_id);
        let variables = module.variables();

        let private = variables.iter().find(|v| v.name().as_str() == "НеЭкспорт").unwrap();
        let exported = variables.iter().find(|v| v.name().as_str() == "Экспортная").unwrap();

        assert_eq!(
            Definition::Variable(private.id()).reference_scope(&db),
            ReferenceScope::FileLocal,
        );
        assert_eq!(
            Definition::Variable(exported.id()).reference_scope(&db),
            ReferenceScope::ModuleSymbolWorkspace,
        );
    }

    #[test]
    fn reference_scope_keeps_parameters_and_locals_file_local() {
        let source = r#"
Процедура Контейнер()
КонецПроцедуры
        "#;
        let (db, file_id) = create_db_with_file(source);
        let sema = Semantics::new(&db);
        let method = sema.find_method(file_id, "Контейнер").unwrap();

        let parameter = Definition::Parameter {
            method_id: method.id(),
            param_name: Name::new("Параметр"),
            param_index: 0,
        };
        let local =
            Definition::Local { method_id: method.id(), var_name: Name::new("Локальная") };

        assert_eq!(parameter.reference_scope(&db), ReferenceScope::FileLocal);
        assert_eq!(local.reference_scope(&db), ReferenceScope::FileLocal);
    }

    #[test]
    fn reference_scope_distinguishes_metadata_from_platform_collections() {
        let (db, _file_id) = create_db_with_file("");

        let builtin = Definition::BuiltinFunction(Name::new("Сообщить"));
        let mdo = Definition::MdoCollectionType(bsl_metadata::MdoType::Catalog);
        let object = Definition::MdoObject {
            mdo_type: bsl_metadata::MdoType::Catalog,
            object_name: Name::new("Товары"),
        };
        let virt = Definition::VirtualTableField {
            table_name: Name::new("Документ"),
            field_name: Name::new("Поле"),
        };

        assert_eq!(builtin.reference_scope(&db), ReferenceScope::Unknown);
        assert_eq!(mdo.reference_scope(&db), ReferenceScope::Unknown);
        assert_eq!(object.reference_scope(&db), ReferenceScope::Metadata);
        assert_eq!(virt.reference_scope(&db), ReferenceScope::Metadata);
        assert_eq!(Definition::Unresolved.reference_scope(&db), ReferenceScope::Unknown);
    }

    #[test]
    fn name_usage_index_aggregates_files_and_normalizes_case() {
        use crate::DefDatabase;
        use base_db::SourceRootId;

        let mut db = RootDatabaseImpl::default();
        let file_a = FileId(0);
        let file_b = FileId(1);
        let file_c = FileId(2);

        let mut file_set = vfs::file_set::FileSet::new();
        file_set.insert(file_a, vfs::VfsPath::new("/a.bsl"));
        file_set.insert(file_b, vfs::VfsPath::new("/b.bsl"));
        file_set.insert(file_c, vfs::VfsPath::new("/c.bsl"));
        let source_root = base_db::SourceRoot::new_local(file_set);
        db.set_source_root(SourceRootId(0), source_root);
        db.set_file_source_root(file_a, SourceRootId(0));
        db.set_file_source_root(file_b, SourceRootId(0));
        db.set_file_source_root(file_c, SourceRootId(0));
        db.set_file_text(
            file_a,
            "Процедура ОбщийМетод() Экспорт\n    ОбщийМетод();\nКонецПроцедуры\n",
        );
        db.set_file_text(file_b, "Процедура B_метод()\n    общийметод();\nКонецПроцедуры\n");
        db.set_file_text(file_c, "Процедура C_метод()\nКонецПроцедуры\n");

        let aggregator = db.name_usage_index(SourceRootId(0));
        let lookup = normalize_usage_name(&Name::new("ОбщийМетод"));

        let mut files = aggregator.files_with(&lookup).to_vec();
        files.sort_unstable();
        assert_eq!(files, vec![file_a, file_b], "file C must be excluded from the bucket");

        assert!(aggregator
            .files_with(&normalize_usage_name(&Name::new("НеУпоминается")))
            .is_empty());
    }
}
