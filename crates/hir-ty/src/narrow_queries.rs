use std::sync::Arc;

use hir_def::hir::{ExprIdx, StmtIdx};
use hir_def::{DefWithBodyId, MethodIdInput, ModuleId, Name};
use rustc_hash::{FxHashMap, FxHashSet};
use vfs::FileId;

use crate::db::HirDatabase;
use crate::narrow::{narrow_query_inner, BlockVarDeltas, NarrowSolution, NarrowState, NarrowValue};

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

#[salsa::tracked(lru = 8192, heap_size = narrow_solution_heap, returns(clone))]
pub fn method_narrow_query<'db>(
    db: &'db dyn HirDatabase,
    method: MethodIdInput<'db>,
) -> Option<Arc<NarrowSolution>> {
    let method_id = method.method_id(db);
    narrow_query_inner(db, method_id.module.file_id, DefWithBodyId::Method(method_id.local_id))
}

#[salsa::tracked(lru = 128, heap_size = narrow_solution_heap, returns(clone))]
pub fn module_code_narrow_query<'db>(
    db: &'db dyn HirDatabase,
    file_id_input: base_db::FileIdInput<'db>,
) -> Option<Arc<NarrowSolution>> {
    let file_id = file_id_input.file_id(db);
    narrow_query_inner(db, file_id, DefWithBodyId::ModuleCode)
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
