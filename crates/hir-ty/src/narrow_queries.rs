use std::sync::Arc;

use bsl_types::builders::Builders;
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::TypeId;
use hir_def::body::Body;
use hir_def::hir::{Expr, ExprIdx, StmtIdx};
use hir_def::{DefWithBodyId, MethodIdInput, ModuleId, Name};
use rustc_hash::{FxHashMap, FxHashSet};
use vfs::FileId;

use crate::db::HirDatabase;
use crate::narrow::{
    expr_rebound_before_read, fold_name, guard_callee_names_used,
    is_pure_state_free_platform_global, narrow_from_infer, narrowed_arms_type, BlockVarDeltas,
    NarrowExprIndex, NarrowSolution, NarrowState, NarrowValue,
};

fn shadowed_names_with_base(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    used: &[Name],
    paired_base: Option<ModuleId>,
) -> FxHashSet<Name> {
    if used.is_empty() {
        return FxHashSet::default();
    }
    crate::infer::shadowed_call_names(db, file_id, owner, paired_base, used)
        .iter()
        .map(fold_name)
        .collect()
}

pub(crate) fn shadowed_guard_callees_with_base(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    body: &Body,
    paired_base: Option<ModuleId>,
) -> FxHashSet<Name> {
    let used = guard_callee_names_used(body);
    shadowed_names_with_base(db, file_id, owner, &used, paired_base)
}

pub(crate) fn shadowed_pure_global_callees_with_base(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    body: &Body,
    paired_base: Option<ModuleId>,
) -> FxHashSet<Name> {
    let platform = bsl_platform::PlatformData::instance();
    let mut seen: FxHashSet<Name> = FxHashSet::default();
    let mut used: Vec<Name> = Vec::new();
    for (_, expr) in body.exprs_iter() {
        let Expr::Call { callee, .. } = expr else { continue };
        let Expr::Path(name) = body.expr_idx(*callee) else { continue };
        let Some(func) = platform.get_global_function(name.as_str()) else { continue };
        if is_pure_state_free_platform_global(&func.name) && seen.insert(fold_name(name)) {
            used.push(name.clone());
        }
    }
    shadowed_names_with_base(db, file_id, owner, &used, paired_base)
}

impl NarrowExprIndex {
    pub(crate) fn is_expr_rebound_before_read(
        &self,
        result: &NarrowSolution,
        body: &Body,
        expr_idx: ExprIdx,
        name: &Name,
    ) -> bool {
        self.site_of(expr_idx).is_some_and(|(_, stmt, root)| {
            expr_rebound_before_read(body, stmt, root, expr_idx, name, result)
        })
    }

    pub fn flow_type_at<DB: TypeKernelDb + ?Sized>(
        &self,
        db: &DB,
        result: &NarrowSolution,
        body: &Body,
        expr_idx: ExprIdx,
        name: &Name,
    ) -> Option<TypeId> {
        let (node, stmt, root) = self.site_of(expr_idx)?;
        let val = result.get_value_at(node, stmt, root, name)?;
        if expr_rebound_before_read(body, stmt, root, expr_idx, name, result) {
            return None;
        }
        Some(match val {
            NarrowValue::Narrowed(arms) => narrowed_arms_type(db, arms),
            NarrowValue::Unknown => db.unknown(),
            NarrowValue::Base(arms) | NarrowValue::Opaque(arms) if arms.is_empty() => db.unknown(),
            NarrowValue::Base(arms) | NarrowValue::Opaque(arms) => db.union(arms.to_vec()),
        })
    }
}

fn narrow_solution_heap(v: &Option<Arc<NarrowSolution>>) -> usize {
    let Some(s) = v.as_deref() else {
        return 0;
    };
    use stdx::heap::{map_table_bytes, vec_bytes};
    let state_bytes = |st: &NarrowState| {
        map_table_bytes::<Name, NarrowValue>(st.narrowed.len())
            + map_table_bytes::<Name, ()>(st.not_undefined.len())
    };
    let nested_maps = s
        .block_deltas
        .values()
        .map(|m| map_table_bytes::<Name, Box<[(u32, NarrowValue)]>>(m.len()))
        .sum::<usize>()
        + s.header_deltas
            .values()
            .map(|m| map_table_bytes::<Name, NarrowValue>(m.len()))
            .sum::<usize>()
        + s.block_not_undefined_kills
            .values()
            .map(|m| map_table_bytes::<Name, u32>(m.len()))
            .sum::<usize>()
        + s.header_not_undefined_kills
            .values()
            .map(|set| map_table_bytes::<Name, ()>(set.len()))
            .sum::<usize>();
    let rebound_names =
        s.rebound_calls.values().chain(s.arg_rebound_calls.values()).map(|v| v.len()).sum();
    let name_sets = [
        s.shadowed_guards.len(),
        s.by_ref_params.len(),
        s.own_module_vars.len(),
        s.call_mutable_module_vars.len(),
    ]
    .into_iter()
    .map(map_table_bytes::<Name, ()>)
    .sum::<usize>();
    s.result.estimated_heap_with(state_bytes)
        + s.expr_index.heap_bytes()
        + nested_maps
        + name_sets
        + vec_bytes::<(u32, NarrowValue)>(s.recorded_statement_states())
        + vec_bytes::<Name>(rebound_names)
        + map_table_bytes::<StmtIdx, u32>(s.stmt_pos.len())
        + map_table_bytes::<cfg::NodeIndex, BlockVarDeltas>(s.block_deltas.len())
        + map_table_bytes::<ExprIdx, FxHashMap<Name, NarrowValue>>(s.header_deltas.len())
        + map_table_bytes::<cfg::NodeIndex, FxHashMap<Name, u32>>(s.block_not_undefined_kills.len())
        + map_table_bytes::<ExprIdx, FxHashSet<Name>>(s.header_not_undefined_kills.len())
        + map_table_bytes::<ExprIdx, Box<[Name]>>(s.rebound_calls.len())
        + map_table_bytes::<ExprIdx, Box<[Name]>>(s.arg_rebound_calls.len())
        + map_table_bytes::<ExprIdx, ()>(s.not_undefined_mutating_calls.len())
}

fn narrow_query_inner(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    extra_bases: Option<&FxHashMap<Name, bsl_types::kind::TypeId>>,
) -> Option<Arc<NarrowSolution>> {
    let module_id = ModuleId { file_id };
    let body_arc = match owner {
        DefWithBodyId::ModuleCode => db.module_bodies_ref(module_id).module_code_arc()?,
        DefWithBodyId::Method(local_id) => {
            let method = hir_def::MethodId { module: module_id, local_id };
            db.interface_method(method)?;
            db.method_body_ref(MethodIdInput::new(db, method))
        }
    };
    let infer_routed = crate::infer::infer_owner(db, file_id, owner);
    let flow = match owner {
        DefWithBodyId::ModuleCode => {
            crate::body_flow::BodyFlow::for_module_code(db, file_id, body_arc)
        }
        DefWithBodyId::Method(local_id) => {
            let method = hir_def::MethodId { module: module_id, local_id };
            crate::body_flow::BodyFlow::for_method(db, MethodIdInput::new(db, method), body_arc)
        }
    };
    narrow_from_infer(db, file_id, owner, &infer_routed, &flow, extra_bases)
}

#[salsa::tracked(lru = 8192, heap_size = narrow_solution_heap, returns(clone))]
pub fn method_narrow_query<'db>(
    db: &'db dyn HirDatabase,
    method: MethodIdInput<'db>,
) -> Option<Arc<NarrowSolution>> {
    let method_id = method.method_id(db);
    narrow_query_inner(
        db,
        method_id.module.file_id,
        DefWithBodyId::Method(method_id.local_id),
        None,
    )
}

#[salsa::tracked(lru = 128, heap_size = narrow_solution_heap, returns(clone))]
pub fn module_code_narrow_query<'db>(
    db: &'db dyn HirDatabase,
    file_id_input: base_db::FileIdInput<'db>,
) -> Option<Arc<NarrowSolution>> {
    let file_id = file_id_input.file_id(db);
    narrow_query_inner(db, file_id, DefWithBodyId::ModuleCode, None)
}

pub(crate) fn narrow_with_extra_bases(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    extra_bases: &FxHashMap<Name, bsl_types::kind::TypeId>,
) -> Option<Arc<NarrowSolution>> {
    narrow_query_inner(db, file_id, owner, Some(extra_bases))
}

pub fn set_narrow_lru_capacity(db: &mut dyn HirDatabase, method_cap: usize, module_cap: usize) {
    method_narrow_query::set_lru_capacity(db, method_cap);
    module_code_narrow_query::set_lru_capacity(db, module_cap);
}

pub fn narrow_query(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
) -> Option<Arc<NarrowSolution>> {
    match owner {
        DefWithBodyId::ModuleCode => {
            module_code_narrow_query(db, base_db::FileIdInput::new(db, file_id))
        }
        DefWithBodyId::Method(local_id) => {
            let method = hir_def::MethodId { module: ModuleId { file_id }, local_id };
            method_narrow_query(db, MethodIdInput::new(db, method))
        }
    }
}
