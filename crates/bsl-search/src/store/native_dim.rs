use super::{
    token_layout_error, validate_complete_source_provenance, Store, EMBED_TEXT_VERSION,
    PROFILE_NATIVE_WIDTH_KEY, TOKEN_LAYOUT_VERSION,
};
use crate::error::SearchError;
use rusqlite::{params, OptionalExtension, TransactionBehavior};

impl Store {
    /// Validate that the store can accept the opt-in source-part layout without writing a claim,
    /// reading on a single consistent SQLite snapshot.
    pub(crate) fn check_token_layout_claim_compatible(
        &self,
        layout_version: &str,
        claim: &str,
    ) -> Result<(), SearchError> {
        if layout_version != TOKEN_LAYOUT_VERSION || claim.is_empty() {
            return Err(token_layout_error());
        }
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        Self::check_token_layout_claim_with_persist(&tx, Some(claim), &[], false)?;
        validate_complete_source_provenance(&tx)?;
        Ok(())
    }

    pub(crate) fn stored_native_dimension(
        &self,
        native_source_key: &str,
    ) -> Result<Option<usize>, SearchError> {
        let text_version: i64 = self.conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if text_version != EMBED_TEXT_VERSION {
            return Ok(None);
        }
        let stored = self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [PROFILE_NATIVE_WIDTH_KEY], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        Ok(stored
            .as_deref()
            .and_then(|value| value.strip_prefix(native_source_key))
            .and_then(|rest| rest.strip_prefix(':'))
            .and_then(|dim| dim.parse::<usize>().ok())
            .filter(|dim| *dim > 0))
    }

    pub(crate) fn save_native_dimension(
        &self,
        native_source_key: &str,
        dim: usize,
    ) -> Result<(), SearchError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![PROFILE_NATIVE_WIDTH_KEY, format!("{native_source_key}:{dim}")],
        )?;
        Ok(())
    }
}
