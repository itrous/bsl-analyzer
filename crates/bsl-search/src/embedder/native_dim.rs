use super::Embedder;
use crate::error::SearchError;
use crate::ports::EmbeddingGenerator;

impl Embedder {
    pub(crate) fn is_native_dim(&self) -> bool {
        self.config.dim.is_none()
    }

    pub(crate) fn native_source_key(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        for field in [
            b"bsl-search-native-dim-v1".as_slice(),
            self.storage_identity().as_bytes(),
            self.token_layout_claim().unwrap_or("").as_bytes(),
            self.config.base_url.as_bytes(),
            self.config.provider.as_deref().unwrap_or("").as_bytes(),
        ] {
            hasher.update(&(field.len() as u64).to_le_bytes());
            hasher.update(field);
        }
        hasher.finalize().to_hex().to_string()
    }

    pub(crate) fn load_stored_native_dimension(
        &self,
        store: &crate::Store,
    ) -> Result<Option<usize>, SearchError> {
        if let Some(dim) = self.width.get().copied() {
            return Ok(Some(dim));
        }
        if let Some(dim) = store.stored_native_dimension(&self.native_source_key())? {
            return Ok(Some(*self.width.get_or_init(|| dim)));
        }
        Ok(None)
    }

    /// Seed width from on-disk metadata without network I/O for HTTP-free cache reads.
    pub(crate) fn seed_stored_dimension_no_http(
        &self,
        store: &crate::Store,
    ) -> Result<(), SearchError> {
        if self.load_stored_native_dimension(store)?.is_none() {
            if let Some(dim) = store.stored_dimension(self.model_id(), self.token_layout_claim())? {
                self.width.get_or_init(|| dim);
            }
        }
        Ok(())
    }

    pub(crate) fn index_dimension(&self, store: &crate::Store) -> Result<usize, SearchError> {
        if let Some(dim) = self.load_stored_native_dimension(store)? {
            return Ok(dim);
        }
        self.resolve_dimension()
    }
}
