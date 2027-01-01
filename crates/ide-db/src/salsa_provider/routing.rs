use std::sync::Arc;

use hir::{DefWithBodyId, MethodId, ModuleId};
use vfs::FileId;

use super::SalsaProvider;
use crate::{metadata::ConfigurationPathInput, RootDatabase};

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
}
