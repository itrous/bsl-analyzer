use bsl_search::{SearchError, SearchHit, Snapshot};
use rmcp::ErrorData as McpError;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;

pub(super) const DIRECT_SEARCH_INITIAL_WINDOW_MULTIPLIER: usize = 3;
pub(super) const DIRECT_SEARCH_MAX_WINDOW_MULTIPLIER: usize = 10;
pub(super) const DIRECT_SEARCH_MIN_MAX_WINDOW: usize = 100;
pub(super) const DIRECT_SEARCH_MAX_REFILL_ROUNDS: usize = 4;

/// How much wider than the caller's `limit` each modality is queried before fusion, so a hit
/// ranked just outside `limit` in one modality but boosted by the other can still surface.
pub(super) const HYBRID_FETCH_MULTIPLIER: usize = 2;

/// The version of the `search` structured hit contract: the fields of one hit object and the
/// envelope around the list. Bump it whenever that shape changes — a machine consumer pins
/// against this, whereas the text listing is a human mirror with no such promise.
///
/// `2` adds `root_id` to every code hit: with extensions in the index the same relative path
/// exists under several roots, so the owning root became part of a hit's identity.
///
/// `3` adds the location contract: a `location` (or a machine `location_unavailable` reason)
/// per code hit and, for `search_code`, a `freshness` envelope. The legacy 1-based
/// `line_start`/`line_end` are untouched.
///
/// `5` — `search_code` only — adds `freshness.drift_watch` and the completeness reasons the
/// overlay's own state gives. The `reference` profile's documentation actions changed nothing
/// and stayed on `4`: their number is independent. Structured indexing advances code to `6`
/// and documentation to `5`; optional semantic failure diagnostics advance them to `7` and `6`.
///
/// `9` — `search_code` only — adds `freshness.build` to the envelope, so an answer can be
/// dated to the code that produced it. The documentation actions carry no envelope and stay
/// on `6`.
///
/// `10` — `search_code` only — adds `snippet_truncated` to a hit whose lines were cut.
pub(super) const SEARCH_CODE_SCHEMA_VERSION: &str = "10";
pub(super) const DOCS_SCHEMA_VERSION: &str = "6";
const STATUS_SCHEMA_VERSION: &str = "4";

// Schema-only mirrors keep the MCP dependency out of the native search crate.
// The parity test below validates every native failure code against this schema.
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[allow(dead_code, reason = "schema-only mirror of the native embedding failure")]
struct SemanticFailureSchema {
    code: SemanticFailureCodeSchema,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(default, with = "usize", extend("maximum" = u64::MAX))]
    request_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(default, with = "usize", extend("maximum" = u64::MAX))]
    max_request_bytes: Option<usize>,
}

#[derive(JsonSchema)]
#[serde(rename_all = "snake_case")]
#[allow(
    dead_code,
    clippy::enum_variant_names,
    reason = "schema-only mirror of the native embedding failure codes"
)]
enum SemanticFailureCodeSchema {
    EmbeddingInvalidConfig,
    EmbeddingInputTooLarge,
    EmbeddingRequestTooLarge,
    EmbeddingResponseTooLarge,
    EmbeddingTimeout,
    EmbeddingTransportError,
    EmbeddingProviderError,
    EmbeddingInvalidResponse,
    EmbeddingFailed,
}

/// The schema version an action's answer carries.
pub(super) fn search_schema_version(action: &str) -> &'static str {
    if action == "search_code" {
        SEARCH_CODE_SCHEMA_VERSION
    } else if action == "status" {
        STATUS_SCHEMA_VERSION
    } else {
        DOCS_SCHEMA_VERSION
    }
}

// `C` is the version `search_code` answers carry; everything else is the same union in both
// profiles. Not a doc comment: it would land in the published schema as its description.
#[derive(JsonSchema, Serialize)]
#[serde(untagged)]
#[allow(dead_code, reason = "schema-only union published by tools/list")]
enum SearchOutput<C, H = Value> {
    SearchCode(SearchHits<SearchCodeAction, C, H>),
    FindDocs(SearchHits<FindDocsAction, SearchSchemaVersion>),
    SearchDocs(SearchHits<SearchDocsAction, SearchSchemaVersion>),
    SearchCodeNotReady(SearchNotReady<SearchCodeAction, C>),
    FindDocsNotReady(SearchNotReady<FindDocsAction, SearchSchemaVersion>),
    SearchDocsNotReady(SearchNotReady<SearchDocsAction, SearchSchemaVersion>),
    ListPlatform {
        action: ListPlatformAction,
        schema_version: ListPlatformSchemaVersion,
        items: Vec<crate::tools::platform::PlatformReference>,
        shown: usize,
        total: usize,
        budget_exhausted: bool,
        budget_hint: Option<String>,
    },
    Status {
        action: StatusAction,
        schema_version: StatusSchemaVersion,
        profile: SearchProfile,
        state: SearchState,
        indexing: crate::indexing::Indexing,
        #[serde(skip_serializing_if = "Option::is_none")]
        embedding_profile: Option<EmbeddingProfile>,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[schemars(default, with = "SemanticFailureSchema")]
        semantic_failure: Option<bsl_search::EmbeddingFailure>,
    },
}

/// The lite profile's `search` answers: the same documentation shapes as reference,
/// without either `search_code` branch and with status naming only `lite`.
#[derive(JsonSchema, Serialize)]
#[serde(untagged)]
#[allow(dead_code, reason = "schema-only union published by tools/list")]
enum LiteSearchOutput {
    FindDocs(SearchHits<FindDocsAction, SearchSchemaVersion>),
    SearchDocs(SearchHits<SearchDocsAction, SearchSchemaVersion>),
    FindDocsNotReady(SearchNotReady<FindDocsAction, SearchSchemaVersion>),
    SearchDocsNotReady(SearchNotReady<SearchDocsAction, SearchSchemaVersion>),
    ListPlatform {
        action: ListPlatformAction,
        schema_version: ListPlatformSchemaVersion,
        items: Vec<crate::tools::platform::PlatformReference>,
        shown: usize,
        total: usize,
        budget_exhausted: bool,
        budget_hint: Option<String>,
    },
    Status {
        action: StatusAction,
        schema_version: StatusSchemaVersion,
        profile: LiteSearchProfile,
        state: SearchState,
        indexing: crate::indexing::Indexing,
        #[serde(skip_serializing_if = "Option::is_none")]
        embedding_profile: Option<EmbeddingProfile>,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[schemars(default, with = "SemanticFailureSchema")]
        semantic_failure: Option<bsl_search::EmbeddingFailure>,
    },
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code, reason = "schema-only enum")]
enum LiteSearchProfile {
    Lite,
}

#[derive(JsonSchema, Serialize)]
struct SearchHits<A, V, H = Value> {
    action: A,
    schema_version: V,
    indexing: crate::indexing::Indexing,
    hits: Vec<H>,
    shown: usize,
    total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(default, with = "SemanticFailureSchema")]
    semantic_failure: Option<bsl_search::EmbeddingFailure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    budget_exhausted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    budget_hint: Option<String>,
}

#[derive(JsonSchema, Serialize)]
struct CodeHitSchema {
    /// Original parent symbol, including when this hit is one token-bounded part.
    #[serde(skip_serializing_if = "Option::is_none")]
    symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_span: Option<SourceSpanSchema>,
    /// At least one line of `snippet` was cut to a window so the hit fit `max_output_tokens`.
    #[serde(skip_serializing_if = "Option::is_none")]
    snippet_truncated: Option<bool>,
}

#[derive(JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
struct SourceSpanSchema {
    /// Zero-based, half-open source byte offsets in the full file.
    byte_start: u32,
    byte_end: u32,
    parent_byte_start: u32,
    parent_byte_end: u32,
    /// One-based part ordinal.
    #[schemars(range(min = 1))]
    part_index: u32,
    #[schemars(range(min = 1))]
    part_count: u32,
}

#[derive(JsonSchema, Serialize)]
struct SearchNotReady<A, V> {
    action: A,
    schema_version: V,
    indexing: crate::indexing::Indexing,
    status: NotReadyStatus,
    retry_after_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    progress: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(default, with = "SemanticFailureSchema")]
    semantic_failure: Option<bsl_search::EmbeddingFailure>,
}

macro_rules! const_enum {
    ($name:ident, $variant:ident, $wire:literal) => {
        #[derive(JsonSchema, Serialize)]
        #[allow(dead_code, reason = "schema-only const discriminator")]
        enum $name {
            #[serde(rename = $wire)]
            $variant,
        }
    };
}

const_enum!(SearchCodeAction, SearchCode, "search_code");
const_enum!(FindDocsAction, FindDocs, "find_docs");
const_enum!(SearchDocsAction, SearchDocs, "search_docs");
const_enum!(ListPlatformAction, ListPlatform, "list_platform");
const_enum!(StatusAction, Status, "status");
const_enum!(SearchCodeSchemaVersion, V10, "10");
const_enum!(SearchSchemaVersion, V6, "6");
const_enum!(ListPlatformSchemaVersion, V1, "1");
const_enum!(StatusSchemaVersion, V4, "4");
const_enum!(NotReadyStatus, NotReady, "not_ready");

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code, reason = "schema-only enum")]
enum SearchProfile {
    Workspace,
    Reference,
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code, reason = "schema-only enum")]
enum SearchState {
    Ready,
    Loading,
    Busy,
    Failed,
}

#[derive(JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
struct EmbeddingProfile {
    wire_model: String,
    storage_identity: String,
    dimension: usize,
}

/// The `workspace` profile's `search` answers: `search_code` on its own version.
pub(crate) fn search_output_schema() -> Arc<serde_json::Map<String, Value>> {
    output_schema::<SearchOutput<SearchCodeSchemaVersion, CodeHitSchema>>()
}

/// The `reference` profile's `search` answers. It serves no `search_code`, and its schema is
/// the one it published before `search_code` got a number of its own.
pub(crate) fn reference_search_output_schema() -> Arc<serde_json::Map<String, Value>> {
    output_schema::<SearchOutput<SearchSchemaVersion>>()
}

/// The `lite` profile's `search` answers: documentation shapes only, status profile `lite`.
pub(crate) fn lite_search_output_schema() -> Arc<serde_json::Map<String, Value>> {
    output_schema::<LiteSearchOutput>()
}

fn output_schema<T: JsonSchema + std::any::Any>() -> Arc<serde_json::Map<String, Value>> {
    let mut schema = (*rmcp::handler::server::tool::schema_for_type::<T>()).clone();
    crate::contract::ensure_object_root(&mut schema);
    Arc::new(schema)
}

/// The root tables a fused list is rendered with, one per modality.
///
/// The two modalities take the engine lock separately, with the query embed between them, so a
/// live root transition can land in that window and leave their answers to different generations.
/// Every hit is therefore anchored with the table its own answer was read under.
#[derive(Clone, Copy, Default)]
pub(super) struct HitRoots<'a> {
    pub(super) lexical: Option<&'a bsl_search::WorkspaceRoots>,
    pub(super) semantic: Option<&'a bsl_search::WorkspaceRoots>,
}

/// The outcome of producing one modality's code hits, separated from presentation so the
/// hybrid path can fuse two modalities. Hard policy/terminal failures stay `Err(McpError)`;
/// these soft states let `hybrid_code` reproduce today's lexical messages and degrade
/// gracefully on a semantic shortfall.
pub(super) enum CodeHits {
    /// Hits (possibly empty) plus the root table the graph-id bridge anchors them with.
    /// The whole table, not one root: a hit's path is relative to the root that owns it, and
    /// which root that is differs per hit.
    Ready {
        hits: Vec<SearchHit>,
        roots: Option<bsl_search::WorkspaceRoots>,
        /// The workspace overlay's `(pending, unread)` counts, read under the same engine lock
        /// as the hits, when the answer came from the engine at all.
        overlay: Option<(usize, usize)>,
    },
    /// No engine is published. The slot looks the same while an index is being built and after
    /// a build that gave up, so whether to wait is for [`MissingIndex`] to say.
    NoIndex,
    /// The index/overlay is still warming or building — no hits yet, emit `message`.
    Pending(String),
    /// The semantic modality cannot serve this request; `hybrid_code` degrades to lexical.
    Unavailable(SemanticUnavailable),
}

/// What an empty engine slot is answered with while an index is on its way.
pub(super) const INDEX_BUILDING: &str =
    "Search index is being built, please try again in a moment.";

/// Why there is no workspace index, when it is not simply being built.
#[derive(Debug, Clone)]
pub(crate) enum MissingIndex {
    /// Another process holds the cache directory and the boot is waiting for it to be freed, so
    /// the index may yet appear; the text says who holds it and how not to wait.
    Awaited(String),
    /// This process will publish none. `reason_code` is the `reasonCode` of the answer:
    /// `native_failure`, as `indexing` names it, or `cache_unavailable`.
    Refused { reason_code: &'static str, message: String },
}

impl MissingIndex {
    /// The cache directory is not this process's to use, and the boot no longer waits for it.
    pub(crate) fn cache(message: String) -> Self {
        Self::Refused { reason_code: "cache_unavailable", message }
    }

    /// The initialization ended without an index, and nothing starts it again.
    pub(crate) fn failed(failure: impl std::fmt::Display) -> Self {
        Self::Refused {
            reason_code: "native_failure",
            message: format!(
                "workspace search initialization failed: {failure}; this process will not try \
                 again, so waiting will not help"
            ),
        }
    }
}

/// Why semantic search could not serve a request — carried so `hybrid_code` can name the
/// reason in its degradation note instead of hard-failing the whole search.
pub(super) enum SemanticUnavailable {
    NotConfigured,
    RuntimeFailed,
    BaselineNotReady,
    BaselineRequired,
    /// The reader's configured embedding model/dimension differs from what the shared baseline
    /// was indexed with, so its query vectors cannot be compared against the stored ones. The
    /// carried string names both identities and the env/config knobs to reconcile them.
    IdentityMismatch(String),
    /// A safe build/query failure; query diagnostics remain response-local.
    EmbeddingFailed(bsl_search::EmbeddingFailure),
    /// The local overlay's semantic half is not ready yet (the warmup pass is running, owed, or
    /// its debt has not been repaid). Refused BEFORE the query embed: a remote embed would only
    /// delay a lexical answer that is already complete for the local edits.
    OverlayPending,
}

impl SemanticUnavailable {
    pub(super) fn note(&self) -> String {
        match self {
            Self::NotConfigured => {
                "semantic skipped: not configured (set EMBEDDING_URL)".to_owned()
            }
            Self::RuntimeFailed => "semantic skipped: runtime initialization failed".to_owned(),
            Self::BaselineNotReady => {
                "semantic skipped: PostgreSQL baseline semantic not ready".to_owned()
            }
            Self::BaselineRequired => {
                "semantic skipped: requires PostgreSQL baseline serving".to_owned()
            }
            Self::IdentityMismatch(message) => message.clone(),
            Self::EmbeddingFailed(_) => "semantic skipped: embedding failed".to_owned(),
            Self::OverlayPending => {
                "semantic skipped: workspace overlay warmup is pending".to_owned()
            }
        }
    }

    pub(super) fn embedding_failure(&self) -> Option<bsl_search::EmbeddingFailure> {
        match self {
            Self::EmbeddingFailed(failure) => Some(*failure),
            _ => None,
        }
    }
}

/// How a search body ends short of an answer.
///
/// Cancellation is a VALUE that flows back through `Result`, never an unwind: the engine
/// guard is a `std::sync::Mutex` guard, and unwinding through it would poison the lock for
/// every later search. A cancelled body returns `Cancelled` from its next cooperative point
/// and releases whatever it held by ordinary return.
///
/// Kept apart from [`McpError`] on purpose — an error is rendered to the client, while a
/// cancelled call renders nothing (see `docs/mcp/LOCATION_CONTRACT.md`).
#[derive(Debug)]
pub(crate) enum SearchFailure {
    /// The client cancelled the request (or the transport went away).
    Cancelled,
    /// A real failure, rendered to the client as-is.
    Error(McpError),
}

impl From<McpError> for SearchFailure {
    fn from(error: McpError) -> Self {
        Self::Error(error)
    }
}

impl From<super::wait::Withdrawn> for SearchFailure {
    fn from(_: super::wait::Withdrawn) -> Self {
        Self::Cancelled
    }
}

impl SearchFailure {
    /// The error of a call that was not cancelled — for tests that drive a search with a
    /// token they never cancel and assert on the error it produced.
    #[cfg(test)]
    pub(crate) fn expect_error(self) -> McpError {
        match self {
            Self::Error(error) => error,
            Self::Cancelled => panic!("the call was cancelled, but the test never cancelled it"),
        }
    }
}

/// Why [`super::try_acquire_engine`] could not hand back the engine
/// guard. The cases need different caller responses, so they stay distinct rather than
/// collapsing into one `None`: a poisoned lock is a real failure (retrying is futile), a
/// timeout is a stall (retrying or degrading to the baseline is reasonable), and a cancelled
/// wait produces no answer at all.
pub(crate) enum AcquireFailure {
    /// A holder panicked while holding the lock; waiting cannot recover it.
    Poisoned,
    /// The lock stayed held past the safety cap — a genuine stall, not ordinary contention.
    TimedOut,
    /// The request was cancelled while waiting; nothing was acquired.
    Cancelled,
}

#[derive(Debug)]
pub(super) enum DirectResult {
    Found(Vec<SearchHit>),
    Unavailable,
    Terminal(SearchError),
    /// The request was cancelled while waiting on the baseline actor. Its own variant, not
    /// `Unavailable`: an unavailable baseline is answered with a fallback or a retry
    /// envelope, and a cancelled call must produce neither.
    Cancelled,
}

/// Outcome of the lock-free baseline readiness check that runs before the query embed.
pub(super) enum DirectResolve {
    /// The baseline is reachable and has a snapshot; carry the ids needed for the search.
    Ready { snapshot: Snapshot, model_id: String, dim: usize },
    /// The baseline is not ready or the engine has no embedding model/dim.
    Unavailable,
    /// A terminal error from the baseline actor (network/auth failure that retrying cannot fix).
    Terminal(SearchError),
    /// The request was cancelled while waiting on the baseline actor.
    Cancelled,
}

pub(super) fn direct_search_initial_window(limit: usize) -> usize {
    limit.max(1).saturating_mul(DIRECT_SEARCH_INITIAL_WINDOW_MULTIPLIER)
}

pub(super) fn direct_search_max_window(limit: usize) -> usize {
    direct_search_initial_window(limit).max(
        limit.saturating_mul(DIRECT_SEARCH_MAX_WINDOW_MULTIPLIER).max(DIRECT_SEARCH_MIN_MAX_WINDOW),
    )
}

/// How many hits a search returns: 10 unless asked, 50 at most. Zero is refused: the answer to it
/// would be "No results found" about a query that has them.
pub(crate) fn hit_limit(requested: Option<usize>) -> Result<usize, McpError> {
    match requested {
        Some(0) => Err(McpError::invalid_params("limit must be at least 1", None)),
        requested => Ok(requested.unwrap_or(10).min(50)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bsl_search::{EmbeddingFailure, EmbeddingFailureCode};
    use serde_json::json;

    /// Each version is written twice, as the number an answer carries and as the constant its
    /// schema admits, and nothing but this holds the two together.
    #[test]
    fn the_schema_of_an_action_admits_the_version_its_answer_carries() {
        let listing = crate::tools::platform::list_platform(
            bsl_platform::PlatformDataInner::instance(),
            None,
            Some("НетТакого"),
            1000,
        )
        .unwrap();
        let listing = listing.structured_content.unwrap()["schema_version"].clone();
        let docs = ["find_docs", "list_platform", "search_docs", "status"];
        let code = ["find_docs", "list_platform", "search_code", "search_docs", "status"];
        for (schema, actions) in [
            (search_output_schema(), code.as_slice()),
            (reference_search_output_schema(), docs.as_slice()),
            (lite_search_output_schema(), docs.as_slice()),
        ] {
            let mut published =
                crate::contract::published_schema_versions(&Value::Object((*schema).clone()));
            // The reference profile serves no `search_code`; its schema keeps the old branch.
            published.retain(|(action, _)| {
                action.as_deref().is_some_and(|action| actions.contains(&action))
            });
            let served: Vec<_> = actions
                .iter()
                .map(|&action| {
                    let version = match action {
                        "list_platform" => listing.as_str().unwrap(),
                        action => search_schema_version(action),
                    };
                    (Some(action.to_owned()), version.to_owned())
                })
                .collect();
            assert_eq!(published, served);
        }
    }

    #[test]
    fn payload_failure_schema_matches_native_serialization_and_rejects_unsafe_shapes() {
        let schema = serde_json::to_value(schemars::schema_for!(SemanticFailureSchema)).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let codes = [
            EmbeddingFailureCode::EmbeddingInvalidConfig,
            EmbeddingFailureCode::EmbeddingInputTooLarge,
            EmbeddingFailureCode::EmbeddingRequestTooLarge,
            EmbeddingFailureCode::EmbeddingResponseTooLarge,
            EmbeddingFailureCode::EmbeddingTimeout,
            EmbeddingFailureCode::EmbeddingTransportError,
            EmbeddingFailureCode::EmbeddingProviderError,
            EmbeddingFailureCode::EmbeddingInvalidResponse,
            EmbeddingFailureCode::EmbeddingFailed,
        ];
        // The list above is checked against the native enum by the compiler: a new code makes
        // this match non-exhaustive, so the mirror cannot fall behind unnoticed.
        for code in codes {
            match code {
                EmbeddingFailureCode::EmbeddingInvalidConfig
                | EmbeddingFailureCode::EmbeddingInputTooLarge
                | EmbeddingFailureCode::EmbeddingRequestTooLarge
                | EmbeddingFailureCode::EmbeddingResponseTooLarge
                | EmbeddingFailureCode::EmbeddingTimeout
                | EmbeddingFailureCode::EmbeddingTransportError
                | EmbeddingFailureCode::EmbeddingProviderError
                | EmbeddingFailureCode::EmbeddingInvalidResponse
                | EmbeddingFailureCode::EmbeddingFailed => {}
            }
        }
        assert_eq!(
            schema["$defs"]["SemanticFailureCodeSchema"]["enum"].as_array().unwrap().len(),
            codes.len()
        );
        for code in codes {
            let value = serde_json::to_value(EmbeddingFailure::new(code)).unwrap();
            validator.validate(&value).unwrap_or_else(|error| panic!("{value}: {error}"));
            assert_eq!(value, json!({"code": code.as_str()}));
        }
        let failure = EmbeddingFailure {
            code: EmbeddingFailureCode::EmbeddingInputTooLarge,
            request_bytes: Some(4097),
            max_request_bytes: Some(4096),
        };
        let value = serde_json::to_value(failure).unwrap();
        assert!(validator.is_valid(&value));
        for invalid in [
            json!({"code": "unknown"}),
            json!({"code": "embedding_failed", "detail": "private"}),
            json!({"code": "embedding_failed", "url": "private"}),
            json!({"request_bytes": 4097}),
        ] {
            assert!(!validator.is_valid(&invalid), "accepted {invalid}");
        }
        for field in ["request_bytes", "max_request_bytes"] {
            for invalid in [json!(-1), json!(1.5), json!(1e30), json!("4096"), Value::Null] {
                let mut bad = value.clone();
                bad[field] = invalid;
                assert!(!validator.is_valid(&bad), "accepted {bad}");
            }
        }

        let output_schema = Value::Object((*search_output_schema()).clone());
        let output_validator = jsonschema::validator_for(&output_schema).unwrap();
        // Every response leaves the handler with its indexing telemetry attached.
        let indexed = |mut result: rmcp::model::CallToolResult| {
            use crate::indexing::{Indexing, Kind, State, Target};
            Indexing::single(Target::new(Kind::Reference, State::Ready, None)).attach(&mut result);
            result.structured_content.unwrap()
        };
        for action in ["search_code", "find_docs", "search_docs"] {
            let ready = indexed(super::super::render::no_hits_response(
                None,
                super::super::render::Envelope::No,
                action,
                None,
            ));
            let pending = indexed(super::super::status::docs_not_ready(action));
            for mut output in [ready, pending] {
                assert!(output.get("semantic_failure").is_none());
                assert!(output_validator.is_valid(&output), "{output}");
                output["semantic_failure"]["code"] = json!("unknown");
                assert!(!output_validator.is_valid(&output), "accepted {output}");
            }
            let ready = super::super::render::failure_hits_response(
                Vec::new(),
                "",
                None,
                super::super::render::Envelope::No,
                action,
                failure,
                6000,
                None,
            );
            let pending = super::super::render::not_ready_with_failure(
                super::super::status::docs_not_ready(action),
                Some(failure),
            );
            for result in [ready, pending] {
                let output = indexed(result);
                assert_eq!(output["semantic_failure"], value);
                assert!(output_validator.is_valid(&output), "{output}");
            }
        }
        use crate::state::{OverlayWarmupState, SemanticRuntimeStatus, WorkspaceSearchMode};
        for profile in [crate::McpProfile::Workspace, crate::McpProfile::Reference] {
            for known_failure in [None, Some(failure)] {
                let runtime = known_failure
                    .map(SemanticRuntimeStatus::EmbeddingFailed)
                    .unwrap_or(SemanticRuntimeStatus::Ready);
                // The slot's verdict follows the runtime the profile owns: a failed runtime with
                // nothing left to publish is terminal, a healthy one leaves the slot idle. Both
                // wordings go through the schema validator this test is about.
                let initialization = if known_failure.is_some() {
                    super::super::status::EmptyIndex::Failed
                } else {
                    super::super::status::EmptyIndex::Idle
                };
                let result = super::super::status::search_status_with_cap(
                    profile,
                    &crate::state::shared_engine(None),
                    &bsl_search::IndexProgress::new(),
                    &Arc::new(std::sync::Mutex::new(runtime)),
                    WorkspaceSearchMode::SqliteLocal,
                    OverlayWarmupState::Pending,
                    None,
                    None,
                    false,
                    initialization,
                    std::time::Duration::ZERO,
                )
                .unwrap();
                let mut output = indexed(result);
                assert_eq!(output.get("semantic_failure"), known_failure.map(|_| &value));
                assert!(output_validator.is_valid(&output), "{output}");
                output["semantic_failure"]["extra"] = json!(true);
                assert!(!output_validator.is_valid(&output));
            }
        }
        let error = super::super::render::embedding_mcp_error(failure);
        assert_eq!(error.message, "Semantic embedding failed; use lexical search or retry.");
        let data = error.data.unwrap();
        assert_eq!(data, json!({"semantic_failure": value}));
        assert!(validator.is_valid(&data["semantic_failure"]));
        let reason = SemanticUnavailable::EmbeddingFailed(failure);
        assert_eq!(reason.embedding_failure(), Some(failure));
        assert_eq!(reason.note(), "semantic skipped: embedding failed");
    }

    #[test]
    fn hit_limit_defaults_clamps_and_refuses_zero() {
        assert_eq!(hit_limit(None).unwrap(), 10);
        assert_eq!(hit_limit(Some(1)).unwrap(), 1);
        assert_eq!(hit_limit(Some(50)).unwrap(), 50);
        assert_eq!(hit_limit(Some(51)).unwrap(), 50);
        let err = hit_limit(Some(0)).unwrap_err();
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert_eq!(err.message, "limit must be at least 1");
    }

    #[test]
    fn identity_mismatch_note_surfaces_the_carried_actionable_message() {
        let message = "semantic skipped: this baseline was indexed with model 'a' (dim 768), \
                       but the reader is configured with model 'b' (dim 1024); set \
                       EMBEDDING_MODEL/EMBEDDING_DIM (or [search.baseline.embedding] in \
                       bsl-analyzer.toml) to match and restart";
        let reason = SemanticUnavailable::IdentityMismatch(message.to_owned());

        assert_eq!(reason.note(), message);
    }
}
