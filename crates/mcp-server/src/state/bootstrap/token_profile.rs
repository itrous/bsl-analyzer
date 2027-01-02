use std::env;
use std::path::{Path, PathBuf};

use bsl_search::{EmbeddingFailure, SearchEngine, SearchError};

#[cfg(test)]
use super::EMBEDDING_PUBLISH_RETRY_BUDGET_WARNINGS;
use super::{DEFAULT_EMBEDDING_PUBLISH_RETRY_BUDGET, EMBEDDING_PUBLISH_RETRY_BUDGET_ENV};
use crate::state::types::{OverlayWarmupState, SemanticRuntimeStatus, WorkspaceSearchMode};
use crate::state::SharedState;

pub(super) type ReferenceInitError = (String, String, Option<EmbeddingFailure>);

pub(super) struct OpenedSearchEngine {
    pub(super) engine: SearchEngine,
    pub(super) semantic_failure: Option<EmbeddingFailure>,
}

pub(super) fn is_semantic_open_failure(
    error: &SearchError,
    prefixes: &crate::state::types::EmbeddingPrefixes,
) -> bool {
    matches!(error, SearchError::Index(message) if message == "token layout mismatch")
        || is_invalid_token_profile_only(error, prefixes)
        || (error.embedding_failure().is_some() && !is_invalid_embedding_config(error))
}

fn is_invalid_embedding_config(error: &SearchError) -> bool {
    error.embedding_failure().is_some_and(|failure| {
        failure.code == bsl_search::EmbeddingFailureCode::EmbeddingInvalidConfig
    })
}

pub(super) fn token_profile_failure(
    prefixes: &crate::state::types::EmbeddingPrefixes,
) -> Option<EmbeddingFailure> {
    prefixes
        .token_profile
        .as_ref()
        .filter(|profile| profile.token_policy.is_none())
        .map(|_| EmbeddingFailure::new(bsl_search::EmbeddingFailureCode::EmbeddingInvalidConfig))
}

pub(super) fn is_invalid_token_profile_only(
    error: &SearchError,
    prefixes: &crate::state::types::EmbeddingPrefixes,
) -> bool {
    is_invalid_embedding_config(error)
        && token_profile_failure(prefixes).is_some()
        && bsl_search::EmbedderConfig::request_bytes_from_env().is_ok()
}

pub(super) fn initial_semantic_runtime_status(
    prefixes: &crate::state::types::EmbeddingPrefixes,
) -> SemanticRuntimeStatus {
    token_profile_failure(prefixes)
        .map_or(SemanticRuntimeStatus::Disabled, SemanticRuntimeStatus::EmbeddingFailed)
}

/// The runtime verdict recorded in the SAME admitted publication as the engine. In the overlay
/// mode it is derived from the startup Phase A's own outcome, so a clean overlay is not reported
/// as "still syncing" and a failed or absent embedder does not hide the lexical verdict.
pub(super) fn semantic_runtime_status_after_publish(
    engine: &SearchEngine,
    mode: &WorkspaceSearchMode,
    indexing: bool,
    prefixes: &crate::state::types::EmbeddingPrefixes,
    open_failure: Option<EmbeddingFailure>,
    overlay: Option<&OverlayWarmupState>,
) -> SemanticRuntimeStatus {
    if let Some(failure) = open_failure.or_else(|| token_profile_failure(prefixes)) {
        return SemanticRuntimeStatus::EmbeddingFailed(failure);
    }
    if indexing {
        return SemanticRuntimeStatus::Indexing;
    }
    if matches!(mode, WorkspaceSearchMode::PostgresRemoteOverlay) {
        if !engine.has_semantic() {
            return SemanticRuntimeStatus::Disabled;
        }
        return match overlay {
            Some(OverlayWarmupState::NoLocalDiffs | OverlayWarmupState::Synced { .. }) => {
                SemanticRuntimeStatus::Ready
            }
            Some(OverlayWarmupState::LexicalOnly) => SemanticRuntimeStatus::Disabled,
            _ => SemanticRuntimeStatus::OverlaySyncing,
        };
    }
    SharedState::semantic_runtime_status_for_mode(engine, mode)
}

fn resolve_token_profile(
    project: Option<&project_model::ProjectConfig>,
    workspace: Option<&Path>,
) -> Result<Option<crate::state::types::EmbeddingTokenProfile>, SearchError> {
    resolve_embedding_token_profile_values(
        project,
        workspace,
        [
            env::var_os(crate::broker::EMBEDDING_MAX_INPUT_TOKENS_ENV),
            env::var_os(crate::broker::EMBEDDING_TOKENIZER_FILE_ENV),
            env::var_os(crate::broker::EMBEDDING_TOKENIZER_SHA256_ENV),
        ],
        [
            env::var_os("EMBEDDING_MAX_INPUT_TOKENS"),
            env::var_os("EMBEDDING_TOKENIZER_FILE"),
            env::var_os("EMBEDDING_TOKENIZER_SHA256"),
        ],
    )
}

pub(super) fn invalid_token_profile() -> crate::state::types::EmbeddingTokenProfile {
    crate::state::types::EmbeddingTokenProfile {
        max_input_tokens: 0,
        tokenizer_file: PathBuf::new(),
        tokenizer_sha256: String::new(),
        token_policy: None,
    }
}

pub(super) fn token_profile_for_bootstrap(
    project: Option<&project_model::ProjectConfig>,
    workspace: Option<&Path>,
) -> Option<crate::state::types::EmbeddingTokenProfile> {
    resolve_token_profile(project, workspace).unwrap_or_else(|_| Some(invalid_token_profile()))
}

/// Resolve the optional token profile once, honoring broker-frozen values before project and
/// environment configuration. The tokenizer is loaded here so later workers clone the frozen
/// policy instead of reopening the artifact.
pub fn resolve_embedding_token_profile_values(
    project: Option<&project_model::ProjectConfig>,
    workspace: Option<&Path>,
    frozen: [Option<std::ffi::OsString>; 3],
    environment: [Option<std::ffi::OsString>; 3],
) -> Result<Option<crate::state::types::EmbeddingTokenProfile>, SearchError> {
    let invalid = || {
        SearchError::from(EmbeddingFailure::new(
            bsl_search::EmbeddingFailureCode::EmbeddingInvalidConfig,
        ))
    };
    let [frozen_limit, frozen_file, frozen_hash] = frozen;
    let [environment_limit, environment_file, environment_hash] = environment;
    let frozen_any = frozen_limit.is_some() || frozen_file.is_some() || frozen_hash.is_some();
    let project_embedding = project.map(|project| &project.search.baseline.embedding);
    let configured_any = project_embedding.is_some_and(|embedding| {
        embedding.max_input_tokens.is_some()
            || embedding.tokenizer_file.is_some()
            || embedding.tokenizer_sha256.is_some()
    }) || environment_limit.is_some()
        || environment_file.is_some()
        || environment_hash.is_some();
    if !frozen_any && !configured_any {
        return Ok(None);
    }
    let limit = if frozen_any {
        frozen_limit
            .as_deref()
            .and_then(|value| value.to_str())
            .and_then(|value| value.parse::<usize>().ok())
    } else if let Some(value) =
        project_embedding.and_then(|embedding| embedding.max_input_tokens.as_ref())
    {
        value.as_integer().and_then(|value| usize::try_from(value).ok())
    } else {
        environment_limit
            .as_deref()
            .and_then(|value| value.to_str())
            .and_then(|value| value.parse::<usize>().ok())
    };
    let root = workspace.unwrap_or(Path::new("."));
    let path = if frozen_any {
        frozen_file.map(PathBuf::from)
    } else if let (Some(project), Some(declared)) =
        (project, project_embedding.and_then(|embedding| embedding.tokenizer_file.as_deref()))
    {
        Some(project.search_tokenizer_file(root).unwrap_or_else(|| root.join(declared)))
    } else {
        environment_file.map(PathBuf::from).map(|path| {
            if path.is_absolute() {
                path
            } else {
                root.join(path)
            }
        })
    };
    let expected_hash = if frozen_any {
        frozen_hash.as_deref().and_then(|value| value.to_str()).map(str::to_owned)
    } else if let Some(hash) =
        project_embedding.and_then(|embedding| embedding.tokenizer_sha256.clone())
    {
        Some(hash)
    } else {
        environment_hash.as_deref().and_then(|value| value.to_str()).map(str::to_owned)
    };
    let (Some(max_input_tokens), Some(path), Some(tokenizer_sha256)) =
        (limit.filter(|value| *value > 0), path, expected_hash.filter(|hash| !hash.is_empty()))
    else {
        return Err(invalid());
    };
    let tokenizer_file = std::fs::canonicalize(path).map_err(|_| invalid())?;
    if !tokenizer_file.is_file() {
        return Err(invalid());
    }
    let token_policy =
        bsl_search::TokenPolicy::load(&tokenizer_file, &tokenizer_sha256, max_input_tokens)
            .map_err(|_| invalid())?;
    Ok(Some(crate::state::types::EmbeddingTokenProfile {
        max_input_tokens,
        tokenizer_file,
        tokenizer_sha256,
        token_policy: Some(token_policy),
    }))
}

pub(super) fn search_failure(error: SearchError) -> ReferenceInitError {
    let reason = error.reason_code().unwrap_or("search_error").to_owned();
    (error.to_string(), reason, error.embedding_failure())
}

impl SharedState {
    #[cfg(test)]
    pub(in crate::state) fn embedding_config(
    ) -> Result<Option<bsl_search::SearchConfig>, SearchError> {
        Self::embedding_config_with_prefixes(None)
    }

    pub(in crate::state) fn embedding_config_with_prefixes(
        prefixes: Option<&crate::state::types::EmbeddingPrefixes>,
    ) -> Result<Option<bsl_search::SearchConfig>, SearchError> {
        let token_policy = prefixes
            .and_then(|prefixes| prefixes.token_profile.as_ref())
            .map(|profile| {
                profile.token_policy.clone().ok_or_else(|| {
                    SearchError::from(EmbeddingFailure::new(
                        bsl_search::EmbeddingFailureCode::EmbeddingInvalidConfig,
                    ))
                })
            })
            .transpose()?;
        // Окружение разработчика в тесты не протекает. `EMBEDDING_URL`, выставленный в
        // оболочке, уводил прогон к настоящему сервису эмбеддингов: запросы упирались в
        // сетевые таймауты и повторы, и завершение состояния ждало их десятками минут —
        // вместо проверки логики тест мерил доступность чужой сети. Внешний эмбеддер в
        // тестовой сборке включает только явная подмена (`test_support::mock_embedding_env`
        // либо `BSL_TEST_EMBEDDING` рядом с ручной установкой адреса).
        #[cfg(test)]
        if std::env::var_os("BSL_TEST_EMBEDDING").is_none() {
            return Ok(None);
        }

        let Ok(base_url) = std::env::var("EMBEDDING_URL") else { return Ok(None) };
        // The model must be declared explicitly: a wrong default would silently mix
        // vectors from different models into one index. Unset means FTS-only.
        let Ok(model) = std::env::var("EMBEDDING_MODEL") else { return Ok(None) };
        let max_request_bytes = bsl_search::EmbedderConfig::request_bytes_from_env()?;
        // No declared width means the request carries no `dimensions` field at all and
        // the model keeps its native one: OpenAI-compatible endpoints that refuse the
        // parameter (litellm's `UnsupportedParamsError` among them) answer only then.
        // An explicit width still wins and doubles as the expectation for the response,
        // so the index is never built for a width nobody declared.
        let dim = bsl_search::EmbedderConfig::dim_from_env()?;
        // Background index/embedding workers otherwise saturate every core and starve interactive
        // `search_code` for tens of seconds during the one-time build. Default to leaving two cores
        // free for queries; an explicit EMBEDDING_CONCURRENCY still wins (operators who want max
        // build throughput set it).
        let concurrency: usize = std::env::var("EMBEDDING_CONCURRENCY")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get().saturating_sub(2).max(2))
                    .unwrap_or(4)
            });

        Ok(Some(bsl_search::SearchConfig {
            embedder: bsl_search::EmbedderConfig {
                base_url,
                model,
                dim,
                native_dim: None,
                api_key: std::env::var("EMBEDDING_API_KEY").ok(),
                provider: std::env::var("EMBEDDING_PROVIDER").ok(),
                query_prefix: prefixes.map_or_else(
                    || std::env::var("EMBEDDING_QUERY_PREFIX").unwrap_or_default(),
                    |prefixes| prefixes.query.clone(),
                ),
                document_prefix: prefixes.map_or_else(
                    || std::env::var("EMBEDDING_DOCUMENT_PREFIX").unwrap_or_default(),
                    |prefixes| prefixes.document.clone(),
                ),
                max_request_bytes,
                token_policy,
            },
            execution: bsl_search::EmbeddingExecutionPolicy {
                batch_size: std::env::var("EMBEDDING_BATCH_SIZE")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(32),
                concurrency,
                progress_interval: std::env::var("EMBEDDING_PROGRESS_INTERVAL")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(20),
            },
        }))
    }

    pub(super) fn embedding_publish_retry_budget() -> std::time::Duration {
        let Ok(raw) = std::env::var(EMBEDDING_PUBLISH_RETRY_BUDGET_ENV) else {
            return DEFAULT_EMBEDDING_PUBLISH_RETRY_BUDGET;
        };
        let budget = raw
            .parse::<u64>()
            .ok()
            .filter(|seconds| *seconds > 0)
            .map(std::time::Duration::from_secs);
        if let Some(budget) =
            budget.filter(|budget| std::time::Instant::now().checked_add(*budget).is_some())
        {
            return budget;
        }
        #[cfg(test)]
        EMBEDDING_PUBLISH_RETRY_BUDGET_WARNINGS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        tracing::warn!(
            variable = EMBEDDING_PUBLISH_RETRY_BUDGET_ENV,
            default_secs = DEFAULT_EMBEDDING_PUBLISH_RETRY_BUDGET.as_secs(),
            "invalid embedding publish retry budget; using default"
        );
        DEFAULT_EMBEDDING_PUBLISH_RETRY_BUDGET
    }

    fn open_semantic_search_engine(
        db_path: &Path,
        config: bsl_search::SearchConfig,
    ) -> Result<SearchEngine, SearchError> {
        let model = config.embedder.model.clone();
        let engine = SearchEngine::new(db_path, config)?;
        tracing::info!(
            files = engine.file_count().unwrap_or(0),
            chunks = engine.chunk_count().unwrap_or(0),
            vectors = engine.vector_count(),
            model,
            "search engine loaded (FTS + semantic)"
        );
        Ok(engine)
    }

    fn open_fts_only_search_engine(db_path: &Path) -> Option<SearchEngine> {
        match SearchEngine::fts_only(db_path) {
            Ok(engine) => {
                tracing::info!(
                    files = engine.file_count().unwrap_or(0),
                    chunks = engine.chunk_count().unwrap_or(0),
                    "search engine loaded (FTS-only)"
                );
                Some(engine)
            }
            Err(e) => {
                tracing::warn!("failed to init FTS-only search engine: {e}");
                None
            }
        }
    }

    #[cfg(test)]
    pub(super) fn open_search_engine(db_path: &Path) -> Result<Option<SearchEngine>, SearchError> {
        Ok(Self::open_search_engine_with_prefixes(db_path, None)?.map(|opened| opened.engine))
    }

    pub(super) fn open_search_engine_with_prefixes(
        db_path: &Path,
        prefixes: Option<&crate::state::types::EmbeddingPrefixes>,
    ) -> Result<Option<OpenedSearchEngine>, SearchError> {
        let fallback_prefixes = crate::state::types::EmbeddingPrefixes::default();
        let effective_prefixes = prefixes.unwrap_or(&fallback_prefixes);
        match Self::embedding_config_with_prefixes(prefixes) {
            Ok(Some(config)) => match Self::open_semantic_search_engine(db_path, config) {
                Ok(engine) => Ok(Some(OpenedSearchEngine { engine, semantic_failure: None })),
                Err(error) if is_semantic_open_failure(&error, effective_prefixes) => {
                    tracing::warn!("failed to init search engine with embedder: {error}");
                    let semantic_failure = Some(error.embedding_failure().unwrap_or_else(|| {
                        EmbeddingFailure::new(
                            bsl_search::EmbeddingFailureCode::EmbeddingInvalidConfig,
                        )
                    }));
                    Ok(Self::open_fts_only_search_engine(db_path)
                        .map(|engine| OpenedSearchEngine { engine, semantic_failure }))
                }
                Err(error) if is_invalid_embedding_config(&error) => Err(error),
                Err(error) => {
                    tracing::warn!("failed to init search engine with embedder: {error}");
                    Ok(Self::open_fts_only_search_engine(db_path)
                        .map(|engine| OpenedSearchEngine { engine, semantic_failure: None }))
                }
            },
            Ok(None) => Ok(Self::open_fts_only_search_engine(db_path)
                .map(|engine| OpenedSearchEngine { engine, semantic_failure: None })),
            Err(error)
                if prefixes
                    .is_some_and(|prefixes| is_invalid_token_profile_only(&error, prefixes)) =>
            {
                tracing::warn!("embedding configuration is invalid; opening lexical search only");
                Ok(Self::open_fts_only_search_engine(db_path).map(|engine| OpenedSearchEngine {
                    engine,
                    semantic_failure: error.embedding_failure(),
                }))
            }
            Err(error) => Err(error),
        }
    }
}
