use crate::error::{EmbeddingFailure, EmbeddingFailureCode, SearchError};
use crate::ports::EmbeddingGenerator;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use ureq::config::Config as UreqConfig;
use ureq::http::Uri;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{
    Buffers, ConnectProxyConnector, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout,
    RustlsConnector, Transport,
};

#[derive(Debug, Clone)]
pub struct EmbedderConfig {
    pub base_url: String,
    pub model: String,
    pub dim: Option<usize>,
    /// Width learned by the live engine. Never sent as a request parameter.
    pub native_dim: Option<usize>,
    pub api_key: Option<String>,
    pub provider: Option<String>,
    pub query_prefix: String,
    pub document_prefix: String,
    pub max_request_bytes: usize,
    /// Exact, already-loaded tokenizer policy shared by clones for one embedding pass.
    pub token_policy: Option<crate::TokenPolicy>,
}

impl Default for EmbedderConfig {
    fn default() -> Self {
        Self {
            base_url: "http://localhost:11434".to_owned(),
            model: "qwen3-embedding".to_owned(),
            dim: Some(1024),
            native_dim: None,
            api_key: None,
            provider: None,
            query_prefix: String::new(),
            document_prefix: String::new(),
            max_request_bytes: Self::DEFAULT_MAX_REQUEST_BYTES,
            token_policy: None,
        }
    }
}

impl EmbedderConfig {
    pub const DEFAULT_MAX_REQUEST_BYTES: usize = 1_048_576;

    pub fn request_bytes_from_env() -> Result<usize, SearchError> {
        match std::env::var("EMBEDDING_MAX_REQUEST_BYTES") {
            Ok(value) => Self::parse_request_bytes(Some(&value)),
            Err(std::env::VarError::NotPresent) => Self::parse_request_bytes(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(invalid_config()),
        }
    }

    fn parse_request_bytes(value: Option<&str>) -> Result<usize, SearchError> {
        match value {
            None => Ok(Self::DEFAULT_MAX_REQUEST_BYTES),
            Some(value) => {
                value.parse::<usize>().ok().filter(|n| *n > 0).ok_or_else(invalid_config)
            }
        }
    }

    /// `EMBEDDING_DIM` as declared. `None` means unset: the request omits `dimensions`
    /// and the model answers in its native width. A set-but-unusable value is a
    /// configuration error rather than a silent fallback, since a typo must not quietly
    /// choose the width the index is built for.
    pub fn dim_from_env() -> Result<Option<usize>, SearchError> {
        match std::env::var("EMBEDDING_DIM") {
            Ok(value) => Self::parse_dim(Some(&value)),
            Err(std::env::VarError::NotPresent) => Self::parse_dim(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(invalid_config()),
        }
    }

    fn parse_dim(value: Option<&str>) -> Result<Option<usize>, SearchError> {
        match value {
            None => Ok(None),
            Some(value) => {
                value.parse::<usize>().ok().filter(|n| *n > 0).map(Some).ok_or_else(invalid_config)
            }
        }
    }

    pub fn validate(&self) -> Result<(), SearchError> {
        if self.max_request_bytes == 0 || self.native_dim == Some(0) {
            Err(invalid_config())
        } else {
            Ok(())
        }
    }
}

fn invalid_config() -> SearchError {
    EmbeddingFailure::new(EmbeddingFailureCode::EmbeddingInvalidConfig).into()
}

/// Отказ сервиса эмбеддингов, разделённый по тому, способен ли повтор его изменить.
enum BatchFailure {
    /// Сервис ответил, и ответ тот же самый сколько ни спрашивай: не принят ключ,
    /// неизвестна модель, негоден или слишком велик запрос. Повторять такое — значит платить
    /// полным расписанием отсрочек за уже известный ответ.
    Permanent(SearchError),
    /// Сеть, перегрузка, сбой на стороне сервиса — состояние, которое проходит.
    Transient(SearchError),
}

impl BatchFailure {
    fn into_error(self) -> SearchError {
        match self {
            Self::Permanent(error) | Self::Transient(error) => error,
        }
    }

    /// Клиентский код означает, что сервис разобрал запрос и отказал по существу, —
    /// кроме трёх, которые говорят «повтори позже», а не «не выйдет»: 408 (запрос не
    /// принят целиком), 425 (слишком рано) и 429 (слишком часто). Разряд перечислен
    /// целиком, а не вырезан из диапазона арифметикой: границы вида `400..=428` читаются
    /// как произвольные и при следующей правке молча захватывают лишний код.
    fn from_status(code: u16, error: SearchError) -> Self {
        const TRY_LATER: [u16; 3] = [408, 425, 429];
        if (400..=499).contains(&code) && !TRY_LATER.contains(&code) {
            Self::Permanent(error)
        } else {
            Self::Transient(error)
        }
    }
}

pub struct Embedder {
    config: EmbedderConfig,
    width: Arc<OnceLock<usize>>,
    storage_identity: String,
    /// Resilient agent for the unattended batch indexing pass: a long global timeout, paired
    /// with [`Self::MAX_RETRIES`] in [`Self::embed_batch`].
    agent: ureq::Agent,
    /// Tight agent for interactive single-query embeds ([`Self::embed`]). A `search_code` caller
    /// is waiting and the engine mutex is held across the call, so the query embed must fail
    /// fast instead of inheriting the batch path's minutes-long timeout-and-retry budget.
    interactive_agent: ureq::Agent,
    /// Persistent transport+pool for non-cancellable batches; keep-alive connections
    /// survive between requests. Cancellable calls own a private agent/stop flag so one
    /// cancellation cannot disturb a concurrent batch on the same Embedder.
    cancellable_agent: Mutex<Option<ureq::Agent>>,
}

impl Clone for Embedder {
    fn clone(&self) -> Self {
        Self { width: self.width.clone(), ..Self::new(self.config.clone()) }
    }
}

impl Embedder {
    /// Global timeout for an interactive query embed. Bounds how long [`Self::embed`] can hold
    /// the engine mutex, so one slow embed cannot stall every concurrent `search_code`.
    const INTERACTIVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);

    /// Global timeout of the resilient agent: the batch indexing pass and the unattended
    /// overlay warmup ([`Self::embed_batch_background`]).
    const BACKGROUND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

    pub fn new(config: EmbedderConfig) -> Self {
        let storage_identity = storage_identity(&config);
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Self::BACKGROUND_TIMEOUT))
            .build()
            .new_agent();
        let interactive_agent = ureq::Agent::config_builder()
            .timeout_global(Some(Self::INTERACTIVE_TIMEOUT))
            .build()
            .new_agent();
        Self {
            width: Arc::new(
                config.dim.or(config.native_dim).map(OnceLock::from).unwrap_or_default(),
            ),
            config,
            storage_identity,
            agent,
            interactive_agent,
            cancellable_agent: Mutex::new(None),
        }
    }

    /// Zero until the first valid response when the model chooses the width.
    pub fn dim(&self) -> usize {
        self.width.get().copied().unwrap_or_default()
    }

    pub(crate) fn index_dimension(&self, store: &crate::Store) -> Result<usize, SearchError> {
        if self.width.get().is_none() {
            if let Some(dim) = store.stored_dimension(self.model_id(), self.token_layout_claim())? {
                self.width.get_or_init(|| dim);
            }
        }
        self.resolve_dimension()
    }

    pub fn model(&self) -> &str {
        &self.config.model
    }

    pub fn model_id(&self) -> &str {
        self.storage_identity()
    }

    pub fn dimension(&self) -> usize {
        self.dim()
    }

    /// A clone of this embedder's configuration, so a caller can rebuild a standalone embedder
    /// (e.g. the off-lock overlay warmup) without reaching into private fields.
    pub fn config(&self) -> EmbedderConfig {
        let mut config = self.config.clone();
        if config.dim.is_none() {
            config.native_dim = self.width.get().copied();
        }
        config
    }

    /// Identity of the vectors produced by this input profile. Empty prefixes retain the
    /// historical model key; dimensions remain a separate part of the storage contract.
    pub fn storage_identity(&self) -> &str {
        &self.storage_identity
    }

    /// Stable SQLite/Postgres layout claim for token-bound indexing, when enabled.
    pub fn token_layout_claim(&self) -> Option<&str> {
        self.config.token_policy.as_ref().map(|_| self.storage_identity())
    }

    /// Tokenizer policy frozen into this embedder, if token-bound inputs are enabled.
    pub fn token_policy(&self) -> Option<&crate::TokenPolicy> {
        self.config.token_policy.as_ref()
    }

    /// Prefix used by document preparation. `check_singleton_input` accepts text after this
    /// prefix has already been applied.
    pub fn document_prefix(&self) -> &str {
        &self.config.document_prefix
    }

    /// Check an already-prefixed final input against both the token bound and the exact
    /// singleton request serialization limit.
    pub fn check_singleton_input(&self, final_input: &str) -> Result<(), SearchError> {
        self.config.validate()?;
        self.check_tokens(final_input)?;
        let item = serde_json::to_vec(final_input)
            .map_err(|_| failure(EmbeddingFailureCode::EmbeddingFailed))?
            .len();
        let singleton = self
            .serialize_request(&[])?
            .len()
            .checked_add(item)
            .ok_or_else(|| failure(EmbeddingFailureCode::EmbeddingInputTooLarge))?;
        if singleton > self.config.max_request_bytes {
            return Err(self.size_failure(singleton, true));
        }
        Ok(())
    }

    const MAX_RETRIES: u32 = 10;

    /// Plan caller-visible requests so each existing owner retains its checkpoints.
    pub fn batch_ranges(
        &self,
        texts: &[&str],
        max_items: usize,
    ) -> Result<Vec<Range<usize>>, SearchError> {
        self.config.validate()?;
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let prepared = texts
            .iter()
            .map(|text| format!("{}{}", self.config.document_prefix, text))
            .collect::<Vec<_>>();
        let prepared: Vec<_> = prepared.iter().map(String::as_str).collect();
        let envelope = self.serialize_request(&[])?.len();
        let mut ranges = Vec::new();
        let mut start = 0;
        let mut bytes = envelope;
        for (i, text) in prepared.iter().enumerate() {
            self.check_tokens(text)?;
            let item = serde_json::to_vec(text)
                .map_err(|_| failure(EmbeddingFailureCode::EmbeddingFailed))?
                .len();
            let singleton = envelope
                .checked_add(item)
                .ok_or_else(|| failure(EmbeddingFailureCode::EmbeddingInputTooLarge))?;
            if singleton > self.config.max_request_bytes {
                return Err(self.size_failure(singleton, true));
            }
            let next = bytes.checked_add(item).and_then(|n| n.checked_add(usize::from(i > start)));
            if i - start == max_items.max(1)
                || next.is_none_or(|n| n > self.config.max_request_bytes)
            {
                ranges.push(start..i);
                start = i;
                bytes = singleton;
            } else {
                bytes = next.expect("checked above");
            }
        }
        ranges.push(start..prepared.len());
        Ok(ranges)
    }

    /// One bounded HTTP request. Work-set owners call `batch_ranges` before scheduling.
    pub fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, SearchError> {
        self.embed_batch_attempts(texts, None)
    }

    /// Same as [`Self::embed_batch`], but abort retries promptly when `cancelled` is raised.
    pub fn embed_batch_cancellable(
        &self,
        texts: &[&str],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<Vec<f32>>, SearchError> {
        self.embed_batch_attempts(texts, Some(cancelled))
    }

    fn embed_batch_attempts(
        &self,
        texts: &[&str],
        cancelled: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> Result<Vec<Vec<f32>>, SearchError> {
        let body = self.prepare_request(texts)?;
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        for attempt in 0..Self::MAX_RETRIES {
            if cancelled.is_some_and(|cancelled| cancelled()) {
                return Err(failure(EmbeddingFailureCode::EmbeddingFailed));
            }
            match self.send_request_attempt(&self.agent, &body, texts.len(), true, cancelled) {
                Ok(result) => return Ok(result),
                // Отказ по существу повторять нельзя: полное расписание отсрочек — около
                // двух минут на партию, и на каждой партии индексации оно платится заново,
                // в каждом рабочем потоке. Снаружи это выглядит как замерший сервер, хотя
                // ответ был получен сразу и он окончателен.
                Err(BatchFailure::Permanent(error)) => {
                    tracing::warn!("embedding batch rejected, not retrying: {error}");
                    return Err(error);
                }
                Err(BatchFailure::Transient(error)) => {
                    if attempt + 1 == Self::MAX_RETRIES
                        || cancelled.is_some_and(|cancelled| cancelled())
                    {
                        return Err(error);
                    }
                    let delay = std::time::Duration::from_millis(500 * 2u64.pow(attempt.min(6)));
                    tracing::warn!(
                        attempt = attempt + 1,
                        max = Self::MAX_RETRIES,
                        delay_ms = delay.as_millis() as u64,
                        "embedding batch failed, retrying: {error}"
                    );
                    let started = std::time::Instant::now();
                    while started.elapsed() < delay {
                        if cancelled.is_some_and(|cancelled| cancelled()) {
                            return Err(error);
                        }
                        let remaining = delay.saturating_sub(started.elapsed());
                        std::thread::sleep(remaining.min(std::time::Duration::from_millis(25)));
                    }
                }
            }
        }
        unreachable!("the last attempt returns its result")
    }

    fn serialize_request(&self, texts: &[&str]) -> Result<Vec<u8>, SearchError> {
        let provider_only = self.config.provider.as_deref().map(|s| [s]);
        let provider =
            provider_only.as_ref().map(|only| ProviderRouting { only, allow_fallbacks: false });
        serde_json::to_vec(&EmbeddingRequest {
            model: &self.config.model,
            input: texts,
            dimensions: self.config.dim,
            provider,
        })
        .map_err(|_| failure(EmbeddingFailureCode::EmbeddingFailed))
    }

    pub(crate) fn prepare_request(&self, texts: &[&str]) -> Result<Vec<u8>, SearchError> {
        self.prepare_request_with_prefix(texts, &self.config.document_prefix)
    }

    fn prepare_request_with_prefix(
        &self,
        texts: &[&str],
        prefix: &str,
    ) -> Result<Vec<u8>, SearchError> {
        self.config.validate()?;
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let prepared = texts.iter().map(|text| format!("{prefix}{text}")).collect::<Vec<_>>();
        let prepared: Vec<_> = prepared.iter().map(String::as_str).collect();
        for text in &prepared {
            self.check_tokens(text)?;
        }
        let body = self.serialize_request(&prepared)?;
        if body.len() > self.config.max_request_bytes {
            return Err(self.size_failure(body.len(), texts.len() == 1));
        }
        Ok(body)
    }

    fn check_tokens(&self, input: &str) -> Result<(), SearchError> {
        if let Some(policy) = &self.config.token_policy {
            policy.check(input)?;
        }
        Ok(())
    }

    fn size_failure(&self, request_bytes: usize, singleton: bool) -> SearchError {
        EmbeddingFailure {
            code: if singleton {
                EmbeddingFailureCode::EmbeddingInputTooLarge
            } else {
                EmbeddingFailureCode::EmbeddingRequestTooLarge
            },
            request_bytes: Some(request_bytes),
            max_request_bytes: Some(self.config.max_request_bytes),
        }
        .into()
    }

    fn make_cancellable_agent(&self, base: &ureq::Agent, stop: Arc<AtomicBool>) -> ureq::Agent {
        let connector =
            ().chain(ConnectProxyConnector::default())
                .chain(CancellableTcpConnector { stop: Arc::clone(&stop) })
                .chain(RustlsConnector::default());
        let resolver = CancellableResolver { stop };
        ureq::Agent::with_parts(base.config().clone(), connector, resolver)
    }

    fn pooled_agent(&self, base: &ureq::Agent) -> ureq::Agent {
        let mut slot =
            self.cancellable_agent.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        slot.get_or_insert_with(|| {
            self.make_cancellable_agent(base, Arc::new(AtomicBool::new(false)))
        })
        .clone()
    }

    fn send_request_attempt(
        &self,
        base: &ureq::Agent,
        body: &[u8],
        input_count: usize,
        count_as_document_batch: bool,
        cancelled: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> Result<Vec<Vec<f32>>, BatchFailure> {
        let Some(cancelled) = cancelled else {
            let agent = self.pooled_agent(base);
            return Self::send_request_with_config(
                &self.config,
                &self.width,
                &agent,
                body,
                input_count,
                count_as_document_batch,
            );
        };
        if cancelled() {
            return Err(BatchFailure::Transient(failure(EmbeddingFailureCode::EmbeddingFailed)));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let agent = self.make_cancellable_agent(base, Arc::clone(&stop));
        let config = self.config.clone();
        let width = self.width.clone();
        let body = body.to_vec();
        let context = crate::lifecycle::Context::current();
        let (sender, receiver) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let run = || {
                Self::send_request_with_config(
                    &config,
                    &width,
                    &agent,
                    &body,
                    input_count,
                    count_as_document_batch,
                )
            };
            let result = match context {
                Some(context) => context.in_scope(run),
                None => run(),
            };
            let _ = sender.send(result);
        });
        loop {
            match receiver.recv_timeout(std::time::Duration::from_millis(25)) {
                Ok(result) => {
                    let _ = handle.join();
                    return result;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if cancelled() {
                        stop.store(true, Ordering::Release);
                        let result = receiver.recv().unwrap_or_else(|_| {
                            Err(BatchFailure::Transient(failure(
                                EmbeddingFailureCode::EmbeddingFailed,
                            )))
                        });
                        let _ = handle.join();
                        return result;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = handle.join();
                    return Err(BatchFailure::Transient(failure(
                        EmbeddingFailureCode::EmbeddingFailed,
                    )));
                }
            }
        }
    }

    fn send_request(
        &self,
        agent: &ureq::Agent,
        body: &[u8],
        input_count: usize,
        count_as_document_batch: bool,
    ) -> Result<Vec<Vec<f32>>, BatchFailure> {
        Self::send_request_with_config(
            &self.config,
            &self.width,
            agent,
            body,
            input_count,
            count_as_document_batch,
        )
    }

    fn send_request_with_config(
        config: &EmbedderConfig,
        width: &OnceLock<usize>,
        agent: &ureq::Agent,
        body: &[u8],
        input_count: usize,
        count_as_document_batch: bool,
    ) -> Result<Vec<Vec<f32>>, BatchFailure> {
        if count_as_document_batch {
            crate::lifecycle::Context::current_embedding_request(input_count);
        }
        let url = format!("{}/v1/embeddings", config.base_url);
        let mut req = agent.post(&url).header("Content-Type", "application/json");
        if let Some(ref key) = config.api_key {
            req = req.header("Authorization", &format!("Bearer {key}"));
        }
        let mut resp = req.send(body).map_err(|e| {
            tracing::debug!(
                request_bytes = body.len(),
                input_count,
                "embedding request failed: {e}"
            );
            match e {
                ureq::Error::StatusCode(code) => {
                    BatchFailure::from_status(code, transport_failure(e, false))
                }
                e => BatchFailure::Transient(transport_failure(e, false)),
            }
        })?;
        // Retain ureq's existing 10 MiB read bound, independent of the request ceiling.
        let body = resp.body_mut().read_to_string().map_err(|e| {
            tracing::debug!("failed to read embedding response body: {e}");
            let error = transport_failure(e, true);
            // The same request draws an answer of the same size; only a broken read may pass.
            if error
                .embedding_failure()
                .is_some_and(|f| f.code == EmbeddingFailureCode::EmbeddingResponseTooLarge)
            {
                BatchFailure::Permanent(error)
            } else {
                BatchFailure::Transient(error)
            }
        })?;
        let mut data = serde_json::from_str::<EmbeddingResponse>(&body)
            .map_err(|e| {
                tracing::debug!(
                    response_bytes = body.len(),
                    line = e.line(),
                    column = e.column(),
                    "failed to parse embedding response"
                );
                BatchFailure::Transient(failure(EmbeddingFailureCode::EmbeddingInvalidResponse))
            })?
            .data;
        data.sort_by_key(|d| d.index);
        let dim = data.first().map_or(0, |d| d.embedding.len());
        if dim == 0
            || data.len() != input_count
            || data.iter().enumerate().any(|(index, d)| {
                d.index != index
                    || d.embedding.len() != dim
                    || d.embedding.iter().any(|v| !v.is_finite())
                    || d.embedding.iter().all(|v| *v == 0.0)
            })
            || *width.get_or_init(|| dim) != dim
        {
            // A parsed answer of the wrong shape — count, order, dimension or non-finite
            // values — is the provider's settled reply to this request, not a passing state:
            // retrying would pay the whole backoff schedule for the same vectors.
            return Err(BatchFailure::Permanent(failure(
                EmbeddingFailureCode::EmbeddingInvalidResponse,
            )));
        }
        Ok(data.into_iter().map(|d| d.embedding).collect())
    }

    /// Embed a single interactive query, fail-fast. Unlike [`Self::embed_batch`] (the resilient
    /// indexing path), this makes ONE attempt on the tight-timeout [`Self::interactive_agent`]:
    /// the caller is an interactive `search_code` holding the engine mutex, so a stuck embedding
    /// service must surface an error in seconds rather than retry for minutes and block every
    /// concurrent search. A transient failure is the caller's to retry as a whole search.
    pub fn embed(&self, text: &str) -> Result<Vec<f32>, SearchError> {
        let body = self.prepare_request_with_prefix(&[text], &self.config.query_prefix)?;
        self.send_request(&self.interactive_agent, &body, 1, false)
            .map_err(BatchFailure::into_error)?
            .pop()
            .ok_or_else(|| failure(EmbeddingFailureCode::EmbeddingInvalidResponse))
    }

    /// Embed a batch fail-fast on the interactive agent. For the workspace-overlay refresh, which
    /// runs while the engine mutex is held (an interactive semantic search or the warmup prime):
    /// it must NOT inherit the indexing path's minutes-long retry budget and stall every
    /// concurrent search. A transient failure just leaves those chunks un-embedded until the next
    /// refresh re-attempts them; lexical search stays available meanwhile.
    pub fn embed_batch_interactive(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, SearchError> {
        let body = self.prepare_request(texts)?;
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        self.send_request(&self.interactive_agent, &body, texts.len(), false)
            .map_err(BatchFailure::into_error)
    }

    /// Embed a batch on the long-timeout agent, ONE attempt, for the unattended overlay warmup.
    /// It runs off the engine mutex, so nobody waits on it and the 12 s interactive budget would
    /// only abort a slow but healthy provider mid-response. Unlike [`Self::embed_batch`] there is
    /// no retry schedule: a refusal (503 included) is returned as is, and the caller's next
    /// refresh re-attempts the chunks that stayed un-embedded.
    pub fn embed_batch_background(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, SearchError> {
        let body = self.prepare_request(texts)?;
        self.send_background_body(&body, texts.len())
    }

    // Worktree traffic is budgeted per physical request. A redirect must never replay
    // a paid body without a separate ownership check and debit.
    pub(crate) fn for_worktree(mut self, max_wait: std::time::Duration) -> Self {
        self.agent = ureq::Agent::config_builder()
            .timeout_global(Some(Self::BACKGROUND_TIMEOUT.min(max_wait)))
            .max_redirects(0)
            .build()
            .new_agent();
        self
    }

    /// Whether a query embedded by either provider may score the other's worktree vectors.
    pub fn same_worktree_profile(&self, other: &Self) -> bool {
        self.storage_identity() == other.storage_identity()
            && self.config.model == other.config.model
            && self.config.base_url == other.config.base_url
            && self.config.provider == other.config.provider
            && self.config.dim == other.config.dim
            && self.width.get() == other.width.get()
            && self.config.query_prefix == other.config.query_prefix
            && self.config.document_prefix == other.config.document_prefix
    }

    pub(crate) fn send_background_body(
        &self,
        body: &[u8],
        count: usize,
    ) -> Result<Vec<Vec<f32>>, SearchError> {
        if count == 0 {
            return Ok(Vec::new());
        }
        self.send_request(&self.agent, body, count, false).map_err(BatchFailure::into_error)
    }

    pub fn health_check(&self) -> Result<(), SearchError> {
        self.config.validate()?;
        let health_url = format!("{}/health", self.config.base_url);
        let models_url = format!("{}/v1/models", self.config.base_url);
        // Проба доступности идёт коротким агентом: вопрос «сервис вообще там есть» полезен
        // только пока на ответ можно опереться, а на батчевом бюджете сама проба ждала бы
        // минутами.
        if self.interactive_agent.get(&health_url).call().is_err() {
            self.interactive_agent
                .get(&models_url)
                .call()
                .map_err(|e| transport_failure(e, false))?;
        }
        Ok(())
    }
}

fn failure(code: EmbeddingFailureCode) -> SearchError {
    EmbeddingFailure::new(code).into()
}

fn transport_failure(error: ureq::Error, reading_response: bool) -> SearchError {
    use EmbeddingFailureCode::*;
    let code = match error {
        ureq::Error::StatusCode(413) => EmbeddingRequestTooLarge,
        ureq::Error::StatusCode(_) => EmbeddingProviderError,
        ureq::Error::Timeout(_) => EmbeddingTimeout,
        ureq::Error::BodyExceedsLimit(_) if reading_response => EmbeddingResponseTooLarge,
        ureq::Error::Io(_)
        | ureq::Error::Http(_)
        | ureq::Error::BadUri(_)
        | ureq::Error::Protocol(_)
        | ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::Tls(_)
        | ureq::Error::Rustls(_)
        | ureq::Error::RedirectFailed
        | ureq::Error::TooManyRedirects
        | ureq::Error::InvalidProxyUrl
        | ureq::Error::ConnectProxyFailed(_)
        | ureq::Error::TlsRequired
        | ureq::Error::RequireHttpsOnly(_)
        | ureq::Error::LargeResponseHeader(_, _) => EmbeddingTransportError,
        _ => EmbeddingFailed,
    };
    failure(code)
}

const CANCEL_POLL: std::time::Duration = std::time::Duration::from_millis(25);

#[derive(Debug)]
struct CancellableTcpConnector {
    stop: Arc<AtomicBool>,
}

impl<In: Transport> Connector<In> for CancellableTcpConnector {
    type Out = Either<In, CancellableTcpTransport>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        if let Some(inner) = chained {
            return Ok(Some(Either::A(inner)));
        }
        if self.stop.load(Ordering::Acquire) {
            return Err(cancelled_io_error());
        }
        let total = details
            .timeout
            .not_zero()
            .map(|limit| *limit)
            .unwrap_or(std::time::Duration::from_secs(120));
        let overall_deadline = std::time::Instant::now() + total;
        let count = details.addrs.len();
        let total_weight = 2.0 * (1.0 - 0.5_f64.powi(count as i32));
        let mut weight = 1.0_f64;
        let mut last_error = None;
        for addr in details.addrs.iter() {
            if self.stop.load(Ordering::Acquire) {
                return Err(cancelled_io_error());
            }
            let secs = total.as_secs_f64() * weight / total_weight;
            let per_addr = std::time::Duration::from_millis((secs * 1000.0) as u64)
                .max(std::time::Duration::from_millis(10));
            weight /= 2.0;
            let deadline = (std::time::Instant::now() + per_addr).min(overall_deadline);
            match connect_tcp_stream(*addr, deadline, details.timeout, &self.stop) {
                Ok(stream) => {
                    if details.config.no_delay() {
                        let _ = stream.set_nodelay(true);
                    }
                    let _ = stream.set_read_timeout(Some(CANCEL_POLL));
                    let _ = stream.set_write_timeout(Some(CANCEL_POLL));
                    let buffers = LazyBuffers::new(
                        details.config.input_buffer_size(),
                        details.config.output_buffer_size(),
                    );
                    return Ok(Some(Either::B(CancellableTcpTransport {
                        stream,
                        buffers,
                        stop: Arc::clone(&self.stop),
                    })));
                }
                Err(ureq::Error::Io(error)) if is_addr_specific_error(&error) => {
                    last_error = Some(ureq::Error::Io(error));
                }
                Err(ureq::Error::Timeout(_)) => {
                    if std::time::Instant::now() >= overall_deadline {
                        return Err(ureq::Error::Timeout(details.timeout.reason));
                    }
                    last_error = Some(ureq::Error::Timeout(details.timeout.reason));
                }
                Err(error) => return Err(error),
            }
        }
        match last_error {
            Some(error) => Err(error),
            None => Err(ureq::Error::ConnectionFailed),
        }
    }
}

fn is_addr_specific_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::HostUnreachable
            | std::io::ErrorKind::NetworkUnreachable
            | std::io::ErrorKind::AddrNotAvailable
    )
}

fn connect_tcp_stream(
    addr: std::net::SocketAddr,
    deadline: std::time::Instant,
    timeout: NextTimeout,
    stop: &AtomicBool,
) -> Result<TcpStream, ureq::Error> {
    if stop.load(Ordering::Acquire) {
        return Err(cancelled_io_error());
    }
    #[cfg(unix)]
    {
        use std::os::fd::FromRawFd;
        let family = match addr {
            std::net::SocketAddr::V4(_) => libc::AF_INET,
            std::net::SocketAddr::V6(_) => libc::AF_INET6,
        };
        let fd = unsafe { libc::socket(family, libc::SOCK_STREAM, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if fd_flags < 0
            || unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) } < 0
        {
            let error = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(error.into());
        }
        struct CloseFd(libc::c_int);
        impl Drop for CloseFd {
            fn drop(&mut self) {
                if self.0 >= 0 {
                    unsafe { libc::close(self.0) };
                }
            }
        }
        let mut guard = CloseFd(fd);
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let rc = match addr {
            std::net::SocketAddr::V4(v4) => {
                let mut raw: libc::sockaddr_in = unsafe { std::mem::zeroed() };
                raw.sin_family = libc::AF_INET as _;
                raw.sin_port = v4.port().to_be();
                raw.sin_addr = libc::in_addr { s_addr: u32::from_ne_bytes(v4.ip().octets()) };
                unsafe {
                    libc::connect(
                        fd,
                        &raw as *const _ as *const libc::sockaddr,
                        std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                    )
                }
            }
            std::net::SocketAddr::V6(v6) => {
                let mut raw: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
                raw.sin6_family = libc::AF_INET6 as _;
                raw.sin6_port = v6.port().to_be();
                raw.sin6_flowinfo = v6.flowinfo();
                raw.sin6_addr = libc::in6_addr { s6_addr: v6.ip().octets() };
                raw.sin6_scope_id = v6.scope_id();
                unsafe {
                    libc::connect(
                        fd,
                        &raw as *const _ as *const libc::sockaddr,
                        std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                    )
                }
            }
        };
        if rc < 0 {
            let error = std::io::Error::last_os_error();
            if !matches!(error.raw_os_error(), Some(libc::EINPROGRESS) | Some(libc::EWOULDBLOCK)) {
                return Err(error.into());
            }
            loop {
                if stop.load(Ordering::Acquire) {
                    return Err(cancelled_io_error());
                }
                let now = std::time::Instant::now();
                if now >= deadline {
                    return Err(ureq::Error::Timeout(timeout.reason));
                }
                let step =
                    deadline.saturating_duration_since(now).min(CANCEL_POLL).as_millis().max(1)
                        as libc::c_int;
                let mut pollfd = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
                let ready = unsafe { libc::poll(&mut pollfd, 1, step) };
                if ready < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error.into());
                }
                if ready == 0 {
                    continue;
                }
                let mut socket_error: libc::c_int = 0;
                let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                let op = unsafe {
                    libc::getsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        libc::SO_ERROR,
                        &mut socket_error as *mut _ as *mut libc::c_void,
                        &mut len,
                    )
                };
                if op < 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                if socket_error != 0 {
                    return Err(std::io::Error::from_raw_os_error(socket_error).into());
                }
                break;
            }
        }
        let raw = guard.0;
        guard.0 = -1;
        let stream = unsafe { TcpStream::from_raw_fd(raw) };
        let _ = stream.set_nonblocking(false);
        Ok(stream)
    }
    #[cfg(not(unix))]
    {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(ureq::Error::Timeout(timeout.reason));
        }
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let _ = sender.send(TcpStream::connect_timeout(&addr, remaining));
        });
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(cancelled_io_error());
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return Err(ureq::Error::Timeout(timeout.reason));
            }
            let step = deadline.saturating_duration_since(now).min(CANCEL_POLL);
            match receiver.recv_timeout(step) {
                Ok(Ok(stream)) => return Ok(stream),
                Ok(Err(error)) => return Err(error.into()),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(ureq::Error::ConnectionFailed)
                }
            }
        }
    }
}

#[derive(Debug)]
struct CancellableTcpTransport {
    stream: TcpStream,
    buffers: LazyBuffers,
    stop: Arc<AtomicBool>,
}

impl Transport for CancellableTcpTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        let total = timeout.not_zero().map(|limit| *limit);
        let started = std::time::Instant::now();
        let Self { stream, buffers, stop } = self;
        let data = buffers.output();
        let mut written = 0;
        while written < amount {
            if stop.load(Ordering::Acquire) {
                return Err(cancelled_io_error());
            }
            if total.is_some_and(|limit| started.elapsed() >= limit) {
                return Err(ureq::Error::Timeout(timeout.reason));
            }
            match stream.write(&data[written..amount]) {
                Ok(0) => {
                    return Err(ureq::Error::Io(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "embedding request connection closed",
                    )))
                }
                Ok(n) => written += n,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let total = timeout.not_zero().map(|limit| *limit);
        let started = std::time::Instant::now();
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Err(cancelled_io_error());
            }
            if total.is_some_and(|limit| started.elapsed() >= limit) {
                return Err(ureq::Error::Timeout(timeout.reason));
            }
            let Self { stream, buffers, .. } = self;
            let read = {
                let input = buffers.input_append_buf();
                stream.read(input)
            };
            match read {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    buffers.input_appended(n);
                    return Ok(true);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn is_open(&mut self) -> bool {
        if self.stop.load(Ordering::Acquire) {
            return false;
        }
        if self.stream.set_nonblocking(true).is_err() {
            return false;
        }
        let mut probe = [0u8; 1];
        let open = matches!(
            self.stream.peek(&mut probe),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
        );
        let _ = self.stream.set_nonblocking(false);
        open
    }
}

#[derive(Debug)]
struct CancellableResolver {
    stop: Arc<AtomicBool>,
}

impl Resolver for CancellableResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &UreqConfig,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let scheme =
            uri.scheme().ok_or_else(|| ureq::Error::BadUri("missing scheme".to_owned()))?;
        let authority =
            uri.authority().ok_or_else(|| ureq::Error::BadUri("missing authority".to_owned()))?;
        let address = DefaultResolver::host_and_port(scheme, authority)
            .ok_or_else(|| ureq::Error::BadUri("unknown scheme".to_owned()))?;
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let _ = sender.send(address.to_socket_addrs());
        });
        let total = timeout.not_zero().map(|limit| *limit);
        let started = std::time::Instant::now();
        let addresses = loop {
            if self.stop.load(Ordering::Acquire) {
                return Err(cancelled_io_error());
            }
            let wait = total.map(|limit| limit.saturating_sub(started.elapsed()));
            if wait.is_some_and(|left| left.is_zero()) {
                return Err(ureq::Error::Timeout(timeout.reason));
            }
            let step = wait.map_or(CANCEL_POLL, |left| left.min(CANCEL_POLL));
            match receiver.recv_timeout(step) {
                Ok(result) => break result.map_err(ureq::Error::from)?,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(ureq::Error::HostNotFound)
                }
            }
        };
        let mut resolved = self.empty();
        for addr in config.ip_family().keep_wanted(addresses).take(16) {
            resolved.push(addr);
        }
        if resolved.is_empty() {
            Err(ureq::Error::HostNotFound)
        } else {
            Ok(resolved)
        }
    }
}

fn cancelled_io_error() -> ureq::Error {
    ureq::Error::Io(std::io::Error::new(
        std::io::ErrorKind::ConnectionAborted,
        "embedding request cancelled",
    ))
}

impl EmbeddingGenerator for Embedder {
    fn resolve_dimension(&self) -> Result<usize, SearchError> {
        // The vector index needs its width before it can load any stored vectors.
        if self.width.get().is_none() {
            self.embed("dimension")?;
        }
        Ok(self.dim())
    }

    fn model_id(&self) -> &str {
        self.storage_identity()
    }

    fn token_layout_claim(&self) -> Option<&str> {
        self.token_layout_claim()
    }

    fn dimension(&self) -> usize {
        self.dim()
    }

    fn batch_ranges(
        &self,
        texts: &[&str],
        max_items: usize,
    ) -> Result<Vec<Range<usize>>, SearchError> {
        Self::batch_ranges(self, texts, max_items)
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, SearchError> {
        Self::embed_batch(self, texts)
    }
}

fn storage_identity(config: &EmbedderConfig) -> String {
    if config.token_policy.is_none()
        && config.query_prefix.is_empty()
        && config.document_prefix.is_empty()
    {
        return config.model.clone();
    }
    let mut hasher = blake3::Hasher::new();
    let mut fields = vec![
        b"bsl-search-input-profile-v1".to_vec(),
        config.model.as_bytes().to_vec(),
        config.query_prefix.as_bytes().to_vec(),
        config.document_prefix.as_bytes().to_vec(),
        b"semantic-document-v1".to_vec(),
    ];
    if let Some(policy) = &config.token_policy {
        let envelope = identity_envelope(config);
        fields.extend([
            policy.tokenizer_sha256().as_bytes().to_vec(),
            policy.max_tokens().to_string().into_bytes(),
            policy.segmentation_version().as_bytes().to_vec(),
            config.max_request_bytes.to_string().into_bytes(),
            blake3::hash(&envelope).to_hex().as_bytes().to_vec(),
        ]);
    }
    for field in fields {
        hasher.update(&(field.len() as u64).to_le_bytes());
        hasher.update(&field);
    }
    format!("profile-v1:{}", hasher.finalize().to_hex())
}

fn identity_envelope(config: &EmbedderConfig) -> Vec<u8> {
    let provider_only = config.provider.as_deref().map(|provider| [provider]);
    let provider =
        provider_only.as_ref().map(|only| ProviderRouting { only, allow_fallbacks: false });
    serde_json::to_vec(&EmbeddingRequest {
        model: &config.model,
        input: &[],
        dimensions: config.dim,
        provider,
    })
    .unwrap_or_default()
}

#[derive(Serialize)]
struct EmbeddingRequest<'a> {
    model: &'a str,
    input: &'a [&'a str],
    #[serde(skip_serializing_if = "Option::is_none")]
    dimensions: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<ProviderRouting<'a>>,
}

#[derive(Serialize)]
struct ProviderRouting<'a> {
    only: &'a [&'a str],
    allow_fallbacks: bool,
}

#[derive(Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingData>,
}

#[derive(Deserialize)]
struct EmbeddingData {
    index: usize,
    embedding: Vec<f32>,
}

#[cfg(test)]
pub(crate) mod payload_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_configuration_defaults_override_and_rejection() {
        assert_eq!(EmbedderConfig::parse_request_bytes(None).unwrap(), 1_048_576);
        assert_eq!(EmbedderConfig::parse_request_bytes(Some("73")).unwrap(), 73);
        for value in ["0", "", "-1", "not-a-number", "184467440737095516160"] {
            let error = EmbedderConfig::parse_request_bytes(Some(value)).unwrap_err();
            assert_eq!(error.to_string(), "embedding_invalid_config");
        }
        assert_eq!(EmbedderConfig::parse_dim(None).unwrap(), None);
        assert_eq!(EmbedderConfig::parse_dim(Some("7")).unwrap(), Some(7));
        for value in ["0", "", " 7", "-1", "seven", "184467440737095516160"] {
            let error = EmbedderConfig::parse_dim(Some(value)).unwrap_err();
            assert_eq!(error.to_string(), "embedding_invalid_config");
        }
        let embedder = Embedder::new(EmbedderConfig { max_request_bytes: 0, ..Default::default() });
        assert_eq!(embedder.embed("input").unwrap_err().to_string(), "embedding_invalid_config");
        assert!(embedder.embed_batch_interactive(&[]).is_err());
    }

    #[test]
    fn token_budget_guards_batch_planning_transport_and_query_inputs() {
        use sha2::{Digest, Sha256};
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("tokenizer.json");
        let artifact = br#"{"version":"1.0","truncation":null,"padding":null,"added_tokens":[],"normalizer":null,"pre_tokenizer":{"type":"Whitespace"},"post_processor":null,"decoder":null,"model":{"type":"WordLevel","vocab":{"[UNK]":0,"document":1,"query":2,"extra":3,"hello":4},"unk_token":"[UNK]"}}"#;
        std::fs::write(&path, artifact).unwrap();
        let hash =
            Sha256::digest(artifact).iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        let policy = crate::TokenPolicy::load(&path, &hash, 2).unwrap();
        let config = EmbedderConfig {
            document_prefix: "document ".to_owned(),
            query_prefix: "query extra ".to_owned(),
            token_policy: Some(policy),
            ..Default::default()
        };
        let embedder = Embedder::new(config.clone());

        assert_eq!(embedder.batch_ranges(&["hello"], 8).unwrap(), vec![0..1]);
        let too_large = embedder.batch_ranges(&["hello unknown"], 8).unwrap_err();
        assert_eq!(
            too_large.embedding_failure().unwrap().code,
            EmbeddingFailureCode::EmbeddingInputTooLarge
        );

        let identity = embedder.storage_identity().to_owned();
        let other_limit = Embedder::new(EmbedderConfig {
            token_policy: Some(crate::TokenPolicy::load(&path, &hash, 3).unwrap()),
            ..config.clone()
        });
        assert_ne!(other_limit.storage_identity(), identity);
        let other_byte_ceiling = Embedder::new(EmbedderConfig {
            max_request_bytes: config.max_request_bytes + 1,
            ..config.clone()
        });
        assert_ne!(other_byte_ceiling.storage_identity(), identity);
        let other_envelope = Embedder::new(EmbedderConfig {
            provider: Some("alternate".to_owned()),
            ..config.clone()
        });
        assert_ne!(other_envelope.storage_identity(), identity);

        let copy = dir.path().join("same-tokenizer.json");
        std::fs::copy(&path, &copy).unwrap();
        let same_policy_other_path = Embedder::new(EmbedderConfig {
            token_policy: Some(crate::TokenPolicy::load(&copy, &hash, 2).unwrap()),
            ..config
        });
        assert_eq!(same_policy_other_path.storage_identity(), identity);
        let too_large = embedder.embed_batch_interactive(&["hello unknown"]).unwrap_err();
        assert_eq!(
            too_large.embedding_failure().unwrap().code,
            EmbeddingFailureCode::EmbeddingInputTooLarge
        );
        let too_large = embedder.embed("hello").unwrap_err();
        assert_eq!(
            too_large.embedding_failure().unwrap().code,
            EmbeddingFailureCode::EmbeddingInputTooLarge
        );
    }

    fn classify(code: u16) -> BatchFailure {
        BatchFailure::from_status(code, SearchError::Embedder(format!("HTTP {code}")))
    }

    /// Разряд перечислён целиком, а не представителем: у клиентских кодов «повтори
    /// позже» — это 408, 425 и 429, и все три обязаны остаться временными. Отнести
    /// хоть один к окончательным значит оборвать партию на состоянии, которое проходит
    /// само.
    #[test]
    fn client_codes_that_mean_try_later_stay_transient() {
        for code in [408, 425, 429] {
            assert!(
                matches!(classify(code), BatchFailure::Transient(_)),
                "HTTP {code} означает «повтори позже» и не может быть окончательным"
            );
        }
    }

    #[test]
    fn client_codes_that_mean_never_are_permanent() {
        for code in [400, 401, 403, 404, 413, 422] {
            assert!(
                matches!(classify(code), BatchFailure::Permanent(_)),
                "HTTP {code} — отказ по существу, повтор его не изменит"
            );
        }
    }

    #[test]
    fn server_codes_stay_transient() {
        for code in [500, 502, 503, 504] {
            assert!(
                matches!(classify(code), BatchFailure::Transient(_)),
                "HTTP {code} — сбой на стороне сервиса, повтор осмыслен"
            );
        }
    }
}
