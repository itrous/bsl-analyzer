//! Streaming search-index chunk writer for the fused cold graph build.

use std::path::{Path, PathBuf};

use bsl_search::SearchEngine;

use crate::workspace_lease::{LeaseOperationError, LeaseOperationOutcome};

use super::{LoadFailure, LoadFailureReason};

#[cfg(test)]
thread_local! {
    pub(super) static FUSED_FILE_COMMITTED_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Translates the graph pass's [`ide::ChunkRow`] stream into the search store for the
/// fused cold build. Filters to files under the search source root, writes each file's
/// chunks + FTS + graph context with NO embedding (filled later by
/// [`SearchEngine::embed_pending_chunks_standalone`]), and records the blake3 of the file's bytes
/// as the skip hash — matching the standalone indexer so a later run reuses unchanged
/// files.
pub(super) struct FusedChunkWriter<'e> {
    engine: &'e mut SearchEngine,
    lease: crate::workspace_lease::WorkspaceLease,
    /// The engine's root table, cloned so writing through `engine` stays possible while
    /// attributing paths. Every registered root is indexed, and a file's key is decided by the
    /// same longest-prefix attribution the rest of the index uses.
    roots: Option<bsl_search::WorkspaceRoots>,
    /// Both spellings are needed when no root table is configured: the scan can emit
    /// the walked path while Windows canonicalization adds a verbatim-path prefix.
    source_root: PathBuf,
    canonical_source_root: Option<PathBuf>,
    pub(super) failure: Option<LoadFailure>,
    /// A source pause skipped at least one module; the caller must discard this
    /// build's publication and rebuild after the pause lifts.
    pub(super) paused: bool,
    observation: Option<bsl_search::lifecycle::Batch>,
}

impl<'e> FusedChunkWriter<'e> {
    pub(super) fn new(
        engine: &'e mut SearchEngine,
        source_path: PathBuf,
        lease: crate::workspace_lease::WorkspaceLease,
    ) -> Self {
        let roots = engine.workspace_roots().cloned();
        let canonical_source_root = source_path.canonicalize().ok();
        let observation = Some(bsl_search::lifecycle::Batch::new(
            engine.store().db_path(),
            bsl_search::lifecycle::Reason::ExplicitRebuild,
        ));
        Self {
            engine,
            lease,
            roots,
            source_root: source_path,
            canonical_source_root,
            failure: None,
            paused: false,
            observation,
        }
    }

    pub(super) fn finish(&mut self, outcome: bsl_search::lifecycle::Outcome) {
        if let Some(observation) = self.observation.take() {
            observation.finish(outcome);
        }
    }

    /// The store key of one emitted module, or `None` when it belongs to no registered root.
    fn key_of(&self, disk_path: &Path) -> Option<bsl_search::FileKey> {
        let Some(roots) = self.roots.as_ref() else {
            let rel = if let Ok(rel) = disk_path.strip_prefix(&self.source_root) {
                rel.to_path_buf()
            } else {
                // A file that can no longer be canonicalized still has a key: the rows carry
                // its canonical spelling already, and the read that follows reports it.
                let canonical_root = self.canonical_source_root.as_ref()?;
                let canonical =
                    disk_path.canonicalize().unwrap_or_else(|_| disk_path.to_path_buf());
                canonical.strip_prefix(canonical_root).ok()?.to_path_buf()
            };
            let rel = rel.to_string_lossy().replace('\\', "/");
            return (!rel.is_empty()).then(|| bsl_search::FileKey::configuration(rel));
        };
        roots.key_of_path(disk_path)
    }
}

impl ide::FusedChunkSink for FusedChunkWriter<'_> {
    fn emit_chunks(
        &mut self,
        rows: &[ide::ChunkRow],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let context = self.observation.as_ref().expect("fused writer not finished").context();
        context.in_scope(|| {
            // The producer emits a module's chunks consecutively, so group consecutive
            // same-path rows into one per-file write (each module appears once per batch).
            let mut groups: Vec<(String, Vec<bsl_search::Chunk>, Vec<Option<String>>)> = Vec::new();
            for row in rows {
                if groups.last().map(|(p, _, _)| p.as_str()) != Some(row.path.as_str()) {
                    groups.push((row.path.clone(), Vec::new(), Vec::new()));
                }
                let (_, chunks, ctxs) = groups.last_mut().expect("just pushed");
                chunks.push(bsl_search::Chunk {
                    kind: row.kind,
                    name: row.symbol.clone(),
                    is_export: row.is_export,
                    annotations: row.annotations.clone(),
                    line_start: row.line_start,
                    line_end: row.line_end,
                    text: row.text.clone(),
                });
                ctxs.push(row.graph_context.clone());
            }

            for (abs, chunks, ctxs) in &mut groups {
                // Graph paths use `/` even on Windows. A canonical Windows path can start
                // with `\\?\`; turning that prefix into `//?/` makes it unreadable there.
                #[cfg(windows)]
                let disk_path = std::path::PathBuf::from(abs.replace('/', "\\"));
                #[cfg(not(windows))]
                let disk_path = std::path::PathBuf::from(abs.as_str());
                // A module outside every registered root is not this index's business. With a table
                // configured that means "under no declared root"; without one it means "outside the
                // configuration", which is the prefix check this used to be — a separator boundary
                // included, so `…/cf_ext` is never mistaken for a file inside `…/cf`.
                let Some(key) = self.key_of(&disk_path) else {
                    continue;
                };
                // Fused IDE rows also contain contexts for path-fallback methods, but the
                // published MCP provider enriches only metadata-shaped module paths. Keep
                // this persisted embedding context on that same store-key policy.
                if chunks
                    .iter()
                    .all(|chunk| ide::method_id_for_path(&key.path, &chunk.name).is_none())
                {
                    ctxs.fill(None);
                }
                // Check the pause against both the canonical path and the declared root
                // spelling (the row is canonical for a symlinked configuration root), and
                // mark the build for a fresh attempt rather than publishing a partial index.
                let walked_path = self
                    .roots
                    .as_ref()
                    .and_then(|roots| roots.resolve_walked(&key))
                    .unwrap_or_else(|| disk_path.clone());
                let bytes =
                    match stdx::read_gate::read_unless_paused_aliased(&disk_path, &walked_path) {
                        Ok(Some(b)) => b,
                        Ok(None) => {
                            self.paused = true;
                            continue;
                        }
                        Err(_) => {
                            bsl_search::lifecycle::decision(
                                self.engine.store().db_path(),
                                &key,
                                bsl_search::lifecycle::Reason::ReadError,
                                None,
                                None,
                            );
                            continue; // unreadable now → leave for the standalone indexer
                        }
                    };
                // The fused writer is one of the index-write paths, so the spelling it reached
                // this module through is recorded beside the key: a removal arriving as that
                // path finds it even when re-attribution cannot (github#192). Best effort —
                // losing the pair costs the fallback, not the build.
                if let Err(error) = self.engine.record_workspace_path_spelling(&disk_path, &key) {
                    tracing::warn!(
                        path = ?disk_path,
                        "failed to record the fused writer's path spelling: {error}"
                    );
                }
                let hash = bsl_search::content_blake3(&bytes);
                // Skip a file whose content is byte-identical to what is already stored: its
                // chunks and (paid-for) embeddings are kept. Re-ingesting would DELETE+reinsert
                // them with a NULL embedding and force a needless re-embed of the whole corpus on
                // every graph rebuild — the exact cost this avoids. The graph itself still rebuilds
                // fully (its own concern); only the embeddings stay incremental.
                //
                // Trade-off: the stored graph context records a method's *outbound* edges (whom it
                // calls / which metadata it reads). If a CALLEE is renamed or removed, an unchanged
                // caller's stored context can name the old target until that caller is itself
                // touched (or a `force_stale` rebuild re-ingests it). We accept this small
                // cross-file staleness in the embedding's context rather than re-embed every caller
                // of any changed symbol — embeddings are an approximation and this self-heals on the
                // next edit of the affected file.
                let stored = self.engine.store().file_hash(&key.root_id, &key.path);
                let reason = bsl_search::lifecycle::hash_reason(
                    stored.as_ref().map(|value| value.as_deref()).map_err(|_| ()),
                    &hash,
                );
                bsl_search::lifecycle::decision(
                    self.engine.store().db_path(),
                    &key,
                    reason,
                    stored.as_ref().ok().and_then(|value| value.as_deref()),
                    Some(&hash),
                );
                if reason == bsl_search::lifecycle::Reason::Unchanged {
                    continue;
                }
                match bsl_search::lifecycle::with_reason(reason, || {
                    self.lease.publish_checkpointed(|checkpoint| {
                        self.engine
                            .ingest_fused_file_checkpointed(&key, &hash, chunks, ctxs, checkpoint)
                    })
                }) {
                    LeaseOperationOutcome::Applied(()) => {}
                    LeaseOperationOutcome::OperationError(LeaseOperationError::Operation(
                        error,
                    )) => {
                        self.failure = Some(LoadFailure::operation(&error));
                        return Err(error.into());
                    }
                    LeaseOperationOutcome::OperationError(LeaseOperationError::Lease(error)) => {
                        self.failure = Some(LoadFailure::operation(error));
                        return Err(std::io::Error::other("fused ingest stopped").into());
                    }
                    LeaseOperationOutcome::TransientRefusal => {
                        self.failure = Some(LoadFailure::new(
                            LoadFailureReason::TransientRefusal,
                            "workspace cache ownership was temporarily refused during fused ingest",
                        ));
                        return Err(std::io::Error::other("fused ingest stopped").into());
                    }
                    LeaseOperationOutcome::Superseded => {
                        self.failure = Some(LoadFailure::new(
                            LoadFailureReason::Superseded,
                            "workspace cache ownership was superseded during fused ingest",
                        ));
                        return Err(std::io::Error::other("fused ingest stopped").into());
                    }
                    LeaseOperationOutcome::Released => {
                        self.failure = Some(LoadFailure::new(
                            LoadFailureReason::Released,
                            "workspace cache ownership was released during fused ingest",
                        ));
                        return Err(std::io::Error::other("fused ingest stopped").into());
                    }
                }
                #[cfg(test)]
                FUSED_FILE_COMMITTED_HOOK.with(|hook| {
                    if let Some(hook) = hook.borrow_mut().take() {
                        hook();
                    }
                });
            }
            Ok(())
        })
    }
}
