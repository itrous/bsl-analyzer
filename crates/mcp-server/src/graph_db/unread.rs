//! Preserve structured file identities across partial graph publications.
use anyhow::Context;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredFileKey {
    root_id: String,
    path: String,
}

pub(super) fn write_unread_keys(
    conn: &rusqlite::Connection,
    unread: &std::collections::BTreeSet<bsl_search::FileKey>,
) -> anyhow::Result<()> {
    let list: Vec<StoredFileKey> = unread
        .iter()
        .map(|key| StoredFileKey { root_id: key.root_id.clone(), path: key.path.clone() })
        .collect();
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('unread_paths', ?1)",
        rusqlite::params![serde_json::to_string(&list)?],
    )?;
    Ok(())
}

/// The same modules, read STRICTLY: every writer of the current schema records the key, even
/// as an empty list, so an absent key, a query that fails or a payload that will not decode is
/// a failure to LOOK, not an empty answer. The structured key is retained
/// all the way to recovery; it must never be flattened with a separator that can collide with a
/// root or path.
pub(crate) fn read_unread_keys_strict(
    conn: &rusqlite::Connection,
) -> anyhow::Result<Vec<bsl_search::FileKey>> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM meta WHERE key = 'unread_paths'", [], |r| r.get(0))
        .optional()
        .context("reading unread_paths")?;
    let Some(raw) = raw else {
        anyhow::bail!("missing unread_paths metadata");
    };
    let keys = serde_json::from_str::<Vec<StoredFileKey>>(&raw)
        .context("decoding structured unread_paths")?;
    Ok(keys.into_iter().map(|key| bsl_search::FileKey::new(key.root_id, key.path)).collect())
}

/// The modules an artefact recorded as unreadable when it was built or last patched. This
/// lenient view is used for counts and diagnostics; it keeps the structured key even when a
/// caller elects to ignore a metadata read error, and is deliberately not an authority for
/// retiring recovery obligations.
pub(crate) fn read_unread_paths(conn: &rusqlite::Connection) -> Vec<bsl_search::FileKey> {
    read_unread_keys_strict(conn).unwrap_or_default()
}
