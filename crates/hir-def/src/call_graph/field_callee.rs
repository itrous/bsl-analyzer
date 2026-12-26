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

pub(super) fn field_callee_to_edge(
    body: &Body,
    caller: CallerId,
    field_base: ExprIdx,
    field: &Name,
    range: TextRange,
    local_method_ids: &FxHashMap<NormName, MethodKey>,
    common_bindings: &crate::common_module_ref::CommonModuleBindings,
) -> Option<CallEdge> {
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
                Some(CallEdge { caller, target, kind: EdgeKind::DirectLocal, range })
            } else {
                // A receiver bound to `ОбщегоНазначения.ОбщийМодуль("Имя")` is the named
                // common module, not the (meaningless) variable name it is held in.
                let resolved_module = common_bindings.resolve(field_base).unwrap_or(module_name);
                Some(CallEdge {
                    caller,
                    target: CallTarget::QualifiedModule {
                        module_name: resolved_module.clone(),
                        method_name: field.clone(),
                    },
                    kind: EdgeKind::DirectQualifiedModule,
                    range,
                })
            }
        }
        Expr::Field { base: inner_base, field: inner_field } => {
            let inner = body.expr_idx(*inner_base);
            if is_register_records(inner) {
                return Some(CallEdge {
                    caller,
                    target: CallTarget::RegisterMovement { register_name: inner_field.clone() },
                    kind: EdgeKind::RegisterMovement,
                    range,
                });
            }
            if let Expr::Path(mdo_type_name) = inner {
                let target =
                    if let Some(manager_type) = ManagerType::from_name(mdo_type_name.as_str()) {
                        CallTarget::ManagerAccess {
                            manager_type,
                            object_name: inner_field.clone(),
                            method_name: Some(field.clone()),
                            collection_name: None,
                        }
                    } else {
                        CallTarget::DynamicMethod { method_name: field.clone() }
                    };
                Some(CallEdge { caller, target, kind: EdgeKind::DirectQualifiedModule, range })
            } else {
                None
            }
        }
        Expr::Index { base, index } => {
            if is_register_records(body.expr_idx(*base)) {
                if let Some(register_name) = extract_literal_register_name(body, *index) {
                    return Some(CallEdge {
                        caller,
                        target: CallTarget::RegisterMovement { register_name },
                        kind: EdgeKind::RegisterMovement,
                        range,
                    });
                }
            }
            None
        }
        _ => None,
    }
}

pub(super) fn resolve_inline_common_module_calls(
    body: &Body,
    caller: CallerId,
    method_env: crate::common_module_ref::EnvScope,
    module_var_scopes: &FxHashMap<NormName, crate::common_module_ref::EnvScope>,
    inline_cm_calls: Vec<(ExprId, &Name, Name, Name, TextRange)>,
    call_edges: &mut Vec<CallEdge>,
) {
    if inline_cm_calls.is_empty() {
        return;
    }
    let states = crate::common_module_ref::classify_global_reads(
        body,
        method_env,
        module_var_scopes,
        inline_cm_calls.iter().map(|&(owner_expr, owner_name, ..)| (owner_expr, owner_name)),
    );
    for (owner_expr, _, module_name, method_name, range) in inline_cm_calls {
        let target = match states.get(&owner_expr).copied() {
            Some(crate::common_module_ref::GlobalReadState::Dead) => continue,
            Some(crate::common_module_ref::GlobalReadState::LiveShadowed) => {
                CallTarget::DynamicMethod { method_name }
            }
            Some(crate::common_module_ref::GlobalReadState::LiveUnshadowed) | None => {
                CallTarget::QualifiedModule { module_name, method_name }
            }
        };
        call_edges.push(CallEdge { caller, target, kind: EdgeKind::DirectQualifiedModule, range });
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
