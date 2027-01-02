use std::path::PathBuf;
use std::sync::Arc;
use stdx::case::CaseExt;

use base_db::SourceRootId;
use bsl_metadata::Configuration;
use hir::{
    call_graph::NotifyReg, dataflow::effect_summary::EffectSummary, AssignmentResolution, Body,
    DefWithBodyId, InferenceDiagnostic, InferenceResult, ItemTree, MethodDocs, MethodId,
    ModuleBodies, ModuleId, ModuleIndex, ModuleMetadata, SymbolTree, VariableDocs, VariableId,
};
use syntax::{Parse, SyntaxNode};
use vfs::{FileId, VfsPath};

use crate::{
    queries::{ModuleCyclomatic, ModuleHirMetrics},
    SdblHirEntries,
};

#[derive(Clone)]
pub struct VisibleConfigWithRoot {
    pub config: bsl_config::VisibleConfig,
    pub root: PathBuf,
}

pub(crate) use crate::body_shared_sets::{metadata_object_roots, privileged_common_module_names};

pub trait AnalysisProvider {
    fn configuration(&self) -> Option<Arc<Configuration>>;

    /// Raw privileged-module flags across visible roots, without requiring the
    /// unrelated metadata families in a complete configuration.
    fn privileged_common_module_names(&self, file_id: FileId) -> Vec<String> {
        privileged_common_module_names(&self.visible_configurations(file_id))
    }

    fn privileged_common_module_names_set(
        &self,
        file_id: FileId,
    ) -> Arc<rustc_hash::FxHashSet<String>> {
        use stdx::case::CaseExt;
        Arc::new(
            self.privileged_common_module_names(file_id)
                .into_iter()
                .map(|n| n.fold_lower())
                .collect(),
        )
    }

    fn unused_local_skip_names(&self, file_id: FileId) -> Arc<rustc_hash::FxHashSet<String>> {
        let metadata = self.module_metadata(ModuleId::new(file_id));
        let mut names = crate::body_shared_sets::module_attribute_skip_names(&metadata, || {
            bsl_platform::PlatformDataInner::instance()
        });
        names.extend(self.module_implicit_field_names(file_id));
        Arc::new(names)
    }

    fn resolve_qualified_exported_method(
        &self,
        file_id: FileId,
        module_name: &hir::Name,
        method_name: &hir::Name,
    ) -> bool {
        crate::body_shared_sets::resolve_qualified_exported_via_provider(
            self,
            file_id,
            module_name,
            method_name,
        )
    }

    /// Visible defining roots of a particular object, in source priority order.
    fn metadata_object_roots(
        &self,
        file_id: FileId,
        kind: bsl_metadata::MdoType,
        name: &str,
    ) -> Vec<PathBuf> {
        metadata_object_roots(self.visible_configurations(file_id), kind, name)
    }

    /// Borrowed objects of the extension that owns the file, compared with its base.
    fn borrowed_objects(&self, _file_id: FileId) -> Option<Arc<crate::BorrowedObjects>> {
        None
    }

    /// Propagate cancellation while a consumer is traversing already-computed facts.
    fn check_cancellation(&self) {}

    /// Whether the HIR semantic facade serves a platform-help snapshot.
    fn platform_help_available(&self) -> bool {
        hir::platform_help_available(bsl_platform::PlatformDataInner::instance())
    }

    fn platform_type_english_name(&self, type_name: &str) -> Option<&'static str> {
        hir::platform_facts::platform_type_english_name(
            bsl_platform::PlatformDataInner::instance(),
            type_name,
        )
    }

    fn global_function_is_thick_client_only(&self, name: &str) -> Option<bool> {
        hir::platform_facts::global_function_is_thick_client_only(
            bsl_platform::PlatformDataInner::instance(),
            name,
        )
    }

    fn form_body_shared_sets(&self, file_id: FileId) -> Arc<crate::FormBodySharedSets> {
        let metadata = self.module_metadata(ModuleId::new(file_id));
        Arc::new(crate::body_shared_sets::compute_form_body_shared_sets(&metadata, || {
            bsl_platform::PlatformDataInner::instance()
        }))
    }

    fn form_command_main_attr_writes(
        &self,
        _file_id: FileId,
    ) -> Vec<hir::FormCommandMainAttrWrite> {
        Vec::new()
    }

    fn visible_configurations(&self, _file_id: FileId) -> Vec<VisibleConfigWithRoot> {
        self.configuration()
            .map(|cfg| {
                vec![VisibleConfigWithRoot {
                    config: bsl_config::VisibleConfig { name: None, configuration: cfg },
                    root: PathBuf::new(),
                }]
            })
            .unwrap_or_default()
    }

    /// The common module whose `Ext/Module.bsl` is `file_id` (i.e. the file is the
    /// module's own body), if any — answering "is this file a common module, and
    /// which?". The default scans the file's visible configs by root-relative URI;
    /// the salsa-backed provider overrides it with a per-common-module reverse index.
    fn common_module_for_file(&self, file_id: FileId) -> Option<Arc<bsl_metadata::CommonModule>> {
        use bsl_metadata::traits::Module;

        let file_path = self.file_path(file_id)?;
        let file_path_lower = file_path.fold_lower();
        for visible in self.visible_configurations(file_id) {
            let found = visible.config.configuration.common_modules().iter().find(|m| {
                m.uri().is_some_and(|uri| {
                    if visible.root.as_os_str().is_empty() {
                        uri.fold_lower() == file_path_lower
                    } else {
                        visible.root.join(uri).to_string_lossy().fold_lower() == file_path_lower
                    }
                })
            });
            if let Some(m) = found {
                return Some(Arc::new(m.clone()));
            }
        }
        None
    }

    /// The metadata object `(mdo_type, name)` visible to `file_id`, merged across
    /// the file's visible configs (base + applicable extension) via
    /// `apply_extension_overlay`. The default folds whatever `visible_configurations`
    /// returns; the salsa-backed provider overrides it with the per-MDO accessor so
    /// it depends on just that object instead of the whole configuration.
    fn resolve_metadata_object(
        &self,
        file_id: FileId,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<Arc<bsl_metadata::MetadataObject>> {
        let mut merged: Option<bsl_metadata::MetadataObject> = None;
        for visible in self.visible_configurations(file_id) {
            if let Some(found) = visible.config.configuration.find_metadata_object(mdo_type, name) {
                match &mut merged {
                    Some(base) if found.adopts(base) => base.apply_extension_overlay(found),
                    Some(base) => *base = found.clone(),
                    None => merged = Some(found.clone()),
                }
            }
        }
        merged.map(Arc::new)
    }

    /// Repeated full writes of calculation register record sets with an action period in a
    /// document's object module.
    fn calculation_register_repeated_full_writes(
        &self,
        _file_id: FileId,
    ) -> Vec<hir::RepeatedCalculationRegisterWrite> {
        Vec::new()
    }

    /// The declared metadata object/register name for `(mdo_type, name)` (matched
    /// case-insensitively in BSL, preserving the declaration's exact casing for path lookups).
    fn resolve_metadata_object_declared_name(
        &self,
        file_id: FileId,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<String> {
        if mdo_type.is_register() {
            self.visible_configurations(file_id).into_iter().rev().find_map(|visible| {
                visible
                    .config
                    .configuration
                    .registers()
                    .iter()
                    .find(|r| {
                        r.mdo_type() == mdo_type && stdx::case::eq_ignore_case(r.name(), name)
                    })
                    .map(|r| r.name().to_owned())
            })
        } else {
            self.resolve_metadata_object(file_id, mdo_type, name).map(|o| o.name.clone())
        }
    }

    /// The common module `name` visible to `file_id` — base config plus the file's
    /// own extension (an extension's common module is visible only within that
    /// extension). The default scans the file's visible configs; the salsa-backed
    /// provider overrides it with the per-common-module accessor.
    fn resolve_common_module(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::CommonModule>> {
        let mut merged: Option<bsl_metadata::CommonModule> = None;
        for visible in self.visible_configurations(file_id) {
            if let Some(found) = visible.config.configuration.find_common_module(name) {
                match &mut merged {
                    Some(base) if found.adopts(base) => base.apply_extension_overlay(found),
                    Some(base) => *base = found.clone(),
                    None => merged = Some(found.clone()),
                }
            }
        }
        merged.map(Arc::new)
    }

    /// Whether a declaration participates in a fully exported local callback surface.
    fn notify_method_is_exported_in_registration(
        &self,
        _file_id: FileId,
        _registration: &NotifyReg,
        _method: MethodId,
        _methods: &[MethodId],
    ) -> bool {
        false
    }

    /// Command-module export protection, or `None` when semantic facts cannot
    /// safely classify the module's exports.
    fn command_module_export_protection(
        &self,
        _file_id: FileId,
    ) -> Option<hir::CommandModuleExportProtection> {
        None
    }

    /// Callback verdicts on the active module surface, if supported by this provider.
    fn notify_handler_verdicts(&self, _file_id: FileId) -> Vec<hir::NotifyHandlerVerdict> {
        Vec::new()
    }

    /// The event subscription `name` visible to `file_id`. The default scans the
    /// provider's visible configurations; the salsa-backed provider overrides it
    /// with the per-event-subscription accessor.
    fn resolve_event_subscription(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::EventSubscription>> {
        self.visible_configurations(file_id)
            .into_iter()
            .find_map(|visible| visible.config.configuration.find_event_subscription(name).cloned())
            .map(Arc::new)
    }

    /// The role `name` visible to `file_id`. The default scans the provider's
    /// visible configurations; the salsa-backed provider overrides it with the
    /// typed substrate.
    fn resolve_role(&self, file_id: FileId, name: &str) -> Option<Arc<bsl_metadata::Role>> {
        self.visible_configurations(file_id)
            .into_iter()
            .find_map(|visible| visible.config.configuration.find_role(name).cloned())
            .map(Arc::new)
    }

    /// Main-configuration EventSubscription enumeration for diagnostics that scan
    /// declared subscriptions while preserving the existing main-only behavior.
    /// The Salsa override falls back to the file's visibility chain when the
    /// project has no main root at all — an extension-only project (github#172).
    fn main_event_subscriptions(
        &self,
        file_id: FileId,
    ) -> Vec<Arc<bsl_metadata::EventSubscription>> {
        self.visible_configurations(file_id)
            .into_iter()
            .find(|visible| visible.config.name.is_none())
            .map(|visible| {
                visible
                    .config
                    .configuration
                    .event_subscriptions()
                    .iter()
                    .cloned()
                    .map(Arc::new)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Every EventSubscription visible through the file's configuration chain.
    /// Unlike `main_event_subscriptions`, this includes declarations owned by the
    /// current extension and its dependencies.
    fn visible_event_subscriptions(
        &self,
        file_id: FileId,
    ) -> Vec<Arc<bsl_metadata::EventSubscription>> {
        self.visible_configurations(file_id)
            .into_iter()
            .flat_map(|visible| {
                visible
                    .config
                    .configuration
                    .event_subscriptions()
                    .iter()
                    .cloned()
                    .map(Arc::new)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Main-configuration Role enumeration for diagnostics that scan declared
    /// roles while preserving the existing main-only behavior. The method name
    /// signals main-only semantics: extensions do not merge roles today, so this
    /// is intentionally restricted to the main configuration rather than the
    /// file's full visible set.
    fn main_roles(&self, file_id: FileId) -> Vec<Arc<bsl_metadata::Role>> {
        self.visible_configurations(file_id)
            .into_iter()
            .find(|visible| visible.config.name.is_none())
            .map(|visible| {
                visible.config.configuration.roles().iter().cloned().map(Arc::new).collect()
            })
            .unwrap_or_default()
    }

    /// The scheduled job `name` visible to `file_id`. The default scans the
    /// provider's visible configurations; the salsa-backed provider overrides it
    /// with the per-scheduled-job accessor.
    fn resolve_scheduled_job(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::ScheduledJob>> {
        self.visible_configurations(file_id)
            .into_iter()
            .find_map(|visible| visible.config.configuration.find_scheduled_job(name).cloned())
            .map(Arc::new)
    }

    /// Main-configuration ScheduledJob enumeration for diagnostics that scan
    /// declared jobs while preserving the existing main-only behavior. The
    /// method name signals main-only semantics: extensions do not merge
    /// scheduled jobs today, so this is intentionally restricted to the main
    /// configuration rather than the file's full visible set.
    fn main_scheduled_jobs(&self, file_id: FileId) -> Vec<Arc<bsl_metadata::ScheduledJob>> {
        self.visible_configurations(file_id)
            .into_iter()
            .find(|visible| visible.config.name.is_none())
            .map(|visible| {
                visible
                    .config
                    .configuration
                    .scheduled_jobs()
                    .iter()
                    .cloned()
                    .map(Arc::new)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The `Ext/Module.bsl` bodies of the common module `name` visible to `file_id`,
    /// for diagnostics that validate the module body (handler method existence/export,
    /// required parameters). The default resolves bodies by root-relative URI across
    /// the file's visible configs and reports them all readable — it has no reader that
    /// could have failed; the salsa-backed provider overrides it with the substrate,
    /// scoped base + the file's own extension, where readability is known.
    ///
    /// Both produce the same MERGED, extension-first order the trait method promises:
    /// `visible_configurations` runs base-first, so the default reverses it at the end.
    /// Without that a provider written to this contract would measure a different
    /// body's signature than the production one.
    fn resolve_common_module_files(&self, file_id: FileId, name: &str) -> hir::CommonModuleBodies {
        use bsl_metadata::traits::Module;

        let mut out = hir::CommonModuleBodies::default();
        for visible in self.visible_configurations(file_id) {
            let Some(uri) =
                visible.config.configuration.find_common_module(name).and_then(|m| m.uri())
            else {
                continue;
            };
            let resolved = if visible.root.as_os_str().is_empty() {
                self.resolve_module_file(uri)
            } else {
                let vfs_path = VfsPath::new(visible.root.join(uri).to_string_lossy().into_owned());
                self.resolve_vfs_path(SourceRootId(0), &vfs_path)
            };
            if let Some(fid) = resolved {
                out.push(fid, false);
            }
        }
        out.reverse_priority();
        out
    }

    fn module_members(&self, source_root_id: SourceRootId) -> Arc<hir::WorkspaceMembers>;

    /// Handler names bound by string into another module anywhere in the source root;
    /// empty for providers without a workspace (metadata-only test providers).
    fn workspace_foreign_handler_bindings(
        &self,
        _source_root_id: SourceRootId,
    ) -> Arc<hir::ForeignHandlerBindings> {
        Arc::new(hir::ForeignHandlerBindings::default())
    }

    /// Common-module methods whose signatures a proven foreign-module notification
    /// registration fixes; empty for providers without a workspace.
    fn notify_foreign_protected_methods(
        &self,
        _file_id: FileId,
    ) -> Arc<crate::NotifyForeignProtectedMethods> {
        Arc::new(crate::NotifyForeignProtectedMethods::default())
    }

    fn module_index(&self, source_root_id: SourceRootId) -> Arc<ModuleIndex>;

    fn assignment_target_kind(&self, _file_id: FileId, _name: &str) -> AssignmentResolution {
        AssignmentResolution::Unknown
    }

    /// Lowercased ru/en names of the module's implicit context fields (object
    /// attributes, register dimensions/resources/attributes, form attributes,
    /// platform record-set properties such as БлокироватьДляИзменения). Empty
    /// for providers without type information.
    fn module_implicit_field_names(&self, _file_id: FileId) -> Vec<String> {
        Vec::new()
    }

    fn kernel_type_display(&self, id: bsl_types::kind::TypeId, locale: base_db::Locale) -> String;

    /// Whether the value sets of two types share a member; see `hir::type_sets_overlap`.
    fn kernel_types_overlap(
        &self,
        left: bsl_types::kind::TypeId,
        right: bsl_types::kind::TypeId,
    ) -> bool;

    /// Labels of a union's own members, each rendered whole. `None` when `id` is not a
    /// union. The whole-type label cannot be split on ` | `: a member can print that
    /// separator itself.
    fn kernel_union_member_labels(
        &self,
        id: bsl_types::kind::TypeId,
        locale: base_db::Locale,
    ) -> Option<Vec<String>>;

    /// Whether the type is `Undefined` or a union containing it.
    fn kernel_type_includes_undefined(&self, id: bsl_types::kind::TypeId) -> bool;

    /// Whether the type is a plain structure; a union is not.
    fn kernel_type_is_structure(&self, id: bsl_types::kind::TypeId) -> bool;

    /// Whether the type is a `ФиксированнаяСтруктура`; a union is not.
    fn kernel_type_is_fixed_structure(&self, id: bsl_types::kind::TypeId) -> bool;

    /// Whether the type is exactly `Boolean`; a union is not.
    fn kernel_type_is_boolean(&self, id: bsl_types::kind::TypeId) -> bool;

    /// Whether the type is a reference to a metadata object; a union is not.
    fn kernel_type_is_metadata_reference(&self, id: bsl_types::kind::TypeId) -> bool;

    /// The project's `min_platform_version`; `None` (the default for providers
    /// without project settings) keeps the min-platform check silent.
    fn min_platform_version(&self) -> Option<Arc<str>> {
        None
    }

    /// The project's `target_platform_version`; `None` means the bundled catalog version.
    fn target_platform_version(&self) -> Option<Arc<str>> {
        None
    }

    /// The configuration's compatibility mode as written; `None` (the default for
    /// providers without project settings) when unknown.
    fn compatibility_mode(&self) -> Option<Arc<str>> {
        None
    }

    /// Selected per-file context. `Some(Unknown)` must not fall back to project facts.
    fn file_compilation_context(
        &self,
        _file_id: FileId,
    ) -> Option<Arc<hir::FileCompilationContext>> {
        None
    }

    /// The vendor support map when `file_id` belongs to the main configuration;
    /// `None` (the default for providers without project settings) when it does
    /// not, or no map is loaded.
    fn vendor_support_for_file(
        &self,
        _file_id: FileId,
    ) -> Option<Arc<bsl_metadata::VendorSupport>> {
        None
    }

    /// Which execution environments the project compiles client and server code
    /// for. The default matches an unconfigured database, so a provider without
    /// project settings does not invent a stricter availability gate.
    fn env_options(&self) -> hir::execution_env::EnvOptions {
        hir::execution_env::EnvOptions::default()
    }

    /// Conflicts in one physical source file, without effective-module routing.
    fn method_declaration_conflicts(
        &self,
        _file_id: FileId,
    ) -> Arc<hir::MethodDeclarationConflicts> {
        Arc::new(hir::MethodDeclarationConflicts::default())
    }

    fn module_doc_structures(&self, file_id: FileId) -> Arc<hir::ModuleDocStructures> {
        let parse = self.parse(file_id);
        let tree = self.item_tree(file_id);
        let module_data = self.module_data(ModuleId::new(file_id));
        let file_text = self.file_text(file_id);
        hir::docs::collect_module_doc_structures(&parse, &tree, &module_data, &file_text)
    }

    fn parse(&self, file_id: FileId) -> Parse<SyntaxNode>;

    fn file_text(&self, file_id: FileId) -> String;

    fn item_tree(&self, file_id: FileId) -> Arc<ItemTree>;

    fn symbol_tree(&self, module_id: ModuleId) -> Arc<SymbolTree>;

    fn module_bodies(&self, module_id: ModuleId) -> Arc<ModuleBodies>;

    /// The module's declarations without their positions: what a body check
    /// may read about the file it lives in.
    fn module_interface(&self, module_id: ModuleId) -> Arc<hir::ModuleInterface>;

    /// One declaration of the module, by key. A per-method check reads its
    /// own declaration and its callees' through these three, not the whole
    /// interface, so an edit of another declaration leaves its memo valid.
    fn interface_method(&self, method_id: MethodId) -> Option<Arc<hir::MethodDecl>> {
        self.module_interface(method_id.module).find_method_by_id_shared(method_id).cloned()
    }

    /// Whether this body can access its form's implicit context. A missing method
    /// declaration stays conservative, matching the previous per-method lookup.
    fn owner_has_form_context(&self, file_id: FileId, owner: DefWithBodyId) -> bool {
        match owner {
            DefWithBodyId::Method(local_id) => hir::method_has_form_context(
                self.interface_method(MethodId { module: ModuleId::new(file_id), local_id })
                    .as_deref(),
            ),
            DefWithBodyId::ModuleCode => true,
        }
    }

    /// The first declaration of `name` in the module — what a bare call
    /// resolves to.
    fn interface_method_named(
        &self,
        module_id: ModuleId,
        name: &hir::Name,
    ) -> Option<Arc<hir::MethodDecl>> {
        self.module_interface(module_id)
            .find_method_shared(intern::NormName::intern(name.as_str()))
            .cloned()
    }

    /// Resolves a `см.`/`See` documentation reference standing in `file_id` according to `kind`.
    /// Providers without workspace context delegate to the domain local resolver.
    fn resolve_doc_see_reference(
        &self,
        file_id: FileId,
        target: &hir::QualifiedName,
        kind: hir::DocSeeTargetKind,
    ) -> hir::DocSeeTargetResolution {
        hir::resolve_reference_local(&self.module_interface(ModuleId::new(file_id)), target, kind)
    }

    fn resolve_doc_see_target(
        &self,
        file_id: FileId,
        target: &hir::QualifiedName,
    ) -> hir::DocSeeTargetResolution {
        self.resolve_doc_see_reference(file_id, target, hir::DocSeeTargetKind::Value)
    }

    fn reference_names_a_value(&self, file_id: FileId, target: &hir::QualifiedName) -> bool {
        !matches!(
            self.resolve_doc_see_target(file_id, target),
            hir::DocSeeTargetResolution::Unresolved
        )
    }

    /// Follows a method's `// См. ...` doc-comment inheritance chain up to 10 hops.
    fn resolve_inherited_method_docs(
        &self,
        file_id: FileId,
        method_id: MethodId,
        initial_link: &str,
    ) -> hir::InheritedMethodDocs {
        hir::resolve_inherited_method_docs_local(
            &self.module_interface(ModuleId::new(file_id)),
            method_id,
            initial_link,
        )
    }

    /// Validates a BSLDoc type name against built-in, platform, and configuration metadata.
    fn resolve_doc_type_name(
        &self,
        _file_id: FileId,
        raw_name: &str,
    ) -> hir::DocTypeNameResolution {
        hir::resolve_doc_type_name_without_config(raw_name)
    }

    /// Pre-merged `#Если` scopes for module `Перем`s and implicit metadata members.
    fn module_member_shadow_scopes(
        &self,
        module_id: ModuleId,
    ) -> Arc<hir::call_graph::ModuleMemberShadowScopes> {
        let var_scopes = self.module_interface(module_id).variable_env_scopes();
        let metadata = self.module_metadata(module_id);
        Arc::new(hir::call_graph::ModuleMemberShadowScopes::build(&var_scopes, Some(&metadata)))
    }

    /// The first module variable named `name`.
    fn interface_variable_named(
        &self,
        module_id: ModuleId,
        name: &hir::Name,
    ) -> Option<Arc<hir::VariableDecl>> {
        self.module_interface(module_id)
            .find_variable_shared(intern::NormName::intern(name.as_str()))
            .cloned()
    }

    /// The method's syntax detached from the file (offsets start at zero).
    fn method_syntax(&self, _method_id: MethodId) -> Option<SyntaxNode> {
        None
    }

    /// Bare call callee IDs whose platform ownership is proved in the active body.
    fn unshadowed_platform_global_calls(
        &self,
        _file_id: FileId,
        _owner: DefWithBodyId,
    ) -> rustc_hash::FxHashSet<hir::ExprId> {
        Default::default()
    }

    /// Bare call callee IDs owned by the platform global surface for policy checks.
    fn policy_platform_global_calls(
        &self,
        _f: FileId,
        _o: DefWithBodyId,
    ) -> rustc_hash::FxHashSet<hir::ExprId> {
        Default::default()
    }

    /// Member accesses on union receivers present in some closed variants and absent in others.
    fn union_member_issues(&self, _f: FileId, _o: DefWithBodyId) -> Vec<hir::UnionMemberIssue> {
        Vec::new()
    }

    /// Index accesses `base[index]` on receivers whose type is proven not to support indexing.
    fn non_indexable_accesses(
        &self,
        _f: FileId,
        _o: DefWithBodyId,
    ) -> Vec<hir::NonIndexableAccess> {
        Vec::new()
    }

    /// Possible desktop and mobile compilation modes for `owner`.
    fn owner_compilation_modes(
        &self,
        _file_id: FileId,
        _owner: DefWithBodyId,
    ) -> hir::execution_env::CompilationModes {
        hir::execution_env::ModeEnvs::ALL.possible_modes()
    }
    /// Call effects proved for expression IDs in the active body.
    fn platform_call_effects(
        &self,
        _file_id: FileId,
        _owner: DefWithBodyId,
    ) -> rustc_hash::FxHashMap<hir::ExprId, hir::dataflow::catch_outcome::CallEffect> {
        Default::default()
    }

    /// Availability of an intended replacement in the active body.
    fn replacement_applicability(
        &self,
        _file_id: FileId,
        _owner: DefWithBodyId,
        _target: &str,
    ) -> hir::ReplacementApplicability {
        hir::ReplacementApplicability::Unknown
    }

    fn infer_owner(&self, _file_id: FileId, owner: DefWithBodyId) -> hir::InferOwnerResult {
        match owner {
            DefWithBodyId::Method(_) => {
                hir::InferOwnerResult::Method(Arc::new(hir::BodyInferenceResult::empty_for(owner)))
            }
            DefWithBodyId::ModuleCode => hir::InferOwnerResult::ModuleCode(Arc::new(
                hir::ModuleCodeInferenceResult::default(),
            )),
        }
    }

    /// Where the value of `expr` came from, proven on every path reaching it. A provider that
    /// knows nothing proves nothing.
    fn value_origin(
        &self,
        _file_id: FileId,
        _owner: DefWithBodyId,
        _expr: hir::ExprId,
    ) -> hir::ValueOrigin {
        hir::ValueOrigin::Unproven(hir::Unproven::OpaqueDefinition)
    }

    /// Subset of `exprs` holding an object of the platform type with these Russian and English
    /// names, by inference or by the documentation of the parameter they read.
    fn platform_object_exprs(
        &self,
        _file_id: FileId,
        _owner: DefWithBodyId,
        _exprs: &[hir::ExprId],
        _names: [&str; 2],
    ) -> rustc_hash::FxHashSet<hir::ExprId> {
        rustc_hash::FxHashSet::default()
    }

    /// Text facts of the requested comparison operands, proven in the given body. A provider
    /// that knows nothing proves nothing.
    fn text_comparison_facts(
        &self,
        _file_id: FileId,
        _owner: DefWithBodyId,
        _body: &Arc<Body>,
        _globals: &rustc_hash::FxHashSet<hir::ExprId>,
        _operands: &[hir::ExprId],
    ) -> rustc_hash::FxHashMap<hir::ExprId, hir::TextFact> {
        Default::default()
    }

    /// Statically proven string and `НСтр`/`NStr` values of the requested expressions.
    fn static_string_values(
        &self,
        _file_id: FileId,
        _owner: DefWithBodyId,
        _body: &Arc<Body>,
        _exprs: &[hir::ExprId],
    ) -> rustc_hash::FxHashMap<hir::ExprId, hir::StaticStringValue> {
        Default::default()
    }

    /// Variables of `known_vars` handed to a project procedure proven to delete the temporary file
    /// named by that argument, keyed by call expression.
    fn temp_file_wrapper_deletions(
        &self,
        _file_id: FileId,
        _owner: DefWithBodyId,
        _body: &Body,
        _known_vars: &rustc_hash::FxHashSet<String>,
        _is_deletion_call: &dyn Fn(&str) -> bool,
    ) -> rustc_hash::FxHashMap<hir::ExprIdx, rustc_hash::FxHashSet<String>> {
        Default::default()
    }

    /// Whether each `Исключение` handler in `try_stmts` writes to the event log through a called
    /// project procedure (directly or transitively) or calls an unresolved procedure.
    fn catch_handlers_project_log(
        &self,
        _file_id: FileId,
        _owner: DefWithBodyId,
        _body: &Body,
        _cfg: &hir::cfg::ControlFlowGraph,
        _try_stmts: &[hir::StmtId],
    ) -> rustc_hash::FxHashMap<hir::StmtId, hir::ProjectCatchLog> {
        Default::default()
    }

    /// The query literals executed as a whole `Запрос` text in the method.
    fn executed_query_texts(&self, _method_id: MethodId) -> Arc<[hir::ExecutedQueryText]> {
        Arc::from(Vec::new())
    }

    /// Covered parameter facts for query literals executed on local unshared `Запрос` objects in
    /// `owner`, solved over the body's CFG.
    fn executed_query_parameter_facts(
        &self,
        _file_id: FileId,
        _owner: DefWithBodyId,
        _body: &Arc<Body>,
    ) -> rustc_hash::FxHashMap<hir::ExprId, hir::ExecutedQueryParameterFacts> {
        Default::default()
    }

    /// Flow-sensitive query literal facts (query-object attestation and template rewrite status)
    /// computed over the body's CFG and inferred receiver types. Returns `None` if the CFG solver
    /// exhausted its budget or failed to converge.
    fn query_literal_flow_facts(
        &self,
        _file_id: FileId,
        _owner: DefWithBodyId,
    ) -> Option<Arc<rustc_hash::FxHashMap<hir::ExprId, hir::QueryLiteralFlowFacts>>> {
        Some(Arc::default())
    }

    fn arg_diagnostics_of(
        &self,
        _file_id: FileId,
        _owner: DefWithBodyId,
    ) -> Arc<Vec<InferenceDiagnostic>> {
        Arc::new(Vec::new())
    }

    /// Local ids of the module's recursive methods; position-free.
    fn module_recursive_methods(
        &self,
        _file_id: FileId,
    ) -> Arc<rustc_hash::FxHashSet<hir::MethodKey>> {
        Arc::new(rustc_hash::FxHashSet::default())
    }

    fn module_level_cfg(&self, _file_id: FileId) -> Arc<hir::cfg::ControlFlowGraph> {
        Arc::new(hir::cfg::ControlFlowGraph::new())
    }

    fn module_code_reaching_definitions(
        &self,
        _file_id: FileId,
    ) -> Option<Arc<hir::dataflow::reaching_defs::ReachingDefsResult>> {
        None
    }

    fn infer(&self, _file_id: FileId) -> Arc<InferenceResult> {
        Arc::new(InferenceResult::default())
    }

    fn module_metadata(&self, module_id: ModuleId) -> Arc<ModuleMetadata>;

    fn call_summary(&self, module_id: ModuleId) -> Arc<hir::ModuleCallSummary>;

    fn notify_candidates(&self, file_id: FileId) -> Arc<Vec<hir::NotifyCandidate>>;

    fn line_index(&self, file_id: FileId) -> Arc<line_index::LineIndex>;

    fn method_line_index(&self, method_id: MethodId) -> Arc<line_index::LineIndex> {
        let text =
            self.method_syntax(method_id).map(|root| root.text().to_string()).unwrap_or_default();
        Arc::new(line_index::LineIndex::new(&text))
    }

    fn file_path(&self, file_id: FileId) -> Option<String>;

    fn file_source_root_id(&self, file_id: FileId) -> SourceRootId;

    fn region_tree(&self, file_id: FileId) -> Arc<hir::RegionTree>;

    fn sdbl_hir_in_file(&self, file_id: FileId) -> SdblHirEntries;

    fn method_sdbl_hir(&self, method_id: MethodId) -> hir::MethodSdblHir {
        let entries = self.sdbl_hir_in_file(method_id.module.file_id);
        crate::body_shared_sets::filter_sdbl_hir_for_method(&entries, method_id.local_id)
    }

    fn all_sdbl_in_file(
        &self,
        file_id: FileId,
    ) -> Arc<Vec<(hir::SdblExprId, syntax::SdblQueryInfo)>>;

    fn module_data(&self, module_id: ModuleId) -> Arc<hir::ModuleData>;

    fn method_docs(&self, method_id: MethodId) -> Option<Arc<MethodDocs>>;

    fn variable_docs(&self, variable_id: VariableId) -> Option<Arc<VariableDocs>>;

    fn method_cfg(&self, _method_id: MethodId) -> Arc<hir::cfg::ControlFlowGraph> {
        Arc::new(hir::cfg::ControlFlowGraph::new())
    }

    fn method_path_terminates(
        &self,
        _method_id: MethodId,
    ) -> Option<Arc<hir::dataflow::path_terminates::PathTerminatesResult>> {
        None
    }

    fn reaching_definitions(
        &self,
        method_id: MethodId,
    ) -> Option<Arc<hir::dataflow::reaching_defs::ReachingDefsResult>>;

    fn file_external_refs(&self, module_id: ModuleId) -> Arc<Vec<hir::ExternalRef>>;

    fn resolve_vfs_path(&self, source_root_id: SourceRootId, vfs_path: &VfsPath) -> Option<FileId>;

    /// [`Self::resolve_vfs_path`] for a CONSTRUCTED candidate: the last
    /// `tail_modes.len()` components match by the caller's case policy (see
    /// `bsl_conventions::SegmentMatch`). The default is the exact lookup —
    /// a provider without a file universe cannot widen it.
    fn resolve_vfs_path_ci(
        &self,
        source_root_id: SourceRootId,
        candidate: &std::path::Path,
        _tail_modes: &[bsl_conventions::SegmentMatch],
    ) -> Option<FileId> {
        let vfs_path = VfsPath::new(candidate.to_string_lossy().into_owned());
        self.resolve_vfs_path(source_root_id, &vfs_path)
    }

    /// Whether `METADATA_SOURCE_ROOT` is populated in this provider (distinguishing
    /// "unbootstrapped" from "prepared snapshot has no header at this root").
    fn has_metadata_source_root(&self) -> bool {
        false
    }

    /// Resolve a configuration-level module (`SessionModule.bsl`, `ManagedApplicationModule.bsl`,
    /// …) under `config_root` in its active storage format (`Designer` or `Edt`), matching
    /// conventional segments case-insensitively and using the snapshot's precomputed root
    /// spellings.
    fn resolve_config_module_file(
        &self,
        _source_root_id: SourceRootId,
        _config_root: &std::path::Path,
        _name: bsl_conventions::ConventionalName,
    ) -> Option<FileId> {
        None
    }

    fn resolve_module_file(&self, relative_uri: &str) -> Option<FileId>;

    fn method_effect_summary(&self, _method: MethodId) -> Arc<EffectSummary> {
        Arc::new(EffectSummary::EMPTY)
    }

    fn method_security_state(
        &self,
        _method: MethodId,
    ) -> Option<Arc<hir::dataflow::DataflowResult<hir::dataflow::security_state::SecurityModeState>>>
    {
        None
    }

    fn module_code_security_state(
        &self,
        _file_id: FileId,
    ) -> Option<Arc<hir::dataflow::DataflowResult<hir::dataflow::security_state::SecurityModeState>>>
    {
        None
    }

    fn method_hir_metrics(&self, _method: MethodId) -> Arc<hir::metrics::HirMethodMetrics> {
        Arc::new(hir::metrics::HirMethodMetrics::default())
    }

    fn module_hir_metrics(&self, _file_id: FileId) -> Arc<ModuleHirMetrics> {
        Arc::new(ModuleHirMetrics::default())
    }

    fn method_cyclomatic(&self, _method: MethodId) -> u32 {
        1
    }

    fn module_cyclomatic(&self, _file_id: FileId) -> Arc<ModuleCyclomatic> {
        Arc::new(ModuleCyclomatic::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{salsa_provider::SalsaProvider, RootDatabaseImpl};
    use base_db::{SourceDatabase, SourceRoot, SourceRootId};
    use vfs::{file_set::FileSet, VfsPath};

    fn setup_db() -> RootDatabaseImpl {
        let mut db = RootDatabaseImpl::new();
        let file_id = FileId(0);

        let mut file_set = FileSet::new();
        file_set.insert(file_id, VfsPath::new("/test.bsl"));
        let source_root = SourceRoot::new_local(file_set);
        db.set_source_root(SourceRootId(0), source_root);
        db.set_file_source_root(file_id, SourceRootId(0));
        db.set_file_text(file_id, "Процедура Тест() КонецПроцедуры");

        db
    }

    #[test]
    fn test_salsa_provider_parse() {
        let db = setup_db();
        let provider = SalsaProvider::new(&db, None);

        let parse = provider.parse(FileId(0));
        assert!(!parse.has_errors());
    }

    #[test]
    fn test_salsa_provider_file_text() {
        let db = setup_db();
        let provider = SalsaProvider::new(&db, None);

        let text = provider.file_text(FileId(0));
        assert_eq!(text, "Процедура Тест() КонецПроцедуры");
    }

    #[test]
    fn test_salsa_provider_item_tree() {
        let db = setup_db();
        let provider = SalsaProvider::new(&db, None);

        let item_tree = provider.item_tree(FileId(0));
        assert_eq!(item_tree.top_level_items().len(), 1);
    }

    #[test]
    fn test_salsa_provider_module_bodies() {
        let db = setup_db();
        let provider = SalsaProvider::new(&db, None);

        let module_id = ModuleId::new(FileId(0));
        let bodies = provider.module_bodies(module_id);

        assert_eq!(bodies.iter_bodies().count(), 1);
    }

    #[test]
    fn test_salsa_provider_symbol_tree() {
        let db = setup_db();
        let provider = SalsaProvider::new(&db, None);

        let module_id = ModuleId::new(FileId(0));
        let symbols = provider.symbol_tree(module_id);

        assert!(symbols.find_method(&hir::Name::new("Тест")).is_some());
    }

    #[test]
    fn test_salsa_provider_line_index() {
        let db = setup_db();
        let provider = SalsaProvider::new(&db, None);

        let line_index = provider.line_index(FileId(0));
        assert_eq!(line_index.line_col(0.into()).line, 0);
    }

    #[test]
    fn test_salsa_provider_source_root_id() {
        let db = setup_db();
        let provider = SalsaProvider::new(&db, None);

        let source_root_id = provider.file_source_root_id(FileId(0));
        assert_eq!(source_root_id, SourceRootId(0));
    }

    #[test]
    fn test_salsa_provider_configuration_none() {
        let db = setup_db();
        let provider = SalsaProvider::new(&db, None);

        assert!(provider.configuration().is_none());
    }
}
