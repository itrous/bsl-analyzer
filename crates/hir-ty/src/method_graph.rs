use std::cell::Cell;
use std::sync::Arc;

use bsl_types::builders::Builders;
use bsl_types::kind::TypeId;
use hir_def::{DefWithBodyId, MethodIdInput};

use crate::db::HirDatabase;
use crate::infer::{BodyInferenceResult, InferenceContext};

thread_local! {
    static RETURN_TYPE_INFER_DEPTH: Cell<usize> = const { Cell::new(0) };
    static RETURN_INFERENCE_SUSPENDED: Cell<bool> = const { Cell::new(false) };
}

/// Cap on nested `infer_method_query` calls when resolving return types across a chain of
/// un-annotated functions. Beyond this depth, callers degrade conservatively to `Unknown`
/// (and `open_result = true`) without entering or poisoning the callee's Salsa cell.
const MAX_RETURN_TYPE_INFER_DEPTH: usize = 64;

pub(crate) fn return_type_depth_exceeded() -> bool {
    RETURN_TYPE_INFER_DEPTH.with(|depth| depth.get() >= MAX_RETURN_TYPE_INFER_DEPTH)
}

pub(crate) fn return_inference_suspended() -> bool {
    RETURN_INFERENCE_SUSPENDED.with(Cell::get)
}

/// While held, user calls do not infer callee bodies: non-metadata return types come from
/// documentation alone, while documented metadata returns degrade to `Unknown` because their
/// bodies cannot be checked for refutation. No tracked query reached from there reads these
/// flags, so none memoises a degraded answer.
pub(crate) struct ReturnInferenceSuspended(usize, bool);

impl ReturnInferenceSuspended {
    pub(crate) fn enter() -> Self {
        let prev_depth =
            RETURN_TYPE_INFER_DEPTH.with(|depth| depth.replace(MAX_RETURN_TYPE_INFER_DEPTH));
        let prev_suspended = RETURN_INFERENCE_SUSPENDED.with(|flag| flag.replace(true));
        Self(prev_depth, prev_suspended)
    }
}

impl Drop for ReturnInferenceSuspended {
    fn drop(&mut self) {
        RETURN_TYPE_INFER_DEPTH.with(|depth| depth.set(self.0));
        RETURN_INFERENCE_SUSPENDED.with(|flag| flag.set(self.1));
    }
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

// A callee's inferred return type, projected from its single full body inference
// (`infer_method_query`) rather than a second, throwaway `infer_all`. Holding just
// a `TypeId` per entry keeps a high cap cheap, so the return type stays resident
// across the batch's chunk-boundary LRU trims even after the projected
// `infer_method` cell is evicted — a later chunk reads the cached type instead of
// re-inferring the whole body.
//
// Fixpoint recovery is retained because this query is the cycle head whenever a
// cross-module call enters a recursive return-type SCC first; the union below is
// the fixpoint that resolves mutually recursive return types.
#[salsa::tracked(
    eviction(policy = sieve, capacity = 262144),
    heap_size = stdx::heap::zero,
    cycle_fn = method_return_type_cycle,
    cycle_initial = method_return_type_initial,
    returns(copy),
)]
pub fn method_return_type_query<'db>(
    db: &'db dyn HirDatabase,
    method: MethodIdInput<'db>,
) -> TypeId {
    let mid = method.method_id(db);
    let _span = tracing::info_span!(
        "method_return_type",
        file_id = mid.module.file_id.0,
        local_id = ?mid.local_id,
    )
    .entered();

    let result = infer_method_query(db, method);

    let unknown = db.unknown();
    let return_tys: Vec<TypeId> = result
        .return_expr_ids
        .iter()
        .filter_map(|id| result.expr_types.get(id).copied())
        .filter(|tid| *tid != unknown)
        .collect();

    let ty = if return_tys.is_empty() { unknown } else { db.union(return_tys) };

    tracing::debug!(
        ?mid,
        ?ty,
        return_exprs = result.return_expr_ids.len(),
        "method_return_type complete",
    );
    ty
}

/// Openness flags projected from a method's body inference.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReturnOpenness {
    /// Some return path may yield a value of no known type (including a lost-write variable).
    pub open: bool,
    /// Some return path reads a module variable whose writes may have been lost to syntax errors.
    pub lost_write: bool,
}

// Whether a value the method returns has no known type, projected from the same body inference
// as the return type. The type cannot carry it: an unknown arm is absorbed by the concrete
// arms of the union, so a result typed as one catalog reference may still hold anything the
// unknown arm produced. A separate `Copy` struct keeps the early cutoff: an edit that changes
// neither the type nor these flags does not recompute the callers.
//
// The recursion floor is `false`, so a recursive method is open only through a return that is
// open on its own: its provisional value never makes the next round open.
#[salsa::tracked(
    eviction(policy = sieve, capacity = 262144),
    heap_size = stdx::heap::zero,
    cycle_fn = method_result_open_cycle,
    cycle_initial = method_result_open_initial,
    returns(copy),
)]
pub fn method_result_open_query<'db>(
    db: &'db dyn HirDatabase,
    method: MethodIdInput<'db>,
) -> ReturnOpenness {
    let result = infer_method_query(db, method);
    ReturnOpenness { open: result.open_result, lost_write: result.returns_lost_write }
}

#[allow(
    clippy::needless_lifetimes,
    reason = "Salsa callback signature requires explicit lifetimes"
)]
pub fn method_result_open_initial<'db>(
    _db: &'db dyn HirDatabase,
    _id: salsa::Id,
    _last_provisional: Option<&ReturnOpenness>,
    _method: MethodIdInput<'db>,
) -> ReturnOpenness {
    ReturnOpenness::default()
}

#[allow(
    clippy::needless_lifetimes,
    reason = "Salsa callback signature requires explicit lifetimes"
)]
pub fn method_result_open_cycle<'db>(
    _db: &'db dyn HirDatabase,
    _cycle: &salsa::Cycle,
    last_provisional: &ReturnOpenness,
    value: ReturnOpenness,
    _method: MethodIdInput<'db>,
) -> ReturnOpenness {
    ReturnOpenness {
        open: last_provisional.open || value.open,
        lost_write: last_provisional.lost_write || value.lost_write,
    }
}

#[allow(
    clippy::needless_lifetimes,
    reason = "Salsa callback signature requires explicit lifetimes"
)]
pub fn method_return_type_initial<'db>(
    db: &'db dyn HirDatabase,
    _id: salsa::Id,
    _last_provisional: Option<&TypeId>,
    _method: MethodIdInput<'db>,
) -> TypeId {
    db.unknown()
}

#[allow(
    clippy::needless_lifetimes,
    reason = "Salsa callback signature requires explicit lifetimes"
)]
pub fn method_return_type_cycle<'db>(
    db: &'db dyn HirDatabase,
    _cycle: &salsa::Cycle,
    last_provisional: &TypeId,
    value: TypeId,
    _method: MethodIdInput<'db>,
) -> TypeId {
    let unknown = db.unknown();
    match (*last_provisional, value) {
        (_, v) if v == unknown => *last_provisional,
        (l, _) if l == unknown => value,
        (l, v) if l == v => value,
        (l, v) => db.union(vec![l, v]),
    }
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
    _db: &'db dyn HirDatabase,
    _cycle: &salsa::Cycle,
    _last_provisional: &Arc<BodyInferenceResult>,
    value: Arc<BodyInferenceResult>,
    _method: MethodIdInput<'db>,
) -> Arc<BodyInferenceResult> {
    value
}
