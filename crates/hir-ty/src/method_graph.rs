use std::cell::Cell;
use std::sync::Arc;

use bsl_types::builders::Builders;
use bsl_types::kind::TypeId;
use hir_def::{DefWithBodyId, MethodIdInput};

use crate::db::HirDatabase;
use crate::infer::{BodyInferenceResult, InferenceContext};

thread_local! {
    static RETURN_TYPE_INFER_DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Cap on nested `infer_method_query` calls when resolving return types across a chain of
/// un-annotated functions. Beyond this depth, callers degrade conservatively to `Unknown`
/// (and `open_result = true`) without entering or poisoning the callee's Salsa cell.
const MAX_RETURN_TYPE_INFER_DEPTH: usize = 64;

pub(crate) fn return_type_depth_exceeded() -> bool {
    RETURN_TYPE_INFER_DEPTH.with(|depth| depth.get() >= MAX_RETURN_TYPE_INFER_DEPTH)
}

struct ReturnTypeDepthGuard;

impl ReturnTypeDepthGuard {
    fn enter() -> Self {
        RETURN_TYPE_INFER_DEPTH.with(|depth| depth.set(depth.get().saturating_add(1)));
        Self
    }
}

impl Drop for ReturnTypeDepthGuard {
    fn drop(&mut self) {
        RETURN_TYPE_INFER_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// Combined return-type and open-result summary projected from a single
/// `infer_method_query`. Keeping both fields in one SIEVE-cached query guarantees
/// that reading `open_result` in a later chunk after `infer_method_query` has been
/// evicted never re-runs full body inference just for the `bool`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MethodReturnSummary {
    pub ty: TypeId,
    pub open_result: bool,
}

fn return_type_of_body(db: &dyn HirDatabase, result: &BodyInferenceResult) -> TypeId {
    let unknown = db.unknown();
    let return_tys: Vec<TypeId> = result
        .return_expr_ids
        .iter()
        .filter_map(|id| result.expr_types.get(id).copied())
        .filter(|tid| *tid != unknown)
        .collect();
    if return_tys.is_empty() {
        unknown
    } else {
        db.union(return_tys)
    }
}

// A callee's inferred return type and open-result flag, projected together from
// its single full body inference (`infer_method_query`). Holding just
// `(TypeId, bool)` per entry keeps a high cap cheap, so both facts stay resident
// across chunk-boundary LRU trims even after the projected `infer_method` cell is
// evicted — a later chunk reads the cached summary instead of re-inferring the body.
//
// Fixpoint recovery is retained because this query is the cycle head whenever a
// cross-module call enters a recursive return-type SCC first; the union + OR below
// is the fixpoint that resolves mutually recursive return summaries. The recursion
// floor for `open_result` is `false`, so a recursive method is open only through a
// return that is open on its own.
#[salsa::tracked(
    eviction(policy = sieve, capacity = 262144),
    heap_size = stdx::heap::zero,
    cycle_fn = method_return_summary_cycle,
    cycle_initial = method_return_summary_initial,
    returns(copy),
)]
pub fn method_return_summary_query<'db>(
    db: &'db dyn HirDatabase,
    method: MethodIdInput<'db>,
) -> MethodReturnSummary {
    let mid = method.method_id(db);
    let _span = tracing::info_span!(
        "method_return_summary",
        file_id = mid.module.file_id.0,
        local_id = ?mid.local_id,
    )
    .entered();

    let result = infer_method_query(db, method);

    let ty = return_type_of_body(db, result);
    let open_result = result.open_result;

    tracing::debug!(
        ?mid,
        ?ty,
        open_result,
        return_exprs = result.return_expr_ids.len(),
        "method_return_summary complete",
    );
    MethodReturnSummary { ty, open_result }
}

pub fn method_return_type_query<'db>(
    db: &'db dyn HirDatabase,
    method: MethodIdInput<'db>,
) -> TypeId {
    method_return_summary_query(db, method).ty
}

pub fn method_result_open_query<'db>(db: &'db dyn HirDatabase, method: MethodIdInput<'db>) -> bool {
    method_return_summary_query(db, method).open_result
}

#[allow(
    clippy::needless_lifetimes,
    reason = "Salsa callback signature requires explicit lifetimes"
)]
pub fn method_return_summary_initial<'db>(
    db: &'db dyn HirDatabase,
    _id: salsa::Id,
    _last_provisional: Option<&MethodReturnSummary>,
    _method: MethodIdInput<'db>,
) -> MethodReturnSummary {
    MethodReturnSummary { ty: db.unknown(), open_result: false }
}

#[allow(
    clippy::needless_lifetimes,
    reason = "Salsa callback signature requires explicit lifetimes"
)]
pub fn method_return_summary_cycle<'db>(
    db: &'db dyn HirDatabase,
    _cycle: &salsa::Cycle,
    last_provisional: &MethodReturnSummary,
    value: MethodReturnSummary,
    _method: MethodIdInput<'db>,
) -> MethodReturnSummary {
    let unknown = db.unknown();
    let ty = match (last_provisional.ty, value.ty) {
        (_, v) if v == unknown => last_provisional.ty,
        (l, _) if l == unknown => value.ty,
        (l, v) if l == v => value.ty,
        (l, v) => db.union(vec![l, v]),
    };
    let open_result = if ty != last_provisional.ty {
        // While the return type is still converging, expressions like `F(N - 1) + 1` can
        // transiently evaluate to `Unknown` and report `open_result = true`. Reset to the
        // recursion floor (`false`) so that transient flag cannot stick or seed a
        // self-sustaining `true` fixpoint; once `ty` stabilizes, `open_result` climbs
        // monotonically (`false -> true`) to its least fixpoint.
        false
    } else {
        last_provisional.open_result || value.open_result
    };
    MethodReturnSummary { ty, open_result }
}

// Single source of truth for a method's body inference. `method_return_type_query`
// projects this instead of running its own `infer_all`, so an un-annotated callee
// that is both batch-inferred and called cross-module is inferred once, not twice.
//
// Fixpoint recovery is required because the projection closes a recursion edge:
// inferring a recursive method `A` resolves its self/mutual call through
// `materialise_signature_enriched -> method_return_type(A) -> infer_method(A)`. When
// the batch loop enters `infer_method(A)` first, `infer_method(A)` is the re-entered
// cycle head and must recover rather than panic. The `cycle_initial` sentinel is the
// empty body result; it is sound ONLY because a provisional `infer_method` value is
// consumed exclusively as return projections (`method_return_type` and
// `method_result_open`, for which `empty_for` yields `open_result: false`), never
// read directly for its `expr_types`/diagnostics. A future direct consumer of a
// provisional result would observe the empty sentinel and must not assume otherwise.
#[salsa::tracked(
    lru = 8192,
    heap_size = crate::infer::heap_estimate::body_inference_result_heap,
    cycle_fn = infer_method_cycle,
    cycle_initial = infer_method_initial,
    returns(ref),
)]
pub fn infer_method_query<'db>(
    db: &'db dyn HirDatabase,
    method: MethodIdInput<'db>,
) -> Arc<BodyInferenceResult> {
    let mid = method.method_id(db);
    let _span = tracing::info_span!(
        "infer_method",
        file_id = mid.module.file_id.0,
        local_id = ?mid.local_id,
    )
    .entered();

    let _depth_guard = ReturnTypeDepthGuard::enter();
    let body = db.method_body_ref(method);
    let mut ctx = InferenceContext::new_for_method(db, method, body);
    ctx.infer_all();
    Arc::new(ctx.finish())
}

/// Switch `infer_method_query`'s LRU cap between the interactive profile and the small
/// sweep profile, in step with the per-method lowering chain it is inferred from
/// (`hir_def::set_lowering_lru_sweep_mode`): files a batch walks once need their
/// inference only while their chunk is analyzed. The interactive value must stay equal
/// to the `lru` literal on the query. Takes effect at the next LRU trim.
pub fn set_infer_method_lru_sweep_mode(db: &mut dyn HirDatabase, sweep: bool) {
    const METHOD_INTERACTIVE: usize = 8192;
    const METHOD_SWEEP: usize = 2048;
    const FILE_INTERACTIVE: usize = 256;
    const FILE_SWEEP: usize = 16;
    const MODULE_CODE_INTERACTIVE: usize = 1024;
    const MODULE_CODE_SWEEP: usize = 32;
    const AUX_INTERACTIVE: usize = 256;
    const AUX_SWEEP: usize = 32;
    let file_cap = if sweep { FILE_SWEEP } else { FILE_INTERACTIVE };
    let aux_cap = if sweep { AUX_SWEEP } else { AUX_INTERACTIVE };
    infer_method_query::set_lru_capacity(db, if sweep { METHOD_SWEEP } else { METHOD_INTERACTIVE });
    crate::infer::set_infer_lru_capacities(
        db,
        file_cap,
        if sweep { MODULE_CODE_SWEEP } else { MODULE_CODE_INTERACTIVE },
        aux_cap,
    );
    crate::notify_targets::set_notify_lru_capacities(db, file_cap);
    crate::arg_diagnostics::set_module_code_arg_diagnostics_lru_capacity(
        db,
        if sweep { FILE_SWEEP } else { 128 },
    );
}

#[allow(
    clippy::needless_lifetimes,
    reason = "Salsa callback signature requires explicit lifetimes"
)]
pub fn infer_method_initial<'db>(
    db: &'db dyn HirDatabase,
    _id: salsa::Id,
    _last_provisional: Option<&Arc<BodyInferenceResult>>,
    method: MethodIdInput<'db>,
) -> Arc<BodyInferenceResult> {
    let mid = method.method_id(db);
    Arc::new(BodyInferenceResult::empty_for(DefWithBodyId::Method(mid.local_id)))
}

#[allow(
    clippy::needless_lifetimes,
    reason = "Salsa callback signature requires explicit lifetimes"
)]
pub fn infer_method_cycle<'db>(
    db: &'db dyn HirDatabase,
    _cycle: &salsa::Cycle,
    last_provisional: &Arc<BodyInferenceResult>,
    value: Arc<BodyInferenceResult>,
    _method: MethodIdInput<'db>,
) -> Arc<BodyInferenceResult> {
    if value.open_result
        && return_type_of_body(db, last_provisional) != return_type_of_body(db, &value)
    {
        // Keep `infer_method`-headed recursion aligned with `method_return_summary_cycle`:
        // reset a transient `open_result = true` while the return type is still converging so
        // a direct recursive return (`Возврат F(...)`) cannot echo it into a false fixpoint.
        let mut next = (*value).clone();
        next.open_result = false;
        return Arc::new(next);
    }
    value
}
