use super::*;

pub fn infer_owner(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
) -> InferOwnerResult {
    match owner {
        DefWithBodyId::Method(local_id) => {
            let module_id = hir_def::ModuleId { file_id };
            let method_id = hir_def::MethodId { module: module_id, local_id };
            let method_input = MethodIdInput::new(db, method_id);
            InferOwnerResult::Method(db.infer_method(method_input))
        }
        DefWithBodyId::ModuleCode => InferOwnerResult::ModuleCode(db.infer_module_code(file_id)),
    }
}

/// The ordinary body inference a notification projection needs. Query facts are
/// deferred because this projection does not consume them; reaching-definitions
/// reads run only when their complete solve fits the projection's shared budget.
/// When every constructor candidate in `owner` is static with unshadowed bare
/// receivers, [`InferenceContext::try_infer_notify_candidates_fast`] resolves
/// those candidates directly without inferring unrelated statements or triggering
/// cross-module callee inference.
pub(crate) fn infer_owner_for_notify(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    body: &Body,
    candidate_exprs: &[ExprId],
    work_limit: usize,
) -> InferOwnerResult {
    let mut ctx = match owner {
        DefWithBodyId::Method(local_id) => {
            let method = hir_def::MethodId { module: hir_def::ModuleId { file_id }, local_id };
            let input = MethodIdInput::new(db, method);
            InferenceContext::new_for_method(db, input, db.method_body_ref(input))
        }
        DefWithBodyId::ModuleCode => {
            let lower =
                hir_def::queries::module_code_lower_query(db, FileIdInput::new(db, file_id));
            if lower.body.expr_count() == body.expr_count()
                && lower.body.stmt_count() == body.stmt_count()
            {
                InferenceContext::new_for_module_code(db, file_id, &lower.body)
            } else {
                InferenceContext::new_for_module_code(db, file_id, &Arc::new(body.clone()))
            }
        }
    };
    ctx.defer_query_facts();
    ctx.defer_reaching_definitions_with_limit(work_limit);
    if !ctx.try_infer_notify_candidates_fast(candidate_exprs) {
        ctx.infer_all_without_definite_init();
    }
    finish_owner_inference(owner, ctx.finish())
}

/// How often a deferred reaching-definitions solve checks for cancellation.
pub(super) const DEFERRED_REACHING_DEFS_CANCEL_INTERVAL: usize = 128;

/// Charges one deferred-solve payment. A payment larger than the remaining
/// allowance is refused without spending anything; accepted work reaches the
/// cancellation check as soon as the interval is crossed, including a large
/// prepayment for an index or suffix-table allocation.
pub(super) fn charge_deferred_reaching_defs(
    remaining: &Cell<usize>,
    spent: &Cell<usize>,
    since_cancel: &Cell<usize>,
    work: usize,
    cancel: &mut dyn FnMut(),
) -> bool {
    let available = remaining.get();
    if work > available {
        return false;
    }
    remaining.set(available - work);
    spent.set(spent.get().saturating_add(work));
    let since = since_cancel.get().saturating_add(work);
    since_cancel.set(since % DEFERRED_REACHING_DEFS_CANCEL_INTERVAL);
    if since >= DEFERRED_REACHING_DEFS_CANCEL_INTERVAL {
        cancel();
    }
    true
}

/// Callee identities whose bare calls resolve to the platform's global callable surface.
/// Variables keep BSL's separate value namespace; callable shadows and unread global
/// surfaces prevent a proof. The optional routes select the same bodies as inference.
pub fn unshadowed_platform_global_calls<'db>(
    db: &'db dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    effective: Option<EffectiveModuleId<'db>>,
    weaving: Option<hir_def::weaving::WeavingModuleId<'db>>,
) -> FxHashSet<ExprId> {
    routed_inference_context(db, file_id, owner, effective, weaving)
        .map(|mut context| context.proven_platform_global_calls())
        .unwrap_or_default()
}

/// The names among `names` that a declaration of the module (or its paired base module in an
/// extension), of the global context, or of the implicit receiver takes over from the platform,
/// or cannot be proven platform-owned due to unread surfaces or torn preprocessor headers.
pub(crate) fn shadowed_call_names(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    paired_base: Option<hir_def::ModuleId>,
    names: &[Name],
) -> Vec<Name> {
    if names.is_empty() {
        return Vec::new();
    }
    let mut context = if let Some(base) = paired_base {
        let ext_method = match owner {
            DefWithBodyId::Method(local_id) => {
                let method = hir_def::MethodId { module: hir_def::ModuleId { file_id }, local_id };
                db.interface_method(method).map(|_| MethodIdInput::new(db, method))
            }
            DefWithBodyId::ModuleCode => None,
        };
        let body = if let Some(input) = ext_method {
            Arc::clone(db.method_body_ref(input))
        } else {
            let lower =
                hir_def::queries::module_code_lower_query(db, FileIdInput::new(db, file_id));
            Arc::clone(&lower.body)
        };
        let ctx_owner = if ext_method.is_some() { owner } else { DefWithBodyId::ModuleCode };
        InferenceContext::new_weaving(db, file_id, base, ctx_owner, &body)
    } else {
        match owner {
            DefWithBodyId::Method(local_id) => {
                let method = hir_def::MethodId { module: hir_def::ModuleId { file_id }, local_id };
                if db.interface_method(method).is_none() {
                    return Vec::new();
                }
                let input = MethodIdInput::new(db, method);
                InferenceContext::new_for_method(db, input, db.method_body_ref(input))
            }
            DefWithBodyId::ModuleCode => {
                let lower =
                    hir_def::queries::module_code_lower_query(db, FileIdInput::new(db, file_id));
                InferenceContext::new_for_module_code(db, file_id, &lower.body)
            }
        }
    };
    names.iter().filter(|name| context.is_guard_call_shadowed(name)).cloned().collect()
}

/// Possible execution environments of `owner` in `file_id`, along with the environments
/// compatible with `Сервер = true` and `Сервер = false` respectively (constrained by any
/// module-level `#Если` enclosing `owner`).
pub fn owner_possible_env_modes(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
) -> (
    Option<hir_def::execution_env::EnvFlags>,
    hir_def::execution_env::EnvFlags,
    hir_def::execution_env::EnvFlags,
) {
    InferenceContext::owner_possible_env_modes_for(db, file_id, None, owner)
}

/// Possible desktop and mobile compilation modes of `owner` in `file_id`, narrowed
/// by module metadata, compilation directives, and enclosing `#Если` conditions.
pub fn owner_compilation_modes(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
) -> hir_def::execution_env::CompilationModes {
    InferenceContext::owner_compilation_modes_for(db, file_id, None, owner).1
}

#[salsa::tracked(lru = 256, heap_size = heap_estimate::inference_result_heap, returns(clone))]
pub fn infer_query<'db>(
    db: &'db dyn HirDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<InferenceResult> {
    let file_id = file_id_input.file_id(db);
    let _p = tracing::info_span!("infer_query", ?file_id).entered();

    let module_id = hir_def::ModuleId { file_id };
    let module_bodies = db.module_bodies_ref(module_id);

    let mut result = InferenceResult::default();

    let fold_body = |result: &mut InferenceResult, body_result: &BodyInferenceResult| {
        let owner = body_result.owner;
        result.expr_types_by_body.insert(owner, body_result.expr_types.clone());
        result.binding_types_by_body.insert(owner, body_result.binding_types.clone());
        result.var_types.extend(body_result.var_types.iter().map(|(k, v)| (k.clone(), *v)));
        result.implicit_locals_by_body.insert(owner, body_result.implicit_locals.clone());
        result.diagnostics.extend(body_result.diagnostics.iter().map(|d| (owner, d.clone())));
        result.call_arg_bindings.extend(body_result.call_arg_bindings.iter().cloned());
        result.query_facts_by_body.insert(owner, body_result.query_facts.clone());
    };

    let fold_module_code = |result: &mut InferenceResult,
                            module_code: &ModuleCodeInferenceResult| {
        let owner = module_code.owner;
        result.expr_types_by_body.insert(owner, module_code.expr_types.clone());
        result.binding_types_by_body.insert(owner, module_code.binding_types.clone());
        result.var_types.extend(module_code.var_types.iter().map(|(k, v)| (k.clone(), *v)));
        result.implicit_locals_by_body.insert(owner, module_code.implicit_locals.clone());
        result.diagnostics.extend(module_code.diagnostics.iter().map(|d| (owner, d.clone())));
        result.call_arg_bindings.extend(module_code.call_arg_bindings.iter().cloned());
        result.query_facts_by_body.insert(owner, module_code.query_facts.clone());
    };

    {
        let _bspan = tracing::info_span!("infer_query.body", kind = "module_code").entered();
        let module_code = db.infer_module_code_ref(file_id);
        fold_module_code(&mut result, module_code);
    }

    for (local_id, _body) in module_bodies.iter_bodies() {
        let _bspan = tracing::info_span!("infer_query.body", kind = "method").entered();
        let method_id = hir_def::MethodId { module: module_id, local_id };
        let method_input = MethodIdInput::new(db, method_id);
        let body_result = db.infer_method_ref(method_input);
        fold_body(&mut result, body_result);
    }

    info!(
        "type inference complete: {} bodies, {} var types, {} diagnostics",
        result.expr_types_by_body.len(),
        result.var_types.len(),
        result.diagnostics.len()
    );

    Arc::new(result)
}

/// Inference over the *effective* module of an `&ИзменениеИКонтроль` extension/base
/// pair. Mirrors [`infer_query`] but runs every body inline through
/// [`InferenceContext::new_effective`] — same-module method/variable lookups resolve
/// against the effective symbol tree (so `#Вставка` code sees base siblings), while
/// metadata / cross-module context belongs to the compiling extension. It deliberately does NOT
/// reuse `infer_method` / `infer_module_code`: those key on `ModuleId{base_file}` and
/// would collide with the base module's own cached inference.
#[salsa::tracked(lru = 256, heap_size = heap_estimate::inference_result_heap, returns(clone))]
pub fn infer_effective<'db>(
    db: &'db dyn HirDatabase,
    eid: EffectiveModuleId<'db>,
) -> Arc<InferenceResult> {
    let base_file = eid.base_file(db);
    let ext_file = eid.ext_file(db);
    let _p = tracing::info_span!("infer_effective", ?base_file, ?ext_file).entered();

    let module_bodies = hir_def::effective_module::module_bodies_effective(db, eid);
    let interface = hir_def::effective_module::module_interface_effective(db, eid);

    // Only the `&ИзменениеИКонтроль` methods actually differ from the base module; every other
    // body is copied verbatim. A copied body's diagnostics are dropped by the orchestrator's
    // `#Вставка` remap, and its effective return equals the base return (identical body +
    // base-keyed sibling resolution), so `effective_returns` would hold exactly the value the
    // base fallback already yields for it. Restricting the returns pass and the fold of inferred
    // facts to the changed methods is therefore output-identical. The query facts are the one
    // exception: a loop in `#Вставка` reaches a query through a copied body too, in the same
    // logical module.
    let changed_ids = effective_changed_methods(db, eid);

    // Pass 1: infer each CHANGED method body once to capture its EFFECTIVE return type. A bare
    // same-module call to a `&ИзменениеИКонтроль` target must see its changed body's
    // return, not the base body's. Module code has no return, so only methods contribute.
    // This resolves one level of method→method return dependency; deeper chains keep the
    // base inference's same pragmatic bound (no panic, no infinite loop).
    let effective_returns = effective_method_returns(db, eid);

    // Pass 2: re-infer every body with the effective returns threaded in; these results are
    // authoritative (a changed method's call-expr types and diagnostics are now correct).
    let mut result = InferenceResult::default();

    let fold_body = |result: &mut InferenceResult, body_result: &BodyInferenceResult| {
        let owner = body_result.owner;
        result.expr_types_by_body.insert(owner, body_result.expr_types.clone());
        result.binding_types_by_body.insert(owner, body_result.binding_types.clone());
        result.var_types.extend(body_result.var_types.iter().map(|(k, v)| (k.clone(), *v)));
        result.implicit_locals_by_body.insert(owner, body_result.implicit_locals.clone());
        result.diagnostics.extend(body_result.diagnostics.iter().map(|d| (owner, d.clone())));
        result.call_arg_bindings.extend(body_result.call_arg_bindings.iter().cloned());
        result.query_facts_by_body.insert(owner, body_result.query_facts.clone());
    };

    if let Some(body) = module_bodies.module_code() {
        let mut ctx = InferenceContext::new_effective(
            db,
            base_file,
            None,
            interface.clone(),
            DefWithBodyId::ModuleCode,
            &Arc::new(body.clone()),
        );
        ctx.set_local_effective_returns(Arc::clone(&effective_returns));
        ctx.apply_routed_env(effective_body_env(db, eid, DefWithBodyId::ModuleCode));
        ctx.infer_all();
        fold_body(&mut result, &ctx.finish());
    }

    for (local_id, body) in module_bodies.iter_bodies() {
        let changed = changed_ids.contains(&local_id);
        let owner = DefWithBodyId::Method(local_id);
        let mut ctx = InferenceContext::new_effective(
            db,
            base_file,
            changed.then_some(ext_file),
            interface.clone(),
            owner,
            &Arc::new(body.clone()),
        );
        ctx.set_local_effective_returns(Arc::clone(&effective_returns));
        ctx.apply_routed_env(effective_body_env(db, eid, owner));
        ctx.infer_all();
        let body_result = ctx.finish();
        if changed {
            fold_body(&mut result, &body_result);
        } else {
            result.query_facts_by_body.insert(owner, body_result.query_facts);
        }
    }

    Arc::new(result)
}

/// The `&ИзменениеИКонтроль` methods the effective module actually changes. Extracted so
/// effective inference and the effective notification projection agree on which bodies
/// run in the extension's context.
#[salsa::tracked(lru = 256, returns(clone))]
pub fn effective_changed_methods<'db>(
    db: &'db dyn HirDatabase,
    eid: EffectiveModuleId<'db>,
) -> Arc<FxHashSet<hir_def::MethodKey>> {
    Arc::new(hir_def::effective_module::changed_method_keys(db, eid))
}

/// The changed methods' effective return types. Shared by [`infer_effective`] and the
/// effective notification projection so the first pass is reasoned about once.
#[salsa::tracked(lru = 256, returns(clone))]
pub fn effective_method_returns<'db>(
    db: &'db dyn HirDatabase,
    eid: EffectiveModuleId<'db>,
) -> Arc<FxHashMap<hir_def::MethodKey, EffectiveReturn>> {
    effective_method_returns_with_query_facts(db, eid, false, 0)
}

pub(super) fn effective_method_returns_with_query_facts<'db>(
    db: &'db dyn HirDatabase,
    eid: EffectiveModuleId<'db>,
    defer_query_facts: bool,
    work_limit: usize,
) -> Arc<FxHashMap<hir_def::MethodKey, EffectiveReturn>> {
    effective_method_returns_and_incompleteness(db, eid, defer_query_facts, work_limit).0
}

// shortcut: single pass over changed methods only (matching the base one-level return bound);
// propagating open results across unchanged wrappers and changed-body recursion is tracked in #1225.
pub(super) fn effective_method_returns_and_incompleteness<'db>(
    db: &'db dyn HirDatabase,
    eid: EffectiveModuleId<'db>,
    defer_query_facts: bool,
    work_limit: usize,
) -> (Arc<FxHashMap<hir_def::MethodKey, EffectiveReturn>>, bool, usize) {
    let base_file = eid.base_file(db);
    let ext_file = eid.ext_file(db);
    let base_module = hir_def::ModuleId::new(base_file);
    let bodies = hir_def::effective_module::module_bodies_effective(db, eid);
    let interface = hir_def::effective_module::module_interface_effective(db, eid);
    let changed = effective_changed_methods(db, eid);
    let mut returns = FxHashMap::default();
    let mut incomplete = false;
    let mut spent = 0usize;
    let mut remaining = work_limit;
    for (local_id, body) in bodies.iter_bodies() {
        if !changed.contains(&local_id) {
            continue;
        }
        let mut ctx = InferenceContext::new_effective(
            db,
            base_file,
            Some(ext_file),
            interface.clone(),
            DefWithBodyId::Method(local_id),
            &Arc::new(body.clone()),
        );
        if defer_query_facts {
            ctx.defer_query_facts();
            ctx.defer_reaching_definitions_with_limit(remaining);
        }
        ctx.infer_all();
        let result = ctx.finish();
        incomplete |= result.reaching_defs_incomplete;
        spent = spent.saturating_add(result.reaching_defs_work_spent);
        remaining = remaining.saturating_sub(result.reaching_defs_work_spent);
        let ty = body_return_type(db, &result);
        let method_id = hir_def::MethodId { module: base_module, local_id };
        let open = result.open_result
            && !crate::method_resolution::documented_return_decides(db, method_id);
        if ty != db.unknown() || open {
            returns.insert(local_id, EffectiveReturn { ty, open });
        }
    }
    (Arc::new(returns), incomplete, spent)
}

/// Inference for one effective body with the shared return threading applied. Projections
/// that need per-body facts [`infer_effective`] folds away read it, so no consumer
/// re-derives the effective context.
pub fn infer_effective_owner(
    db: &dyn HirDatabase,
    eid: EffectiveModuleId<'_>,
    owner: DefWithBodyId,
    body: &Body,
) -> InferOwnerResult {
    infer_effective_owner_with_query_facts(db, eid, owner, body, false, 0)
}

/// The effective body inference a notification projection needs. Query facts are
/// deferred because they would solve reaching definitions outside the projection's
/// budget; the result marks them incomplete. Ordinary inference keeps the full path.
pub(crate) fn infer_effective_owner_for_notify(
    db: &dyn HirDatabase,
    eid: EffectiveModuleId<'_>,
    owner: DefWithBodyId,
    body: &Body,
    work_limit: usize,
) -> InferOwnerResult {
    infer_effective_owner_with_query_facts(db, eid, owner, body, true, work_limit)
}

pub(super) fn infer_effective_owner_with_query_facts(
    db: &dyn HirDatabase,
    eid: EffectiveModuleId<'_>,
    owner: DefWithBodyId,
    body: &Body,
    defer_query_facts: bool,
    work_limit: usize,
) -> InferOwnerResult {
    let base_file = eid.base_file(db);
    let ext_file = eid.ext_file(db);
    let changed = effective_changed_methods(db, eid);
    let ext = match owner {
        DefWithBodyId::Method(local_id) if changed.contains(&local_id) => Some(ext_file),
        _ => None,
    };
    let interface = hir_def::effective_module::module_interface_effective(db, eid);
    let mut ctx = InferenceContext::new_effective(
        db,
        base_file,
        ext,
        interface,
        owner,
        &Arc::new(body.clone()),
    );
    let (returns, returns_incomplete, returns_spent) = if defer_query_facts {
        effective_method_returns_and_incompleteness(db, eid, true, work_limit)
    } else {
        (effective_method_returns(db, eid), false, 0)
    };
    ctx.set_local_effective_returns(returns);
    ctx.apply_routed_env(effective_body_env(db, eid, owner));
    if defer_query_facts {
        ctx.defer_query_facts();
        ctx.defer_reaching_definitions_with_limit(work_limit.saturating_sub(returns_spent));
        ctx.account_reaching_defs_work(returns_spent, returns_incomplete);
    }
    ctx.infer_all();
    finish_owner_inference(owner, ctx.finish())
}

pub(super) fn finish_owner_inference(
    owner: DefWithBodyId,
    result: BodyInferenceResult,
) -> InferOwnerResult {
    match owner {
        DefWithBodyId::Method(_) => InferOwnerResult::Method(Arc::new(result)),
        DefWithBodyId::ModuleCode => {
            InferOwnerResult::ModuleCode(Arc::new(ModuleCodeInferenceResult::from_body(result)))
        }
    }
}

/// The `ПродолжитьВызов` facts of a weaving extension module: the base method return and
/// arity per interceptor, plus every recognized interception by the extension method's
/// local id. Built in one pass over the module's methods and shared by [`infer_weaving`]
/// and the weaving notification projection, whose per-body environment reads the index
/// instead of rescanning the declarations.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct WeavingProceedFacts {
    pub(crate) returns: FxHashMap<hir_def::MethodKey, TypeId>,
    pub(crate) arities: FxHashMap<hir_def::MethodKey, (usize, usize)>,
    pub(crate) interceptions: FxHashMap<hir_def::MethodKey, Interception>,
    /// The base method each around interceptor wraps. A notify projection computes
    /// its return later, against the projection's shared remaining budget.
    pub(crate) base_methods: FxHashMap<hir_def::MethodKey, hir_def::MethodId>,
}

#[salsa::tracked(lru = 256, returns(clone))]
pub(crate) fn weaving_proceed_facts<'db>(
    db: &'db dyn HirDatabase,
    wid: WeavingModuleId<'db>,
) -> Arc<WeavingProceedFacts> {
    weaving_proceed_facts_impl(db, wid, false)
}

#[salsa::tracked(lru = 256, returns(clone))]
pub(crate) fn weaving_proceed_facts_for_notify<'db>(
    db: &'db dyn HirDatabase,
    wid: WeavingModuleId<'db>,
) -> Arc<WeavingProceedFacts> {
    weaving_proceed_facts_impl(db, wid, true)
}

pub(super) fn weaving_proceed_facts_impl<'db>(
    db: &'db dyn HirDatabase,
    wid: WeavingModuleId<'db>,
    defer_inference: bool,
) -> Arc<WeavingProceedFacts> {
    let ext_file = wid.ext_file(db);
    let base_module = hir_def::ModuleId::new(wid.base_file(db));
    let ext_module = hir_def::ModuleId::new(ext_file);
    let ext_symbols = db.symbol_tree_ref(ext_module);
    let base_symbols = db.symbol_tree_ref(base_module);
    let ext_parse = db.parse(ext_file);
    let mut facts = WeavingProceedFacts::default();
    for method in ext_symbols.methods() {
        let Some(node) = method.syntax_node(&ext_parse) else {
            continue;
        };
        let Some(interception) = hir_def::weaving::interceptor_target(&node) else {
            continue;
        };
        facts.interceptions.insert(method.id.local_id, interception.clone());
        if interception.kind != hir_def::weaving::InterceptionKind::Around {
            continue;
        }
        let Some(base_method) = base_symbols.find_method(&Name::new(&interception.target)) else {
            continue;
        };
        facts.base_methods.insert(method.id.local_id, base_method.id);
        // `required` mirrors `FunctionSignature::required_count`: one past the last
        // non-defaulted parameter (defaults are trailing in well-formed BSL).
        let total = base_method.params.len();
        let required = base_method.params.iter().rposition(|p| !p.has_default).map_or(0, |i| i + 1);
        facts.arities.insert(method.id.local_id, (required, total));

        if defer_inference || crate::method_graph::return_type_depth_exceeded() {
            continue;
        }
        let base_input = hir_def::MethodIdInput::new(db, base_method.id);
        let ret = crate::method_graph::method_return_type_query(db, base_input);
        if ret != db.unknown() && ret != db.undefined() {
            facts.returns.insert(method.id.local_id, ret);
        }
    }
    Arc::new(facts)
}

/// A base method's return type for a notify projection: its ordinary inference
/// would run the reaching-definitions solve the projection is metering, so this
/// runs a context that defers both query facts and reaching definitions.
pub(super) fn method_return_type_with_deferred_inference(
    db: &dyn HirDatabase,
    method: MethodIdInput<'_>,
    work_limit: usize,
) -> (TypeId, bool, usize) {
    let body = db.method_body_ref(method);
    let mut ctx = InferenceContext::new_for_method(db, method, body);
    ctx.defer_query_facts();
    ctx.defer_reaching_definitions_with_limit(work_limit);
    ctx.infer_all();
    let result = ctx.finish();
    let incomplete = result.reaching_defs_incomplete;
    let spent = result.reaching_defs_work_spent;
    (body_return_type(db, &result), incomplete, spent)
}

/// Inference for one extension body under weaving, with the shared `ПродолжитьВызов`
/// facts applied. Read by projections that need the per-body facts `infer_weaving` folds
/// away.
pub fn infer_weaving_owner(
    db: &dyn HirDatabase,
    wid: WeavingModuleId<'_>,
    owner: DefWithBodyId,
    body: &Body,
) -> InferOwnerResult {
    infer_weaving_owner_with_query_facts(db, wid, owner, body, false, 0)
}

/// The weaving body inference a notification projection needs. See
/// [`infer_effective_owner_for_notify`] for why query facts are deferred.
pub(crate) fn infer_weaving_owner_for_notify(
    db: &dyn HirDatabase,
    wid: WeavingModuleId<'_>,
    owner: DefWithBodyId,
    body: &Body,
    work_limit: usize,
) -> InferOwnerResult {
    infer_weaving_owner_with_query_facts(db, wid, owner, body, true, work_limit)
}

pub(super) fn infer_weaving_owner_with_query_facts(
    db: &dyn HirDatabase,
    wid: WeavingModuleId<'_>,
    owner: DefWithBodyId,
    body: &Body,
    defer_query_facts: bool,
    work_limit: usize,
) -> InferOwnerResult {
    let ext_file = wid.ext_file(db);
    let base_module = hir_def::ModuleId::new(wid.base_file(db));
    let facts = if defer_query_facts {
        weaving_proceed_facts_for_notify(db, wid)
    } else {
        weaving_proceed_facts(db, wid)
    };

    let mut base_return = None;
    let mut base_incomplete = false;
    let mut base_spent = 0usize;
    if defer_query_facts {
        if let DefWithBodyId::Method(local_id) = owner {
            if let Some(&base_method) = facts.base_methods.get(&local_id) {
                let base_input = hir_def::MethodIdInput::new(db, base_method);
                let (ret, incomplete, spent) =
                    method_return_type_with_deferred_inference(db, base_input, work_limit);
                base_return = (ret != db.unknown() && ret != db.undefined()).then_some(ret);
                base_incomplete = incomplete;
                base_spent = spent;
            }
        }
    }

    let mut ctx =
        InferenceContext::new_weaving(db, ext_file, base_module, owner, &Arc::new(body.clone()));
    ctx.apply_routed_env(weaving_body_env(db, wid, &facts, owner));
    if defer_query_facts {
        ctx.defer_query_facts();
        ctx.defer_reaching_definitions_with_limit(work_limit.saturating_sub(base_spent));
        ctx.account_reaching_defs_work(base_spent, base_incomplete);
    }
    if let DefWithBodyId::Method(local_id) = owner {
        ctx.proceed_base = facts.base_methods.get(&local_id).copied();
        if let Some(ret) = base_return.or_else(|| facts.returns.get(&local_id).copied()) {
            ctx.set_proceed_return(ret);
        }
        if let Some(&(required, total)) = facts.arities.get(&local_id) {
            ctx.set_proceed_arity(required, total);
        }
    }
    ctx.infer_all();
    finish_owner_inference(owner, ctx.finish())
}

/// Whether a bare call name is the platform `ПродолжитьВызов` / `ProceedWithCall` global, the
/// call that re-enters the original base method from a `&Вместо` interceptor. Mirrors the
/// recognition in `hir_def::body::lower::expr` (which is private there), folding the name to
/// lower so the bilingual case-insensitive spellings match.
pub(super) fn is_proceed_with_call_name(name: &Name) -> bool {
    matches!(name.as_str().fold_lower().as_str(), "продолжитьвызов" | "proceedwithcall")
}

/// Inference over an extension module's OWN bodies under *weaving* (`&Вместо` /
/// `&Перед` / `&После`). Unlike [`infer_effective`] there is no text splice: the
/// extension module keeps its native text and is inferred through
/// [`InferenceContext::new_weaving`], so a bare same-module call that targets a base
/// method resolves via the base fallback (no spurious `UnresolvedMethodCall`) while
/// configuration / metadata context stays the extension file. Single pass — the
/// changed-return threading of effective inference is a later increment.
#[salsa::tracked(lru = 256, heap_size = heap_estimate::inference_result_heap, returns(clone))]
pub fn infer_weaving<'db>(
    db: &'db dyn HirDatabase,
    wid: hir_def::weaving::WeavingModuleId<'db>,
) -> Arc<InferenceResult> {
    let ext_file = wid.ext_file(db);
    let base_file = wid.base_file(db);
    let _p = tracing::info_span!("infer_weaving", ?ext_file, ?base_file).entered();

    let base_module = hir_def::ModuleId::new(base_file);
    let ext_module = hir_def::ModuleId::new(ext_file);
    let module_bodies = db.module_bodies_ref(ext_module);

    // A `&Вместо("M")` interceptor's body may call `ПродолжитьВызов(...)` to re-enter the
    // original base method `M`. The shared facts carry, per ext method `local_id`: (a) `M`'s
    // return type so the call types as `M`'s result, and (b) `M`'s arity `(required, total)` so
    // the call is validated as a call to `M`. `&Перед`/`&После` carry no `ПродолжитьВызов`, so
    // they are skipped. See [`weaving_proceed_facts`].
    let proceed = weaving_proceed_facts(db, wid);

    let mut result = InferenceResult::default();

    let fold_body = |result: &mut InferenceResult, body_result: &BodyInferenceResult| {
        let owner = body_result.owner;
        result.expr_types_by_body.insert(owner, body_result.expr_types.clone());
        result.binding_types_by_body.insert(owner, body_result.binding_types.clone());
        result.var_types.extend(body_result.var_types.iter().map(|(k, v)| (k.clone(), *v)));
        result.implicit_locals_by_body.insert(owner, body_result.implicit_locals.clone());
        result.diagnostics.extend(body_result.diagnostics.iter().map(|d| (owner, d.clone())));
        result.call_arg_bindings.extend(body_result.call_arg_bindings.iter().cloned());
        result.query_facts_by_body.insert(owner, body_result.query_facts.clone());
    };

    if let Some(body) = module_bodies.module_code() {
        let mut ctx = InferenceContext::new_weaving(
            db,
            ext_file,
            base_module,
            DefWithBodyId::ModuleCode,
            &Arc::new(body.clone()),
        );
        ctx.apply_routed_env(weaving_body_env(db, wid, &proceed, DefWithBodyId::ModuleCode));
        ctx.infer_all();
        fold_body(&mut result, &ctx.finish());
    }

    for (local_id, body) in module_bodies.iter_bodies() {
        let owner = DefWithBodyId::Method(local_id);
        let mut ctx = InferenceContext::new_weaving(
            db,
            ext_file,
            base_module,
            owner,
            &Arc::new(body.clone()),
        );
        ctx.apply_routed_env(weaving_body_env(db, wid, &proceed, owner));
        ctx.proceed_base = proceed.base_methods.get(&local_id).copied();
        if let Some(ret) = proceed.returns.get(&local_id) {
            ctx.set_proceed_return(*ret);
        }
        if let Some(&(required, total)) = proceed.arities.get(&local_id) {
            ctx.set_proceed_arity(required, total);
        }
        ctx.infer_all();
        fold_body(&mut result, &ctx.finish());
    }

    Arc::new(result)
}

/// A method body's inferred return type: the union of its non-`Unknown` return-expression
/// types (mirrors `method_graph::method_return_type_query`, reused here so effective
/// inference can capture a changed method's return without the base-keyed query).
pub(super) fn body_return_type(db: &dyn HirDatabase, body_result: &BodyInferenceResult) -> TypeId {
    let unknown = db.unknown();
    let tys: Vec<TypeId> = body_result
        .return_expr_ids
        .iter()
        .filter_map(|id| body_result.expr_types.get(id).copied())
        .filter(|t| *t != unknown)
        .collect();
    if tys.is_empty() {
        unknown
    } else {
        db.union(tys)
    }
}

#[salsa::tracked(lru = 1024, heap_size = heap_estimate::module_code_inference_result_heap, returns(ref))]
pub fn infer_module_code_query<'db>(
    db: &'db dyn HirDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<ModuleCodeInferenceResult> {
    let file_id = file_id_input.file_id(db);
    let _p = tracing::info_span!("infer_module_code_query", ?file_id).entered();

    let module_id = hir_def::ModuleId { file_id };
    let module_bodies = db.module_bodies_ref(module_id);

    let Some(body) = module_bodies.module_code_arc() else {
        return Arc::new(ModuleCodeInferenceResult::default());
    };

    let mut ctx = InferenceContext::new_for_module_code(db, file_id, body);
    ctx.infer_all();
    let body_result = ctx.finish();
    Arc::new(ModuleCodeInferenceResult::from_body(body_result))
}

pub fn type_of_expr_query(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    expr: ExprId,
) -> TypeId {
    infer_owner(db, file_id, owner).type_id_of_expr(expr).unwrap_or_else(|| db.unknown())
}

pub(crate) fn set_infer_lru_capacities(
    db: &mut dyn HirDatabase,
    file_cap: usize,
    module_code_cap: usize,
    aux_cap: usize,
) {
    infer_query::set_lru_capacity(db, file_cap);
    infer_effective::set_lru_capacity(db, file_cap);
    infer_weaving::set_lru_capacity(db, file_cap);
    infer_module_code_query::set_lru_capacity(db, module_code_cap);
    effective_changed_methods::set_lru_capacity(db, aux_cap);
    effective_method_returns::set_lru_capacity(db, aux_cap);
    module_variables::set_effective_module_variable_types_lru_capacity(db, aux_cap);
    weaving_proceed_facts::set_lru_capacity(db, aux_cap);
    weaving_proceed_facts_for_notify::set_lru_capacity(db, aux_cap);
}
