use std::sync::Arc;

use base_db::FileIdInput;
use hir::{DefWithBodyId, MethodId, ModuleId};
use vfs::FileId;

use super::SalsaProvider;
use crate::{metadata::ConfigurationPathInput, provider::AnalysisProvider, RootDatabase};

/// Routes the seven local per-module queries (`parse` / `file_text` / `item_tree` /
/// `symbol_tree` / `module_bodies` / `infer` / `line_index`) of the extension file to the
/// spliced `&ИзменениеИКонтроль` effective module, so the diagnostics inference pass sees a
/// coherent merged source map. Everything else stays on the base/extension context.
#[derive(Clone, Copy)]
pub(super) struct EffectiveRoute<'db> {
    pub(super) eid: hir::EffectiveModuleId<'db>,
    pub(super) ext_file: FileId,
}

/// Routes the extension file's `infer` query to weaving inference (base module as
/// same-module sibling fallback), so the diagnostics pass over a `&Вместо` / `&Перед` /
/// `&После` module sees the base methods it targets. Unlike [`EffectiveRoute`] there is
/// no text splice, so only `infer` is routed; parse / symbol-tree stay the ext file's.
#[derive(Clone, Copy)]
pub(super) struct WeavingRoute<'db> {
    pub(super) wid: hir::WeavingModuleId<'db>,
    pub(super) ext_file: FileId,
}

impl<'db> SalsaProvider<'db> {
    pub fn new(
        db: &'db dyn RootDatabase,
        configuration_path_input: Option<ConfigurationPathInput<'db>>,
    ) -> Self {
        Self { db, configuration_path_input, file_set: None, effective: None, weaving: None }
    }

    pub fn with_file_set(
        db: &'db dyn RootDatabase,
        configuration_path_input: Option<ConfigurationPathInput<'db>>,
        file_set: Option<&'db vfs::file_set::FileSet>,
    ) -> Self {
        Self { db, configuration_path_input, file_set, effective: None, weaving: None }
    }

    /// Route the extension file's local queries to its effective `&ИзменениеИКонтроль`
    /// module. Used only by the diagnostics inference pass; all other consumers keep the
    /// default (no-op) provider so behaviour is byte-identical for ordinary modules.
    pub fn with_effective(mut self, eid: hir::EffectiveModuleId<'db>, ext_file: FileId) -> Self {
        self.effective = Some(EffectiveRoute { eid, ext_file });
        self
    }

    /// Route the extension file's `infer` query to its weaving inference. Used only by the
    /// diagnostics inference pass; all other consumers keep the default provider so
    /// behaviour is byte-identical for ordinary modules.
    pub fn with_weaving(mut self, wid: hir::WeavingModuleId<'db>, ext_file: FileId) -> Self {
        self.weaving = Some(WeavingRoute { wid, ext_file });
        self
    }

    pub fn db(&self) -> &'db dyn RootDatabase {
        self.db
    }

    /// The effective id when `file_id` is the routed extension file.
    pub(super) fn effective_for(&self, file_id: FileId) -> Option<hir::EffectiveModuleId<'db>> {
        self.effective.filter(|r| r.ext_file == file_id).map(|r| r.eid)
    }

    /// The weaving id when `file_id` is the routed extension file.
    pub(super) fn weaving_for(&self, file_id: FileId) -> Option<hir::WeavingModuleId<'db>> {
        self.weaving.filter(|r| r.ext_file == file_id).map(|r| r.wid)
    }

    /// A routed body (effective splice or weaving interceptor) has ids of its own, so its
    /// flow is built from the body in hand instead of the memoised method/module-code one.
    pub(super) fn body_flow_for(
        &self,
        file_id: FileId,
        owner: DefWithBodyId,
        body: &Arc<hir::Body>,
    ) -> hir::BodyFlow {
        if self.effective_for(file_id).is_some() || self.weaving_for(file_id).is_some() {
            hir::BodyFlow::detached(Arc::clone(body), matches!(owner, DefWithBodyId::Method(_)))
        } else {
            match owner {
                DefWithBodyId::Method(local_id) => {
                    let method_id = MethodId { module: ModuleId::new(file_id), local_id };
                    let input = hir::MethodIdInput::new(self.db, method_id);
                    hir::BodyFlow::for_method(self.db, input, body)
                }
                DefWithBodyId::ModuleCode => hir::BodyFlow::for_module_code(self.db, file_id, body),
            }
        }
    }

    /// Build the CFG for a spliced `&ИзменениеИКонтроль` method from its effective body
    /// so `StmtId` indices match `module_bodies_effective` instead of the physical ext file.
    pub(super) fn effective_method_cfg(
        &self,
        method_id: MethodId,
    ) -> Option<Arc<hir::cfg::ControlFlowGraph>> {
        let eid = self.effective_for(method_id.module.file_id)?;
        let bodies = hir::module_bodies_effective(self.db, eid);
        let body = bodies
            .lower_result(method_id.local_id)
            .map(|r| Arc::clone(&r.result.body))
            .unwrap_or_else(|| Arc::new(hir::Body::default()));
        Some(
            self.body_flow_for(
                method_id.module.file_id,
                DefWithBodyId::Method(method_id.local_id),
                &body,
            )
            .cfg(self.db),
        )
    }

    pub(super) fn routed_owner_has_form_context(
        &self,
        file_id: FileId,
        owner: DefWithBodyId,
    ) -> bool {
        if self.effective_for(file_id).is_some() {
            match owner {
                DefWithBodyId::Method(local_id) => hir::method_has_form_context(
                    self.interface_method(MethodId { module: ModuleId::new(file_id), local_id })
                        .as_deref(),
                ),
                DefWithBodyId::ModuleCode => true,
            }
        } else if let Some(wid) = self.weaving_for(file_id) {
            hir::weaving_owner_has_form_context(self.db, wid, owner)
        } else {
            hir::owner_has_form_context(self.db, file_id, owner)
        }
    }

    pub(super) fn routed_module_member_shadow_scopes(
        &self,
        module_id: ModuleId,
    ) -> Arc<hir::call_graph::ModuleMemberShadowScopes> {
        if self.effective_for(module_id.file_id).is_some() {
            let vars = self.module_interface(module_id).variable_env_scopes();
            return Arc::new(hir::call_graph::ModuleMemberShadowScopes::build(
                &vars,
                Some(&self.module_metadata(module_id)),
            ));
        }
        crate::body_shared_sets::module_member_shadow_scopes_query(
            self.db,
            FileIdInput::new(self.db, module_id.file_id),
        )
    }

    pub(super) fn routed_infer_owner(
        &self,
        file_id: FileId,
        owner: DefWithBodyId,
    ) -> hir::InferOwnerResult {
        // Owner inference is a per-body projection of the same merge routing as `infer`:
        // an effective `#Вставка` body must be inferred in the spliced module context and a
        // weaving interceptor in the base-fallback one, otherwise its assignment-target
        // verdicts describe a different body than the one the caller is walking.
        if let Some(eid) = self.effective_for(file_id) {
            let bodies = hir::module_bodies_effective(self.db, eid);
            let body = match owner {
                DefWithBodyId::Method(local_id) => bodies.body(local_id),
                DefWithBodyId::ModuleCode => bodies.module_code(),
            };
            if let Some(body) = body {
                return hir::infer_effective_owner(self.db, eid, owner, body);
            }
        }
        if let Some(wid) = self.weaving_for(file_id) {
            let bodies = self.db.module_bodies(ModuleId::new(file_id));
            let body = match owner {
                DefWithBodyId::Method(local_id) => bodies.body(local_id),
                DefWithBodyId::ModuleCode => bodies.module_code(),
            };
            if let Some(body) = body {
                return hir::infer_weaving_owner(self.db, wid, owner, body);
            }
        }
        hir::infer_owner(self.db, file_id, owner)
    }

    pub(super) fn routed_query_literal_flow_facts(
        &self,
        file_id: FileId,
        owner: DefWithBodyId,
    ) -> Option<Arc<rustc_hash::FxHashMap<hir::ExprId, hir::QueryLiteralFlowFacts>>> {
        if let Some(eid) = self.effective_for(file_id) {
            crate::queries::query_literal_flow_facts_effective_query(self.db, eid, owner)
        } else if let Some(wid) = self.weaving_for(file_id) {
            crate::queries::query_literal_flow_facts_weaving_query(self.db, wid, owner)
        } else {
            let input = FileIdInput::new(self.db, file_id);
            crate::queries::query_literal_flow_facts_standalone_query(self.db, input, owner)
        }
    }

    pub(super) fn routed_method_line_index(
        &self,
        method_id: MethodId,
    ) -> Arc<line_index::LineIndex> {
        if self.effective_for(method_id.module.file_id).is_some() {
            let text = self
                .method_syntax(method_id)
                .map(|root| root.text().to_string())
                .unwrap_or_default();
            return Arc::new(line_index::LineIndex::new(&text));
        }
        crate::queries::method_line_index_query(
            self.db,
            hir::MethodIdInput::new(self.db, method_id),
        )
    }
}
