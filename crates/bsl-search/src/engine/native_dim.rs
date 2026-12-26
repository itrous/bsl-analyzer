use super::{
    Embedder, FenceOutcome, IndexPassState, IndexProgress, SearchEngine, Store, VectorIndex,
};
use crate::error::SearchError;
use std::ops::ControlFlow;
use std::sync::Arc;

impl SearchEngine {
    pub(super) fn check_store_token_layout_claim_compatible(
        store: &Store,
        embedder: &Embedder,
    ) -> Result<(), SearchError> {
        if let Some(claim) = embedder.token_layout_claim() {
            store.check_token_layout_claim_compatible(
                crate::token_policy::SEGMENTATION_VERSION,
                claim,
            )?;
        }
        Ok(())
    }

    pub(super) fn ensure_store_token_layout_claim(
        store: &Store,
        embedder: &Embedder,
    ) -> Result<(), SearchError> {
        if let Some(claim) = embedder.token_layout_claim() {
            store.ensure_token_layout_claim(crate::token_policy::SEGMENTATION_VERSION, claim)?;
        }
        Ok(())
    }

    pub(super) fn is_token_layout_mismatch(error: &SearchError) -> bool {
        matches!(error, SearchError::Index(message) if message == "token layout mismatch")
    }

    /// Resolve width for opening a semantic engine and persist any required token layout claim
    /// or learned native width strictly under `apply`. Returns `Ok(FenceOutcome::Applied(None))`
    /// when the store has an incompatible token layout claim and the caller should fall back to
    /// FTS-only.
    pub(super) fn resolve_open_dimension<F>(
        store: &Store,
        embedder: &Embedder,
        apply: &mut F,
    ) -> Result<FenceOutcome<Option<usize>>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut(
                &mut dyn FnMut() -> ControlFlow<()>,
            ) -> ControlFlow<(), Result<(), SearchError>>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        if let Err(error) = Self::check_store_token_layout_claim_compatible(store, embedder) {
            if Self::is_token_layout_mismatch(&error) {
                return Ok(FenceOutcome::Applied(None));
            }
            return Err(error);
        }
        let already_stored_native =
            embedder.is_native_dim() && embedder.load_stored_native_dimension(store)?.is_some();
        let dim = embedder.index_dimension(store)?;
        let needs_claim = embedder.token_layout_claim().is_some();
        let needs_save_native = embedder.is_native_dim() && !already_stored_native;
        if needs_claim || needs_save_native {
            let mut mismatch = false;
            let persisted = Self::fenced_checkpointed_value(apply, |_| {
                if let Err(error) = Self::ensure_store_token_layout_claim(store, embedder) {
                    if Self::is_token_layout_mismatch(&error) {
                        mismatch = true;
                        return ControlFlow::Continue(Ok(()));
                    }
                    return ControlFlow::Continue(Err(error));
                }
                if needs_save_native {
                    if let Err(error) =
                        store.save_native_dimension(&embedder.native_source_key(), dim)
                    {
                        return ControlFlow::Continue(Err(error));
                    }
                }
                ControlFlow::Continue(Ok(()))
            })?;
            match persisted {
                FenceOutcome::Applied(()) => {
                    if mismatch {
                        return Ok(FenceOutcome::Applied(None));
                    }
                }
                FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
                FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
                FenceOutcome::Released => return Ok(FenceOutcome::Released),
            }
        }
        Ok(FenceOutcome::Applied(Some(dim)))
    }

    pub(super) fn resolve_pass_dimension<F>(
        store: &Store,
        embedder: &Embedder,
        should_continue: Option<&(dyn Fn() -> bool + Sync)>,
        apply: &mut F,
        mut retry_transient: Option<&mut (dyn FnMut() -> bool + '_)>,
    ) -> Result<FenceOutcome<usize>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut() -> Result<(), SearchError>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        embedder.config().validate()?;
        Self::check_store_token_layout_claim_compatible(store, embedder)?;
        if let Some(dim) = embedder.load_stored_native_dimension(store)? {
            return Ok(FenceOutcome::Applied(dim));
        }
        let stopped = || should_continue.is_some_and(|keep_going| !keep_going());
        if stopped() {
            return Ok(FenceOutcome::Released);
        }
        let admitted = match retry_transient.as_deref_mut() {
            Some(retry) => {
                let mut retry_if_running = || !stopped() && retry();
                Self::fenced_value_retrying(apply, || Ok(()), &mut retry_if_running)?
            }
            None => Self::fenced_value(apply, || Ok(()))?,
        };
        if stopped() {
            return Ok(FenceOutcome::Released);
        }
        match admitted {
            FenceOutcome::Applied(()) => {}
            FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
            FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
            FenceOutcome::Released => return Ok(FenceOutcome::Released),
        }
        let dim = crate::ports::EmbeddingGenerator::resolve_dimension(embedder)?;
        if stopped() {
            return Ok(FenceOutcome::Released);
        }
        if embedder.is_native_dim() {
            let saved = match retry_transient {
                Some(retry) => {
                    let mut retry_if_running = || !stopped() && retry();
                    Self::fenced_value_retrying(
                        apply,
                        || store.save_native_dimension(&embedder.native_source_key(), dim),
                        &mut retry_if_running,
                    )?
                }
                None => Self::fenced_value(apply, || {
                    store.save_native_dimension(&embedder.native_source_key(), dim)
                })?,
            };
            if stopped() {
                return Ok(FenceOutcome::Released);
            }
            match saved {
                FenceOutcome::Applied(()) => {}
                FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
                FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
                FenceOutcome::Released => return Ok(FenceOutcome::Released),
            }
        }
        Ok(FenceOutcome::Applied(dim))
    }

    pub(super) fn cancelled_pass_index(
        store: &Store,
        embedder: &Embedder,
        progress: Option<&Arc<IndexProgress>>,
        outcome: FenceOutcome<usize>,
    ) -> Result<(VectorIndex, FenceOutcome<()>), SearchError> {
        let (state, unit) = match outcome {
            FenceOutcome::TransientRefusal => {
                (IndexPassState::Failed, FenceOutcome::TransientRefusal)
            }
            FenceOutcome::Superseded => (IndexPassState::Superseded, FenceOutcome::Superseded),
            FenceOutcome::Released => (IndexPassState::Cancelled, FenceOutcome::Released),
            FenceOutcome::Applied(_) => unreachable!(),
        };
        if let Some(progress) = progress {
            let mut pass = progress.begin_pass();
            pass.finish(state);
        }
        let index =
            match store.stored_dimension(embedder.model_id(), embedder.token_layout_claim())? {
                Some(dim) => {
                    let (_, data) = Self::load_embeddings_for_profile(store, embedder, dim)?;
                    VectorIndex::build(dim, &data)?
                }
                None => VectorIndex::new(1)?,
            };
        Ok((index, unit))
    }
}
