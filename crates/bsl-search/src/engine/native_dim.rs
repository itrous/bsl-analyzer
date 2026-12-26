use super::{Embedder, FenceOutcome, SearchEngine, Store, VectorIndex};
use crate::error::SearchError;
use std::ops::ControlFlow;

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
    /// or learned native width strictly under `apply`, using short busy-timeout admissions so
    /// a contending SQLite writer never pins the workspace lease. Returns
    /// `Ok(FenceOutcome::Applied(None))` when the store has an incompatible token layout claim
    /// and the caller should fall back to FTS-only.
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
        let native_source_key = embedder.is_native_dim().then(|| embedder.native_source_key());
        let already_stored_native = match native_source_key.as_deref() {
            Some(key) => store.stored_native_dimension(key)?.is_some(),
            None => true,
        };
        let dim = embedder.index_dimension(store)?;
        let token_layout_to_write = match embedder.token_layout_claim() {
            Some(claim) if !store.token_layout_claim_matches(claim)? => {
                Some((crate::token_policy::SEGMENTATION_VERSION, claim))
            }
            _ => None,
        };
        let native_width_to_write =
            native_source_key.as_deref().filter(|_| !already_stored_native).map(|key| (key, dim));
        if token_layout_to_write.is_none() && native_width_to_write.is_none() {
            return Ok(FenceOutcome::Applied(Some(dim)));
        }

        enum CommitAttempt {
            Committed,
            Mismatch,
            Retry(SearchError),
        }
        let deadline = std::time::Instant::now() + crate::store::DEFAULT_BUSY_TIMEOUT;
        loop {
            let persisted = Self::fenced_checkpointed_value(&mut *apply, |_| {
                match store.commit_open_metadata_with_busy_timeout(
                    token_layout_to_write,
                    native_width_to_write,
                    crate::store::FENCED_OPEN_BUSY_TIMEOUT,
                ) {
                    Ok(()) => ControlFlow::Continue(Ok(CommitAttempt::Committed)),
                    Err(error) if Self::is_token_layout_mismatch(&error) => {
                        ControlFlow::Continue(Ok(CommitAttempt::Mismatch))
                    }
                    Err(error) if crate::store::sqlite_bootstrap_retryable(&error) => {
                        ControlFlow::Continue(Ok(CommitAttempt::Retry(error)))
                    }
                    Err(error) => ControlFlow::Continue(Err(error)),
                }
            })?;
            match persisted {
                FenceOutcome::Applied(CommitAttempt::Committed) => {
                    return Ok(FenceOutcome::Applied(Some(dim)));
                }
                FenceOutcome::Applied(CommitAttempt::Mismatch) => {
                    return Ok(FenceOutcome::Applied(None));
                }
                FenceOutcome::Applied(CommitAttempt::Retry(error)) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(error);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
                FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
                FenceOutcome::Released => return Ok(FenceOutcome::Released),
            }
        }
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
        let mut stopped_during_retry = false;
        let admitted = match retry_transient.as_deref_mut() {
            Some(retry) => {
                let mut retry_if_running = || {
                    if stopped() {
                        stopped_during_retry = true;
                        return false;
                    }
                    if !retry() {
                        return false;
                    }
                    if stopped() {
                        stopped_during_retry = true;
                        return false;
                    }
                    true
                };
                Self::fenced_value_retrying(apply, || Ok(()), &mut retry_if_running)?
            }
            None => Self::fenced_value(apply, || Ok(()))?,
        };
        match admitted {
            FenceOutcome::Applied(()) if stopped() => return Ok(FenceOutcome::Released),
            FenceOutcome::Applied(()) => {}
            FenceOutcome::TransientRefusal if stopped_during_retry => {
                return Ok(FenceOutcome::Released);
            }
            FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
            FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
            FenceOutcome::Released => return Ok(FenceOutcome::Released),
        }
        let dim = match crate::ports::EmbeddingGenerator::resolve_dimension(embedder) {
            Ok(dim) => dim,
            Err(_) if stopped() => return Ok(FenceOutcome::Released),
            Err(error) => return Err(error),
        };
        if stopped() {
            return Ok(FenceOutcome::Released);
        }
        if embedder.is_native_dim() {
            let persist = || store.save_native_dimension(&embedder.native_source_key(), dim);
            let mut save_stopped_during_retry = false;
            let saved = match retry_transient {
                Some(retry) => {
                    let mut retry_if_running = || {
                        if stopped() {
                            save_stopped_during_retry = true;
                            return false;
                        }
                        if !retry() {
                            return false;
                        }
                        if stopped() {
                            save_stopped_during_retry = true;
                            return false;
                        }
                        true
                    };
                    Self::fenced_value_retrying(apply, persist, &mut retry_if_running)?
                }
                None => Self::fenced_value(apply, persist)?,
            };
            match saved {
                FenceOutcome::Applied(()) if stopped() => {
                    return Ok(FenceOutcome::Released);
                }
                FenceOutcome::Applied(()) => {}
                FenceOutcome::TransientRefusal if save_stopped_during_retry => {
                    return Ok(FenceOutcome::Released);
                }
                FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
                FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
                FenceOutcome::Released => return Ok(FenceOutcome::Released),
            }
        }
        Ok(FenceOutcome::Applied(dim))
    }

    /// Build the fallback `VectorIndex` when a standalone pass exits before entering
    /// `run_embedding_pass_owned`. If the embedder already measured its width, enforce the
    /// profile against that measured width instead of blindly trusting the DB's stored width.
    pub(super) fn cancelled_pass_index(
        store: &Store,
        embedder: &Embedder,
        outcome: FenceOutcome<usize>,
    ) -> Result<(VectorIndex, FenceOutcome<()>), SearchError> {
        let unit = match outcome {
            FenceOutcome::TransientRefusal => FenceOutcome::TransientRefusal,
            FenceOutcome::Superseded => FenceOutcome::Superseded,
            FenceOutcome::Released => FenceOutcome::Released,
            FenceOutcome::Applied(_) => unreachable!(),
        };
        let known_dim = match embedder.dim() {
            0 => store.stored_dimension(embedder.model_id(), embedder.token_layout_claim())?,
            dim => Some(dim),
        };
        let index = match known_dim {
            Some(dim) => {
                let unclaimed_empty = embedder
                    .token_layout_claim()
                    .is_some_and(|claim| !store.token_layout_claim_matches(claim).unwrap_or(false))
                    && store.stored_embedding_count()? == 0;
                if unclaimed_empty {
                    VectorIndex::new(dim)?
                } else {
                    let (_, data) = Self::load_embeddings_for_profile(store, embedder, dim)?;
                    VectorIndex::build(dim, &data)?
                }
            }
            None => VectorIndex::new(1)?,
        };
        Ok((index, unit))
    }
}
