use super::*;

pub(super) struct DeadExprFilter {
    all_dead: bool,
    dead_stmts: FxHashSet<crate::hir::StmtIdx>,
    enclosing: Box<[Option<cfg_types::StmtId>]>,
}

impl DeadExprFilter {
    pub(super) fn new(body: &Body, method_env: crate::common_module_ref::EnvScope) -> Self {
        if method_env.is_dead() {
            return Self {
                all_dead: true,
                dead_stmts: FxHashSet::default(),
                enclosing: Box::new([]),
            };
        }
        if !body.stmts_iter().any(|(_, s)| matches!(s, crate::hir::Stmt::PreprocIf { .. })) {
            return Self {
                all_dead: false,
                dead_stmts: FxHashSet::default(),
                enclosing: Box::new([]),
            };
        }
        let dead_stmts = crate::common_module_ref::dead_stmts(body, method_env);
        let enclosing =
            if dead_stmts.is_empty() { Box::new([]) } else { body.build_enclosing_stmt_index() };
        Self { all_dead: false, dead_stmts, enclosing }
    }

    pub(super) fn is_dead(&self, expr: ExprId) -> bool {
        if self.all_dead {
            return true;
        }
        if self.dead_stmts.is_empty() {
            return false;
        }
        self.enclosing
            .get(expr.into_raw().into_u32() as usize)
            .and_then(|s| *s)
            .is_some_and(|stmt| self.dead_stmts.contains(&stmt.to_idx()))
    }
}

/// Collect all `Expr::Path` root receivers of `Expr::Field` expressions inside `owner`
/// (a method or module code) that are shadowed by a parameter, local variable, or
/// `#Если`-compatible module `Перем` in their active compilation environment.
/// Operates on a single lowered `Body` plus top-level [`crate::ModuleItemScopes`] so
/// callers never have to lower every method in the file.
pub fn shadowed_field_bases(
    body: &Body,
    module_item_scopes: &crate::ModuleItemScopes,
    item_tree: &ItemTree,
    owner: Option<MethodKey>,
    module_metadata: Option<&crate::ModuleMetadata>,
    owner_modes: Option<(crate::execution_env::EnvFlags, crate::execution_env::EnvFlags, bool)>,
) -> FxHashSet<ExprId> {
    use cfg_types::IdConversion;
    let method_env = match owner {
        Some(local_id) => item_tree
            .method(local_id)
            .map(|m| {
                module_item_scopes
                    .method_env_scope(crate::MethodOffset::new(m.source_range().start()))
            })
            .unwrap_or_else(crate::common_module_ref::EnvScope::all),
        None => crate::common_module_ref::EnvScope::all(),
    };
    let mut reads = Vec::new();
    for (_, expr) in body.exprs_iter() {
        let Expr::Field { base, .. } = expr else { continue };
        let mut base = *base;
        while let Expr::Field { base: inner, .. } = body.expr_idx(base) {
            base = *inner;
        }
        if let Expr::Path(name) = body.expr_idx(base) {
            reads.push((ExprId::from_idx(base), name));
        }
    }
    if reads.is_empty() {
        return FxHashSet::default();
    }
    let no_context = module_metadata
        .is_some_and(|m| m.module_type == bsl_metadata::ModuleType::FormModule)
        && owner.is_some_and(|lid| {
            item_tree.method(lid).is_some_and(|m| {
                m.annotations().iter().any(|a| {
                    matches!(
                        a.kind,
                        crate::item_tree::AnnotationKind::AtServerNoContext
                            | crate::item_tree::AnnotationKind::AtClientAtServerNoContext
                    )
                })
            })
        });
    let (module_member_scopes, form_member_scopes) =
        merge_implicit_member_shadows(&module_item_scopes.var_scopes, module_metadata);
    let member_scopes = match &form_member_scopes {
        Some(form_scopes) if !no_context => form_scopes,
        _ => module_member_scopes.as_ref(),
    };
    let method_env = match owner_modes {
        Some((st, sf, allow_mobile)) => {
            let all_mobile = crate::common_module_ref::EnvScope::all().mobile;
            method_env.intersect(crate::common_module_ref::EnvScope {
                server_true: st,
                server_false: sf,
                mobile: if allow_mobile { all_mobile } else { 0 },
            })
        }
        None => method_env,
    };
    if method_env.is_dead() {
        return reads.into_iter().map(|(expr, _)| expr).collect();
    }
    let states = crate::common_module_ref::classify_global_reads(
        body,
        method_env,
        member_scopes,
        reads.into_iter(),
    );
    states
        .into_iter()
        .filter_map(|(expr, state)| {
            (!matches!(state, crate::common_module_ref::GlobalReadState::LiveUnshadowed))
                .then_some(expr)
        })
        .collect()
}

pub(super) struct FieldCallCtx<'a> {
    pub(super) body: &'a Body,
    pub(super) caller: CallerId,
    pub(super) local_method_ids: &'a FxHashMap<NormName, MethodKey>,
    pub(super) common_bindings: &'a crate::common_module_ref::CommonModuleBindings,
}

pub(super) struct DeferredCommonModuleCall<'a> {
    pub(super) owner_expr: ExprId,
    pub(super) owner_name: &'a Name,
    pub(super) module_name: Name,
    pub(super) method_name: Name,
    pub(super) range: TextRange,
    pub(super) bare_receiver: bool,
}

pub(super) fn push_field_call_edge<'a>(
    ctx: &FieldCallCtx<'a>,
    field_base: ExprIdx,
    field: &Name,
    range: TextRange,
    call_edges: &mut Vec<CallEdge>,
    deferred_cm_calls: &mut Vec<DeferredCommonModuleCall<'a>>,
) {
    match field_callee_to_edge(
        ctx.body,
        ctx.caller,
        field_base,
        field,
        range,
        ctx.local_method_ids,
        ctx.common_bindings,
    ) {
        FieldCalleeOutcome::Edge(edge) => call_edges.push(edge),
        FieldCalleeOutcome::DeferredCommonModule { owner_expr, owner_name, module_name } => {
            deferred_cm_calls.push(DeferredCommonModuleCall {
                owner_expr,
                owner_name,
                module_name,
                method_name: field.clone(),
                range,
                bare_receiver: true,
            });
        }
        FieldCalleeOutcome::Unhandled => {
            if let Some((owner_expr, owner_name, module_name)) =
                crate::common_module_ref::common_module_call_owner_and_target(ctx.body, field_base)
            {
                deferred_cm_calls.push(DeferredCommonModuleCall {
                    owner_expr,
                    owner_name,
                    module_name,
                    method_name: field.clone(),
                    range,
                    bare_receiver: false,
                });
            } else {
                call_edges.push(CallEdge {
                    caller: ctx.caller,
                    target: CallTarget::DynamicMethod {
                        method_name: field.clone(),
                        bare_receiver: false,
                    },
                    kind: EdgeKind::DirectQualifiedModule,
                    range,
                });
            }
        }
    }
}

/// Augment module-level `Перем` scopes with implicit value members of the module's
/// owning metadata object (attributes, tabular sections, common attributes, form
/// attributes, register fields). In 1C BSL these members shadow global common modules
/// of the same name (`Цены.Очистить()` on a document tabular section `Цены`).
pub(crate) fn merge_implicit_member_shadows<'a>(
    module_var_scopes: &'a VarScopeMap,
    module_metadata: Option<&crate::ModuleMetadata>,
) -> (std::borrow::Cow<'a, VarScopeMap>, Option<VarScopeMap>) {
    use crate::common_module_ref::EnvScope;

    let Some(meta) = module_metadata else {
        return (std::borrow::Cow::Borrowed(module_var_scopes), None);
    };
    let mut module_scopes = std::borrow::Cow::Borrowed(module_var_scopes);
    let record_into = |map: &mut FxHashMap<NormName, EnvScope>, name: &str| {
        map.insert(NormName::intern(name), EnvScope::all());
    };
    let mut form_scopes: Option<FxHashMap<NormName, EnvScope>> = None;
    match meta.module_type {
        bsl_metadata::ModuleType::FormModule => {
            let map = form_scopes.get_or_insert_with(|| module_scopes.as_ref().clone());
            if meta.is_ordinary_form_module() {
                record_into(map, "ЭлементыФормы");
                record_into(map, "Controls");
            } else {
                record_into(map, "Элементы");
                record_into(map, "Items");
            }
            if let Some(form) = &meta.form {
                for attr in &form.attributes {
                    record_into(map, &attr.name);
                }
            }
        }
        bsl_metadata::ModuleType::ObjectModule => {
            if let Some(mdo) = &meta.mdo {
                for_each_mdo_member_name(mdo, true, |name| {
                    record_into(module_scopes.to_mut(), name);
                });
            }
        }
        bsl_metadata::ModuleType::ValueManagerModule => {
            if let Some(mdo) = &meta.mdo {
                for ca in &mdo.common_attributes {
                    record_into(module_scopes.to_mut(), &ca.name);
                }
                for sep in &mdo.independent_separators {
                    record_into(module_scopes.to_mut(), &sep.name);
                }
            }
        }
        bsl_metadata::ModuleType::RecordSetModule => {
            record_into(module_scopes.to_mut(), "Отбор");
            record_into(module_scopes.to_mut(), "Filter");
            if let Some(register) = &meta.register {
                for_each_register_member_name(register, |name| {
                    record_into(module_scopes.to_mut(), name);
                });
            }
        }
        _ => {}
    }
    (module_scopes, form_scopes)
}

pub(super) enum FieldCalleeOutcome<'a> {
    Edge(CallEdge),
    DeferredCommonModule { owner_expr: ExprId, owner_name: &'a Name, module_name: Name },
    Unhandled,
}

pub(super) fn field_callee_to_edge<'a>(
    body: &'a Body,
    caller: CallerId,
    field_base: ExprIdx,
    field: &Name,
    range: TextRange,
    local_method_ids: &FxHashMap<NormName, MethodKey>,
    common_bindings: &crate::common_module_ref::CommonModuleBindings,
) -> FieldCalleeOutcome<'a> {
    match body.expr_idx(field_base) {
        Expr::Path(module_name) => {
            let module_name_lower = module_name.as_str().fold_lower();
            if is_this_object(&module_name_lower) {
                let target = if let Some(&callee_local_id) =
                    local_method_ids.get(&NormName::intern(field.as_str()))
                {
                    CallTarget::Local { callee_local_id }
                } else {
                    tracing::debug!(
                        method_name = field.as_str(),
                        "Unresolved this-object method call in call graph extraction"
                    );
                    CallTarget::ThisObjectMethod { method_name: field.clone() }
                };
                FieldCalleeOutcome::Edge(CallEdge {
                    caller,
                    target,
                    kind: EdgeKind::DirectLocal,
                    range,
                })
            } else if let Some(resolved_module) = common_bindings.resolve(field_base) {
                // A receiver bound to `ОбщегоНазначения.ОбщийМодуль("Имя")` is the named
                // common module, not the (meaningless) variable name it is held in.
                FieldCalleeOutcome::Edge(CallEdge {
                    caller,
                    target: CallTarget::QualifiedModule {
                        module_name: resolved_module.clone(),
                        method_name: field.clone(),
                    },
                    kind: EdgeKind::DirectQualifiedModule,
                    range,
                })
            } else {
                // Defer to `classify_global_reads` so a parameter, local variable, or
                // module `Перем` that shadows a common module name emits `DynamicMethod`
                // rather than fabricating a `QualifiedModule` edge.
                FieldCalleeOutcome::DeferredCommonModule {
                    owner_expr: ExprId::from_idx(field_base),
                    owner_name: module_name,
                    module_name: module_name.clone(),
                }
            }
        }
        Expr::Field { base: inner_base, field: inner_field } => {
            let inner = body.expr_idx(*inner_base);
            if is_register_records(inner) {
                return FieldCalleeOutcome::Edge(CallEdge {
                    caller,
                    target: CallTarget::RegisterMovement { register_name: inner_field.clone() },
                    kind: EdgeKind::RegisterMovement,
                    range,
                });
            }
            if let Expr::Path(mdo_type_name) = inner {
                let target = if let Some(manager_type) =
                    ManagerType::from_name(mdo_type_name.as_str())
                {
                    CallTarget::ManagerAccess {
                        manager_type,
                        object_name: inner_field.clone(),
                        method_name: Some(field.clone()),
                        collection_name: None,
                    }
                } else {
                    CallTarget::DynamicMethod { method_name: field.clone(), bare_receiver: false }
                };
                FieldCalleeOutcome::Edge(CallEdge {
                    caller,
                    target,
                    kind: EdgeKind::DirectQualifiedModule,
                    range,
                })
            } else {
                FieldCalleeOutcome::Unhandled
            }
        }
        Expr::Index { base, index } => {
            if is_register_records(body.expr_idx(*base)) {
                if let Some(register_name) = extract_literal_register_name(body, *index) {
                    return FieldCalleeOutcome::Edge(CallEdge {
                        caller,
                        target: CallTarget::RegisterMovement { register_name },
                        kind: EdgeKind::RegisterMovement,
                        range,
                    });
                }
            }
            FieldCalleeOutcome::Unhandled
        }
        _ => FieldCalleeOutcome::Unhandled,
    }
}

pub(super) fn resolve_inline_common_module_calls(
    body: &Body,
    caller: CallerId,
    method_env: crate::common_module_ref::EnvScope,
    module_var_scopes: &FxHashMap<NormName, crate::common_module_ref::EnvScope>,
    inline_cm_calls: Vec<DeferredCommonModuleCall<'_>>,
    call_edges: &mut Vec<CallEdge>,
) {
    if inline_cm_calls.is_empty() {
        return;
    }
    let states = crate::common_module_ref::classify_global_reads(
        body,
        method_env,
        module_var_scopes,
        inline_cm_calls.iter().map(|c| (c.owner_expr, c.owner_name)),
    );
    for call in inline_cm_calls {
        let target = match states.get(&call.owner_expr).copied() {
            Some(crate::common_module_ref::GlobalReadState::Dead) => continue,
            Some(crate::common_module_ref::GlobalReadState::LiveShadowed) => {
                CallTarget::DynamicMethod {
                    method_name: call.method_name,
                    bare_receiver: call.bare_receiver,
                }
            }
            Some(crate::common_module_ref::GlobalReadState::LiveUnshadowed) | None => {
                CallTarget::QualifiedModule {
                    module_name: call.module_name,
                    method_name: call.method_name,
                }
            }
        };
        call_edges.push(CallEdge {
            caller,
            target,
            kind: EdgeKind::DirectQualifiedModule,
            range: call.range,
        });
    }
}

fn extract_literal_register_name(body: &Body, idx: ExprIdx) -> Option<Name> {
    match body.expr_idx(idx) {
        Expr::Literal(Literal::String(s)) => Some(Name::new(s)),
        Expr::Field { base, field } if is_name_property(field) => {
            let Expr::Field { base: coll_base, field: register_name } = body.expr_idx(*base) else {
                return None;
            };
            let Expr::Field { base: meta_base, field: collection } = body.expr_idx(*coll_base)
            else {
                return None;
            };
            let is_register_collection =
                ManagerType::from_name(collection.as_str()).is_some_and(ManagerType::is_register);
            (is_register_collection && is_metadata_root(body.expr_idx(*meta_base)))
                .then(|| register_name.clone())
        }
        _ => None,
    }
}

fn is_name_property(field: &Name) -> bool {
    let lower = field.as_str().fold_lower();
    lower == "имя" || lower == "name"
}

fn is_metadata_root(expr: &Expr) -> bool {
    matches!(expr, Expr::Path(name) if {
        let lower = name.as_str().fold_lower();
        lower == "метаданные" || lower == "metadata"
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualifiedModuleCall {
    pub module_name: Name,
    pub method_name: Name,
    pub range: cfg_types::LocalRange,
}

/// Pre-merged shadowing scopes for a module's `Перем` declarations and implicit
/// metadata members, built once per file and shared across every body check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleMemberShadowScopes {
    module_scopes: VarScopeMap,
    form_scopes: Option<VarScopeMap>,
}

impl ModuleMemberShadowScopes {
    pub fn build(
        module_var_scopes: &VarScopeMap,
        module_metadata: Option<&crate::ModuleMetadata>,
    ) -> Self {
        let (module_scopes, form_scopes) =
            merge_implicit_member_shadows(module_var_scopes, module_metadata);
        Self { module_scopes: module_scopes.into_owned(), form_scopes }
    }

    fn for_body(&self, no_context: bool) -> &VarScopeMap {
        match &self.form_scopes {
            Some(form_scopes) if !no_context => form_scopes,
            _ => &self.module_scopes,
        }
    }
}

/// Whether `body` contains any `Expr::Call` whose callee is an `Expr::Field`.
pub fn body_has_field_call(body: &Body) -> bool {
    body.exprs_iter().any(|(_, expr)| {
        matches!(expr, Expr::Call { callee, .. } if matches!(body.expr_idx(*callee), Expr::Field { .. }))
    })
}

/// Extract direct qualified common-module calls from a single lowered body using
/// pre-built module shadowing scopes, reusing the same binding and shadowing
/// rules as [`extract_call_summary`] without depending on the full `ModuleInterface`.
pub fn extract_body_qualified_module_calls(
    body: &Body,
    source_map: &crate::body::BodySourceMap,
    owner_decl: Option<&crate::MethodDecl>,
    shadow_scopes: &ModuleMemberShadowScopes,
) -> Vec<QualifiedModuleCall> {
    use crate::common_module_ref::EnvScope;

    let caller = match owner_decl {
        Some(decl) => CallerId::Method(decl.id.local_id),
        None => CallerId::ModuleCode,
    };
    let method_env =
        owner_decl.map_or_else(EnvScope::all, |d| EnvScope::from_mode_envs(d.preproc_modes));
    let dead_exprs = DeadExprFilter::new(body, method_env);

    let no_context = owner_decl.is_some_and(|decl| {
        decl.directives.iter().any(|kind| {
            matches!(
                kind,
                crate::item_tree::AnnotationKind::AtServerNoContext
                    | crate::item_tree::AnnotationKind::AtClientAtServerNoContext
            )
        })
    });
    let member_scopes = shadow_scopes.for_body(no_context);

    let common_bindings =
        crate::common_module_ref::CommonModuleBindings::for_body(body, method_env, member_scopes);
    let empty_locals: FxHashMap<NormName, MethodKey> = FxHashMap::default();
    let field_ctx = FieldCallCtx {
        body,
        caller,
        local_method_ids: &empty_locals,
        common_bindings: &common_bindings,
    };

    let mut call_edges = Vec::new();
    let mut inline_cm_calls = Vec::new();

    for (expr_id, expr) in body.exprs_iter() {
        if dead_exprs.is_dead(expr_id) {
            continue;
        }
        let Expr::Call { callee, .. } = expr else { continue };
        let Expr::Field { base: field_base, field } = body.expr_idx(*callee) else { continue };
        let Some(range) = source_map.expr_range(expr_id) else { continue };
        push_field_call_edge(
            &field_ctx,
            *field_base,
            field,
            range.in_root(),
            &mut call_edges,
            &mut inline_cm_calls,
        );
    }

    resolve_inline_common_module_calls(
        body,
        caller,
        method_env,
        member_scopes,
        inline_cm_calls,
        &mut call_edges,
    );

    call_edges
        .into_iter()
        .filter_map(|edge| {
            if edge.kind != EdgeKind::DirectQualifiedModule {
                return None;
            }
            match edge.target {
                CallTarget::QualifiedModule { module_name, method_name } => {
                    Some(QualifiedModuleCall {
                        module_name,
                        method_name,
                        range: cfg_types::LocalRange::of_detached_node(edge.range),
                    })
                }
                _ => None,
            }
        })
        .collect()
}
