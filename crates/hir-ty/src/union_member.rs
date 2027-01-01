use std::sync::Arc;

use bsl_platform::MemberSurface;
use bsl_types::builders::Builders;
use bsl_types::kind::{TypeId, TypeKind};
use hir_def::body::Body;
use hir_def::effective_module::EffectiveModuleId;
use hir_def::execution_env::EnvFlags;
use hir_def::hir::{Expr, ExprIdx, StmtIdx};
use hir_def::resolver::Resolver;
use hir_def::weaving::WeavingModuleId;
use hir_def::{
    DefWithBodyId, ExprId, IdConversion, MethodId, MethodIdInput, ModuleId, Name, StmtId,
};
use rustc_hash::{FxHashMap, FxHashSet};
use vfs::FileId;

use crate::body_flow::BodyFlow;
use crate::db::HirDatabase;
use crate::infer::{
    closed_platform_type_candidate, platform_object_surface_is_closed, value_may_hold_open_result,
    InferOwnerResult,
};
use crate::narrow::{
    containing_expr_root, prefer_refined_base, refine_by_expr_guards, NarrowSolution,
};

/// A member access (method call or field read/write) on a union of known closed
/// types where the member exists on at least one variant and is proven absent on
/// at least one other variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnionMemberIssue {
    pub expr: ExprId,
    pub member_name: Name,
    pub is_field: bool,
    pub missing_arms: Vec<TypeId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArmMemberStatus {
    Present,
    Missing,
    /// Open or incomplete receiver surface — cannot prove absence of the member.
    Open,
}

/// Checks a single body (method or module-level code) for method calls and field
/// accesses on union types where the member is available only in a strict subset
/// of the known closed variants. Routes through an extension's effective or
/// weaving context when present.
///
/// Opt-in consumer: called only when `UnionMemberPartiallyAvailable` is enabled,
/// so default workspace sweeps incur zero cost.
pub fn union_member_issues<'db>(
    db: &'db dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    effective: Option<EffectiveModuleId<'db>>,
    weaving: Option<WeavingModuleId<'db>>,
) -> Vec<UnionMemberIssue> {
    let module_id = ModuleId::new(file_id);
    if let Some(eid) = effective {
        if eid.ext_file(db) != file_id {
            return Vec::new();
        }
        let bodies = hir_def::effective_module::module_bodies_effective(db, eid);
        let body = match owner {
            DefWithBodyId::Method(local_id) => {
                bodies.lower_result(local_id).map(|l| &l.result.body)
            }
            DefWithBodyId::ModuleCode => bodies.module_code_arc(),
        };
        let Some(body) = body else {
            return Vec::new();
        };
        let infer = crate::infer::infer_effective_owner(db, eid, owner, body);
        let flow = BodyFlow::detached(Arc::clone(body), matches!(owner, DefWithBodyId::Method(_)));
        return union_member_issues_for_body(
            db,
            file_id,
            module_id,
            owner,
            &flow,
            infer.dead_stmts(),
            infer.expr_types(),
            infer.open_result_calls(),
            Some(&infer),
            true,
        );
    }
    if let Some(wid) = weaving {
        if wid.ext_file(db) != file_id {
            return Vec::new();
        }
        let bodies = db.module_bodies_ref(module_id);
        let body = match owner {
            DefWithBodyId::Method(local_id) => {
                bodies.lower_result(local_id).map(|l| &l.result.body)
            }
            DefWithBodyId::ModuleCode => bodies.module_code_arc(),
        };
        let Some(body) = body else {
            return Vec::new();
        };
        let infer = crate::infer::infer_weaving_owner(db, wid, owner, body);
        let flow = match owner {
            DefWithBodyId::Method(local_id) => BodyFlow::for_method(
                db,
                MethodIdInput::new(db, MethodId { module: module_id, local_id }),
                body,
            ),
            DefWithBodyId::ModuleCode => BodyFlow::for_module_code(db, file_id, body),
        };
        return union_member_issues_for_body(
            db,
            file_id,
            module_id,
            owner,
            &flow,
            infer.dead_stmts(),
            infer.expr_types(),
            infer.open_result_calls(),
            Some(&infer),
            false,
        );
    }
    match owner {
        DefWithBodyId::Method(local_id) => {
            let method = MethodId { module: module_id, local_id };
            let input = MethodIdInput::new(db, method);
            let body = db.method_body_ref(input);
            let infer = db.infer_method_ref(input);
            if infer.owner_is_dead {
                return Vec::new();
            }
            let flow = BodyFlow::for_method(db, input, body);
            union_member_issues_for_body(
                db,
                file_id,
                module_id,
                owner,
                &flow,
                &infer.dead_stmts,
                &infer.expr_types,
                &infer.open_result_calls,
                None,
                false,
            )
        }
        DefWithBodyId::ModuleCode => {
            let module_bodies = db.module_bodies_ref(module_id);
            let Some(body) = module_bodies.module_code_arc() else {
                return Vec::new();
            };
            let infer = db.infer_module_code_ref(file_id);
            let flow = BodyFlow::for_module_code(db, file_id, body);
            union_member_issues_for_body(
                db,
                file_id,
                module_id,
                owner,
                &flow,
                &infer.dead_stmts,
                &infer.expr_types,
                &infer.open_result_calls,
                None,
                false,
            )
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "per-body inference slices passed directly without a wrapper struct"
)]
fn union_member_issues_for_body(
    db: &dyn HirDatabase,
    file_id: FileId,
    module_id: ModuleId,
    owner: DefWithBodyId,
    flow: &BodyFlow,
    dead_stmt_ids: &[StmtId],
    expr_types: &FxHashMap<ExprId, TypeId>,
    open_result_calls: &[ExprId],
    routed_infer: Option<&InferOwnerResult>,
    detached_effective: bool,
) -> Vec<UnionMemberIssue> {
    let body = flow.body();
    if body.is_lowering_incomplete() {
        return Vec::new();
    }

    let dead_stmt_set: FxHashSet<StmtId> = dead_stmt_ids.iter().copied().collect();
    let enclosing_stmt = (!dead_stmt_set.is_empty()).then(|| body.build_enclosing_stmt_index());
    let is_dead_expr = |expr_id: ExprId| -> bool {
        enclosing_stmt.as_ref().is_some_and(|idx| {
            idx.get(expr_id.into_raw().into_u32() as usize)
                .copied()
                .flatten()
                .is_some_and(|stmt| dead_stmt_set.contains(&stmt))
        })
    };

    let mut call_callees: FxHashSet<ExprIdx> = FxHashSet::default();
    let mut candidates: Vec<(ExprId, ExprId, Name, bool)> = Vec::new();

    for (expr_id, expr) in body.exprs_iter() {
        match expr {
            Expr::Call { callee, .. } => {
                call_callees.insert(*callee);
                if let Expr::Field { base, field } = body.expr_idx(*callee) {
                    let callee_id = ExprId::from_idx(*callee);
                    let base_id = ExprId::from_idx(*base);
                    if !is_dead_expr(callee_id)
                        && !body.is_recovered(callee_id)
                        && !body.is_recovered(base_id)
                        && !field.is_missing()
                    {
                        candidates.push((callee_id, base_id, field.clone(), false));
                    }
                }
            }
            Expr::MethodCall { receiver, method, .. } => {
                let base_id = ExprId::from_idx(*receiver);
                if !is_dead_expr(expr_id)
                    && !body.is_recovered(expr_id)
                    && !body.is_recovered(base_id)
                    && !method.is_missing()
                {
                    candidates.push((expr_id, base_id, method.clone(), false));
                }
            }
            _ => {}
        }
    }

    for (field_id, expr) in body.exprs_iter() {
        let expr_idx = field_id.to_idx();
        if call_callees.contains(&expr_idx) || is_dead_expr(field_id) {
            continue;
        }
        if let Expr::Field { base, field } = expr {
            let base_id = ExprId::from_idx(*base);
            if !body.is_recovered(field_id) && !body.is_recovered(base_id) && !field.is_missing() {
                candidates.push((field_id, base_id, field.clone(), true));
            }
        }
    }

    if candidates.is_empty() {
        return Vec::new();
    }

    let doc_param_types = if detached_effective {
        FxHashMap::default()
    } else {
        documented_param_types(db, module_id, owner, body)
    };
    let resolver = Resolver::with_builtins_and_workspace(module_id);
    let obj_resolver = crate::object_resolver::DbObjectResolver::new(db, file_id);
    let body_env = crate::method_environment::owner_body_env(db, file_id, owner);
    let source_root_id = db.file_source_root_input(file_id).source_root_id(db);
    let module_index = db.module_index(source_root_id);
    let target_version = db.target_platform_version();
    let narrowing_enabled = db.type_narrowing_enabled();

    let dead_stmts: FxHashSet<StmtIdx> = dead_stmt_ids.iter().map(|s| s.to_idx()).collect();
    let mut narrow: Option<Option<Arc<NarrowSolution>>> = None;
    let mut shadowed_guards: Option<FxHashSet<Name>> = None;
    let mut module_vars: Option<FxHashSet<Name>> = None;
    let mut out = Vec::new();

    for (expr_id, base_id, member_name, is_field) in candidates {
        let mut inferred_base = expr_types.get(&base_id).copied().unwrap_or_else(|| db.unknown());

        let receiver_ty = if let Expr::Path(var_name) = body.expr(base_id) {
            if matches!(db.lookup_type(inferred_base), TypeKind::Unknown) {
                if let Some(&doc_ty) =
                    doc_param_types.get(&intern::NormName::intern(var_name.as_str()))
                {
                    inferred_base = doc_ty;
                }
            }
            if narrowing_enabled && narrow.is_none() {
                let paired_base = routed_infer.and_then(|inf| inf.paired_base());
                shadowed_guards.get_or_insert_with(|| {
                    crate::narrow::shadowed_guard_callees_with_base(
                        db,
                        file_id,
                        owner,
                        body,
                        paired_base,
                    )
                });
                module_vars.get_or_insert_with(|| {
                    crate::infer::module_variable_names(db, file_id, paired_base, body, &dead_stmts)
                        .call_mutable
                });
                let extra_bases: FxHashMap<Name, TypeId> = doc_param_types
                    .iter()
                    .map(|(norm, &ty)| (Name::new(norm.as_str()), ty))
                    .collect();
                narrow = Some(match routed_infer {
                    Some(infer) => crate::narrow::narrow_from_infer(
                        db,
                        file_id,
                        owner,
                        infer,
                        flow,
                        (!extra_bases.is_empty()).then_some(&extra_bases),
                    ),
                    None if extra_bases.is_empty() => db.narrow(file_id, owner),
                    None => crate::narrow_queries::narrow_with_extra_bases(
                        db,
                        file_id,
                        owner,
                        &extra_bases,
                    ),
                });
            }
            let narrow_sol = narrow.as_ref().and_then(|n| n.as_deref());
            if narrow_sol.is_some_and(|sol| sol.expr_index().is_unreachable(sol, base_id.to_idx()))
            {
                continue;
            }
            let empty = FxHashSet::default();
            let shadowed_ref = shadowed_guards.as_ref().unwrap_or(&empty);
            let module_vars_ref = module_vars.as_ref().unwrap_or(&empty);
            resolve_path_receiver_type(
                db,
                body,
                base_id,
                var_name,
                inferred_base,
                narrow_sol,
                shadowed_ref,
                module_vars_ref,
            )
        } else {
            inferred_base
        };

        let receiver_ty =
            crate::method_resolution::data_object_or_empty(db, receiver_ty).unwrap_or(receiver_ty);

        let TypeKind::Union(arms) = db.lookup_type(receiver_ty) else {
            continue;
        };

        if value_may_hold_open_result(db, flow, open_result_calls, base_id) {
            continue;
        }

        let live: Vec<TypeId> = arms
            .iter()
            .copied()
            .filter(|id| !matches!(db.lookup_type(*id), TypeKind::Undefined | TypeKind::Null))
            .collect();
        if live.len() < 2 {
            continue;
        }

        let mut present_count = 0usize;
        let mut missing_arms = Vec::new();
        let mut has_open_arm = false;

        for arm in live {
            let status = if is_field {
                check_arm_field(
                    db,
                    file_id,
                    &obj_resolver,
                    &module_index,
                    arm,
                    &member_name,
                    body_env,
                    target_version.as_deref(),
                )
            } else {
                check_arm_method(
                    db,
                    file_id,
                    &resolver,
                    &obj_resolver,
                    &module_index,
                    arm,
                    &member_name,
                    body_env,
                    target_version.as_deref(),
                )
            };
            match status {
                ArmMemberStatus::Present => present_count += 1,
                ArmMemberStatus::Missing => {
                    if !missing_arms.contains(&arm) {
                        missing_arms.push(arm);
                    }
                }
                ArmMemberStatus::Open => {
                    has_open_arm = true;
                    break;
                }
            }
        }

        if !has_open_arm && present_count > 0 && !missing_arms.is_empty() {
            out.push(UnionMemberIssue { expr: expr_id, member_name, is_field, missing_arms });
        }
    }

    out
}

fn documented_param_types(
    db: &dyn HirDatabase,
    module_id: ModuleId,
    owner: DefWithBodyId,
    body: &Body,
) -> FxHashMap<intern::NormName, TypeId> {
    let mut out = FxHashMap::default();
    let DefWithBodyId::Method(local_id) = owner else {
        return out;
    };
    let method_id = MethodId { module: module_id, local_id };
    let Some(method_symbol) = db.interface_method(method_id) else {
        return out;
    };
    if method_symbol.docs.is_none() {
        return out;
    }
    let signature = crate::method_resolution::materialise_signature(
        db,
        &method_symbol,
        db.map_key_types_enabled(),
    );
    let referenced = crate::doc_see::doc_see_signature_query(db, MethodIdInput::new(db, method_id));
    let unknown = db.unknown();
    for (index, (binding, ty)) in body.params().zip(signature.params.iter().copied()).enumerate() {
        let ty = referenced.param(index).unwrap_or(ty);
        if ty == unknown {
            continue;
        }
        let name = intern::NormName::intern(body.binding(binding).name.as_str());
        out.insert(name, ty);
    }
    out
}

#[allow(
    clippy::too_many_arguments,
    reason = "caller context passed directly without a single-use wrapper struct"
)]
fn resolve_path_receiver_type(
    db: &dyn HirDatabase,
    body: &Body,
    expr_id: ExprId,
    name: &Name,
    base: TypeId,
    narrow: Option<&NarrowSolution>,
    shadowed_guards: &FxHashSet<Name>,
    module_vars: &FxHashSet<Name>,
) -> TypeId {
    let mut rebound = |var: &Name, within: ExprIdx| {
        let target_norm = intern::NormName::intern(var.as_str());
        if module_vars.contains(&Name::new(target_norm.as_str())) {
            match narrow {
                Some(sol) => sol.expr_has_rebound_call_before_read(body, within, expr_id, var),
                None => crate::narrow::expr_has_mutating_call_before_read(
                    body,
                    within,
                    expr_id,
                    shadowed_guards,
                ),
            }
        } else {
            false
        }
    };
    let mut guard_shadowed =
        |callee: &Name| crate::narrow::is_guard_callee_shadowed(shadowed_guards, callee);

    match narrow {
        Some(result) => {
            let index = result.expr_index();
            let flow = match index.flow_type_at(db, result, body, expr_id.to_idx(), name) {
                Some(narrowed) => prefer_refined_base(db, narrowed, base),
                None => base,
            };
            index.refine_by_expr_guards(
                db,
                body,
                expr_id.to_idx(),
                name,
                flow,
                base,
                &mut rebound,
                &mut guard_shadowed,
            )
        }
        None => {
            let root = containing_expr_root(body, expr_id.to_idx());
            refine_by_expr_guards(
                db,
                body,
                root,
                expr_id.to_idx(),
                name,
                base,
                base,
                &mut rebound,
                &mut guard_shadowed,
            )
        }
    }
}

fn is_platform_member_removed(
    db: &dyn HirDatabase,
    ty: TypeId,
    member: &Name,
    is_property: bool,
    target_version: Option<&str>,
) -> bool {
    let Some(type_name) = closed_platform_type_candidate(db, ty) else {
        return false;
    };
    let platform = bsl_platform::PlatformData::instance();
    if is_property {
        platform
            .get_property(&type_name, member.as_str())
            .is_some_and(|prop| prop.is_removed_in(target_version))
    } else {
        platform
            .get_method(&type_name, member.as_str())
            .is_some_and(|method| method.is_removed_in(target_version))
    }
}

fn env_admits_member(body_env: EnvFlags, member_env: EnvFlags) -> bool {
    body_env.is_empty() || member_env.is_empty() || !(member_env & body_env).is_empty()
}

#[allow(
    clippy::too_many_arguments,
    reason = "per-arm semantic context passed directly without a wrapper struct"
)]
fn check_arm_method(
    db: &dyn HirDatabase,
    file_id: FileId,
    resolver: &Resolver,
    obj_resolver: &dyn crate::object_resolver::MetadataResolution,
    module_index: &hir_def::ModuleIndex,
    arm: TypeId,
    method_name: &Name,
    body_env: EnvFlags,
    target_version: Option<&str>,
) -> ArmMemberStatus {
    let coerced = crate::this_object::coerce_to_metadata_ref_id(db, arm).unwrap_or(arm);
    match db.lookup_type(coerced) {
        TypeKind::Unknown | TypeKind::Any | TypeKind::Never | TypeKind::Union(_) => {
            return ArmMemberStatus::Open;
        }
        TypeKind::Number(_)
        | TypeKind::String(_)
        | TypeKind::Date(_)
        | TypeKind::Boolean
        | TypeKind::Uuid
        | TypeKind::ValueStorage
        | TypeKind::TypeDescriptor => {
            return ArmMemberStatus::Missing;
        }
        TypeKind::CommonModule(facet) => {
            let mod_name = Name::new(&facet.name);
            return match crate::method_resolution::resolve_user_call(
                db,
                coerced,
                method_name,
                resolver,
            ) {
                crate::method_resolution::UserCallTarget::Method(user_call) => {
                    if user_call.resolution.is_export
                        || user_call.resolution.method_id.module.file_id == file_id
                    {
                        ArmMemberStatus::Present
                    } else {
                        ArmMemberStatus::Missing
                    }
                }
                crate::method_resolution::UserCallTarget::BodyUnread => ArmMemberStatus::Open,
                crate::method_resolution::UserCallTarget::NotUserMethod => {
                    if module_index.resolve_common_module(&mod_name).is_some() {
                        ArmMemberStatus::Missing
                    } else {
                        ArmMemberStatus::Open
                    }
                }
            };
        }
        _ => {}
    }

    // 1. User methods (ObjectModule / RecordSetModule / ManagerModule).
    match crate::method_resolution::resolve_user_call(db, coerced, method_name, resolver) {
        crate::method_resolution::UserCallTarget::Method(user_call) => {
            if user_call.resolution.is_export
                || user_call.resolution.method_id.module.file_id == file_id
            {
                return ArmMemberStatus::Present;
            }
        }
        crate::method_resolution::UserCallTarget::BodyUnread => {
            return ArmMemberStatus::Open;
        }
        crate::method_resolution::UserCallTarget::NotUserMethod => {}
    }

    // 2. Platform methods on this arm.
    if !is_platform_member_removed(db, coerced, method_name, false, target_version) {
        if let Some(info) = crate::method_lookup::lookup_method(db, coerced, method_name) {
            return if env_admits_member(body_env, info.env) {
                ArmMemberStatus::Present
            } else {
                ArmMemberStatus::Missing
            };
        }
    }

    // 3. Decide whether absence on this arm is proven (closed surface).
    let platform = bsl_platform::PlatformData::instance();
    let is_closed = match db.lookup_type(coerced) {
        TypeKind::ObjectManager(_) | TypeKind::ThisManager { .. } => {
            crate::manager_lookup::manager_members_closed(db, obj_resolver, coerced)
        }
        TypeKind::MetadataRef(facet) => {
            let has_user_module = crate::method_resolution::object_kind_to_mdo(facet.kind)
                .is_some()
                || matches!(
                    facet.kind,
                    bsl_types::kind::MetadataKind::InformationRegisterRecordSet
                        | bsl_types::kind::MetadataKind::AccumulationRegisterRecordSet
                        | bsl_types::kind::MetadataKind::AccountingRegisterRecordSet
                        | bsl_types::kind::MetadataKind::CalculationRegisterRecordSet
                );
            !has_user_module || db.file_has_visible_config(file_id)
        }
        _ => closed_platform_type_candidate(db, coerced).is_some_and(|name| {
            platform_object_surface_is_closed(platform, &name, MemberSurface::Methods)
        }),
    };

    if is_closed {
        ArmMemberStatus::Missing
    } else {
        ArmMemberStatus::Open
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "per-arm semantic context passed directly without a wrapper struct"
)]
fn check_arm_field(
    db: &dyn HirDatabase,
    file_id: FileId,
    obj_resolver: &dyn crate::object_resolver::MetadataResolution,
    module_index: &hir_def::ModuleIndex,
    arm: TypeId,
    field_name: &Name,
    body_env: EnvFlags,
    target_version: Option<&str>,
) -> ArmMemberStatus {
    let coerced = crate::this_object::coerce_to_metadata_ref_id(db, arm).unwrap_or(arm);
    match db.lookup_type(coerced) {
        TypeKind::Unknown | TypeKind::Any | TypeKind::Never | TypeKind::Union(_) => {
            return ArmMemberStatus::Open;
        }
        TypeKind::Number(_)
        | TypeKind::String(_)
        | TypeKind::Date(_)
        | TypeKind::Boolean
        | TypeKind::Uuid
        | TypeKind::ValueStorage
        | TypeKind::TypeDescriptor => {
            return ArmMemberStatus::Missing;
        }
        TypeKind::CommonModule(facet) => {
            let mod_name = Name::new(&facet.name);
            let Some(cm_file) = module_index.resolve_common_module(&mod_name) else {
                return ArmMemberStatus::Open;
            };
            if db.file_is_unread(cm_file) {
                return ArmMemberStatus::Open;
            }
            return match db.interface_variable_named(ModuleId::new(cm_file), field_name) {
                Some(var) if var.is_export || cm_file == file_id => ArmMemberStatus::Present,
                _ => ArmMemberStatus::Missing,
            };
        }
        _ => {}
    }

    if let Some(info) = crate::field_lookup::lookup_field(db, obj_resolver, coerced, field_name)
        .filter(|info| {
            !matches!(info.origin, crate::field_enum::FieldOrigin::PlatformProperty { .. })
                || !is_platform_member_removed(db, coerced, field_name, true, target_version)
        })
    {
        if let crate::field_enum::FieldOrigin::PlatformProperty { env } = info.origin {
            if !env_admits_member(body_env, env) {
                return ArmMemberStatus::Missing;
            }
        }
        return ArmMemberStatus::Present;
    }

    if crate::manager_lookup::lookup_manager_field(db, obj_resolver, coerced, field_name).is_some()
    {
        return ArmMemberStatus::Present;
    }

    let platform = bsl_platform::PlatformData::instance();
    let is_closed = match db.lookup_type(coerced) {
        TypeKind::MetadataRef(_) => {
            db.file_has_visible_config(file_id)
                && !crate::field_enum::metadata_fields_open(db, obj_resolver, coerced)
        }
        TypeKind::ManagerCollection(_) | TypeKind::MetadataObjectCollection(_) => {
            db.file_has_visible_config(file_id)
        }
        TypeKind::Structure(facet) => facet.closed,
        TypeKind::ObjectManager(_) | TypeKind::ThisManager { .. } => {
            crate::manager_lookup::manager_members_closed(db, obj_resolver, coerced)
        }
        _ => {
            crate::field_lookup::is_closed_metadata_description(db, coerced)
                || crate::field_lookup::is_checked_attribute_collection(db, obj_resolver, coerced)
                || closed_platform_type_candidate(db, coerced).is_some_and(|name| {
                    platform_object_surface_is_closed(platform, &name, MemberSurface::Fields)
                })
        }
    };

    if is_closed {
        ArmMemberStatus::Missing
    } else {
        ArmMemberStatus::Open
    }
}
