use super::{Embedder, FenceOutcome, SearchEngine, Store};
use crate::error::SearchError;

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

    /// Resolve width for opening a semantic engine without mutating `token_layout_claim_v1`
    /// before a dimension probe succeeds. Returns `Ok(None)` when the store has an incompatible
    /// token layout claim and the caller should fall back to FTS-only.
    pub(super) fn resolve_open_dimension(
        store: &Store,
        embedder: &Embedder,
    ) -> Result<Option<(usize, bool)>, SearchError> {
        if let Err(error) = Self::check_store_token_layout_claim_compatible(store, embedder) {
            if Self::is_token_layout_mismatch(&error) {
                return Ok(None);
            }
            return Err(error);
        }
        let already_stored_native =
            embedder.is_native_dim() && embedder.load_stored_native_dimension(store)?.is_some();
        let dim = embedder.index_dimension(store)?;
        if let Err(error) = Self::ensure_store_token_layout_claim(store, embedder) {
            if Self::is_token_layout_mismatch(&error) {
                return Ok(None);
            }
            return Err(error);
        }
        Ok(Some((dim, already_stored_native)))
    }

    pub(super) fn persist_native_dimension_if_new(
        store: &Store,
        embedder: &Embedder,
        dim: usize,
        already_stored_native: bool,
    ) -> Result<(), SearchError> {
        if embedder.is_native_dim() && !already_stored_native {
            store.save_native_dimension(&embedder.native_source_key(), dim)?;
        }
        Ok(())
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
        if should_continue.is_some_and(|keep_going| !keep_going()) {
            return Ok(FenceOutcome::Released);
        }
        let admitted = match retry_transient.as_deref_mut() {
            Some(retry) => Self::fenced_value_retrying(apply, || Ok(()), retry)?,
            None => Self::fenced_value(apply, || Ok(()))?,
        };
        match admitted {
            FenceOutcome::Applied(()) => {}
            FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
            FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
            FenceOutcome::Released => return Ok(FenceOutcome::Released),
        }
        let dim = crate::ports::EmbeddingGenerator::resolve_dimension(embedder)?;
        if embedder.is_native_dim() {
            let saved = match retry_transient {
                Some(retry) => Self::fenced_value_retrying(
                    apply,
                    || store.save_native_dimension(&embedder.native_source_key(), dim),
                    retry,
                )?,
                None => Self::fenced_value(apply, || {
                    store.save_native_dimension(&embedder.native_source_key(), dim)
                })?,
            };
            match saved {
                FenceOutcome::Applied(()) => {}
                FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
                FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
                FenceOutcome::Released => return Ok(FenceOutcome::Released),
            }
        }
        Ok(FenceOutcome::Applied(dim))
    }
}
