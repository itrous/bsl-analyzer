use super::{write_body_patch, BodyPatch, GraphBuildSummary, GraphMeta, PatchError};
use rusqlite::Connection;
use std::{path::Path, sync::Arc, time::Duration};

const PATCH_LOCK_WAIT: Duration = Duration::from_millis(250);

/// A patch written to the graph database and not yet committed. Dropping it rolls the
/// transaction back before the connection closes.
pub(crate) struct PatchTransaction {
    conn: Option<Connection>,
    summary: Option<GraphBuildSummary>,
}

impl PatchTransaction {
    /// Make the patch durable. On failure the transaction is rolled back where it can be; the
    /// caller settles what the file holds by its `publication_id`.
    pub(crate) fn commit(mut self) -> rusqlite::Result<GraphBuildSummary> {
        let conn = self.conn.take().expect("a patch transaction commits once");
        let summary = self.summary.take().expect("a patch transaction holds its summary");
        let result = { conn.execute_batch("COMMIT") };
        match result {
            Ok(()) => Ok(summary),
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }
}

impl Drop for PatchTransaction {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let _ = conn.execute_batch("ROLLBACK");
        }
    }
}

/// Write `patch` into the published graph database `db_path` inside one transaction, without
/// committing it. Nothing else has the file open in this process (the caller holds reads back).
/// The journal is kept between transactions and truncated to nothing, so a crash leaves a
/// journal the next open rolls back: the file holds the old publication or the new one, never
/// a mix. Data, derived counts, unread files, `publication_id`, revision, fingerprints and the
/// final `force_stale` are all in this transaction; nothing is written after it.
pub(crate) fn begin_body_patch(
    db_path: &Path,
    project: &crate::graph::ProjectSnapshot,
    universe: &crate::graph::universe::ScannedUniverse,
    patch: &BodyPatch,
    meta: &GraphMeta,
    force_stale: bool,
    budget: Duration,
) -> Result<PatchTransaction, PatchError> {
    let failed = |error: rusqlite::Error| PatchError::Failed(error.into());
    let conn = Connection::open(db_path).map_err(failed)?;
    conn.busy_timeout(PATCH_LOCK_WAIT).map_err(failed)?;
    // The settings that make a commit durable are read back: a connection that silently kept
    // another journal mode or `synchronous` would weaken the file it writes into.
    let mode: String =
        conn.query_row("PRAGMA journal_mode = PERSIST", [], |r| r.get(0)).map_err(failed)?;
    conn.execute_batch("PRAGMA journal_size_limit = 0; PRAGMA synchronous = FULL;")
        .map_err(failed)?;
    let synchronous: i64 =
        conn.query_row("PRAGMA synchronous", [], |r| r.get(0)).map_err(failed)?;
    if !mode.eq_ignore_ascii_case("persist") || synchronous != 2 {
        return Err(PatchError::Failed(anyhow::anyhow!(
            "graph database refused durable settings: journal_mode={mode}, synchronous={synchronous}"
        )));
    }
    match conn.execute_batch("BEGIN IMMEDIATE") {
        Ok(()) => {}
        Err(rusqlite::Error::SqliteFailure(code, _))
            if code.code == rusqlite::ErrorCode::DatabaseBusy =>
        {
            return Err(PatchError::Busy);
        }
        Err(error) => return Err(failed(error)),
    }
    let interrupt = conn.get_interrupt_handle();
    let transaction = PatchTransaction { conn: Some(conn), summary: None };

    // The budget interrupts the statement in flight; the rollback follows when the
    // transaction is dropped.
    let (finished, timeout) = std::sync::mpsc::channel::<()>();
    let expired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watchdog = {
        let expired = Arc::clone(&expired);
        std::thread::spawn(move || {
            if timeout.recv_timeout(budget) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                expired.store(true, std::sync::atomic::Ordering::SeqCst);
                interrupt.interrupt();
            }
        })
    };
    let conn = transaction.conn.as_ref().expect("the connection is open until commit");
    let started = std::time::Instant::now();
    let written = write_body_patch(conn, project, universe, patch, meta, force_stale);
    drop(finished);
    let _ = watchdog.join();
    // Finishing late is an overrun too: the budget bounds how long the file is held.
    let overran = expired.load(std::sync::atomic::Ordering::SeqCst) || started.elapsed() > budget;
    match written {
        Ok(_) | Err(_) if overran => Err(PatchError::Budget),
        Ok(summary) => {
            let mut transaction = transaction;
            transaction.summary = Some(summary);
            Ok(transaction)
        }
        Err(error) => Err(PatchError::Failed(error)),
    }
}
