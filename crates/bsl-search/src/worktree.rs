//! Connection-local search over saved extension overrides.
use crate::document::{prepare_indexed_documents, semantic_text_for_indexed_document};
use crate::lexical::lexical_hits_for_documents;
use crate::workspace_overlay::cosine_similarity;
use crate::{
    Chunker, Embedder, EmbeddingExecutionPolicy, EmbeddingFailure, EmbeddingFailureCode, FileKey,
    IndexedDocument, SearchError, SearchHit,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// Public reasons contain no document text, credentials, or provider response.
#[derive(Clone, Copy, PartialEq, Eq, Debug, thiserror::Error, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeVectorError {
    #[error("invalid_vector_budget")]
    InvalidBudget,
    #[error("vectors_disabled")]
    Disabled,
    #[error("provider_unavailable")]
    ProviderUnavailable,
    #[error("vector_budget_exhausted")]
    BudgetExhausted,
    #[error("vector_work_cancelled")]
    Cancelled,
    #[error("owner_lost")]
    OwnerLost,
    #[error("vector_work_busy")]
    Busy,
    #[error("vectors_pending")]
    Pending,
    #[error("vector_memory_limit")]
    MemoryLimit,
    #[error("vector_retry_deadline")]
    Deadline,
    #[error(transparent)]
    Embedding(EmbeddingFailure),
}

impl From<SearchError> for WorktreeVectorError {
    fn from(error: SearchError) -> Self {
        Self::Embedding(
            error
                .embedding_failure()
                .unwrap_or_else(|| EmbeddingFailure::new(EmbeddingFailureCode::EmbeddingFailed)),
        )
    }
}

/// Traffic paid by this connection across all saved generations.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct WorktreeVectorUsage {
    /// Attempted document POSTs, including failed attempts.
    pub requests: u64,
    /// Sum of serialized UTF-8 request body lengths.
    pub bytes: u64,
}

/// Coverage remains observable even when a query has no hits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct WorktreeVectorStatus {
    /// Number of searchable chunks in this saved generation.
    pub documents: usize,
    /// Chunks with a compatible, published document vector.
    pub embedded: usize,
    /// Document traffic since this connection was established.
    pub usage: WorktreeVectorUsage,
    /// Cause of a semantic shortfall, independently of lexical availability.
    pub reason: Option<WorktreeVectorError>,
}

struct Connection {
    limits: Option<(u64, u64)>,
    usage: Mutex<WorktreeVectorUsage>,
    worker: Mutex<()>,
    max_request_time: Duration,
}

impl Connection {
    fn charge(&self, len: usize) -> Result<(), WorktreeVectorError> {
        let (requests, bytes) = self.limits.ok_or(WorktreeVectorError::Disabled)?;
        let mut usage = self.usage.lock().unwrap();
        let len = u64::try_from(len).map_err(|_| WorktreeVectorError::BudgetExhausted)?;
        if usage.requests >= requests || len > bytes - usage.bytes {
            return Err(WorktreeVectorError::BudgetExhausted);
        }
        usage.requests += 1;
        usage.bytes += len;
        Ok(())
    }
}

/// Create one per connection. Only its own previous generation can donate vectors.
pub struct WorktreeSearchSession(Arc<Connection>);

impl WorktreeSearchSession {
    /// A missing budget permits lexical search only.
    pub fn new(budget: Option<(u64, u64)>) -> Result<Self, WorktreeVectorError> {
        Self::with_request_timeout(budget, Duration::MAX)
    }

    /// Bound a provider call by the lifetime available to the daemon after disconnect.
    pub fn with_request_timeout(
        budget: Option<(u64, u64)>,
        max_request_time: Duration,
    ) -> Result<Self, WorktreeVectorError> {
        if matches!(budget, Some((0, _) | (_, 0))) {
            return Err(WorktreeVectorError::InvalidBudget);
        }
        Ok(Self(Arc::new(Connection {
            limits: budget,
            usage: Mutex::default(),
            worker: Mutex::default(),
            max_request_time,
        })))
    }

    /// The fixed connection state may be counted once across overlapping generations.
    pub fn estimated_bytes(&self) -> usize {
        size_of::<Self>() + size_of::<Connection>() + 2 * size_of::<usize>()
    }

    /// Build a network-free generation from the caller's saved, changed files.
    pub fn prepare<'a>(
        &self,
        files: impl IntoIterator<Item = (FileKey, &'a str)>,
        embedder: Option<Embedder>,
        previous: Option<&WorktreeSearchIndex>,
    ) -> Arc<WorktreeSearchIndex> {
        self.prepare_cancellable(files, embedder, previous, || false)
            .expect("unconditional preparation cannot be cancelled")
    }

    /// Abort a superseded generation between files and chunks, without publishing any of it.
    pub fn prepare_cancellable<'a>(
        &self,
        files: impl IntoIterator<Item = (FileKey, &'a str)>,
        embedder: Option<Embedder>,
        previous: Option<&WorktreeSearchIndex>,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<Arc<WorktreeSearchIndex>, WorktreeVectorError> {
        let embedder = self.0.limits.and(embedder).map(|e| e.for_worktree(self.0.max_request_time));
        let reason = if self.0.limits.is_none() {
            Some(WorktreeVectorError::Disabled)
        } else if embedder.is_none() {
            Some(WorktreeVectorError::ProviderUnavailable)
        } else {
            None
        };
        let previous = previous.filter(|old| {
            Arc::ptr_eq(&self.0, &old.connection)
                && embedder
                    .as_ref()
                    .zip(old.embedder.as_ref())
                    .is_some_and(|(new, old)| new.same_worktree_profile(old))
        });
        let mut documents = Vec::new();
        let mut inputs = BTreeMap::<Arc<str>, Option<Arc<[f32]>>>::new();
        let mut bytes = size_of::<WorktreeSearchIndex>();
        let mut document_error = None;
        for (key, source) in files {
            if cancelled() {
                return Err(WorktreeVectorError::Cancelled);
            }
            let (prepared, eligible) =
                match prepare_indexed_documents(&key, source, None, embedder.as_ref()) {
                    Ok((docs, _)) => (docs, embedder.is_some()),
                    Err(error) => {
                        document_error.get_or_insert_with(|| error.into());
                        let (docs, _) = crate::document::prepare_indexed_documents_chunked(
                            &key,
                            source,
                            &Chunker::chunk(source),
                            None,
                        );
                        (docs, false)
                    }
                };
            for document in prepared {
                if cancelled() {
                    return Err(WorktreeVectorError::Cancelled);
                }
                let input = eligible
                    .then(|| semantic_text_for_indexed_document(&document))
                    .and_then(|text| {
                        if let Some((existing, _)) = inputs.get_key_value(text.as_str()) {
                            return Some(existing.clone());
                        }
                        if let Some(embedder) = &embedder {
                            if embedder.token_policy().is_none() {
                                if let Err(error) = embedder.prepare_request(&[text.as_str()]) {
                                    document_error.get_or_insert_with(|| error.into());
                                    return None;
                                }
                            }
                        }
                        let input: Arc<str> = text.into();
                        bytes = bytes.saturating_add(input.len() + 128);
                        inputs.insert(input.clone(), None);
                        Some(input)
                    });
                bytes = bytes
                    .saturating_add(size_of::<(IndexedDocument, Option<Arc<str>>)>() * 2)
                    .saturating_add(document.text.capacity())
                    .saturating_add(document.path.capacity())
                    .saturating_add(document.root_id.capacity())
                    .saturating_add(document.collection.capacity())
                    .saturating_add(document.kind.capacity())
                    .saturating_add(document.symbol_name.capacity())
                    .saturating_add(document.content_hash.capacity())
                    .saturating_add(
                        document.source_span.as_ref().map_or(0, |s| s.parent_symbol.capacity()),
                    );
                documents.push((document, input));
            }
        }
        if let Some(previous) = previous {
            let old = previous.vectors.lock().unwrap();
            for (input, value) in &mut inputs {
                *value = old.get(input).cloned().flatten();
            }
        }
        if cancelled() {
            return Err(WorktreeVectorError::Cancelled);
        }
        Ok(Arc::new(WorktreeSearchIndex {
            connection: self.0.clone(),
            embedder: embedder.map(Arc::new),
            documents,
            vectors: Mutex::new(inputs),
            preparation_error: reason,
            document_error,
            last_error: Mutex::new(None),
            bytes,
        }))
    }
}

/// Searchable data for exactly one saved generation. Only paid vectors can be added.
pub struct WorktreeSearchIndex {
    connection: Arc<Connection>,
    // Embedder::clone constructs fresh default HTTP agents. The background job
    // must keep this connection's timeout and prohibition on redirecting a body.
    embedder: Option<Arc<Embedder>>,
    documents: Vec<(IndexedDocument, Option<Arc<str>>)>,
    vectors: Mutex<VectorsByInput>,
    preparation_error: Option<WorktreeVectorError>,
    document_error: Option<WorktreeVectorError>,
    last_error: Mutex<Option<WorktreeVectorError>>,
    bytes: usize,
}

type VectorsByInput = BTreeMap<Arc<str>, Option<Arc<[f32]>>>;

impl WorktreeSearchIndex {
    /// Report that the daemon's memory admission deferred the pending vectors.
    pub fn defer_for_memory(&self) {
        *self.last_error.lock().unwrap() = Some(WorktreeVectorError::MemoryLimit);
    }
    /// Clone the provider for a single question when the shared engine is busy and this
    /// generation has a budget and prepared semantic input.
    pub fn query_embedder(&self) -> Option<Embedder> {
        self.embedder.as_deref().cloned()
    }

    /// A differently configured provider cannot score this generation's vectors.
    pub fn accepts_query_profile(&self, embedder: &Embedder) -> bool {
        self.embedder.as_ref().is_some_and(|e| e.same_worktree_profile(embedder))
    }
    /// Size estimate of prepared input, lexical documents and resident vectors.
    pub fn estimated_bytes(&self) -> usize {
        let vectors = self.vectors.lock().unwrap();
        vectors
            .values()
            .flatten()
            .fold(self.bytes, |bytes, v| bytes.saturating_add(size_of_val(v.as_ref()) + 32))
    }

    /// Conservative incremental reservation for final vectors, serialized requests, temporary
    /// preparation strings and the bounded provider response body.
    pub fn vector_reserve_bytes(&self) -> usize {
        let Some(embedder) = &self.embedder else { return 0 };
        let vectors = self.vectors.lock().unwrap();
        let missing = vectors.iter().filter(|(_, v)| v.is_none());
        let mut count = 0usize;
        let mut text = 0usize;
        for (key, _) in missing {
            count += 1;
            text = text.saturating_add(
                key.len().saturating_add(embedder.document_prefix().len()).saturating_add(32),
            );
        }
        if count == 0 {
            return 0;
        }
        text.saturating_mul(8)
            .saturating_add(
                count.saturating_mul(embedder.dim().saturating_mul(12).saturating_add(128)),
            )
            .saturating_add(2 * 10 * 1024 * 1024)
    }

    /// Exact symbol names outrank substrings under the existing BSL lexical scorer.
    pub fn lexical_hits(&self, query: &str, limit: usize) -> Vec<SearchHit> {
        lexical_hits_for_documents(self.documents.iter().map(|(doc, _)| doc), query, limit)
    }

    /// Score local vectors with the query embedding already used for the shared index.
    pub fn semantic_hits(&self, query: &[f32], limit: usize) -> Vec<SearchHit> {
        let vectors = self.vectors.lock().unwrap();
        let mut scores: Vec<_> = self
            .documents
            .iter()
            .filter_map(|(doc, key)| {
                let vector = vectors.get(key.as_ref()?)?.as_ref()?;
                (vector.len() == query.len()).then(|| (doc, cosine_similarity(query, vector)))
            })
            .collect();
        drop(vectors);
        scores.sort_by(|a, b| b.1.total_cmp(&a.1));
        scores
            .into_iter()
            .take(limit)
            .map(|(document, score)| SearchHit::from_document(document, score))
            .collect()
    }

    /// Per-document coverage and connection-wide traffic.
    pub fn status(&self) -> WorktreeVectorStatus {
        let vectors = self.vectors.lock().unwrap();
        let embedded = self
            .documents
            .iter()
            .filter(|(_, k)| k.as_ref().and_then(|k| vectors.get(k)).is_some_and(Option::is_some))
            .count();
        let pending = vectors.values().any(Option::is_none);
        let last_error = *self.last_error.lock().unwrap();
        WorktreeVectorStatus {
            documents: self.documents.len(),
            embedded,
            usage: *self.connection.usage.lock().unwrap(),
            reason: last_error
                .or(self.preparation_error)
                .or_else(|| pending.then_some(WorktreeVectorError::Pending))
                .or(self.document_error),
        }
    }

    /// Run under the daemon's background permit. Never retain the saved generation
    /// across a provider call or a lease retry. The callback validates each batch
    /// right before its debit and again before publishing the response.
    pub fn embed_pending(
        index: &Weak<Self>,
        check: impl FnMut(&[FileKey]) -> Result<(), WorktreeVectorError>,
    ) -> Result<(), WorktreeVectorError> {
        Self::embed_pending_with_batch(
            index,
            EmbeddingExecutionPolicy::default().batch_size(),
            check,
        )
    }

    pub fn embed_pending_with_batch(
        index: &Weak<Self>,
        batch_size: usize,
        mut check: impl FnMut(&[FileKey]) -> Result<(), WorktreeVectorError>,
    ) -> Result<(), WorktreeVectorError> {
        let connection = index.upgrade().ok_or(WorktreeVectorError::Cancelled)?.connection.clone();
        let _worker = connection.worker.try_lock().map_err(|_| WorktreeVectorError::Busy)?;
        let result = Self::embed_batches(index, batch_size, &mut check);
        if let Some(current) = index.upgrade() {
            *current.last_error.lock().unwrap() = result.err();
        }
        result
    }

    // One representative per unique input. Retaining document numbers instead
    // of references lets the owner drop all texts while the provider is busy.
    fn pending_documents(&self) -> Vec<usize> {
        let vectors = self.vectors.lock().unwrap();
        let mut by_input = BTreeMap::new();
        for (i, (_, key)) in self.documents.iter().enumerate() {
            if let Some(key) = key {
                if vectors.get(key).is_some_and(Option::is_none) {
                    by_input.entry(key).or_insert(i);
                }
            }
        }
        by_input.into_values().collect()
    }

    fn input(&self, document: usize) -> &Arc<str> {
        self.documents[document].1.as_ref().expect("pending documents have an input")
    }

    fn embed_batches(
        index: &Weak<Self>,
        batch_size: usize,
        check: &mut impl FnMut(&[FileKey]) -> Result<(), WorktreeVectorError>,
    ) -> Result<(), WorktreeVectorError> {
        let current = || index.upgrade().ok_or(WorktreeVectorError::Cancelled);
        let (embedder, pending) = {
            let view = current()?;
            let embedder = view.embedder.clone().ok_or(
                view.preparation_error.unwrap_or(WorktreeVectorError::ProviderUnavailable),
            )?;
            (embedder, view.pending_documents())
        };
        let mut deadline = None;
        let batch_size = batch_size.max(1);
        for batch in pending.chunks(batch_size) {
            let ranges = {
                let view = current()?;
                let texts: Vec<_> = batch.iter().map(|&i| view.input(i).as_ref()).collect();
                embedder.batch_ranges(&texts, batch_size)?
            };
            for range in ranges {
                let ids = &batch[range];
                let (body, mut sources) = {
                    let view = current()?;
                    let texts: Vec<_> = ids.iter().map(|&i| view.input(i).as_ref()).collect();
                    let sources: Vec<_> = ids
                        .iter()
                        .map(|&i| {
                            let doc = &view.documents[i].0;
                            FileKey::new(&doc.root_id, &doc.path)
                        })
                        .collect();
                    (embedder.prepare_request(&texts)?, sources)
                };
                sources.sort_unstable();
                sources.dedup();
                check_owner(index, &mut || check(&sources), &mut deadline)?;
                current()?.connection.charge(body.len())?;
                let paid = embedder.send_background_body(&body, ids.len())?;
                check_owner(index, &mut || check(&sources), &mut deadline)?;
                let view = current()?;
                let mut vectors = view.vectors.lock().unwrap();
                for (&i, vector) in ids.iter().zip(paid) {
                    vectors.insert(Arc::clone(view.input(i)), Some(vector.into()));
                }
            }
        }
        let _ = current()?;
        Ok(())
    }
}

fn check_owner(
    index: &Weak<WorktreeSearchIndex>,
    check: &mut impl FnMut() -> Result<(), WorktreeVectorError>,
    deadline: &mut Option<Instant>,
) -> Result<(), WorktreeVectorError> {
    loop {
        if index.strong_count() == 0 {
            return Err(WorktreeVectorError::Cancelled);
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(WorktreeVectorError::Deadline);
        }
        match check() {
            Err(WorktreeVectorError::Busy) => {
                let end = deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(600));
                let retry = (*end).min(Instant::now() + Duration::from_secs(2));
                while index.strong_count() > 0 && Instant::now() < retry {
                    std::thread::sleep(
                        Duration::from_millis(100)
                            .min(retry.saturating_duration_since(Instant::now())),
                    );
                }
            }
            result => return result,
        }
    }
}

/// Shared candidates come from persisted rows only. Semantic mode takes an already paid query.
#[derive(Clone, Copy)]
pub enum WorktreeQuery<'a> {
    Lexical(&'a str),
    Semantic(&'a [f32]),
}

/// The shortlist was bounded or a candidate lacked evidence for the session view.
pub struct WorktreeSharedHits {
    /// Qualified persisted candidates, sorted by score after row validation.
    pub hits: Vec<SearchHit>,
    /// The fetch limit or missing evidence prevented a full answer.
    pub truncated: bool,
}

/// The saved chunks that reproduce the full fingerprint published for this external file.
pub struct WorktreeBaselineFile(Vec<IndexedDocument>);

impl WorktreeBaselineFile {
    /// Validate the complete file under the publisher's chunk layout before using any hit.
    pub fn verify(
        key: &FileKey,
        source: &str,
        fingerprint: &str,
        embedder: Option<&Embedder>,
    ) -> Option<Self> {
        let (documents, _) = prepare_indexed_documents(key, source, None, embedder).ok()?;
        (crate::workspace_overlay::fingerprint_overlay_documents(&documents, &key.path)
            == fingerprint)
            .then_some(Self(documents))
    }

    /// Match the remote location and return the saved chunk, retaining its backend score.
    pub fn qualify(&self, hit: &SearchHit) -> Option<SearchHit> {
        self.0
            .iter()
            .find(|doc| {
                doc.collection == hit.collection
                    && doc.root_id == hit.root_id
                    && doc.path == hit.file_path
                    && doc.kind == hit.kind
                    && doc.symbol_name == hit.symbol_name
                    && doc.line_start == hit.line_start
                    && doc.line_end == hit.line_end
                    && (hit.text.is_empty() || hit.text == doc.text)
                    && hit.source_span == doc.source_span
            })
            .map(|doc| SearchHit::from_document(doc, hit.score))
    }
}

#[cfg(test)]
mod tests;
