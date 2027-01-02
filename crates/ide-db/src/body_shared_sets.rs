//! File-level derived sets shared across per-method body diagnostic queries.
//!
//! Each `method_diagnostics_query` creates its own `AnalysisContext`, so caching
//! these sets in a context-local `OnceLock` would still rebuild them once per
//! method in a cold Salsa run. Computing them in `#[salsa::tracked]` queries
//! keyed by `FileIdInput` lets every method in the file share one `Arc`.

use std::sync::Arc;

use base_db::FileIdInput;
use hir::call_graph::ModuleMemberShadowScopes;
use hir::ModuleId;
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::{fold_lower_per_char, CaseExt};
use vfs::FileId;

use crate::provider::VisibleConfigWithRoot;
use crate::RootDatabase;

pub(crate) fn visible_configurations(
    db: &dyn RootDatabase,
    configuration_path_input: Option<crate::metadata::ConfigurationPathInput<'_>>,
    file_id: FileId,
) -> Vec<VisibleConfigWithRoot> {
    let load = |name: Option<String>, path: std::path::PathBuf| {
        let path_input = crate::metadata::intern_configuration_path(
            db,
            &path.to_string_lossy(),
            db.config_root_revision_for_path(&path),
        );
        let configuration = db.load_configuration(path_input);
        VisibleConfigWithRoot {
            config: bsl_config::VisibleConfig { name, configuration },
            root: path,
        }
    };

    // Only the roots the FILE may see: base + its dependency chain. An
    // unrelated sibling extension must not leak into per-file diagnostics
    // even though it is registered in the workspace.
    match db.visible_roots_for_file(file_id) {
        Some(roots) => roots
            .main
            .into_iter()
            .map(|path| load(None, path))
            .chain(roots.chain.into_iter().map(|(name, path)| load(Some(name), path)))
            .collect(),
        None => match configuration_path_input {
            Some(path_input) => {
                let root = std::path::PathBuf::from(path_input.path(db));
                vec![VisibleConfigWithRoot {
                    config: bsl_config::VisibleConfig {
                        name: None,
                        configuration: db.load_configuration(path_input),
                    },
                    root,
                }]
            }
            None => Vec::new(),
        },
    }
}

pub(crate) fn privileged_common_module_names(configs: &[VisibleConfigWithRoot]) -> Vec<String> {
    use bsl_metadata::traits::MdObject;
    configs
        .iter()
        .flat_map(|visible| visible.config.configuration.common_modules())
        .filter(|module| module.is_privileged())
        .map(|module| module.name().to_owned())
        .collect()
}

pub(crate) fn metadata_object_roots(
    configs: Vec<VisibleConfigWithRoot>,
    kind: bsl_metadata::MdoType,
    name: &str,
) -> Vec<std::path::PathBuf> {
    configs
        .into_iter()
        .filter(|visible| visible.config.configuration.has_metadata_object(kind, name))
        .map(|visible| visible.root)
        .collect()
}

/// Lowercased attribute/tabular-section/register/form-context names that refer
/// to the module's implicit context rather than local variables.
pub(crate) fn module_attribute_skip_names<'a>(
    metadata: &hir::ModuleMetadata,
    platform: impl FnOnce() -> &'a bsl_platform::PlatformDataInner,
) -> FxHashSet<String> {
    match metadata.module_type {
        bsl_metadata::ModuleType::ObjectModule => {
            let Some(mdo) = &metadata.mdo else {
                return FxHashSet::default();
            };
            let mut names = FxHashSet::default();
            for attr in &mdo.attributes {
                names.insert(fold_lower_per_char(&attr.name));
                if let Some(ref en) = attr.name_en {
                    names.insert(fold_lower_per_char(en));
                }
            }
            for common in &mdo.common_attributes {
                names.insert(fold_lower_per_char(&common.name));
            }
            for ts in &mdo.tabular_sections {
                names.insert(fold_lower_per_char(ts.name()));
                if let Some(en) = ts.name_en() {
                    names.insert(fold_lower_per_char(en));
                }
            }
            names
        }
        bsl_metadata::ModuleType::RecordSetModule => {
            let Some(register) = &metadata.register else {
                return FxHashSet::default();
            };
            let mut names = FxHashSet::default();
            for dim in register.dimensions() {
                names.insert(fold_lower_per_char(dim.name()));
            }
            for res in register.resources() {
                names.insert(fold_lower_per_char(res.name()));
                if let Some(en) = res.name_en() {
                    names.insert(fold_lower_per_char(en));
                }
            }
            for attr in register.attributes() {
                names.insert(fold_lower_per_char(attr.name()));
                if let Some(en) = attr.name_en() {
                    names.insert(fold_lower_per_char(en));
                }
            }
            for common in register.common_attributes() {
                names.insert(fold_lower_per_char(&common.name));
            }
            names
        }
        bsl_metadata::ModuleType::FormModule => {
            let managed_form = metadata.form.as_ref().is_none_or(|form| form.is_managed());
            let mut names: FxHashSet<String> =
                hir::platform_facts::form_context_property_names(platform(), managed_form)
                    .into_iter()
                    .collect();
            if let Some(form) = &metadata.form {
                for attr_name in form.attribute_names() {
                    names.insert(fold_lower_per_char(attr_name));
                }
            }
            names
        }
        _ => FxHashSet::default(),
    }
}

#[salsa::tracked(lru = 256, returns(clone))]
pub(crate) fn privileged_common_module_names_set_query<'db>(
    db: &'db dyn RootDatabase,
    file_id_input: FileIdInput<'db>,
) -> Option<Arc<FxHashSet<String>>> {
    let file_id = file_id_input.file_id(db);
    let names = db.privileged_common_module_names_from_inputs(file_id)?;
    Some(Arc::new(names.into_iter().map(|n| n.fold_lower()).collect()))
}

#[salsa::tracked(lru = 256, returns(clone))]
pub(crate) fn unused_local_skip_names_query<'db>(
    db: &'db dyn RootDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<FxHashSet<String>> {
    let file_id = file_id_input.file_id(db);
    let metadata = db.module_metadata(ModuleId::new(file_id));
    let mut names = module_attribute_skip_names(&metadata, || db.platform_data());
    names.extend(hir::module_implicit_field_names(db, file_id));
    Arc::new(names)
}

/// Per-file managed form lookup tables shared across every per-method body check.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FormBodySharedSets {
    /// Folded standard platform property names of this managed form's context.
    pub standard_properties: FxHashSet<String>,
    /// Folded form attribute name -> declared display name.
    pub form_attributes: FxHashMap<String, String>,
    /// Folded event handler names bound in `Form.xml` / `Form.form` (excluding unnamed UUID events).
    pub bound_event_handlers: FxHashSet<String>,
}

pub(crate) fn compute_form_body_shared_sets<'a>(
    metadata: &hir::ModuleMetadata,
    platform: impl FnOnce() -> &'a bsl_platform::PlatformDataInner,
) -> FormBodySharedSets {
    if metadata.module_type != bsl_metadata::ModuleType::FormModule {
        return FormBodySharedSets::default();
    }
    let Some(form) = metadata.form.as_deref() else {
        return FormBodySharedSets::default();
    };
    if !form.is_managed() {
        return FormBodySharedSets::default();
    }

    let standard_properties =
        hir::platform_facts::managed_form_standard_property_names(platform(), form)
            .into_iter()
            .collect();
    let form_attributes = form
        .attributes()
        .iter()
        .map(|attr| (fold_lower_per_char(&attr.name), attr.name.clone()))
        .collect();
    let bound_event_handlers = form
        .event_handlers()
        .iter()
        .filter(|h| !h.is_unnamed_event())
        .map(|h| h.handler_name.fold_lower())
        .collect();

    FormBodySharedSets { standard_properties, form_attributes, bound_event_handlers }
}

#[salsa::tracked(lru = 256, returns(clone))]
pub(crate) fn form_body_shared_sets_query<'db>(
    db: &'db dyn RootDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<FormBodySharedSets> {
    let file_id = file_id_input.file_id(db);
    let metadata = db.module_metadata(ModuleId::new(file_id));
    Arc::new(compute_form_body_shared_sets(&metadata, || db.platform_data()))
}

#[salsa::tracked(lru = 256, returns(clone))]
pub(crate) fn module_member_shadow_scopes_query<'db>(
    db: &'db dyn RootDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<ModuleMemberShadowScopes> {
    let file_id = file_id_input.file_id(db);
    let var_scopes = hir::module_variable_scopes_query(db, file_id_input);
    let metadata = db.module_metadata(ModuleId::new(file_id));
    Arc::new(ModuleMemberShadowScopes::build(&var_scopes, Some(&metadata)))
}

pub(crate) fn privileged_names_set_for_file(
    db: &dyn RootDatabase,
    file_id: FileId,
    fallback: impl FnOnce() -> Vec<String>,
) -> Arc<FxHashSet<String>> {
    privileged_common_module_names_set_query(db, FileIdInput::new(db, file_id))
        .unwrap_or_else(|| Arc::new(fallback().into_iter().map(|n| n.fold_lower()).collect()))
}

pub(crate) fn filter_sdbl_hir_for_method(
    entries: &crate::SdblHirEntries,
    local_id: hir::MethodKey,
) -> hir::MethodSdblHir {
    let owner = hir::DefWithBodyId::Method(local_id);
    Arc::new(
        entries
            .iter()
            .filter(|(sdbl_id, _)| sdbl_id.owner == owner)
            .map(|(sdbl_id, pkg)| (sdbl_id.expr_id, Arc::clone(pkg)))
            .collect(),
    )
}

pub(crate) fn effective_method_syntax(
    db: &dyn RootDatabase,
    eid: hir::EffectiveModuleId<'_>,
    local_id: hir::MethodKey,
) -> Option<syntax::SyntaxNode> {
    let item_tree = hir::item_tree_effective(db, eid);
    let range = item_tree.method(local_id)?.source_range();
    let root = hir::parse_effective(db, eid).syntax_node();
    let node = root.covering_element(range).into_node().filter(|n| n.text_range() == range)?;
    Some(hir::detach(&node))
}

pub(crate) fn resolve_qualified_exported_in_db(
    db: &dyn RootDatabase,
    file_id: FileId,
    module_name: &hir::Name,
    method_name: &hir::Name,
) -> bool {
    let resolver = hir::Resolver::with_workspace_scope(ModuleId::new(file_id));
    matches!(
        resolver.resolve_qualified_method(db, module_name, method_name),
        Ok(res) if res.is_export
    )
}

pub(crate) fn resolve_qualified_exported_via_provider<P: crate::AnalysisProvider + ?Sized>(
    provider: &P,
    file_id: FileId,
    module_name: &hir::Name,
    method_name: &hir::Name,
) -> bool {
    let bodies = provider.resolve_common_module_files(file_id, module_name.as_str());
    if !bodies.is_empty() {
        return bodies.iter().any(|body| {
            provider
                .interface_method_named(ModuleId::new(body.file), method_name)
                .is_some_and(|m| m.is_export)
        });
    }
    let source_root_id = provider.file_source_root_id(file_id);
    provider.module_index(source_root_id).resolve_common_module(module_name).is_some_and(
        |target_file_id| {
            provider
                .interface_method_named(ModuleId::new(target_file_id), method_name)
                .is_some_and(|m| m.is_export)
        },
    )
}
