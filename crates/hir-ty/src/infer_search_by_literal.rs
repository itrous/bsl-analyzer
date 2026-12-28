//! Searches of a metadata object's manager: by a value written in the code,
//! `Справочники.Валюты.НайтиПоКоду("840")`, and repeated in a loop.
//!
//! The spelling is syntax, but whether the receiver searches the database at all is its type's
//! to say: a structure or a common module may have a method of the same name.

use std::sync::Arc;

use bsl_metadata::MdoType;
use bsl_types::kind::{TypeId, TypeKind};
use dataflow::reaching_defs::{ExecutionChoices, ReachingDefsResult, StatementReadIndex};
use hir_def::body::Body;
use hir_def::hir::{Expr, Literal, Stmt};
use hir_def::resolver::Resolver;
use hir_def::{ExprId, IdConversion, Name, StmtId};
use rustc_hash::FxHashSet;

use super::{
    BareNameUse, CompileEnvScope, HirDatabase, ImplicitDatabaseReadKind, InferenceContext,
    InferenceDiagnostic, ReachingDef, TextFlow,
};
use crate::method_lookup::is_platform_name;
use crate::method_resolution::{resolve_user_call, UserCallTarget};
use crate::object_resolver::DbObjectResolver;
use crate::platform_type_name::{name_eq_ci, MANAGER_NAMES};

const SEARCHES: [(&str, &str); 3] = [
    ("НайтиПоНаименованию", "FindByDescription"),
    ("НайтиПоКоду", "FindByCode"),
    ("НайтиПоНомеру", "FindByNumber"),
];

pub(super) struct SearchByLiteralCandidate {
    call_expr: ExprId,
    callee: ExprId,
    receiver: ExprId,
    receiver_ty: TypeId,
    method: Name,
}

struct ReachingPlan {
    excluded: FxHashSet<StmtId>,
    reaching: Option<ReachingIndex>,
    compiled: bool,
}

struct ReachingIndex {
    defs: Arc<ReachingDefsResult>,
    index: StatementReadIndex,
}

impl ReachingIndex {
    fn new(defs: Arc<ReachingDefsResult>) -> Self {
        let index = StatementReadIndex::new(Arc::clone(&defs));
        Self { defs, index }
    }
}

impl InferenceContext<'_> {
    /// Collects literal-search calls for post-inference resolution so loop back-edges have their
    /// RHS types populated and reaching definitions can be indexed once per body/compilation.
    pub(super) fn record_search_by_literal_candidate(
        &mut self,
        call_expr: ExprId,
        callee: ExprId,
        receiver: ExprId,
        receiver_ty: TypeId,
        method: &Name,
        args: &[ExprId],
    ) {
        if !is_search_by_literal(&self.body, method, args) {
            return;
        }
        self.search_by_literal_candidates.push(SearchByLiteralCandidate {
            call_expr,
            callee,
            receiver,
            receiver_ty,
            method: method.clone(),
        });
    }

    /// Evaluates every collected literal-search call once all expression types are inferred.
    pub(super) fn finish_search_by_literal(&mut self) {
        if self.search_by_literal_candidates.is_empty() {
            return;
        }
        let candidates = std::mem::take(&mut self.search_by_literal_candidates);
        let plans = self.build_search_reaching_plans();
        for candidate in candidates {
            let call_stmt = self.enclosing_stmt_of(candidate.call_expr);
            let torn = self.body.is_torn_expression(candidate.call_expr);
            let reported = plans.iter().any(|plan| {
                if !plan.excluded.is_empty()
                    && (torn || call_stmt.is_some_and(|stmt| plan.excluded.contains(&stmt)))
                {
                    return false;
                }
                self.candidate_is_search(&candidate, plan)
            });
            if reported {
                self.push_inference_diagnostic(InferenceDiagnostic::SearchByLiteral {
                    expr: candidate.call_expr,
                    callee: candidate.callee,
                    method: candidate.method,
                });
            }
        }
    }

    fn build_search_reaching_plans(&mut self) -> Vec<ReachingPlan> {
        let has_preproc =
            self.body.stmts_iter().any(|(_, stmt)| matches!(stmt, Stmt::PreprocIf(_)));
        if has_preproc {
            let text_flow = TextFlow {
                local_writes: self.local_writes(),
                environments: self.text_environments(),
                context_file: Some(self.context_file_id),
                paired_base: self.paired_base(),
                proceed_base: self.proceed_base,
                torn_exports: self.torn_exports.clone().into_boxed_slice(),
            };
            let compilations =
                text_flow.compilations(&self.body, self.owner, &self.implicit_locals);
            if !compilations.is_empty() {
                let mut fallback: Option<Option<Arc<ReachingDefsResult>>> = None;
                return compilations
                    .into_iter()
                    .map(|compilation| {
                        let solved = self.flow.compiled_reaching_defs(
                            self.db,
                            ExecutionChoices {
                                branches: Some(compilation.choices),
                                argument_may_write: &|_| true,
                            },
                        );
                        if let Some(defs) = solved {
                            ReachingPlan {
                                excluded: compilation.excluded,
                                reaching: Some(ReachingIndex::new(defs)),
                                compiled: true,
                            }
                        } else {
                            let defs = fallback
                                .get_or_insert_with(|| self.executable_reaching_defs())
                                .clone();
                            ReachingPlan {
                                excluded: compilation.excluded,
                                reaching: defs.map(ReachingIndex::new),
                                compiled: false,
                            }
                        }
                    })
                    .collect();
            }
        }
        vec![ReachingPlan {
            excluded: FxHashSet::default(),
            reaching: self.executable_reaching_defs().map(ReachingIndex::new),
            compiled: !has_preproc,
        }]
    }

    fn candidate_is_search(
        &mut self,
        candidate: &SearchByLiteralCandidate,
        plan: &ReachingPlan,
    ) -> bool {
        let resolver = self.get_resolver();
        let obj_resolver = DbObjectResolver::new(self.db, self.context_file_id);
        if !self.checked_receivers.contains_key(&candidate.receiver) {
            match self.body.expr(candidate.receiver).clone() {
                Expr::Field { base, field } => {
                    let base_id = ExprId::from_idx(base);
                    if let Some(base_types) = self.reaching_local_types(base_id, plan) {
                        return base_types.into_iter().any(|base_ty| {
                            self.field_on_base_is_search(
                                &resolver,
                                &obj_resolver,
                                base_ty,
                                &field,
                                &candidate.method,
                            )
                        });
                    }
                    if self.is_unknown(candidate.receiver_ty) {
                        return self.expr_types.get(&base_id).copied().is_some_and(|base_ty| {
                            self.field_on_base_is_search(
                                &resolver,
                                &obj_resolver,
                                base_ty,
                                &field,
                                &candidate.method,
                            )
                        });
                    }
                }
                Expr::Index { base, index } => {
                    let base_id = ExprId::from_idx(base);
                    let literal_name = match self.body.expr(ExprId::from_idx(index)) {
                        Expr::Literal(Literal::String(name)) => Some(Name::new(name)),
                        _ => None,
                    };
                    if let Some(base_types) = self.reaching_local_types(base_id, plan) {
                        return base_types.into_iter().any(|base_ty| {
                            self.index_on_base_is_search(
                                &resolver,
                                &obj_resolver,
                                base_ty,
                                literal_name.as_ref(),
                                &candidate.method,
                            )
                        });
                    }
                    if self.is_unknown(candidate.receiver_ty) {
                        return self.expr_types.get(&base_id).copied().is_some_and(|base_ty| {
                            self.index_on_base_is_search(
                                &resolver,
                                &obj_resolver,
                                base_ty,
                                literal_name.as_ref(),
                                &candidate.method,
                            )
                        });
                    }
                }
                _ => {}
            }
        }
        let candidates = self
            .reaching_local_types(candidate.receiver, plan)
            .unwrap_or_else(|| vec![candidate.receiver_ty]);
        candidates
            .into_iter()
            .any(|ty| may_be_search_manager(self.db, &resolver, ty, &candidate.method))
    }

    fn field_on_base_is_search(
        &self,
        resolver: &Resolver,
        obj_resolver: &DbObjectResolver<'_, dyn HirDatabase>,
        base_ty: TypeId,
        field: &Name,
        method: &Name,
    ) -> bool {
        let base_ty =
            crate::method_resolution::data_object_or_empty(self.db, base_ty).unwrap_or(base_ty);
        match self.db.lookup_type(base_ty) {
            TypeKind::Union(arms) => arms.iter().any(|arm| {
                self.field_on_base_is_search(resolver, obj_resolver, *arm, field, method)
            }),
            TypeKind::ManagerCollection(mdo) => {
                if let Some(info) = crate::manager_lookup::lookup_manager_field(
                    self.db,
                    obj_resolver,
                    base_ty,
                    field,
                ) {
                    may_be_search_manager(self.db, resolver, info.ty, method)
                } else {
                    mdo_supports_search(*mdo, method)
                }
            }
            _ => crate::field_lookup::lookup_field(self.db, obj_resolver, base_ty, field)
                .is_some_and(|info| may_be_search_manager(self.db, resolver, info.ty, method)),
        }
    }

    fn index_on_base_is_search(
        &self,
        resolver: &Resolver,
        obj_resolver: &DbObjectResolver<'_, dyn HirDatabase>,
        base_ty: TypeId,
        literal_name: Option<&Name>,
        method: &Name,
    ) -> bool {
        match self.db.lookup_type(base_ty) {
            TypeKind::Union(arms) => arms.iter().any(|arm| {
                self.index_on_base_is_search(resolver, obj_resolver, *arm, literal_name, method)
            }),
            TypeKind::ManagerCollection(mdo) => {
                if let Some(obj_name) = literal_name {
                    if let Some(info) = crate::manager_lookup::lookup_manager_field(
                        self.db,
                        obj_resolver,
                        base_ty,
                        obj_name,
                    ) {
                        return may_be_search_manager(self.db, resolver, info.ty, method);
                    }
                }
                mdo_supports_search(*mdo, method)
            }
            TypeKind::Array(facet) => facet
                .element
                .is_some_and(|elem| may_be_search_manager(self.db, resolver, elem, method)),
            _ => false,
        }
    }

    /// Reaching types for a body-owned local at `expr` (including condition/loop headers).
    /// Returns `None` when `expr` is not a local or has no reaching-definitions state, so the
    /// caller falls back to the sequentially inferred type.
    fn reaching_local_types(&mut self, expr: ExprId, plan: &ReachingPlan) -> Option<Vec<TypeId>> {
        if self.checked_receivers.contains_key(&expr) {
            return None;
        }
        let Expr::Path(name) = self.body.expr(expr).clone() else {
            return None;
        };
        if !self.body_owns_bare_name_at(&name, expr, BareNameUse::ReadValue).assigned_in_body {
            return None;
        }
        let reaching = plan.reaching.as_ref()?;
        let stmt = self.enclosing_stmt_of(expr)?;
        let raw_defs = crate::possible_writes::defs_reaching_read_with_index(
            &self.body,
            &reaching.defs,
            name.as_str(),
            expr,
            stmt,
            Some(&reaching.index),
        )?;
        let read_scope = (!plan.compiled).then(|| self.compile_scope_at_expr(expr));
        Some(
            self.reaching_defs_of(raw_defs)
                .into_iter()
                .filter(|def| {
                    read_scope.is_none_or(|scope| self.reaching_def_overlaps_scope(def, scope))
                })
                .filter_map(|def| (!def.possible_write).then_some(def.ty).flatten())
                .collect(),
        )
    }

    pub(super) fn reaching_def_overlaps_scope(
        &self,
        definition: &ReachingDef,
        read_scope: CompileEnvScope,
    ) -> bool {
        if let Some(stmt) = definition.stmt {
            let Some(scope) = self.body_stmt_scopes.get(&stmt).copied() else {
                return false;
            };
            if !scope.may_overlap(read_scope) {
                return false;
            }
        }
        if let Some(binding) = definition.binding {
            match self.body_binding_scope_stmts.get(&binding) {
                Some(stmt) => {
                    let Some(scope) = self.body_stmt_scopes.get(stmt).copied() else {
                        return false;
                    };
                    if !scope.may_overlap(read_scope) {
                        return false;
                    }
                }
                None if self.body.params().any(|param| param == binding) => {}
                None => return false,
            }
        }
        true
    }

    /// A manager's platform search inside a loop reads the database on every pass. A user method
    /// of the same name is not one, so the call must have resolved to the platform.
    pub(super) fn report_search_in_loop(
        &mut self,
        call_expr: ExprId,
        callee: ExprId,
        receiver_ty: TypeId,
        method: &Name,
    ) {
        if self.loop_depth > 0
            && !self.calls_with_unread_target.contains(&callee)
            && matches!(self.db.lookup_type(receiver_ty), TypeKind::ObjectManager(_))
            && (is_search(method)
                || is_platform_name(method, "НайтиПоРеквизиту", "FindByAttribute"))
            && self.platform_read_call_is_resolved(callee, false)
        {
            self.push_inference_diagnostic(InferenceDiagnostic::ImplicitDatabaseRead {
                expr: call_expr,
                kind: ImplicitDatabaseReadKind::ManagerFind { method: method.clone() },
            });
        }
    }
}

fn is_search(method: &Name) -> bool {
    SEARCHES.iter().any(|(ru, en)| is_platform_name(method, ru, en))
}

/// Whether the call is spelled as a search by a string or number literal, or by nothing at all.
fn is_search_by_literal(body: &Body, method: &Name, args: &[ExprId]) -> bool {
    is_search(method)
        && args.first().is_none_or(|arg| {
            matches!(body.expr(*arg), Expr::Literal(Literal::String(_) | Literal::Number(_)))
        })
}

fn mdo_supports_search(mdo: MdoType, method: &Name) -> bool {
    let Some(prefix) = mdo.manager_type_prefix() else {
        return false;
    };
    if !bsl_platform::PlatformData::instance().all_methods().is_empty() {
        return !bsl_platform::find_prefixed_methods(prefix, method.as_str()).is_empty();
    }
    if is_platform_name(method, "НайтиПоКоду", "FindByCode") {
        return matches!(
            mdo,
            MdoType::Catalog
                | MdoType::ChartOfAccounts
                | MdoType::ChartOfCalculationTypes
                | MdoType::ChartOfCharacteristicTypes
                | MdoType::ExchangePlan
        );
    }
    if is_platform_name(method, "НайтиПоНаименованию", "FindByDescription") {
        return matches!(
            mdo,
            MdoType::Catalog
                | MdoType::ChartOfAccounts
                | MdoType::ChartOfCalculationTypes
                | MdoType::ChartOfCharacteristicTypes
                | MdoType::ExchangePlan
                | MdoType::Task
        );
    }
    if is_platform_name(method, "НайтиПоНомеру", "FindByNumber") {
        return matches!(mdo, MdoType::Document | MdoType::BusinessProcess | MdoType::Task);
    }
    false
}

/// Whether a value of type `ty` can be a metadata manager whose platform search `method` runs.
/// One such arm of a union is enough: the search runs on the path that brings it.
fn may_be_search_manager(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    ty: TypeId,
    method: &Name,
) -> bool {
    match db.lookup_type(ty) {
        TypeKind::ObjectManager(facet) => {
            mdo_supports_search(facet.mdo, method)
                && matches!(
                    resolve_user_call(db, ty, method, resolver),
                    UserCallTarget::NotUserMethod
                )
        }
        TypeKind::ThisManager { owner, .. } => {
            mdo_supports_search(owner.mdo_type, method)
                && matches!(
                    resolve_user_call(db, ty, method, resolver),
                    UserCallTarget::NotUserMethod
                )
        }
        TypeKind::PlatformObject(facet) => MANAGER_NAMES
            .iter()
            .find(|(_, ru, en)| name_eq_ci(&facet.name, ru, en))
            .is_some_and(|(mdo, _, _)| mdo_supports_search(*mdo, method)),
        TypeKind::Union(arms) => {
            arms.iter().any(|arm| may_be_search_manager(db, resolver, *arm, method))
        }
        _ => false,
    }
}
