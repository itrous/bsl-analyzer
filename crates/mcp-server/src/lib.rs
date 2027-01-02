mod baseline;
pub mod broker;
mod cache;
pub mod cache_inventory;
#[cfg(windows)]
pub mod cache_windows;
mod cancel;
mod change_hub;
#[cfg(test)]
#[cfg(windows)]
mod check_executor_windows_tests;
#[cfg(test)]
mod check_executor_wire_tests;
pub mod contract;
mod diagnostics_state;
mod drift_classify;
mod graph;
mod graph_db;
pub mod graph_pg_overlay;
mod graph_query;
mod http;
mod indexing;
mod initialization;
mod patch_metrics;
pub use initialization::{refuse_initialization, refuse_stdio, InitializationFailure};
#[cfg(test)]
mod indexing_runtime_tests;
#[cfg(test)]
mod inventory;
pub mod project;
#[cfg(test)]
mod serve_stream_tests;
mod state;
mod tasks;
#[cfg(test)]
mod test_clock;
#[cfg(test)]
mod test_wait;
mod tools;
#[cfg(test)]
mod walk_probe;
mod workspace_handle;
mod workspace_lease;
pub mod worktree;

/// Test-only entry counters proving that a lite session never starts heavy subsystems.
#[cfg(test)]
pub(crate) mod lite_probe {
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(crate) static GRAPH_WATCHER_STARTS: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static GRAPH_BUILD_STARTS: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static GRAPH_DB_OPENS: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static WORKSPACE_SEARCH_INITS: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static CODE_INDEX_OPENS: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static SCOPE_GUARDS: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static OVERLAY_RETRIES: AtomicUsize = AtomicUsize::new(0);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct Counters {
        pub(crate) graph_watcher_starts: usize,
        pub(crate) graph_build_starts: usize,
        pub(crate) graph_db_opens: usize,
        pub(crate) workspace_search_inits: usize,
        pub(crate) code_index_opens: usize,
        pub(crate) scope_guards: usize,
        pub(crate) overlay_retries: usize,
    }

    pub(crate) fn snapshot() -> Counters {
        Counters {
            graph_watcher_starts: GRAPH_WATCHER_STARTS.load(Ordering::SeqCst),
            graph_build_starts: GRAPH_BUILD_STARTS.load(Ordering::SeqCst),
            graph_db_opens: GRAPH_DB_OPENS.load(Ordering::SeqCst),
            workspace_search_inits: WORKSPACE_SEARCH_INITS.load(Ordering::SeqCst),
            code_index_opens: CODE_INDEX_OPENS.load(Ordering::SeqCst),
            scope_guards: SCOPE_GUARDS.load(Ordering::SeqCst),
            overlay_retries: OVERLAY_RETRIES.load(Ordering::SeqCst),
        }
    }
}

/// An allocator that counts what the thread it runs on allocates.
///
/// Per-THREAD on purpose: the harness runs tests beside each other, and a global counter would
/// report every other test's work as this one's. The counters are `Cell`s with a const
/// initialiser, so reading them allocates nothing and cannot recurse into this allocator.
///
/// It exists because the cost of the recovery ledger is part of the contract, and a cost that
/// is asserted rather than measured is exactly the one that turns out to be wrong: what was
/// called "the opens a pass makes" was the length of a list nobody opened.
#[cfg(test)]
pub(crate) mod measured_alloc {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, MutexGuard};

    thread_local! {
        /// Whether THIS thread is measuring. Per-thread rather than global for two reasons:
        /// the harness runs tests beside each other, so a shared switch would be a race
        /// between two measurements; and a thread that is not measuring pays one thread-local
        /// read per allocation, which keeps the suite's half-second budgets about the code
        /// they are written for rather than about this allocator.
        static ARMED: Cell<bool> = const { Cell::new(false) };
        static LIVE: Cell<isize> = const { Cell::new(0) };
        static PEAK: Cell<isize> = const { Cell::new(0) };
        static COUNT: Cell<usize> = const { Cell::new(0) };
    }

    fn armed() -> bool {
        ARMED.try_with(Cell::get).unwrap_or(false)
    }

    /// The one block shape the process-wide watch counts, and how many blocks of it came
    /// by. `0` bytes is "nothing watched": no allocation has that size.
    static WATCHED_BYTES: AtomicUsize = AtomicUsize::new(0);
    static WATCHED_ALIGN: AtomicUsize = AtomicUsize::new(0);
    static WATCHED_BLOCKS: AtomicUsize = AtomicUsize::new(0);
    /// One watch at a time: the shape is process-wide, so two tests watching beside each
    /// other would count each other's blocks.
    static WATCH_TURN: Mutex<()> = Mutex::new(());

    fn count_watched(bytes: usize, align: usize) {
        if bytes == WATCHED_BYTES.load(Ordering::Relaxed)
            && align == WATCHED_ALIGN.load(Ordering::Relaxed)
        {
            WATCHED_BLOCKS.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Counts, on EVERY thread, the blocks that come by with exactly this size and
    /// alignment - from an allocation or a reallocation to that size.
    ///
    /// For work that fans out over a pool: the per-thread counters above cannot see what
    /// a worker allocates. The shape has to be one nothing else in the process allocates
    /// by accident, which the caller buys with an input of an unusual length.
    pub(crate) struct BlockWatch {
        _turn: MutexGuard<'static, ()>,
    }

    pub(crate) fn watch_blocks(bytes: usize, align: usize) -> BlockWatch {
        assert!(bytes > 0, "no allocation has zero bytes: that would watch nothing");
        let turn = WATCH_TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        WATCHED_BLOCKS.store(0, Ordering::Relaxed);
        WATCHED_ALIGN.store(align, Ordering::Relaxed);
        WATCHED_BYTES.store(bytes, Ordering::Relaxed);
        BlockWatch { _turn: turn }
    }

    impl BlockWatch {
        /// Blocks of the watched shape that have come by since the watch began.
        pub(crate) fn blocks(&self) -> usize {
            WATCHED_BLOCKS.load(Ordering::Relaxed)
        }
    }

    impl Drop for BlockWatch {
        fn drop(&mut self) {
            WATCHED_BYTES.store(0, Ordering::Relaxed);
        }
    }

    /// What one thread's allocator calls added up to since `arm`: how many blocks were
    /// allocated, the NET bytes (allocated minus freed), and the high-water mark of that net.
    ///
    /// A net flow, not a live set. Every free on an armed thread is subtracted, including a
    /// block allocated before `arm` or on another thread, so `live` can sit below zero and
    /// `peak` is not a footprint. Only a difference between two samples of one armed stretch
    /// means something — what was allocated and not freed between them — and that is the only
    /// way the measurements in this crate read it.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) struct Sample {
        pub(crate) blocks: usize,
        pub(crate) live: isize,
        pub(crate) peak: isize,
    }

    pub(crate) fn sample() -> Sample {
        Sample {
            blocks: COUNT.try_with(Cell::get).unwrap_or_default(),
            live: LIVE.try_with(Cell::get).unwrap_or_default(),
            peak: PEAK.try_with(Cell::get).unwrap_or_default(),
        }
    }

    /// Begin measuring what THIS thread allocates and frees, from zero.
    pub(crate) fn arm() {
        let _ = LIVE.try_with(|live| live.set(0));
        let _ = PEAK.try_with(|peak| peak.set(0));
        let _ = COUNT.try_with(|count| count.set(0));
        let _ = ARMED.try_with(|armed| armed.set(true));
    }

    pub(crate) fn disarm() {
        let _ = ARMED.try_with(|armed| armed.set(false));
    }

    /// Start the high-water mark again from the net as it stands now.
    pub(crate) fn reset_peak() {
        let live = LIVE.try_with(Cell::get).unwrap_or_default();
        let _ = PEAK.try_with(|peak| peak.set(live));
    }

    pub(crate) struct Measuring;

    // SAFETY: every call forwards to the system allocator with the same pointer and layout it
    // was given; the counters are thread-local `Cell`s that allocate nothing.
    unsafe impl GlobalAlloc for Measuring {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let pointer = unsafe { System.alloc(layout) };
            count_watched(layout.size(), layout.align());
            if !pointer.is_null() && armed() {
                note(layout.size() as isize);
            }
            pointer
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let pointer = unsafe { System.alloc_zeroed(layout) };
            count_watched(layout.size(), layout.align());
            if !pointer.is_null() && armed() {
                note(layout.size() as isize);
            }
            pointer
        }

        unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
            if armed() {
                let _ = LIVE.try_with(|live| live.set(live.get() - layout.size() as isize));
            }
            unsafe { System.dealloc(pointer, layout) }
        }

        unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let moved = unsafe { System.realloc(pointer, layout, new_size) };
            count_watched(new_size, layout.align());
            if !moved.is_null() && armed() {
                note(new_size as isize - layout.size() as isize);
            }
            moved
        }
    }

    /// The counters are a net flow, and a difference between two samples is exact.
    #[test]
    fn the_counters_are_a_net_flow_only_differences_can_read() {
        let allocated_before_arming: Vec<u8> = Vec::with_capacity(4096);
        arm();
        let start = sample();
        drop(allocated_before_arming);
        let freed = sample();
        let inside: Vec<u8> = Vec::with_capacity(1024);
        let allocated = sample();
        drop(inside);
        disarm();
        assert_eq!(
            freed.live - start.live,
            -4096,
            "a block allocated before arming is subtracted when it is freed",
        );
        assert!(freed.live < 0, "so the net can sit below zero, and is not a live set");
        assert_eq!(
            allocated.live - freed.live,
            1024,
            "a difference between two samples is exactly what was allocated between them",
        );
    }

    fn note(bytes: isize) {
        let _ = COUNT.try_with(|count| count.set(count.get().saturating_add(1)));
        let _ = LIVE.try_with(|live| {
            let now = live.get() + bytes;
            live.set(now);
            let _ = PEAK.try_with(|peak| {
                if now > peak.get() {
                    peak.set(now);
                }
            });
        });
    }
}

#[cfg(test)]
#[global_allocator]
static MEASURED_ALLOC: measured_alloc::Measuring = measured_alloc::Measuring;

pub use baseline::{
    effective_baseline_schemas, resolve_project_baseline_diagnostics, BaselineConfigDiagnostics,
    BaselineResolutionSummary,
};
pub use cache::{
    default_persistent_base, expected_scope_from_env, family_in_base, rotated_log_path,
    CacheOrigin, WorkspaceCacheLayout, ROTATED_LOG_RETENTION, WORKSPACE_CACHE_BASE_ENV,
    WORKSPACE_CACHE_SCOPE_ENV,
};
pub use graph_db::{
    read_source_root_scoped_sqlite_method_call_digest, read_sqlite_method_call_digest,
};
pub use http::{serve_http, wildcard_allowed_hosts, MAX_HTTP_REQUEST_BODY_BYTES};
use state::WorkspaceSearchMode;
pub use state::{resolve_embedding_token_profile_values, WorkspaceInitError};
pub use state::{
    CheckExecutorProfile, EmbeddingPrefixes, EmbeddingTokenProfile, OnecConnection, SessionConfig,
    SharedState,
};
pub use tools::platform::{
    build_reference_documents_from, reference_documents_fingerprint,
    REFERENCE_DOCUMENT_SCHEMA_VERSION,
};
pub use workspace_handle::{WorkspaceHandle, WorkspaceRead, WorkspaceReadiness};

fn indexed_search_budget(command: &SearchCommand) -> Option<usize> {
    match command {
        SearchCommand::SearchCode(params) => {
            Some(params.max_output_tokens.unwrap_or(tools::response::DEFAULT_OUTPUT_BUDGET_TOKENS))
        }
        SearchCommand::FindDocs { max_output_tokens, .. }
        | SearchCommand::SearchDocs { max_output_tokens, .. } => {
            Some(max_output_tokens.unwrap_or(tools::response::DEFAULT_OUTPUT_BUDGET_TOKENS))
        }
        SearchCommand::Status | SearchCommand::ListPlatform(_) => None,
    }
}

fn finish_indexed_search(
    response: CallToolResult,
    indexing: indexing::Indexing,
    budget: Option<usize>,
    stale: bool,
) -> Result<CallToolResult, McpError> {
    finish_indexed_answer(response, indexing, budget, stale, None)
}

/// [`finish_indexed_search`] that knows what a code search looked for: a line too long for the
/// budget is then shown around it.
fn finish_indexed_answer(
    mut response: CallToolResult,
    indexing: indexing::Indexing,
    budget: Option<usize>,
    stale: bool,
    code_query: Option<&str>,
) -> Result<CallToolResult, McpError> {
    if response.structured_content.as_ref().is_some_and(|body| body["action"] == "list_platform") {
        return Ok(response);
    }
    indexing.attach(&mut response);
    let response = mark_graph_stale(response, stale);
    match budget {
        Some(budget) => tools::search::finalize_indexed_response(response, budget, code_query),
        None => Ok(response),
    }
}

fn mark_graph_stale(mut response: CallToolResult, stale: bool) -> CallToolResult {
    if stale {
        if let Some(body) = response.structured_content.as_mut() {
            let old_mirror = serde_json::to_string(body).expect("JSON serializes");
            // Only fields the tool's schema already declares: a top-level `stale` is part of
            // some envelopes but not of others, and must not appear unannounced.
            if body.get("stale").is_some() {
                body["stale"] = serde_json::Value::Bool(true);
            }
            if body.get("freshness").is_some() {
                body["freshness"]["stale"] = serde_json::Value::Bool(true);
            }
            let mirror = serde_json::to_string(body).expect("JSON serializes");
            for content in &mut response.content {
                if let rmcp::model::ContentBlock::Text(text) = content {
                    if text.text == old_mirror {
                        text.text.clone_from(&mirror);
                    }
                }
            }
        }
    }
    response
}

pub async fn serve_stdio(server: McpServer) -> anyhow::Result<()> {
    serve_stream(server, rmcp::transport::stdio()).await
}

/// Serve one MCP session over an arbitrary bidirectional transport. The transport
/// carries framed JSON-RPC; MCP handling is identical whether the bytes come from
/// stdio (`serve_stdio`) or a local socket (the broker). This is the single seam
/// stdio and socket serving share.
pub async fn serve_stream<T, A>(server: McpServer, transport: T) -> anyhow::Result<()>
where
    T: rmcp::transport::IntoTransport<rmcp::RoleServer, std::io::Error, A>,
{
    serve_stream_with_shutdown(server, transport, tokio_util::sync::CancellationToken::new()).await
}

/// Cancel RMCP's service task and await its transport cleanup before the broker exits.
pub async fn serve_stream_with_shutdown<T, A>(
    server: McpServer,
    transport: T,
    shutdown: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()>
where
    T: rmcp::transport::IntoTransport<rmcp::RoleServer, std::io::Error, A>,
{
    use rmcp::ServiceExt;
    let session_shutdown = tokio_util::sync::CancellationToken::new();
    let relay_shutdown = session_shutdown.clone();
    let scope_shutdown = server.scope_transport_stop();
    let relay = tokio::spawn(async move {
        tokio::select! {
            () = shutdown.cancelled() => {},
            () = scope_shutdown.cancelled() => {},
        }
        relay_shutdown.cancel();
    });
    // RMCP cancels its token when a session ends. A child keeps one client's disconnect
    // from stopping the broker's other sessions while still observing broker shutdown.
    let result = async {
        let session = match tokio::time::timeout(
            initialization::INITIALIZE_BUDGET,
            server.serve_with_ct(transport, session_shutdown.child_token()),
        )
        .await
        {
            Ok(Ok(session)) => session,
            Ok(Err(rmcp::service::ServerInitializeError::Cancelled)) => return Ok(()),
            Ok(Err(error)) => return Err(anyhow::anyhow!("{error}")),
            Err(_) => {
                tracing::warn!(phase = "mcp_initialize", "MCP initialize budget expired");
                anyhow::bail!("MCP initialize timed out waiting for the client handshake");
            }
        };
        #[cfg(test)]
        tracing::debug!(target: "broker_lifetime_probe", phase = "session-initialized");
        session.waiting().await.map_err(|e| anyhow::anyhow!("{e}"))?;
        #[cfg(test)]
        tracing::debug!(target: "broker_lifetime_probe", phase = "session-waiting-returned");
        Ok(())
    }
    .await;
    relay.abort();
    result
}

use crate::graph::GraphStatus;
use crate::tools::resident::FailureAnswer;
use std::collections::BTreeSet;

use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResponse, CallToolResult, ListResourcesResult, PaginatedRequestParams,
    ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
    ResourceContents, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{tool, tool_handler, tool_router, ErrorData as McpError, RoleServer, ServerHandler};
use schemars::JsonSchema;
use serde::Deserialize;

/// MCP resource URI reporting the active platform help provenance in lite.
pub(crate) const PLATFORM_HELP_URI: &str = "bsl-analyzer://platform-help";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpProfile {
    Workspace,
    Reference,
    Lite,
}

impl McpProfile {
    /// Stable lowercase tag for the profile. Used as part of the broker backend
    /// identity, so it must stay byte-stable across releases.
    pub fn as_str(self) -> &'static str {
        match self {
            McpProfile::Workspace => "workspace",
            McpProfile::Reference => "reference",
            McpProfile::Lite => "lite",
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct MetadataParams {
    /// info (source only) | tree | object | form | template (source only) | status.
    action: String,
    /// `tree`: case-insensitive substring to narrow the returned tree (optional).
    filter: Option<String>,
    /// `tree` in infobase mode: metadata collection, e.g. `Справочники`/`Documents`.
    meta_type: Option<String>,
    /// `tree` in infobase mode: case-insensitive object name/synonym substring.
    name_mask: Option<String>,
    /// `tree` in infobase mode: maximum returned objects (default 100, max 1000).
    max_items: Option<u32>,
    /// Mode-dependent metadata object type. Use a singular analyzer type for `mode=source`
    /// and `mode=auto` without `connection`, e.g. `Документ`/`Справочник`/`ОбщийМодуль`.
    /// Use a plural live-service collection for `mode=infobase` and `mode=auto` with
    /// `connection`, e.g. `Документы`/`Справочники`. Forms are source-only. Required for
    /// `object`, `form` and `template`; values are passed through without singular/plural conversion.
    object_type: Option<String>,
    /// Metadata object name, e.g. `ЗаказКлиента`. Required for `object`; for `form` it
    /// selects the owner object (omit for a configuration-level common form).
    object_name: Option<String>,
    /// `form`: form name (optional; omit to list the owner's forms).
    form_name: Option<String>,
    /// Source `form`/`template`/Role or ChartOfAccounts object: empty for base, extension label for its visible scope; omit for `form`/`template` to include extensions.
    root_id: Option<String>,
    /// `template`: template name (optional; omit to list the owner's templates).
    template_name: Option<String>,
    /// `object`: exact predefined account code in the selected chart of accounts (optional).
    predefined_code: Option<String>,
    /// `tree`/`object`/`info`: output budget in tokens (~4 UTF-8 bytes each)
    /// for `content` and `structuredContent` together (default 6000).
    max_output_tokens: Option<usize>,
    /// Named live 1C connection for `mode=infobase` (optional).
    connection: Option<String>,
    /// auto | source | infobase (default auto).
    mode: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct LegacySearchQueryParams {
    /// Free-text query.
    #[schemars(length(min = 1))]
    #[serde(deserialize_with = "deserialize_non_empty_string")]
    query: String,
    /// Cap on returned hits (default 10, max 50).
    limit: Option<usize>,
    /// Output budget in tokens (~4 chars each) for the text listing and the structured hits
    /// together; over-budget results are trimmed to fit with `budget_exhausted: true` (default
    /// 6000).
    max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct LegacySearchStatusParams {}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DocsSearchParams {
    /// Free-text query for the selected search action.
    #[schemars(length(min = 1))]
    #[serde(deserialize_with = "deserialize_non_empty_string")]
    query: String,
    /// Cap on returned platform-reference hits (default 10, max 50).
    limit: Option<usize>,
    /// Output budget in tokens (~4 chars each) for text and structured content together.
    max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListPlatformParams {
    /// Optional platform entity kind: type, method, property, constructor, or global_function.
    kind: Option<tools::platform::PlatformReferenceKind>,
    /// Optional case-insensitive substring of the Russian or English platform entity name.
    name: Option<String>,
    /// Output budget in tokens (~4 chars each) for text and structured content together.
    max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
#[schemars(transform = document_search_action)]
enum WorkspaceSearchParams {
    SearchCode(LegacySearchQueryParams),
    Status(LegacySearchStatusParams),
    ListPlatform(ListPlatformParams),
    FindDocs(DocsSearchParams),
    SearchDocs(DocsSearchParams),
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
#[schemars(transform = document_search_action)]
enum ReferenceSearchParams {
    FindDocs(LegacySearchQueryParams),
    SearchDocs(LegacySearchQueryParams),
    Status(LegacySearchStatusParams),
    ListPlatform(ListPlatformParams),
}

fn document_search_action(schema: &mut schemars::Schema) {
    contract::ensure_object_root(schema.ensure_object());

    fn visit(object: &mut serde_json::Map<String, serde_json::Value>) {
        if let Some(properties) =
            object.get_mut("properties").and_then(serde_json::Value::as_object_mut)
        {
            if let Some(action) =
                properties.get_mut("action").and_then(serde_json::Value::as_object_mut)
            {
                action.insert(
                    "description".to_string(),
                    serde_json::Value::String(
                        "Requested search, platform-listing, or lifecycle action.".to_string(),
                    ),
                );
            }
        }
        for value in object.values_mut() {
            match value {
                serde_json::Value::Object(child) => visit(child),
                serde_json::Value::Array(values) => {
                    for value in values {
                        if let serde_json::Value::Object(child) = value {
                            visit(child);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    visit(schema.ensure_object());
}

enum SearchCommand {
    SearchCode(LegacySearchQueryParams),
    Status,
    ListPlatform(ListPlatformParams),
    FindDocs { query: String, limit: Option<usize>, max_output_tokens: Option<usize> },
    SearchDocs { query: String, limit: Option<usize>, max_output_tokens: Option<usize> },
}

impl From<WorkspaceSearchParams> for SearchCommand {
    fn from(params: WorkspaceSearchParams) -> Self {
        match params {
            WorkspaceSearchParams::SearchCode(params) => Self::SearchCode(params),
            WorkspaceSearchParams::Status(_) => Self::Status,
            WorkspaceSearchParams::ListPlatform(params) => Self::ListPlatform(params),
            WorkspaceSearchParams::FindDocs(params) => Self::FindDocs {
                query: params.query,
                limit: params.limit,
                max_output_tokens: params.max_output_tokens,
            },
            WorkspaceSearchParams::SearchDocs(params) => Self::SearchDocs {
                query: params.query,
                limit: params.limit,
                max_output_tokens: params.max_output_tokens,
            },
        }
    }
}

impl From<ReferenceSearchParams> for SearchCommand {
    fn from(params: ReferenceSearchParams) -> Self {
        match params {
            ReferenceSearchParams::FindDocs(params) => Self::FindDocs {
                query: params.query,
                limit: params.limit,
                max_output_tokens: params.max_output_tokens,
            },
            ReferenceSearchParams::SearchDocs(params) => Self::SearchDocs {
                query: params.query,
                limit: params.limit,
                max_output_tokens: params.max_output_tokens,
            },
            ReferenceSearchParams::Status(_) => Self::Status,
            ReferenceSearchParams::ListPlatform(params) => Self::ListPlatform(params),
        }
    }
}

fn deserialize_non_empty_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if value.is_empty() {
        return Err(serde::de::Error::custom("must not be empty"));
    }
    Ok(value)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SyntaxHelpByNameParams {
    /// Platform member name to look up, e.g. `СтрНайти` or a type method.
    name: String,
    /// Owning platform type when `name` is a member of a specific type (optional).
    type_name: Option<String>,
    /// Output budget in tokens (~4 chars each) covering the compatibility Markdown and the
    /// structured card together: the Markdown is truncated at a line boundary with a note
    /// pointing at the single-member lookup, and the card's listings take what is left
    /// (`budget_exhausted` says when they were cut). Default 6000.
    max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SyntaxHelpByReferenceIdParams {
    /// Exact stable identifier returned by `search(action="list_platform")`.
    #[schemars(length(min = 1))]
    #[serde(deserialize_with = "deserialize_non_empty_string")]
    reference_id: String,
    /// Output budget in tokens (~4 chars each) for Markdown and structured content together.
    max_output_tokens: Option<usize>,
}

#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = syntax_help_xor_schema)]
#[allow(dead_code, reason = "schema-only mirror; deserialization enforces the same XOR below")]
enum SyntaxHelpParamsSchema {
    ByName(SyntaxHelpByNameParams),
    ByReferenceId(SyntaxHelpByReferenceIdParams),
}

enum SyntaxHelpParams {
    ByName(SyntaxHelpByNameParams),
    ByReferenceId(SyntaxHelpByReferenceIdParams),
}

impl<'de> Deserialize<'de> for SyntaxHelpParams {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        let object = value
            .as_object()
            .ok_or_else(|| serde::de::Error::custom("syntax_help params must be an object"))?;
        if object.contains_key("reference_id") {
            if object.contains_key("name") || object.contains_key("type_name") {
                return Err(serde::de::Error::custom(
                    "reference_id cannot be combined with name or type_name",
                ));
            }
            serde_json::from_value(value).map(Self::ByReferenceId).map_err(serde::de::Error::custom)
        } else {
            serde_json::from_value(value).map(Self::ByName).map_err(serde::de::Error::custom)
        }
    }
}

impl JsonSchema for SyntaxHelpParams {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SyntaxHelpParams".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        // Inlined, not referenced: this schema IS the published inputSchema, and a root
        // consisting of a `$ref` says nothing about itself — the specification types the
        // root as an object, and a client is not required to follow the reference to
        // learn that.
        <SyntaxHelpParamsSchema as JsonSchema>::json_schema(generator)
    }
}

fn syntax_help_xor_schema(schema: &mut schemars::Schema) {
    let object = schema.ensure_object();
    let Some(mut branches) = object
        .remove("anyOf")
        .or_else(|| object.remove("oneOf"))
        .and_then(|value| value.as_array().cloned())
    else {
        return;
    };
    if let Some(name_branch) = branches.first_mut().and_then(serde_json::Value::as_object_mut) {
        let properties = name_branch
            .entry("properties".to_owned())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
            .as_object_mut()
            .expect("schemars emits branch properties as an object");
        properties.insert("reference_id".to_owned(), serde_json::Value::Bool(false));
    }
    object.insert("oneOf".to_owned(), serde_json::Value::Array(branches));
    contract::ensure_object_root(object);
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct QueryParams {
    /// validate | execute | schema.
    action: String,
    /// SDBL text — required for `validate`/`execute`, omitted for `schema`.
    query: Option<String>,
    /// `execute`: cap on returned rows (optional, minimum 1).
    #[schemars(range(min = 1))]
    limit: Option<u32>,
    /// `execute`: named SDBL query parameters (`Param` or `&Param` → value; for dates pass
    /// `{"type": "date", "value": "YYYY-MM-DD[THH:MM:SS]"}` or use `ДАТАВРЕМЯ(...)` in SQL) (optional).
    parameters: Option<std::collections::HashMap<String, serde_json::Value>>,
    /// Named live 1C connection (optional when only one/default connection exists).
    connection: Option<String>,
    /// `validate`: the configuration root the query is meant for — `""` for the configuration,
    /// an extension's id otherwise. An assertion about context, not a narrowing knob: an id
    /// that is not registered fails the call, a registered one is echoed back in `context`.
    root_id: Option<String>,
    /// `execute`: output budget in tokens (~4 chars each) on top of the `limit` row cap —
    /// `limit` bounds how many rows come back, nothing bounds how wide they are. An
    /// over-budget table is truncated at a row boundary with a note (default 6000); when the
    /// row cap fired too, the note says raising the budget alone will not help.
    max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ExecuteParams {
    /// check | run | eval.
    action: String,
    /// BSL source to `check`/`run`, or the single expression to `eval`.
    code: String,
    /// Named live 1C connection (optional when only one/default connection exists).
    connection: Option<String>,
    /// Source kind for `check`: snippet (default) or complete module.
    input_kind: Option<check_contract::InputKind>,
    /// Expected module kind when `input_kind` is `module`.
    module_type: Option<check_contract::ModuleType>,
    /// Metadata owner or explicit synthetic context for module checks.
    context: Option<check_contract::ModuleContext>,
    /// Output budget in tokens (~4 UTF-8 bytes each) for text and structured content together
    /// (default 6000). Truncated values or user messages are marked explicitly.
    max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct EventLogParams {
    /// Lower time bound (inclusive), ISO-8601, e.g. `2026-07-05T00:00:00` or `2026-07-05`.
    date_from: Option<String>,
    /// Upper time bound (inclusive), ISO-8601; a date without time (e.g. `2026-07-05`) covers
    /// the end of that day (`23:59:59`).
    date_to: Option<String>,
    /// Severity: Информация/Предупреждение/Ошибка/Примечание or Information/Warning/Error/Note.
    level: Option<String>,
    /// Infobase user name (deleted users can only be matched by name).
    user: Option<String>,
    /// Event name, e.g. `_$Session$_.Authentication` or a metadata event like `_$Data$_.Post`.
    event: Option<String>,
    /// Full metadata name to filter by, e.g. `Документ.ЗаказКлиента`.
    metadata: Option<String>,
    /// Case-insensitive substring filter over the comment/data columns, applied AFTER the
    /// platform read — so it narrows the already-`limit`-capped newest window, it does not
    /// scan the whole log. Widen `limit` if a match may lie deeper.
    contains: Option<String>,
    /// Max records (newest first), default 100, minimum 1, capped at 1000.
    #[schemars(range(min = 1))]
    limit: Option<u32>,
    /// Named live 1C connection (optional when only one/default connection exists).
    connection: Option<String>,
    /// Output budget in tokens (~4 chars each) on top of the `limit` record cap — `limit`
    /// counts records, it does not bound their size. An over-budget read drops the oldest
    /// records, flags `budget_exhausted: true` and carries a `budget_hint` (default 6000);
    /// when the record cap fired too, the hint says raising the budget alone will not help.
    /// In the response, `returned` counts the records actually delivered and `total` the ones
    /// the platform read for this `limit` window — neither is the whole matching population,
    /// which the platform never reports.
    max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GraphParams {
    /// overview | schema | status | node | source | neighbors | callers | callees | resolve
    action: String,
    /// Durable node id (required for node/neighbors/callers/callees).
    id: Option<String>,
    /// Imprecise lookup string (required for `resolve`): wrong casing, a bare method/object
    /// name, or a partial id.
    query: Option<String>,
    /// Durable node ids (required for `source`).
    #[serde(default)]
    ids: Vec<String>,
    /// Output budget in tokens (~4 chars each) for source-bearing actions: `source`
    /// (default 4000) and `node`/`neighbors` at `detail=bodies` (default 6000). When the
    /// body output is truncated the response carries `budget_exhausted: true`.
    max_output_tokens: Option<usize>,
    /// names | signatures | bodies (default: signatures).
    detail: Option<String>,
    /// in | out | both — only for `neighbors` (default: in).
    dir: Option<String>,
    /// Traversal depth for neighbors (default: 1).
    depth: Option<usize>,
    /// Server-side cap on returned neighbour nodes (default: 50).
    max_nodes: Option<usize>,
    /// Keep only edges with these provenances (resolved/inferred/visibility_blocked/unresolved).
    #[serde(default)]
    provenance: Vec<String>,
    /// Keep only edges of these kinds (call/manager_creates/manager_access/query_ref/
    /// contains/data_binding) — lets metadata-impact queries isolate e.g. only `query_ref`.
    #[serde(default)]
    edge_kinds: Vec<String>,
    /// How many top-centrality methods to include in `overview` (default: 20).
    top: Option<usize>,
    /// Ask each edge where its call is written — for `neighbors`/`callers`/`callees`
    /// (default: false). Off, an edge carries no `call_site*` key at all, which is how an
    /// edge nobody asked about is told apart from one that has no place.
    call_sites: Option<bool>,
    /// Cap on places per edge when `call_sites` is on (default: 20, max: 200). What the cap
    /// cuts is declared: `call_sites_total` counts the places before any are shown.
    max_call_sites: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = symbol_info_input_schema)]
struct SymbolInfoParams {
    /// Qualified name of the symbol (primary input): a common-module method
    /// (`ОбщегоНазначения.ЗначениеРеквизитаОбъекта`), a metadata object (`Справочник.Товары`)
    /// or its attribute (`Справочник.Товары.Артикул`), an object/manager module method
    /// (`Документ.ЗаказКлиента.Провести`), or a platform member (`СтрНайти`, `Массив.Добавить`).
    /// Case-insensitive; the MdoType keyword accepts singular or plural, RU or EN.
    symbol: Option<String>,
    /// `path`: the source root that path is spelled against, as carried by every `search`
    /// code hit. Omit for a path already spelled against the workspace; `""` names the
    /// configuration. An extension repeats the configuration's layout, so the same relative
    /// path exists under several roots and the pair is what names one file.
    root_id: Option<String>,
    /// Positional fallback for locals/parameters that have no qualified name: absolute or
    /// workspace-relative `.bsl` path, or a path relative to `root_id`. Requires `line`.
    path: Option<String>,
    /// `path`: 0-based line of the symbol occurrence.
    line: Option<u32>,
    /// `path`: 0-based offset within the line of the symbol occurrence, counted in UTF-16
    /// units — the unit every column this server publishes is counted in, so a
    /// `range.start_character` out of any answer goes straight back in (default 0).
    column: Option<u32>,
    /// Card sections to include: any of `definition` | `type` | `doc`. Empty = all. `usages`
    /// is always a summary and is added when the call graph is ready.
    #[serde(default)]
    include: Vec<String>,
    /// Keep only members of this machine kind; does not affect symbol resolution or `include`.
    member_kind: Option<SymbolMemberKindFilter>,
    /// Keep only members with this exact case-insensitive name.
    member_name: Option<String>,
    /// Type/label language: `ru` (default) or `en`.
    locale: Option<String>,
    /// Output budget in tokens (~4 chars each); an over-budget member list is trimmed and the
    /// response carries `truncated: true` with a `budget_hint` (default 6000).
    max_output_tokens: Option<usize>,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum SymbolMemberKindFilter {
    Attribute,
    TabularSection,
    Method,
    Variable,
    Property,
    FormAttribute,
    FormElement,
    Handler,
}

impl SymbolMemberKindFilter {
    fn as_str(self) -> &'static str {
        match self {
            Self::Attribute => "attribute",
            Self::TabularSection => "tabular_section",
            Self::Method => "method",
            Self::Variable => "variable",
            Self::Property => "property",
            Self::FormAttribute => "form_attribute",
            Self::FormElement => "form_element",
            Self::Handler => "handler",
        }
    }
}

fn symbol_info_input_schema(schema: &mut schemars::Schema) {
    let object = schema.ensure_object();
    object.insert(
        "anyOf".to_owned(),
        serde_json::json!([
            {"required": ["symbol"]},
            {"required": ["path", "line"]}
        ]),
    );
    object.insert(
        "dependentRequired".to_owned(),
        serde_json::json!({
            "root_id": ["path", "line"],
            "path": ["line"],
            "line": ["path"],
            "column": ["path", "line"]
        }),
    );
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReferencesParams {
    /// Qualified name of the symbol whose references you want: a common-module method
    /// (`ОбщегоНазначения.ЗначениеРеквизитаОбъекта`), an object/manager module method
    /// (`Справочник.Товары.ОбновитьКэш`), a form-module method
    /// (`Документ.Заказ.Форма.ФормаДокумента.ПриОткрытии` — those need no `Экспорт`, since
    /// handlers never have it), or a short unique name. Case-insensitive. Any OTHER member
    /// declared without `Экспорт` has no qualified name — `symbol_info` reads the same
    /// spelling the same way — so reach it by `path` with `line_content`.
    symbol: Option<String>,
    /// `symbol`: which root to look for the DECLARATION in. The way out of
    /// `outcome: "ambiguous"`, when a configuration and an extension declare the same name.
    /// Not a filter on the answer — that is `area_root_id`.
    anchor_root_id: Option<String>,
    /// `path`: the source root that path is spelled against, as carried by every `search`
    /// code hit. Omit for a path already spelled against the workspace; `""` names the
    /// configuration.
    root_id: Option<String>,
    /// Anchor on a file for what no name addresses (a local, a parameter, a non-exported
    /// member): absolute or workspace-relative `.bsl` path, or a path relative to `root_id`.
    /// Needs `line_content` (the text of the line, checked against the file) or `line` (bare
    /// coordinates, taken on trust) — either alone will do, and together they narrow.
    path: Option<String>,
    /// `path`: 0-based line of the occurrence to anchor on.
    line: Option<u32>,
    /// `path`: 0-based offset within the line, counted in UTF-16 units — the unit every
    /// column this server publishes is counted in, so a `range.start_character` out of any
    /// answer goes straight back in. Defaults to 0 for a `path`+`line`
    /// anchor; beside `line_content` it has NO default and narrows only when you pass it —
    /// sending one picks the token under it and refuses when that token is not in your quote,
    /// which is the opposite of what the quote is for.
    column: Option<u32>,
    /// `path`: the text of the line the occurrence is on, as you read it — any substring that
    /// carries at least one whole identifier (a quote cutting a name in half certifies
    /// nothing and is refused by name). Checked against the file before anything is counted,
    /// so a file edited since you read it answers `outcome: "anchor_stale"` instead of a
    /// confident list about whatever token now stands at your coordinates. Makes `line`
    /// optional — and `line` beside it never CHOOSES: when the quote names one symbol the
    /// answer is that symbol wherever it moved (`anchor.relocated_from_line`), and when it
    /// names several the answer is `ambiguous` with `pointed_by_line` on the place your line
    /// stood at.
    line_content: Option<String>,
    /// Show only references from this root. Narrows the ANSWER, not the anchor: a symbol
    /// declared in the configuration and used from an extension takes `anchor_root_id: ""`
    /// with `area_root_id: "<extension>"`.
    area_root_id: Option<String>,
    /// Show only references under this root-relative directory prefix (e.g.
    /// `CommonModules/Продажи`). Combine with `area_root_id`: one relative path lives in
    /// every root that repeats the configuration's layout.
    area_path_prefix: Option<String>,
    /// Keep only these kinds: any of `declaration` | `call` | `write` | `read`. Empty = all.
    #[serde(default)]
    kinds: Vec<String>,
    /// Whether the declaration itself is one of the references (default: true).
    include_declaration: Option<bool>,
    /// Cap on returned references (default 50, max 500). `total` is counted before it, and
    /// the per-file histogram covers everything the limit hid.
    limit: Option<usize>,
    /// Cap on candidate files walked (default 2000, max 10000). Reaching it makes `total` a
    /// lower bound and sets `narrowing_comparable: false`.
    max_files: Option<usize>,
    /// Add a one-line `snippet` of source to every reference (default false). Decoration
    /// only: it is paid for out of whatever budget the answer leaves, so the references, the
    /// `total` and the per-file histogram are the same either way, and previews that did not
    /// fit are counted in `previews_omitted`.
    include_preview: Option<bool>,
    /// Output budget in tokens (~4 chars each), default 6000; a trimmed response says so in
    /// `freshness.completeness`.
    max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DiagnosticsParams {
    /// catalog | schema | status | file | snippet | workspace.
    action: String,
    /// `file`: absolute or workspace-relative `.bsl` path, or a path relative to `root_id`.
    /// `snippet`: the host module whose context `code` is analysed in (optional).
    path: Option<String>,
    /// `file`/`snippet`: the source root `path` is spelled against, as carried by every
    /// `search` code hit. Omit for a path already spelled against the workspace; `""` names
    /// the configuration.
    root_id: Option<String>,
    /// `snippet`: BSL text to analyse — statements or whole methods — that is not a file.
    code: Option<String>,
    /// `snippet`: statements | module (default: module when `code` declares a method, a
    /// variable section or a directive, else statements — wrapped into a procedure).
    code_kind: Option<String>,
    /// `snippet`: server | client (default server) — picks the host when `path` is omitted,
    /// and the directive of the wrapper in a form module.
    environment: Option<String>,
    /// `snippet`: names `code` reads that the runner provides (e.g. `Результат`), so they
    /// are not reported as unresolved or unused.
    #[serde(default)]
    known_variables: Vec<String>,
    /// `catalog`: narrow to these codes. `file`/`snippet`: keep only these codes.
    #[serde(default)]
    codes: Vec<String>,
    /// `catalog`: ru | en (default ru) — title language.
    locale: Option<String>,
    /// `file`/`snippet`: inclusive severity floor error|warning|info|hint (default warning).
    min_severity: Option<String>,
    /// `file`: 0-based first line to include (optional).
    range_start: Option<usize>,
    /// `file`: 0-based last line to include (optional).
    range_end: Option<usize>,
    /// `file`/`snippet`: concise | detailed (default concise).
    detail: Option<String>,
    /// `file`/`snippet`: cap on returned findings (default 200).
    max_findings: Option<usize>,
    /// `workspace`: cap on files swept (default 1000).
    max_files: Option<usize>,
    /// `catalog`/`file`/`snippet`/`workspace`: output budget in tokens (~4 chars each), minimum 256;
    /// a truncated response carries `budget_exhausted: true` and a `budget_hint` on how to narrow it
    /// (tighten `codes`/`min_severity`/range or raise the budget). When omitted, no token
    /// budget applies — only the action's own count caps (`max_findings`/`max_files`).
    #[schemars(range(min = 256))]
    max_output_tokens: Option<usize>,
}

fn lite_diagnostics_input_schema() -> std::sync::Arc<serde_json::Map<String, serde_json::Value>> {
    let schema = rmcp::handler::server::common::schema_for_input::<DiagnosticsParams>()
        .unwrap_or_else(|e| panic!("Invalid input schema for `DiagnosticsParams`: {e}"));
    let mut object = schema.as_ref().clone();
    if let Some(properties) =
        object.get_mut("properties").and_then(serde_json::Value::as_object_mut)
    {
        properties.remove("max_files");
        properties.insert(
            "action".to_owned(),
            serde_json::json!({
                "description": "catalog | schema | status | file | snippet.",
                "type": "string",
                "enum": ["catalog", "schema", "status", "file", "snippet"]
            }),
        );
        if let Some(root_id) = properties.get_mut("root_id") {
            *root_id = serde_json::json!({
                "description": "The source root `path` is spelled against. Omit for a path already spelled against the workspace; \"\" names the configuration.",
                "type": ["string", "null"]
            });
        }
        if let Some(budget) = properties.get_mut("max_output_tokens") {
            if let Some(object) = budget.as_object_mut() {
                object.insert(
                    "description".to_owned(),
                    serde_json::Value::String(
                        "catalog/file/snippet: output budget in tokens (~4 chars each), minimum 256; a truncated response carries `budget_exhausted: true` and a `budget_hint` on how to narrow it (tighten `codes`/`min_severity`/range or raise the budget). When omitted, no token budget applies — only `max_findings`.".to_owned(),
                    ),
                );
            }
        }
    }
    object.insert("required".to_owned(), serde_json::json!(["action"]));
    object.insert(
        "allOf".to_owned(),
        serde_json::json!([
            {
                "if": {"properties": {"action": {"const": "file"}}, "required": ["action"]},
                "then": {"required": ["path"], "properties": {"path": {"type": "string"}}}
            },
            {
                "if": {"properties": {"action": {"const": "snippet"}}, "required": ["action"]},
                "then": {"required": ["code"], "properties": {"code": {"type": "string"}}}
            }
        ]),
    );
    std::sync::Arc::new(object)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SourcePauseParams {
    /// status | pause | resume.
    action: String,
    /// `pause`: how long to stay away from the sources, in seconds (default 120, at most
    /// 1800). Calling `pause` again renews the deadline.
    seconds: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct OutlineParams {
    /// Absolute or workspace-relative `.bsl` path, or a path relative to `root_id`.
    path: String,
    /// The source root `path` is spelled against, as carried by every `search` code hit. Omit
    /// for a path already spelled against the workspace; `""` names the configuration. An
    /// extension repeats the configuration's layout, so the same relative path exists under
    /// several roots and the pair is what names one file.
    root_id: Option<String>,
    /// `full` (default) — every region and declaration; `regions` — the regions alone, for a
    /// module too big to read method by method.
    mode: Option<String>,
    /// Output budget in tokens (~4 chars each); an over-budget map stops partway through the
    /// file and the response carries `truncated: true` with a `budget_hint` (default 6000).
    max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ItsHelpParams {
    /// Natural-language question for the ITS expert help.
    question: String,
    /// Output budget in tokens (~4 chars each); a long answer is truncated at a line boundary
    /// with a continuation note (default 6000).
    max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DebugParams {
    /// attach | disconnect | set_breakpoint | remove_breakpoint | continue | step |
    /// wait_stop | stack_trace | locals | eval.
    action: String,
    /// `attach`: debugger host (required).
    host: Option<String>,
    /// `attach`: debugger port (default 1550).
    port: Option<u16>,
    /// `attach`: infobase name (required).
    infobase: Option<String>,
    /// `attach`: configuration source root (optional).
    config_root: Option<String>,
    /// `attach`: `[name, root]` pairs for loaded extensions (optional).
    #[serde(default)]
    extensions: Vec<[String; 2]>,
    /// `attach`: debug TARGET TYPES to attach, default `Client`, `ManagedClient`, `Server`,
    /// `ServerEmulation`, `HTTPService`; an empty or omitted list means that default (optional).
    #[serde(default)]
    auto_attach: Vec<String>,
    /// `set_breakpoint`/`remove_breakpoint`: target module id (required).
    module: Option<String>,
    /// `set_breakpoint`/`remove_breakpoint`: 1-based line (required).
    line: Option<u32>,
    /// `set_breakpoint`: conditional-breakpoint expression (optional).
    condition: Option<String>,
    /// `step`: `over`/`next`, `in`/`into`, or `out` (required).
    direction: Option<String>,
    /// `continue`/`step`: id of the halted target to act on, as `attach` or `wait_stop` print it
    /// (optional; default the target of the latest stop).
    target: Option<String>,
    /// `wait_stop`: max seconds to wait for a stop event (optional).
    timeout_secs: Option<u64>,
    /// `locals`/`eval`: stack frame to evaluate in — frame 0 is the current frame, and the
    /// numbering matches the printed stack (optional, default 0).
    stack_level: Option<u32>,
    /// `eval`: BSL expression to evaluate in the current stop (required).
    expression: Option<String>,
    /// Output budget in tokens (~4 chars each) for the state-reading actions `stack_trace`,
    /// `locals`, `wait_stop` and `eval`: a deep stack or a wide frame is truncated at a line
    /// boundary with a continuation note (default 6000).
    max_output_tokens: Option<usize>,
}

fn default_debug_port() -> u16 {
    1550
}

fn require<T>(val: Option<T>, field: &str, action: &str) -> Result<T, McpError> {
    val.ok_or_else(|| {
        McpError::invalid_params(format!("'{field}' is required for action '{action}'"), None)
    })
}

/// How long a graph request waits for a hand-over between owners before it answers busy.
const GRAPH_ADMISSION_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// A graph refusal in the tool's error form, carrying a machine-readable `reason`:
/// `graph_busy` — retry shortly; `owner_changed` — another process owns the graph now, open a
/// new session; `graph_unavailable` — this process will not open the graph, the message says
/// why. None of them is an empty answer.
fn graph_refusal(reason: &'static str, message: impl Into<String>) -> McpError {
    McpError::internal_error(message.into(), Some(serde_json::json!({ "reason": reason })))
}

/// The verdict that travels with the EMPTY database when the resident did not
/// hand itself over.
///
/// Both inputs are here on purpose. The status seen before the read is the only
/// evidence when no read was attempted; the moment one was, it is stale — the
/// idle sweeper can evict the base between the two, and then the earlier
/// `answered` would describe tables that were never consulted as exhaustively
/// searched.
fn fallback_workspace_state<R>(
    before_read: ide::ProviderState,
    read: Option<&crate::diagnostics_state::ResidentOutcome<R>>,
) -> ide::ProviderState {
    match read {
        None => before_read,
        Some(outcome) => unread_resident_state(outcome),
    }
}

/// What a read that did NOT hand over the resident says about it.
///
/// Separate from the status taken before the read, and that separation is the
/// point: the idle sweeper can evict the base between the two, and reusing the
/// earlier `answered` would serve an EMPTY database under a verdict that says
/// every table was consulted — a proven zero over nothing at all.
fn unread_resident_state<R>(
    outcome: &crate::diagnostics_state::ResidentOutcome<R>,
) -> ide::ProviderState {
    use crate::diagnostics_state::ResidentOutcome;
    match outcome {
        // A read that succeeded is not this function's business; answering
        // `answered` here is what the caller must never be able to do.
        ResidentOutcome::Ready(..) | ResidentOutcome::Loading => ide::ProviderState::NotReady,
        ResidentOutcome::Disabled => ide::ProviderState::Unavailable,
        ResidentOutcome::Failed(_) => ide::ProviderState::Failed,
    }
}

#[cfg(test)]
mod resident_state_tests {
    use super::*;
    use crate::diagnostics_state::ResidentOutcome;

    /// The empty database served when a read hands nothing over must never be
    /// described as consulted. `answered` over empty tables is a proven zero
    /// about a workspace nobody looked at — the one verdict `providers` exists
    /// to make impossible.
    #[test]
    fn an_unread_resident_is_never_answered() {
        let outcomes: [ResidentOutcome<()>; 4] = [
            ResidentOutcome::Loading,
            ResidentOutcome::Disabled,
            ResidentOutcome::Failed("сборка упала".into()),
            // Ready reaches this path only when the caller misroutes it, and
            // even then the answer must not claim the tables were read.
            ResidentOutcome::Ready(
                (),
                crate::diagnostics_state::Freshness {
                    revision: 0,
                    stale: false,
                    reload: "",
                    topology: 0,
                },
            ),
        ];
        for outcome in &outcomes {
            assert_ne!(unread_resident_state(outcome), ide::ProviderState::Answered);
        }
    }

    /// The regression this decision exists to prevent: the status said `ready`,
    /// the read then found nothing to hand over, and the empty database went out
    /// under `answered`. The state before the read is evidence only while no
    /// read has happened.
    #[test]
    fn a_read_that_handed_nothing_over_overrides_the_status_before_it() {
        assert_eq!(
            fallback_workspace_state(
                ide::ProviderState::Answered,
                Some(&ResidentOutcome::<()>::Loading)
            ),
            ide::ProviderState::NotReady,
        );
        // And the other direction: with no read attempted the status IS the
        // evidence, so a decision that always looked at the outcome would be
        // just as wrong.
        assert_eq!(
            fallback_workspace_state(ide::ProviderState::Failed, None::<&ResidentOutcome<()>>),
            ide::ProviderState::Failed,
        );
    }

    /// And each non-ready outcome keeps its own advice: waiting helps, waiting
    /// is pointless, or there is nothing to wait for.
    #[test]
    fn each_unread_outcome_keeps_its_own_advice() {
        assert_eq!(
            unread_resident_state(&ResidentOutcome::<()>::Loading),
            ide::ProviderState::NotReady
        );
        assert_eq!(
            unread_resident_state(&ResidentOutcome::<()>::Disabled),
            ide::ProviderState::Unavailable
        );
        assert_eq!(
            unread_resident_state(&ResidentOutcome::<()>::Failed("нет".into())),
            ide::ProviderState::Failed
        );
    }
}

/// The same reading for the resident database, which backs three of the five
/// providers at once.
///
/// It has to be a state and not "ready or not". A resident whose build failed
/// and one still building are the same emptiness and opposite advice, and a
/// reference-profile server has no resident to wait for at all — three answers
/// a boolean cannot hold, which is how a failed build came to be reported as
/// one still in progress.
fn resident_provider_state(
    status: &crate::diagnostics_state::DiagnosticsStatus,
) -> ide::ProviderState {
    use crate::diagnostics_state::DiagnosticsStatus;
    match status {
        DiagnosticsStatus::Ready { .. } => ide::ProviderState::Answered,
        DiagnosticsStatus::Idle | DiagnosticsStatus::Loading => ide::ProviderState::NotReady,
        DiagnosticsStatus::Failed(_) => ide::ProviderState::Failed,
        DiagnosticsStatus::Disabled => ide::ProviderState::Unavailable,
    }
}

/// Which of a profile's tools this process serves.
///
/// Composition is decided once, at construction, and the router is never mutated
/// afterwards: a session's `tools/list` cannot change under the client, and no
/// `notifications/tools/list_changed` is ever sent. A hidden tool is hidden by rmcp's own
/// mechanism, so calling it fails with the error an unknown name gets — the build does not
/// leak that it could have served it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolGate {
    hidden: BTreeSet<String>,
}

impl ToolGate {
    /// Hide exactly these names. This is the primitive; launch policy is
    /// [`ToolGate::for_launch`].
    pub fn hiding(names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self { hidden: names.into_iter().map(Into::into).collect() }
    }

    /// The gate one launch asks for: `opt_in_tools(profile) \ enabled`.
    ///
    /// The difference is taken over the opt-in set, never over everything the profile
    /// declares. Hiding "everything not named" would empty the surface on a plain launch
    /// and would make naming an already-served tool a destructive act, while both the
    /// contract and the backend identity treat it as an identity operation.
    pub fn for_launch(profile: McpProfile, enabled: &[String]) -> Self {
        Self {
            hidden: contract::opt_in_tools(profile)
                .filter(|name| !enabled.iter().any(|enabled| enabled == name))
                .map(str::to_owned)
                .collect(),
        }
    }
}

#[derive(Clone)]
pub struct McpServer {
    profile: McpProfile,
    state: SharedState,
    tool_router: ToolRouter<Self>,
    shutdown_owner: bool,
}

#[tool_router(router = workspace_tool_router)]
impl McpServer {
    /// A server serving the profile's default surface.
    pub fn new(profile: McpProfile, state: SharedState) -> Self {
        Self::with_gate(profile, state, &ToolGate::for_launch(profile, &[]))
    }

    /// A server serving what `gate` leaves visible.
    pub fn with_gate(profile: McpProfile, state: SharedState, gate: &ToolGate) -> Self {
        Self {
            profile,
            state,
            tool_router: Self::gated_router(profile, gate),
            shutdown_owner: true,
        }
    }

    /// Attach a new MCP session to this shared backend with its own tool surface and
    /// native 1C/debug context. Dropping the returned server leaves the backend alive.
    pub fn for_session(&self, config: SessionConfig) -> Self {
        let gate = ToolGate::for_launch(self.profile, config.enabled_tools());
        let state = self.state.for_session(config);
        state.ensure_workspace_services();
        let mut session = Self::with_gate(self.profile, state, &gate);
        session.shutdown_owner = false;
        if session.state.diagnostics().worktree.is_some() {
            worktree::schema::configure(&mut session.tool_router);
        }
        session
    }

    /// The router a profile serves under `gate`. Exposed without state so the declaration
    /// can be compared against the composition a launch actually produces.
    pub fn gated_router(profile: McpProfile, gate: &ToolGate) -> ToolRouter<Self> {
        let mut router = Self::profile_router(profile);
        for name in &gate.hidden {
            router.disable_route(name.clone());
        }
        router
    }

    pub(crate) fn profile_router(profile: McpProfile) -> ToolRouter<Self> {
        let mut router = match profile {
            McpProfile::Workspace => Self::workspace_tool_router(),
            McpProfile::Reference => Self::reference_tool_router(),
            McpProfile::Lite => Self::lite_tool_router(),
        };
        router.merge(Self::shared_tool_router());
        if matches!(profile, McpProfile::Lite) {
            if let Some(route) = router.map.get_mut("syntax_help") {
                let mut schema = serde_json::Value::Object((*route.attr.input_schema).clone());
                if let Some(definition) = schema
                    .get_mut("$defs")
                    .and_then(serde_json::Value::as_object_mut)
                    .and_then(|defs| defs.get_mut("SyntaxHelpByNameParams"))
                    .and_then(serde_json::Value::as_object_mut)
                {
                    definition
                        .insert("additionalProperties".to_owned(), serde_json::Value::Bool(false));
                }
                if let Some(object) = schema.as_object() {
                    route.attr.input_schema = std::sync::Arc::new(object.clone());
                }
            }
        }
        router
    }

    pub fn shutdown(&self) {
        if self.shutdown_owner {
            self.state.shutdown();
        }
    }

    /// [`shutdown`](Self::shutdown) with a caller-chosen bound on how long the owners may take
    /// to leave. The bound covers the owners' wait only; the stops before it are unchanged.
    /// See [`SharedState::shutdown_within`].
    pub fn shutdown_within(&self, owners_budget: std::time::Duration) {
        if self.shutdown_owner {
            self.state.shutdown_within(owners_budget);
        }
    }

    pub fn scope_transport_stop(&self) -> tokio_util::sync::CancellationToken {
        self.state.scope_transport_stop()
    }

    /// The state attached to this session. Native clients in this value are session-local;
    /// its disk/index handles point at the shared backend.
    pub fn shared_state(&self) -> &SharedState {
        &self.state
    }

    /// Whether a newer daemon generation owns this workspace's derived caches. The broker
    /// backend consults it when it falls idle: staying warm buys a reconnecting client a
    /// resident state that can no longer maintain itself, while the memory it holds is the
    /// same multi-gigabyte footprint as a working backend's.
    pub fn superseded(&self) -> bool {
        self.state.superseded()
    }

    pub(crate) fn background_work_active(&self) -> bool {
        self.state.background_work_active()
    }

    /// Whether this server, superseded, has finished its graph reads and let the graph file go:
    /// from then on it has nothing to finish but its sessions, and a transport serving it
    /// closes them rather than keep a client on a backend that answers `owner_changed`.
    pub fn graph_released(&self) -> bool {
        self.state.graph_released()
    }

    /// Browse source/live metadata, managed and ordinary forms, report schemas and templates.
    /// Use to answer "what objects exist / what does object X contain / what is on form Y" —
    /// attributes, tabular sections, forms, types — straight from the metadata substrate. Not
    /// for call relationships (use `graph`) and not for finding code by meaning (use `search`).
    /// Actions: `info` — source-only configuration summary; `tree` — the metadata object tree (filterable);
    /// `object` — one object's structure (needs `object_type` + `object_name`); `form` — a
    /// source-only form layout (needs `object_type`); `template` — source template contents; `status` — resident readiness.
    /// For `object`, use a singular analyzer type (`Документ`) in source mode or auto without
    /// `connection`, and a plural live-service collection (`Документы`) in infobase mode or auto
    /// with `connection`; the server does not convert between the forms. Reads the
    /// resident analysis host; while it builds it returns a retry envelope, not an error —
    /// `structuredContent.status == "loading"`, same field `diagnostics`/`graph` set, so retry
    /// shortly instead of reading the answer as "no such object".
    #[tool(name = "metadata", annotations(read_only_hint = true))]
    async fn metadata(
        &self,
        params: Parameters<MetadataParams>,
        ct: tokio_util::sync::CancellationToken,
        caller: tasks::TaskCapable,
    ) -> Result<CallToolResponse, McpError> {
        use crate::diagnostics_state::ResidentOutcome;

        let p = params.0;
        let mode = p.mode.as_deref().unwrap_or("auto");
        if p.predefined_code.as_ref().is_some_and(|code| p.action != "object" || code.is_empty()) {
            return Err(McpError::invalid_params(
                "predefined_code requires action=object and a non-empty code",
                None,
            ));
        }
        if !matches!(mode, "auto" | "source" | "infobase") {
            return Err(McpError::invalid_params(
                format!("Unknown metadata mode '{mode}'. Expected: auto, source, infobase"),
                None,
            ));
        }
        // `status` reports the resident lifecycle (and kicks the lazy build), so an agent can
        // poll readiness here instead of firing `info` just to read its `loading` envelope.
        // Answered ahead of every mode branch: readiness is a property of this server, not of
        // the requested mode, and a client that passes `connection` on every metadata call
        // would otherwise be told the action does not exist. Rendered by the shared renderer,
        // so it is byte-identical to `diagnostics status`: one resident, one status shape.
        if p.action == "status" {
            let diag = self.state.diagnostics();
            diag.ensure_loading();
            return Ok(tools::resident::status(
                &diag.status_report(),
                self.state.owns_caches_for_status(),
                self.state.standalone_notice().as_deref(),
            )
            .into());
        }

        let source_only = matches!(p.action.as_str(), "info" | "form" | "template");
        let live = mode == "infobase" || (mode == "auto" && p.connection.is_some());
        if live && source_only {
            return Err(McpError::invalid_params(
                format!("Metadata action '{}' is unavailable in infobase mode", p.action),
                None,
            ));
        }
        // A loading response must not hide malformed action inputs.
        if matches!(p.action.as_str(), "object" | "form" | "template") {
            require(p.object_type.as_deref(), "object_type", &p.action)?;
        }
        if p.action == "object" {
            require(p.object_name.as_deref(), "object_name", &p.action)?;
        }
        if p.template_name.is_some() && p.action != "template" {
            return Err(McpError::invalid_params("template_name requires action=template", None));
        }
        let supports_object_root = p.object_type.as_deref().is_some_and(|kind| {
            matches!(kind.to_lowercase().as_str(), "role" | "роль")
                || tools::metadata::parse_source_mdo_type(kind)
                    .is_ok_and(|mdo| mdo == bsl_metadata::MdoType::ChartOfAccounts)
        });
        if p.root_id.is_some()
            && !(matches!(p.action.as_str(), "form" | "template")
                || p.action == "object" && supports_object_root)
        {
            return Err(McpError::invalid_params(
                "root_id is supported for form, template, and source Role or ChartOfAccounts objects",
                None,
            ));
        }
        if live && p.root_id.is_some() {
            return Err(McpError::invalid_params("root_id requires source mode", None));
        }
        if live {
            return match p.action.as_str() {
                "tree" => {
                    let meta_type = require(p.meta_type, "meta_type", "tree in infobase mode")?;
                    tools::metadata::get_live_metadata_tree(
                        &self.state,
                        p.connection.as_deref(),
                        &meta_type,
                        p.name_mask,
                        p.max_items.unwrap_or(100),
                        p.max_output_tokens.unwrap_or(tools::response::DEFAULT_OUTPUT_BUDGET_TOKENS),
                    )
                    .await
                }
                "object" => {
                    let object_type = require(p.object_type, "object_type", "object")?;
                    let object_name = require(p.object_name, "object_name", "object")?;
                    tools::metadata::get_live_metadata_object(
                        &self.state,
                        p.connection.as_deref(),
                        &object_type,
                        &object_name,
                        p.predefined_code.as_deref(),
                        p.max_output_tokens.unwrap_or(tools::response::DEFAULT_OUTPUT_BUDGET_TOKENS),
                    )
                    .await
                }
                other => Err(McpError::invalid_params(
                    format!(
                        "Metadata action '{other}' is unavailable in infobase mode. Expected: tree, object"
                    ),
                    None,
                )),
            }
            .map(CallToolResponse::from);
        }

        // `info`/`tree`/`object` read the resident analysis host. Trigger the build if idle
        // or idle-evicted and, while it is not ready, return a "loading, retry" envelope —
        // never a hard "not loaded" error, so an evicted resident degrades to slow, not
        // wrong. Reference/shared profiles have no resident and stay "not configured".
        let diag = self.state.diagnostics().clone();
        // Kicks the lazy build only: every outcome, `loading` included, is rendered from
        // the read, so an already-cancelled request is never handed a body.
        diag.ensure_loading();

        let action = p.action.clone();
        let filter = p.filter.clone();
        let object_type = p.object_type.clone();
        let object_name = p.object_name.clone();
        let predefined_code = p.predefined_code.clone();
        let form_name = p.form_name.clone();
        let template_name = p.template_name.clone();
        let root_id = p.root_id.clone();
        let max_output_tokens =
            p.max_output_tokens.unwrap_or(tools::response::DEFAULT_OUTPUT_BUDGET_TOKENS);

        let retry_diag = diag.clone();
        tasks::resident_response(
            self,
            caller,
            "metadata",
            ct,
            move |session| {
                let read = || {
                    session.read(|resident, analysis, _generation| {
                        let db = analysis.database();
                        let ws_roots = resident.workspace_roots();
                        let resolved_root = tools::metadata::resolve_metadata_root(
                            resident,
                            db,
                            root_id.as_deref(),
                        );
                        let result: Result<CallToolResult, McpError> = (|| match action.as_str() {
                            "info" => tools::metadata::info_from_db(db, Some(ws_roots)),
                            "tree" => tools::metadata::tree_from_db(
                                db,
                                Some(ws_roots),
                                filter.clone(),
                                max_output_tokens,
                            ),
                            "form" => tools::metadata::form_from_db_in(
                                db,
                                Some(ws_roots),
                                resolved_root.display_id.as_deref(),
                                resolved_root.exact_path.as_deref(),
                                &require(object_type.clone(), "object_type", "form")?,
                                object_name.as_deref(),
                                form_name.as_deref(),
                            ),
                            "template" => tools::metadata::template_from_db_in(
                                db,
                                Some(ws_roots),
                                resolved_root.display_id.as_deref(),
                                resolved_root.exact_path.as_deref(),
                                &require(object_type.clone(), "object_type", "template")?,
                                object_name.as_deref(),
                                template_name.as_deref(),
                            ),
                            "object" => {
                                let object_type =
                                    require(object_type.clone(), "object_type", "object")?;
                                let object_name =
                                    require(object_name.clone(), "object_name", "object")?;
                                if matches!(object_type.to_lowercase().as_str(), "role" | "роль")
                                {
                                    tools::metadata::role_from_db_in(
                                        db,
                                        Some(ws_roots),
                                        resolved_root.display_id.as_deref(),
                                        resolved_root.exact_path.as_deref(),
                                        &object_name,
                                    )
                                } else {
                                    let result = if let Some(root_id) =
                                        resolved_root.display_id.as_deref()
                                    {
                                        tools::metadata::chart_of_accounts_from_db_in(
                                            db,
                                            root_id,
                                            resolved_root.exact_path.as_deref(),
                                            &object_name,
                                        )?
                                    } else {
                                        tools::metadata::object_from_db(
                                            db,
                                            &object_type,
                                            &object_name,
                                        )?
                                    };
                                    match predefined_code.as_deref() {
                                        Some(code) => {
                                            tools::metadata::select_predefined_account(result, code)
                                        }
                                        None => Ok(result),
                                    }
                                }
                            }
                            other => Err(contract::unknown_action(
                                McpProfile::Workspace,
                                "metadata",
                                other,
                            )),
                        })();
                        let may_exist = action == "object"
                            && result.is_err()
                            && object_type
                                .as_deref()
                                .is_some_and(tools::metadata::is_resolvable_object_type)
                            && object_name.as_deref().is_some_and(|name| {
                                tools::metadata::object_may_exist_on_disk(
                                    db,
                                    &resolved_root,
                                    object_type.as_deref().unwrap_or_default(),
                                    name,
                                )
                            });
                        (result, may_exist)
                    })
                };

                // Only trigger a full workspace rescan on an object miss when the targeted
                // disk probe indicates a matching descriptor may exist on disk (#1106, #1127).
                let outcome =
                    session.read_retrying_a_stale_miss(read, |(_answer, may_exist)| *may_exist);

                match outcome {
                    ResidentOutcome::Ready((result, _), _freshness) => result.and_then(|result| {
                        tools::metadata::bound_source_response(result, max_output_tokens)
                    }),
                    ResidentOutcome::Loading => {
                        Ok(tools::metadata::loading(&session.status_report()))
                    }
                    ResidentOutcome::Disabled => Err(McpError::invalid_params(
                        "metadata is only available in the workspace profile",
                        None,
                    )),
                    ResidentOutcome::Failed(msg) => match session.resident_failure(&msg) {
                        FailureAnswer::Failed { reason, data } => Err(McpError::internal_error(
                            format!("metadata database: {reason}"),
                            Some(data),
                        )),
                        // The lifecycle moved on between the read and the snapshot: the retry
                        // is running (or a resident is being published), so the answer is this
                        // tool's not-ready envelope — never a failure with no way back.
                        FailureAnswer::Moved(report) => Ok(tools::metadata::loading(&report)),
                    },
                }
            },
            move || tools::metadata::loading(&retry_diag.status_report()),
        )
        .await
    }

    /// Search project code or the built-in platform reference from the workspace profile.
    /// Actions: `search_code` searches project source; `find_docs`/`search_docs` search platform
    /// reference text; `list_platform` lists exact platform entities; `status` reports project
    /// code-index readiness. Not for walking call relationships — use `graph` — or analyzer
    /// findings — use `diagnostics`. While an index warms up its search action returns a retry
    /// envelope; retry shortly. Hits arrive twice: a listing for people in the text block, and
    /// the same hits in `structuredContent` — `{schema_version, hits: [{rank, modality, root_id, path,
    /// line_start, line_end, location, symbol, kind, graph_id, snippet, snippet_truncated_lines,
    /// snippet_truncated}], shown, total, budget_exhausted?, degraded?, freshness}`.
    /// `location` is the shared location contract (0-based, end-exclusive, UTF-16 columns,
    /// `(root_id, path)` as the file key) and `freshness` carries machine-readable completeness; the 1-based `line_start`/`line_end`
    /// stay as they were. Read the structured form: it is the versioned
    /// contract, whereas the text layout may be reformatted in any release. Absent fields mean
    /// absent facts — no `symbol` is a file/header chunk, no `graph_id` means the hit has no
    /// durable id to pass to `graph`. `total` is the ranked list before the output budget cut
    /// it (already bounded by `limit`), not the configuration-wide match count.
    #[tool(
        name = "search",
        output_schema = tools::search::search_output_schema(),
        annotations(read_only_hint = true)
    )]
    async fn workspace_search(
        &self,
        params: Parameters<WorkspaceSearchParams>,
        ct: tokio_util::sync::CancellationToken,
    ) -> Result<CallToolResult, McpError> {
        let started = std::time::Instant::now();
        let command = SearchCommand::from(params.0);
        let budget = indexed_search_budget(&command);
        let code_query = match &command {
            SearchCommand::SearchCode(params) => Some(params.query.clone()),
            _ => None,
        };
        if budget.is_some() && ct.is_cancelled() {
            return Err(McpError::internal_error("request cancelled", None));
        }
        let reference =
            matches!(&command, SearchCommand::FindDocs { .. } | SearchCommand::SearchDocs { .. });
        let response = match command {
            SearchCommand::Status => {
                let engine = self.state.search_engine().clone();
                let progress = self.state.index_progress().clone();
                let semantic_runtime = self.state.semantic_runtime();
                let workspace_search_mode = self.state.workspace_search_mode();
                let overlay_warmup = self
                    .state
                    .overlay_warmup()
                    .lock()
                    .map(|guard| guard.clone())
                    .unwrap_or(crate::state::OverlayWarmupState::Pending);
                let baseline = self.state.baseline_view();
                let drift_watch = self.state.search_watch().drift_watch;
                let poll_cycle = self.state.poll_cycle();
                let backlog = self.state.overlay_backlog_state();
                let slow_holds = self.state.overlay_backlog_slow_holds();
                // The boot's own flag, not the runtime status: an empty slot with a failed
                // runtime is terminal only once that thread has gone.
                let initialization =
                    tools::search::index_initialization(&self.state, McpProfile::Workspace);
                let status = tokio::task::spawn_blocking(move || {
                    tools::search::search_status(
                        McpProfile::Workspace,
                        &engine,
                        &progress,
                        &semantic_runtime,
                        workspace_search_mode,
                        overlay_warmup,
                        baseline.configured,
                        baseline.external,
                        baseline.pending,
                        initialization,
                    )
                })
                .await
                .map_err(|e| McpError::internal_error(format!("Task error: {e}"), None))?;
                let index = self.state.worktree_index().ok().flatten();
                status.map(|status| {
                    let result = tools::search::append_workspace_changes(
                        status,
                        drift_watch,
                        poll_cycle,
                        &backlog,
                        slow_holds,
                    );
                    match index {
                        Some(index) => tools::search::with_worktree_status(result, &index),
                        None => result,
                    }
                })
            }
            // `search_code` is the unified lexical+semantic code search (smart-fused: exact-symbol
            // tier then semantic tail).
            SearchCommand::SearchCode(params) => {
                let query = params.query;
                let limit = params.limit.unwrap_or(10).min(50);
                let max_output_tokens = usize::MAX;
                if self.state.diagnostics().worktree.is_some() {
                    let state = self.state.clone();
                    let progress = self.state.index_progress();
                    let retry = || {
                        tools::search::search_not_ready(
                            "The saved worktree view is loading; retry after publication.",
                            progress,
                            "search_code",
                        )
                    };
                    let mut answer = match state.worktree_index() {
                        Ok(Some(index)) => {
                            let outcome = tools::search::search_call(ct, move |cancel| {
                                tools::search::worktree_code(&state, &index, cancel, &query, limit)
                            })
                            .await;
                            cancellable_answer(outcome, "search", started, retry)?
                        }
                        Err(error) if error != worktree::LOADING => {
                            return Err(McpError::internal_error(error, None))
                        }
                        _ => retry(),
                    };
                    worktree::schema::stamp("search", &mut answer);
                    return finish_indexed_answer(
                        answer,
                        self.state.workspace_indexing(),
                        budget,
                        self.state.graph().is_reloading(),
                        code_query.as_deref(),
                    );
                }
                let engine = self.state.search_engine().clone();
                let semantic_runtime = self.state.semantic_runtime();
                let workspace_search_mode = self.state.workspace_search_mode();
                let overlay_failure = self
                    .state
                    .overlay_warmup()
                    .lock()
                    .ok()
                    .and_then(|state| state.embedding_failure());
                // A query landing during the deferred baseline connect gets the retry
                // envelope, not the gates' "fix config / restart MCP" errors — those are
                // for resolved-and-broken, this is merely not-resolved-yet. One snapshot
                // feeds both the pending check and the gates, so a publish in between
                // cannot produce a torn pending/configured/external mix.
                let baseline = self.state.baseline_view();
                if matches!(
                    workspace_search_mode,
                    crate::state::WorkspaceSearchMode::PostgresRemoteOverlay
                ) && baseline.pending
                {
                    return finish_indexed_search(
                        tools::search::not_ready_with_failure(
                            tools::search::baseline_warming_not_ready(self.state.index_progress()),
                            overlay_failure.or_else(|| {
                                semantic_runtime
                                    .lock()
                                    .ok()
                                    .and_then(|state| state.embedding_failure())
                            }),
                        ),
                        self.state.workspace_indexing(),
                        budget,
                        self.state.graph().is_reloading(),
                    );
                }
                let configured_baseline = baseline.configured;
                let external_baseline = baseline.external;
                let index_progress = self.state.index_progress().clone();
                self.state.request_overlay_refresh();
                let retry_progress = index_progress.clone();
                let watch = self.state.search_watch();
                let missing = self.state.missing_index();
                let outcome = tools::search::search_call(ct, move |cancel| {
                    tools::search::hybrid_code_cancellable(
                        &engine,
                        cancel,
                        &semantic_runtime,
                        overlay_failure,
                        workspace_search_mode,
                        configured_baseline.as_ref(),
                        external_baseline,
                        &index_progress,
                        &query,
                        limit,
                        max_output_tokens,
                        watch,
                        missing,
                    )
                })
                .await;
                cancellable_answer(outcome, "search", started, || {
                    tools::search::search_not_ready(
                        "Search was cut short by an index rebuild; please retry.",
                        &retry_progress,
                        "search_code",
                    )
                })
            }
            SearchCommand::ListPlatform(params) => {
                let max_output_tokens = params
                    .max_output_tokens
                    .unwrap_or(tools::response::DEFAULT_OUTPUT_BUDGET_TOKENS);
                let platform = self.state.platform();
                tokio::task::spawn_blocking(move || {
                    tools::platform::list_platform(
                        platform,
                        params.kind,
                        params.name.as_deref(),
                        max_output_tokens,
                    )
                })
                .await
                .map_err(|e| McpError::internal_error(format!("Task error: {e}"), None))?
            }
            command @ (SearchCommand::FindDocs { .. } | SearchCommand::SearchDocs { .. }) => {
                self.state.ensure_reference_loading();
                let semantic_runtime = self.state.reference_semantic_runtime();
                let semantic_failure =
                    semantic_runtime.lock().ok().and_then(|state| state.embedding_failure());
                if let crate::state::ReferenceSearchLifecycle::Failed { message, reason_code } =
                    self.state.reference_lifecycle()
                {
                    if let Some(failure) = semantic_failure {
                        return Err(tools::search::embedding_mcp_error(failure));
                    }
                    let failure = if matches!(self.profile, McpProfile::Lite) {
                        format!("lite platform help initialization failed: {message}")
                    } else {
                        format!("reference search initialization failed: {message}")
                    };
                    return Err(McpError::internal_error(
                        failure,
                        Some(serde_json::json!({"reasonCode": reason_code})),
                    ));
                }
                let semantic = matches!(&command, SearchCommand::SearchDocs { .. });
                let (query, limit, _max_output_tokens) = match command {
                    SearchCommand::FindDocs { query, limit, max_output_tokens }
                    | SearchCommand::SearchDocs { query, limit, max_output_tokens } => {
                        (query, limit, max_output_tokens)
                    }
                    _ => unreachable!(),
                };
                let engine = self.state.reference_search_engine();
                let platform = self.state.platform();
                let baseline = self.state.reference_baseline_view();
                let configured = baseline.configured;
                let external = baseline.external;
                let limit = limit.unwrap_or(10).min(50);
                let max_output_tokens = usize::MAX;
                let outcome = tools::search::search_call(ct, move |cancel| {
                    let semantic_failure =
                        semantic_runtime.lock().ok().and_then(|state| state.embedding_failure());
                    if semantic {
                        tools::search::search_docs_with_runtime(
                            platform,
                            &engine,
                            cancel,
                            semantic_failure,
                            Some(&semantic_runtime),
                            configured.as_ref(),
                            external,
                            &query,
                            limit,
                            max_output_tokens,
                        )
                    } else {
                        tools::search::find_docs_with_runtime(
                            platform,
                            &engine,
                            cancel,
                            semantic_failure,
                            Some(&semantic_runtime),
                            configured.as_ref(),
                            external,
                            &query,
                            limit,
                            max_output_tokens,
                        )
                    }
                })
                .await;
                let action = if semantic { "search_docs" } else { "find_docs" };
                cancellable_answer(outcome, "search", started, || {
                    tools::search::docs_not_ready(action)
                })
            }
        }?;
        let indexing = if reference {
            self.state.reference_indexing()
        } else {
            self.state.workspace_indexing()
        };
        let stale = self.state.graph().is_reloading();
        finish_indexed_answer(response, indexing, budget, stale, code_query.as_deref())
    }

    /// Validate or execute SDBL (the 1C query language) against the configuration schema. Use
    /// to check a query for errors before shipping it, to run a read-only query, or to fetch
    /// the query-language schema. Not for browsing metadata structure (use `metadata`) and not
    /// for BSL code (use `execute`). Actions: `validate` — parse and type-check a query (`query`
    /// required); `execute` — run it (`query` required; optional `limit`, `parameters`);
    /// `schema` — the SDBL schema reference. `execute` output is bounded by `max_output_tokens`
    /// on top of `limit` and appends a truncation note.
    #[tool(name = "query", annotations(read_only_hint = true))]
    async fn query(
        &self,
        params: Parameters<QueryParams>,
        ct: tokio_util::sync::CancellationToken,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let max_output_tokens =
            p.max_output_tokens.unwrap_or(tools::response::DEFAULT_OUTPUT_BUDGET_TOKENS);
        match p.action.as_str() {
            "schema" => Ok(tools::query::schema()),
            "validate" => {
                let query = require(p.query, "query", "validate")?;
                tools::query::validate_query(
                    &self.state,
                    &query,
                    p.root_id.as_deref(),
                    p.connection.as_deref(),
                    ct,
                    max_output_tokens,
                )
                .await
            }
            "execute" => {
                let query = require(p.query, "query", "execute").map_err(|mut error| {
                    error.data = Some(serde_json::json!({"phase": "admission"}));
                    error
                })?;
                let result = tokio::select! {
                    biased;
                    () = ct.cancelled() => {
                        return Err(McpError::internal_error("Request cancelled", None));
                    }
                    result = tools::query::execute_query(
                        &self.state,
                        &query,
                        p.limit,
                        p.parameters,
                        p.connection.as_deref(),
                        max_output_tokens,
                    ) => result,
                };
                if ct.is_cancelled() {
                    Err(McpError::internal_error("Request cancelled", None))
                } else {
                    result
                }
            }
            other => Err(contract::unknown_action(McpProfile::Workspace, "query", other)),
        }
    }

    /// Run or syntax-check BSL code in an embedded interpreter. Use to confirm a snippet
    /// compiles, run a small script, or evaluate a single expression. Not for querying the
    /// database (use `query` for SDBL) and not for analyzer findings (use `diagnostics`).
    /// Actions: `check` — syntax-check `code`; `run` — execute `code`; `eval` — evaluate the
    /// single expression in `code`. `run`/`eval` execute code, so this tool is not read-only.
    /// `run` returns user messages in their original order, with explicit unavailable/truncated state.
    /// Interrupted transport reports `unknown_execution_state`; execution is never retried automatically.
    /// `max_output_tokens` bounds text and structured output together.
    /// For complete modules, a configured check_executor retains priority and never falls back.
    /// With no executor, epf_module_check explicitly enables only an admitted synthetic server
    /// Object module through HTTP; declarations are checked without invoking their bodies.
    /// Real metadata owners and unsupported/client contexts require the external executor.
    #[tool(name = "execute")]
    async fn execute(
        &self,
        params: Parameters<ExecuteParams>,
        ct: tokio_util::sync::CancellationToken,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let budget = p.max_output_tokens.unwrap_or(tools::response::DEFAULT_OUTPUT_BUDGET_TOKENS);
        match p.action.as_str() {
            "check" => {
                tools::execution::check_syntax(
                    &self.state,
                    &p.code,
                    p.connection.as_deref(),
                    budget,
                    p.input_kind.unwrap_or_default(),
                    p.module_type,
                    p.context,
                    ct,
                )
                .await
            }
            "run" => {
                tools::execution::execute_code(
                    &self.state,
                    &p.code,
                    p.connection.as_deref(),
                    budget,
                )
                .await
            }
            "eval" => {
                tools::execution::eval_expression(
                    &self.state,
                    &p.code,
                    p.connection.as_deref(),
                    budget,
                )
                .await
            }
            other => Err(contract::unknown_action(McpProfile::Workspace, "execute", other)),
        }
    }

    /// Read the 1C infobase event log (журнал регистрации) through the deployed BSL_Analyzer
    /// extension. Use to inspect runtime events — errors, authentications, data changes —
    /// filtered by time, user, event, metadata object, or severity. Not for static analysis of
    /// source (use `diagnostics`): this reads live runtime records from a running infobase.
    /// Filters: `date_from`/`date_to`, `level`, `user`, `event`, `metadata`, and `contains`
    /// (post-read substring over the newest `limit` window). `limit` is newest-first (default
    /// 100, max 1000) and bounds the record COUNT; `max_output_tokens` bounds the response
    /// SIZE and flags `budget_exhausted`. Requires the extension deployed with event-log read
    /// rights.
    #[tool(name = "event_log", annotations(read_only_hint = true))]
    async fn event_log(
        &self,
        params: Parameters<EventLogParams>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        tools::event_log::event_log(
            &self.state,
            tools::event_log::EventLogQuery {
                date_from: p.date_from,
                date_to: p.date_to,
                level: p.level,
                user: p.user,
                event: p.event,
                metadata: p.metadata,
                contains: p.contains,
                limit: p.limit,
                connection: p.connection,
            },
            p.max_output_tokens.unwrap_or(tools::response::DEFAULT_OUTPUT_BUDGET_TOKENS),
        )
        .await
    }

    /// Drive a live 1C debugger session: attach, set breakpoints, step, and inspect state. Use
    /// to debug a running infobase — attach, break, then step and read locals/eval. Not for
    /// static analysis (use `diagnostics`) and not for running standalone code (use `execute`).
    /// Actions: `attach`/`disconnect`; `set_breakpoint`/`remove_breakpoint`; `continue`/`step`;
    /// `wait_stop`; `stack_trace`; `locals`; `eval`. State-reading actions are bounded by
    /// `max_output_tokens` and append a truncation note. Requires a reachable debug endpoint
    /// (`host` + `infobase`, default port 1550).
    #[tool(name = "debug")]
    async fn debug(&self, params: Parameters<DebugParams>) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let session = self.state.debug_session().clone();
        let budget = p.max_output_tokens.unwrap_or(tools::response::DEFAULT_OUTPUT_BUDGET_TOKENS);

        match p.action.as_str() {
            "attach" => {
                let host = require(p.host, "host", "attach")?;
                let infobase = require(p.infobase, "infobase", "attach")?;
                let port = p.port.unwrap_or_else(default_debug_port);
                let workspace_root = self.state.workspace_root().cloned();
                let config_root = p.config_root;
                let extensions = p.extensions;
                let auto_attach = p.auto_attach;
                tokio::task::spawn_blocking(move || {
                    tools::debug::debug_attach(
                        &session,
                        tools::debug::AttachParams {
                            host: &host,
                            port,
                            infobase: &infobase,
                            config_root: config_root.as_deref(),
                            workspace_root: workspace_root.as_deref(),
                            extensions: &extensions,
                            auto_attach: &auto_attach,
                        },
                        budget,
                    )
                })
                .await
                .map_err(|e| McpError::internal_error(format!("Task error: {e}"), None))?
            }
            "disconnect" => {
                tokio::task::spawn_blocking(move || tools::debug::debug_disconnect(&session))
                    .await
                    .map_err(|e| McpError::internal_error(format!("Task error: {e}"), None))?
            }
            "set_breakpoint" => {
                let module = require(p.module, "module", "set_breakpoint")?;
                let line = require(p.line, "line", "set_breakpoint")?;
                let condition = p.condition;
                tokio::task::spawn_blocking(move || {
                    tools::debug::debug_set_breakpoint(
                        &session,
                        &module,
                        line,
                        condition.as_deref(),
                    )
                })
                .await
                .map_err(|e| McpError::internal_error(format!("Task error: {e}"), None))?
            }
            "remove_breakpoint" => {
                let module = require(p.module, "module", "remove_breakpoint")?;
                let line = require(p.line, "line", "remove_breakpoint")?;
                tokio::task::spawn_blocking(move || {
                    tools::debug::debug_remove_breakpoint(&session, &module, line)
                })
                .await
                .map_err(|e| McpError::internal_error(format!("Task error: {e}"), None))?
            }
            "continue" => {
                let target = p.target;
                tokio::task::spawn_blocking(move || {
                    tools::debug::debug_continue(&session, target.as_deref())
                })
                .await
                .map_err(|e| McpError::internal_error(format!("Task error: {e}"), None))?
            }
            "step" => {
                let direction = require(p.direction, "direction", "step")?;
                let target = p.target;
                tokio::task::spawn_blocking(move || {
                    tools::debug::debug_step(&session, &direction, target.as_deref())
                })
                .await
                .map_err(|e| McpError::internal_error(format!("Task error: {e}"), None))?
            }
            "wait_stop" => {
                let timeout_secs = p.timeout_secs;
                tokio::task::spawn_blocking(move || {
                    tools::debug::debug_wait_stop(&session, timeout_secs, budget)
                })
                .await
                .map_err(|e| McpError::internal_error(format!("Task error: {e}"), None))?
            }
            "stack_trace" => tokio::task::spawn_blocking(move || {
                tools::debug::debug_stack_trace(&session, budget)
            })
            .await
            .map_err(|e| McpError::internal_error(format!("Task error: {e}"), None))?,
            "locals" => {
                let stack_level = p.stack_level;
                tokio::task::spawn_blocking(move || {
                    tools::debug::debug_locals(&session, stack_level, budget)
                })
                .await
                .map_err(|e| McpError::internal_error(format!("Task error: {e}"), None))?
            }
            "eval" => {
                let expression = require(p.expression, "expression", "eval")?;
                let stack_level = p.stack_level;
                tokio::task::spawn_blocking(move || {
                    tools::debug::debug_eval(&session, &expression, stack_level, budget)
                })
                .await
                .map_err(|e| McpError::internal_error(format!("Task error: {e}"), None))?
            }
            other => Err(contract::unknown_action(McpProfile::Workspace, "debug", other)),
        }
    }

    /// The name dictionary behind `graph action=resolve`.
    ///
    /// Five providers, each of which may be missing for its own reason, and the
    /// answer says which were. Neither the graph nor the resident is required:
    /// a host with neither still answers from the platform, and each of the two
    /// says what it is actually doing — building, failed, or absent from this
    /// profile — instead of returning an empty list that would read as a proven
    /// zero.
    async fn resolve_names(
        &self,
        query: String,
        limit: usize,
        ct: tokio_util::sync::CancellationToken,
        index: Option<std::sync::Arc<worktree::SessionIndex>>,
    ) -> Result<CallToolResult, McpError> {
        use crate::diagnostics_state::{resident_call, ResidentOutcome};

        let graph = self.state.graph().clone();

        let diag = self.state.diagnostics().clone();
        diag.ensure_loading();
        let resident_state = resident_provider_state(&diag.status());
        let resident_ready = resident_state == ide::ProviderState::Answered;

        let started = std::time::Instant::now();
        let retry_diag = diag.clone();
        let outcome = resident_call(diag, ct, move |session| {
            // Before the read that folds `module_members`: its symbol trees, warmed in
            // chunks with a trim between, so a cold fold assembles from memos instead
            // of holding every workspace file's syntax tree and text until it answers.
            // A resident gone between here and the read is the read's own `Loading`.
            if resident_ready {
                let warm_cancel = std::sync::Arc::clone(session.cancel());
                let _ =
                    session.read_fanout(|resident, _| resident.warm_module_members(&warm_cancel));
            }
            let wait_for_graph = index.is_none() && !query.trim().is_empty();
            graph.read_optional(wait_for_graph, |snapshot| {
                let source = worktree::graph::dictionary(index.as_deref(), &graph, snapshot);

                let served =
                    |db: &ide::RootDatabaseImpl,
                     workspace: ide::ProviderState,
                     roots: Option<&bsl_search::WorkspaceRoots>| {
                        tools::graph::resolve(db, workspace, &*source, roots, &query, limit)
                    };

                let outcome = resident_ready.then(|| {
                    session.read(|resident, analysis, _generation| {
                        let (value, completeness) = served(
                            analysis.database(),
                            ide::ProviderState::Answered,
                            Some(resident.workspace_roots()),
                        );
                        (value, completeness, resident.unread_count())
                    })
                });

                // Decided from the read that actually happened, while the outcome is
                // still in hand.
                let workspace = fallback_workspace_state(resident_state, outcome.as_ref());

                let answer = match outcome {
                    Some(ResidentOutcome::Ready((value, completeness, unread), _)) => {
                        // Modules that could not be read hold members this search
                        // would have matched.
                        Some((
                            value,
                            completeness.when(
                                unread > 0,
                                tools::location::ReasonCode::UnreadableFiles,
                                "some workspace files could not be read, so the search was \
                                 not exhaustive",
                            ),
                        ))
                    }
                    _ => None,
                };

                // No resident: an empty database under the verdict decided above, so
                // its three providers report what is actually true of it — building,
                // failed, or absent from this profile. The platform still answers,
                // which is the whole point of serving this action ahead of the gate.
                let (value, completeness) = answer.unwrap_or_else(|| {
                    session.read_detached(|empty| served(empty.database(), workspace, None))
                });

                // Not `graph::envelope`: that one stamps the graph's revision and
                // drift verdict, and this answer is not the graph's.
                let completeness = completeness.when(
                    index.is_some(),
                    tools::location::ReasonCode::ModalityDegraded,
                    worktree::graph::PARTIAL,
                );
                let mut value = value;
                let mut response = serde_json::json!({
                    "freshness": tools::name_answer::NameAnswer::freshness(completeness).to_value(),
                });
                if let Some(index) = &index {
                    if let Some(candidates) = value["candidates"].as_array_mut() {
                        index.graph.project_candidates(
                            candidates,
                            &index.files,
                            snapshot.snapshot().map(|s| &*s.graph),
                        );
                    }
                    value["total_exact"] = serde_json::json!(false);
                    response["coverage"] = worktree::graph::coverage();
                }
                response["result"] = value;
                Ok(tools::response::structured(response))
            })
        })
        .await;
        cancellable_answer(outcome, "graph resolve", started, || {
            tools::metadata::loading(&retry_diag.status_report())
        })
    }

    /// Whole-config semantic call graph: traverse who-calls-whom and object/metadata usage by
    /// durable node id. Use to understand call relationships and change impact — start with
    /// `overview` on an unfamiliar project, then `node`/`callers`/`callees`/`neighbors` on the
    /// ids it returns. Not for finding code by meaning (use `search`) and not for analyzer
    /// findings (use `diagnostics`). Actions: `overview`, `schema`, `status`, `resolve`
    /// (imprecise name → candidates, each with every address that works), `node`, `source`,
    /// `neighbors`, `callers`, `callees`. Source-bearing actions honour `max_output_tokens`
    /// and flag `budget_exhausted` on truncation. Lazily indexes on first use; while it
    /// builds, traversal returns a retry envelope — but `resolve` answers anyway, from the
    /// name dictionary, and names every source it could not consult.
    #[tool(name = "graph", output_schema = tools::graph::graph_output_schema(), annotations(read_only_hint = true))]
    async fn graph(
        &self,
        params: Parameters<GraphParams>,
        ct: tokio_util::sync::CancellationToken,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let graph = self.state.graph().clone();
        let loading_budget = match p.action.as_str() {
            "source" => Some(p.max_output_tokens.unwrap_or(4000)),
            "node" | "neighbors" | "callers" | "callees" => {
                Some(p.max_output_tokens.unwrap_or(tools::graph::DEFAULT_BODY_BUDGET_TOKENS))
            }
            _ => None,
        };
        let finish_loading = |response| {
            finish_indexed_search(
                response,
                indexing::Indexing::single(graph.indexing_snapshot()),
                loading_budget,
                graph.is_reloading(),
            )
        };

        // `schema` is static and needs no loaded graph.
        if p.action == "schema" {
            let mut result = tools::graph::schema();
            if self.state.diagnostics().worktree.is_some() {
                worktree::schema::stamp("graph", &mut result);
            }
            return Ok(result);
        }

        let index = match self.state.worktree_index() {
            Ok(index) => index,
            Err(message) if message == worktree::LOADING => {
                if p.action == "status" {
                    return Ok(worktree::graph::loading_status());
                }
                return finish_indexed_search(
                    tools::graph::loading(Some("preparing the session graph"), None),
                    indexing::Indexing::single(indexing::Target::new(
                        indexing::Kind::Graph,
                        indexing::State::Waiting,
                        Some(indexing::Reason::PendingWork),
                    )),
                    loading_budget,
                    false,
                );
            }
            Err(message) => return Err(graph_refusal("worktree_unavailable", message)),
        };
        // `status` reports the graph lifecycle (and kicks the lazy build) so an agent can start
        // it and poll progress instead of reading a flat `loading` envelope from a data action.
        if p.action == "status" {
            graph.ensure_first_build();
            let (report, target) = graph.status_report_with_indexing();
            if let Some(index) = index {
                let (response, target) = worktree::graph::status(
                    report,
                    target,
                    index.generation,
                    index.files.file_count(),
                    index.files.unread_files(),
                );
                return finish_indexed_search(
                    response,
                    indexing::Indexing::single(target),
                    None,
                    false,
                );
            }
            return finish_indexed_search(
                tools::graph::status(&report),
                indexing::Indexing::single(target),
                None,
                false,
            );
        }

        // Lazily trigger the background load on first use.
        graph.ensure_first_build();
        let superseded = graph.superseded_latched();

        // `resolve` is a name lookup, not a graph traversal: the platform answers it
        // with no index at all and the resident's tables answer it without the graph,
        // so it is served BEFORE the readiness gate rather than behind a `loading`
        // envelope that carried no candidates. The `ensure_loading` above still runs —
        // without it the `graph: not_ready` this action reports would never converge,
        // because nothing else would start the build.
        if p.action == "resolve" {
            let query = require(p.query, "query", "resolve")?;
            let limit = p.top.unwrap_or(tools::graph::DEFAULT_RESOLVE_LIMIT);
            let response = self.resolve_names(query, limit, ct, index).await?;
            return if response
                .structured_content
                .as_ref()
                .is_some_and(|body| body["status"] == "loading")
            {
                finish_loading(response)
            } else {
                Ok(response)
            };
        }

        // Asked first: whatever else is wrong with the graph here, a superseded process answers
        // only that its owner changed.
        if superseded {
            return Err(graph_refusal("owner_changed", crate::graph::SUPERSEDED_GRAPH_ERROR));
        }
        if let Some(index) = index {
            return tokio::task::spawn_blocking(move || {
                let gate_cancel = ct.clone();
                let _cancel_gate =
                    stdx::read_gate::with_thread_cancel(move || gate_cancel.is_cancelled());
                graph.read_optional(false, |snapshot| {
                    let snapshot = snapshot.snapshot();
                    let response = index.graph.answer(
                        &index.files,
                        snapshot.map(|s| &*s.graph),
                        &p,
                        index.generation,
                        index.topology,
                        snapshot.map(|s| graph.cached_freshness(s)),
                    )?;
                    finish_indexed_search(
                        response,
                        indexing::Indexing::single(indexing::Target::new(
                            indexing::Kind::Graph,
                            indexing::State::Ready,
                            None,
                        )),
                        None,
                        false,
                    )
                })
            })
            .await
            .map_err(|error| {
                McpError::internal_error(format!("session graph task: {error}"), None)
            })?;
        }

        if let Some(reason) = graph.unavailable_reason() {
            return Err(graph_refusal("graph_unavailable", reason));
        }
        // A new owner waiting for the previous one to let the file go: a request waits a moment
        // for the hand-over, then says it is busy rather than holding the client indefinitely.
        if graph.waiting_for_access_since().is_some() {
            let admission = tokio::time::Instant::now() + GRAPH_ADMISSION_WAIT;
            while graph.waiting_for_access_since().is_some()
                && tokio::time::Instant::now() < admission
            {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            if let Some(since) = graph.waiting_for_access_since() {
                return Err(graph_refusal(
                    "graph_busy",
                    format!(
                        "the graph is being handed over from the previous owner ({}s so far); \
                         retry shortly",
                        since.elapsed().as_secs()
                    ),
                ));
            }
        }
        match graph.status() {
            GraphStatus::Disabled => {
                return Err(McpError::invalid_params(
                    "graph is only available in the workspace profile",
                    None,
                ))
            }
            GraphStatus::Idle | GraphStatus::Loading => {
                if !graph.has_installed_snapshot() {
                    return finish_loading(tools::graph::loading(
                        Some("call graph is still indexing; retry shortly"),
                        graph.cold_build_eta_seconds(),
                    ));
                }
            }
            GraphStatus::Failed(msg) => {
                return Err(McpError::internal_error(format!("graph load failed: {msg}"), None))
            }
            GraphStatus::Ready { .. } => {}
        }

        let reading = graph.clone();
        let served = tokio::task::spawn_blocking(move || {
            let graph = reading;
            graph.read(|snapshot| {
                let gdb = &snapshot.graph;
                // The table of the publication that is answering — every node this call serves
                // is placed against it, or says why it could not be.
                let roots = snapshot.workspace_roots();
                let (value, completeness) = match p.action.as_str() {
                    "overview" => tools::graph::overview(gdb, p.top.unwrap_or(20), roots),
                    "node" => {
                        let id = require(p.id, "id", "node")?;
                        let detail = tools::graph::detail_from(p.detail.as_deref())
                            .map_err(|e| McpError::invalid_params(e, None))?;
                        let budget =
                            p.max_output_tokens.unwrap_or(tools::graph::DEFAULT_BODY_BUDGET_TOKENS);
                        tools::graph::node(gdb, &id, detail, budget, roots)
                    }
                    "source" => {
                        if p.ids.is_empty() {
                            return Err(McpError::invalid_params(
                                "'ids' is required (non-empty) for action 'source'",
                                None,
                            ));
                        }
                        let budget = p.max_output_tokens.unwrap_or(4000);
                        tools::graph::source(gdb, &p.ids, budget, roots)
                    }
                    action @ ("neighbors" | "callers" | "callees") => {
                        let id = require(p.id, "id", action)?;
                        let dir = match action {
                            "callers" => ide::Direction::In,
                            "callees" => ide::Direction::Out,
                            _ => tools::graph::direction_from(p.dir.as_deref())
                                .map_err(|e| McpError::invalid_params(e, None))?,
                        };
                        let detail = tools::graph::detail_from(p.detail.as_deref())
                            .map_err(|e| McpError::invalid_params(e, None))?;
                        tools::graph::validate_edge_kinds(&p.edge_kinds)
                            .map_err(|e| McpError::invalid_params(e, None))?;
                        tools::graph::validate_provenance(&p.provenance)
                            .map_err(|e| McpError::invalid_params(e, None))?;
                        let max_call_sites = tools::graph::call_site_cap(p.max_call_sites)
                            .map_err(|e| McpError::invalid_params(e, None))?;
                        let neighbors = ide::NeighborsParams {
                            id: &id,
                            dir,
                            depth: p.depth.unwrap_or(1),
                            max_nodes: p.max_nodes.unwrap_or(50),
                            detail,
                            provenance_filter: p.provenance.clone(),
                            edge_kind_filter: p.edge_kinds.clone(),
                            call_sites: p.call_sites.unwrap_or(false),
                            max_call_sites,
                        };
                        let budget =
                            p.max_output_tokens.unwrap_or(tools::graph::DEFAULT_BODY_BUDGET_TOKENS);
                        tools::graph::neighbors(gdb, &neighbors, budget, roots)
                    }
                    other => {
                        return Err(contract::unknown_action(McpProfile::Workspace, "graph", other))
                    }
                };
                // Request reads report the publication already paired with this descriptor;
                // background owners detect drift and schedule reloads.
                // A request may ask the graph to look again sooner — nothing more. It reads no
                // disk itself: all it does is move the watcher's probe forward, so a workspace in
                // use notices a healed subtree at the cadence a request path used to walk at.
                graph.note_request();
                let freshness = graph.cached_freshness(snapshot);
                // Modules the artefact could not read are missing nodes and edges: that is
                // incompleteness of the answer, not merely drift.
                let completeness = completeness.when(
                    snapshot.unread_files() > 0,
                    tools::location::ReasonCode::UnreadableFiles,
                    "some workspace modules could not be read when the graph was built",
                );
                Ok(tools::graph::envelope(freshness, completeness, value))
            })
        })
        .await
        .map_err(|e| McpError::internal_error(format!("Task error: {e}"), None))?;
        match served {
            Ok(response) => response,
            Err(crate::graph::GraphReadError::OwnerChanged) => {
                Err(graph_refusal("owner_changed", crate::graph::SUPERSEDED_GRAPH_ERROR))
            }
            Err(_) if graph.superseded_latched() => {
                Err(graph_refusal("owner_changed", crate::graph::SUPERSEDED_GRAPH_ERROR))
            }
            Err(
                error @ (crate::graph::GraphReadError::Busy
                | crate::graph::GraphReadError::HandlesInUse),
            ) => Err(graph_refusal("graph_busy", error.to_string())),
            Err(_) => finish_loading(tools::graph::loading(None, graph.cold_build_eta_seconds())),
        }
    }

    /// One symbol's consolidated card: kind, signature, type, doc, definition site, and a
    /// usages summary — by qualified name. Use to answer "what is X / where is it defined / what
    /// does it return / who calls it" for a single symbol in ONE call, instead of chaining
    /// hover + definition + references. Pass `symbol` (a common-module method
    /// `ОбщегоНазначения.ЗначениеРеквизитаОбъекта`, a metadata object `Справочник.Товары` or its
    /// attribute `Справочник.Товары.Артикул`, an object/manager method
    /// `Документ.ЗаказКлиента.Провести`, or a platform member `СтрНайти`); for a local/parameter
    /// with no qualified name pass `path`+`line` instead. An imprecise `symbol` returns candidate
    /// ids (not an error) — resolve one, or open it in `graph`. Not for finding code by meaning
    /// (use `search`), whole-object browsing (use `metadata`), or the full caller list (use
    /// `graph` with the returned `graph_id`). Reads the resident host; while it builds it returns
    /// a retry envelope. The `usages` summary needs the call graph; if it is still indexing the
    /// core card is still served with `usages_unavailable`.
    #[tool(
        name = "symbol_info",
        output_schema = tools::symbol_info::symbol_info_output_schema(),
        annotations(read_only_hint = true)
    )]
    async fn symbol_info(
        &self,
        params: Parameters<SymbolInfoParams>,
        ct: tokio_util::sync::CancellationToken,
        caller: tasks::TaskCapable,
    ) -> Result<CallToolResponse, McpError> {
        use crate::diagnostics_state::ResidentOutcome;

        let p = params.0;
        if p.symbol.as_deref().is_some_and(|symbol| !ide::is_well_formed_symbol(symbol)) {
            return Err(McpError::invalid_params(
                "'symbol' must be a dot-separated sequence of identifiers",
                None,
            ));
        }
        let has_position_field =
            p.root_id.is_some() || p.path.is_some() || p.line.is_some() || p.column.is_some();
        let has_complete_position = p.path.is_some() && p.line.is_some();
        if has_position_field && !has_complete_position {
            return Err(McpError::invalid_params(
                "positional context requires both 'path' and 'line'",
                None,
            ));
        }
        if p.symbol.is_none() && !has_complete_position {
            return Err(McpError::invalid_params(
                "one of 'symbol' or 'path'+'line' is required",
                None,
            ));
        }

        // The core card resolves on the resident host. Kicks the lazy build and nothing
        // more: every outcome, the retry envelope included, is rendered from the read, so
        // an already-cancelled request is never handed a body.
        let diag = self.state.diagnostics().clone();
        diag.ensure_loading();

        let sections = tools::symbol_info::sections_from(&p.include)?;
        let locale = tools::symbol_info::locale_from(p.locale.as_deref())?;
        let max_output_tokens =
            p.max_output_tokens.unwrap_or(tools::response::DEFAULT_OUTPUT_BUDGET_TOKENS);
        let member_kind = p.member_kind.map(SymbolMemberKindFilter::as_str);
        let member_name = p.member_name.clone();
        let symbol = p.symbol.clone();
        let root_id = p.root_id.clone();
        let path = p.path.clone();
        let line = p.line;
        let column = p.column;

        // The graph is enrichment only (usages + fuzzy candidates on a resident miss). Take a
        // best-effort snapshot: `None` when it is not `Ready`, in which case the core card is
        // still served (with `usages_unavailable`).
        let index = match self.state.worktree_index() {
            Ok(index) => index,
            Err(message) if message == worktree::LOADING => {
                return Ok(
                    tools::symbol_info::loading(&self.state.diagnostics().status_report()).into()
                )
            }
            Err(message) => return Err(graph_refusal("worktree_unavailable", message)),
        };
        let graph = self.state.graph().clone();
        graph.ensure_first_build();

        let retry_diag = diag.clone();
        tasks::resident_response(
            self,
            caller,
            "symbol_info",
            ct,
            move |session| {
                let read = || {
                    session.read(|resident, analysis, _generation| {
                        // The root table and the unread count are read UNDER the same lock as
                        // the card, so the envelope describes the resident that answered rather
                        // than whatever it became afterwards.
                        let card = tools::symbol_info::resolve_card(
                            resident,
                            analysis.database(),
                            symbol.as_deref(),
                            root_id.as_deref(),
                            path.as_deref(),
                            line,
                            column,
                            sections,
                            locale,
                        );
                        card.map(|card| {
                            (card, resident.workspace_roots().clone(), resident.unread_count())
                        })
                    })
                };

                // This tool's miss is an absent card for a request made BY NAME, and which
                // answers qualify is the tool's own rule — see `warrants_rescan`.
                let outcome = session.read_retrying_a_stale_miss(read, |answer| {
                    tools::symbol_info::warrants_rescan(
                        symbol.as_deref(),
                        answer.as_ref().map(|(card, _, _)| card.as_ref()),
                    )
                });

                let (card, roots, unread_files, freshness) = match outcome {
                    ResidentOutcome::Ready(result, freshness) => {
                        let (card, roots, unread_files) = result?;
                        (card, roots, unread_files, freshness)
                    }
                    ResidentOutcome::Loading => {
                        return Ok(tools::symbol_info::loading(&session.status_report()))
                    }
                    ResidentOutcome::Disabled => {
                        return Err(McpError::invalid_params(
                            "symbol_info is only available in the workspace profile",
                            None,
                        ))
                    }
                    ResidentOutcome::Failed(msg) => match session.resident_failure(&msg) {
                        FailureAnswer::Failed { reason, data } => {
                            return Err(tools::symbol_info::database_error(reason, data))
                        }
                        FailureAnswer::Moved(report) => {
                            return Ok(tools::symbol_info::loading(&report))
                        }
                    },
                };

                let wait_for_graph = index.is_none()
                    && match card.as_ref() {
                        Some(c) => !c.semantics_unavailable && c.graph_id.is_some(),
                        None => symbol.is_some(),
                    };
                graph.read_optional(wait_for_graph, |snapshot| {
                    let gdb = snapshot.snapshot().map(|s| &*s.graph);
                    // The resident card and the graph snapshot are independently
                    // published caches. A graph rebuild in flight therefore makes
                    // this cross-source answer stale even if the resident has not
                    // started its own reload yet.
                    let graph_reloading = graph.is_reloading();

                    let stamp = tools::symbol_info::ResidentStamp {
                        roots: Some(&roots),
                        revision: freshness.revision,
                        topology: freshness.topology,
                        stale: freshness.stale || graph_reloading,
                        unread_files,
                    };

                    match card {
                        Some(mut card) => {
                            tools::symbol_info::filter_members(
                                &mut card,
                                member_kind,
                                member_name.as_deref(),
                            );
                            if let Some(index) = &index {
                                let key = card
                                    .definition_path
                                    .as_deref()
                                    .or_else(|| {
                                        card.definition.as_ref().and_then(|d| d.path.as_deref())
                                    })
                                    .and_then(|path| roots.key_of_path(std::path::Path::new(path)));
                                card.graph_id = card
                                    .graph_id
                                    .as_deref()
                                    .and_then(|id| {
                                        index.graph.address(id, key.as_ref(), &index.files, gdb)
                                    })
                                    .map(str::to_owned);
                                return Ok(tools::symbol_info::render_session_card(
                                    &card,
                                    &index.graph,
                                    max_output_tokens,
                                    &stamp,
                                ));
                            }
                            Ok(tools::symbol_info::render_card(
                                &card,
                                tools::name_answer::GraphUsagesSource::new(snapshot, &graph),
                                tools::symbol_info::DEFAULT_TOP_MODULES,
                                max_output_tokens,
                                &stamp,
                            ))
                        }
                        None => {
                            // Resident miss: offer the name dictionary's candidates for an
                            // imprecise name. The lookup runs under the resident lock — it
                            // reads that database's tables, and placing a candidate needs
                            // the same file set that produced it.
                            let symbol = symbol.as_deref().unwrap_or_default();
                            let source =
                                worktree::graph::dictionary(index.as_deref(), &graph, snapshot);
                            // The lookup folds `module_members`: warm its symbol trees
                            // in chunks first, or a cold fold holds every file's tree
                            // until it answers. The card read above found the resident
                            // ready, so the graph read is held for the warm-up, where
                            // it used to be held for the unchunked fold.
                            let warm_cancel = std::sync::Arc::clone(session.cancel());
                            let _ = session.read_fanout(|resident, _| {
                                resident.warm_module_members(&warm_cancel)
                            });
                            let answer = session.read(|resident, analysis, _generation| {
                                let query = ide::NameQuery::new(
                                    symbol,
                                    tools::symbol_info::DEFAULT_CANDIDATE_LIMIT,
                                );
                                tools::name_answer::NameAnswer::lookup_and_render(
                                    analysis.database(),
                                    Some(resident.workspace_roots()),
                                    &query,
                                    &*source,
                                )
                            });
                            match answer {
                                ResidentOutcome::Ready(mut answer, _) => {
                                    if let Some(index) = &index {
                                        index.graph.project_candidates(
                                            &mut answer.candidates,
                                            &index.files,
                                            gdb,
                                        );
                                        answer.total_exact = false;
                                        answer.completeness = answer.completeness.when(
                                            true,
                                            tools::location::ReasonCode::ModalityDegraded,
                                            worktree::graph::PARTIAL,
                                        );
                                        return Ok(worktree::graph::annotate(
                                            tools::symbol_info::render_not_found(
                                                symbol, answer, &stamp,
                                            ),
                                        ));
                                    }
                                    Ok(tools::symbol_info::render_not_found(symbol, answer, &stamp))
                                }
                                // The resident was evicted between the card read and this
                                // one; a retry envelope is the honest answer, not a miss
                                // with no candidates.
                                _ => Ok(tools::symbol_info::loading(&session.status_report())),
                            }
                        }
                    }
                })
            },
            move || tools::symbol_info::loading(&retry_diag.status_report()),
        )
        .await
    }

    /// Every occurrence of ONE symbol across the workspace, each labelled with what it does
    /// at its site (`declaration` | `call` | `write` | `read`). Use to answer "who uses X",
    /// "is this method called anywhere", "where is this variable written" before renaming or
    /// deleting. Pass `symbol` (a qualified name — `ОбщегоНазначения.Метод`,
    /// `Справочник.Товары.ОбновитьКэш` — exported members only, plus form-module methods as
    /// `Документ.Заказ.Форма.ФормаДокумента.ПриОткрытии` — or a short unique name); for a
    /// local, a parameter or a non-exported member pass `path` with `line_content` — the text
    /// of the line as you read it, which is checked against the file before anything is
    /// counted — or `path`+`line` when you trust the coordinates. The answer always says which of five things happened in
    /// `outcome`: `resolved` (the list IS the answer, and an empty list is a proven zero unless
    /// `total_is_lower_bound` or `freshness.completeness` says the walk was cut short or
    /// could not read everything),
    /// `ambiguous` (several declarations answer to that name — the answer's
    /// `resolution_hint` names the axis that separates THESE ones: a root, a qualified
    /// `symbol`, or a `root_id`+`path` pair with the text of a line), `not_found` (nothing matched exactly), `unsupported_symbol` (the
    /// name resolves to something no reference walk enumerates — a
    /// platform member or a module as a whole), `anchor_stale` (the quoted line does not
    /// describe that file any more — `anchor_stale.reason` says how, and the freshness
    /// envelope says which revision you diverged from). For metadata objects and their
    /// members, the walk covers BSL code, SDBL queries, XML declarations/references, and
    /// deterministic platform string calls (`Тип`/`Type`, `Новый ОписаниеТипов`/`New TypeDescription`,
    /// `ПредопределенноеЗначение`/`PredefinedValue`, `ОткрытьФорму`/`OpenForm`,
    /// `ПолучитьФорму`/`GetForm`, `ПерейтиПоНавигационнойСсылке`/`GotoURL`); arbitrary
    /// string literals (such as `Правило.ИмяОбъекта = "РегистрСведений.Цены"`) are not
    /// scanned — use `search` for free-form string occurrences. Narrow a large answer with `area_root_id`,
    /// `area_path_prefix` or `kinds` and walk the per-file `files` histogram; there is no
    /// cursor. Not for the caller graph of a method (use `graph` with its `graph_id`) or for
    /// finding code by meaning (use `search`). Reads the resident host; while it builds it
    /// returns a retry envelope.
    #[tool(
        name = "references",
        output_schema = tools::references::references_output_schema(),
        annotations(read_only_hint = true)
    )]
    async fn references(
        &self,
        params: Parameters<ReferencesParams>,
        ct: tokio_util::sync::CancellationToken,
        caller: tasks::TaskCapable,
    ) -> Result<CallToolResponse, McpError> {
        use crate::diagnostics_state::ResidentOutcome;

        let p = params.0;
        if p.symbol.is_none() && p.path.is_none() {
            return Err(McpError::invalid_params(
                if p.line_content.is_some() {
                    tools::references::CONTENT_NEEDS_PATH
                } else {
                    tools::references::NO_ANCHOR
                },
                None,
            ));
        }

        // The call graph anchors names of its own, and its state is what `providers`
        // reports: passing no source at all would report it as never consulted while the
        // answer quietly depended on the resident alone.
        let index = match self.state.worktree_index() {
            Ok(index) => index,
            Err(message) if message == worktree::LOADING => {
                return Ok(
                    tools::references::loading(&self.state.diagnostics().status_report()).into()
                )
            }
            Err(message) => return Err(graph_refusal("worktree_unavailable", message)),
        };
        let graph = self.state.graph().clone();

        let diag = self.state.diagnostics().clone();
        // Kicks the lazy build, and nothing more. The lifecycle is NOT branched on here:
        // an answer decided before `resident_call` is an answer decided before the
        // cancellation token is ever consulted, so an already-cancelled request would be
        // handed a `loading` body — the one shape the contract says a cancelled call
        // never produces. Every outcome, `loading` included, is rendered from the read.
        diag.ensure_loading();

        let max_output_tokens = p.max_output_tokens.unwrap_or(tools::references::DEFAULT_BUDGET);

        let retry_diag = diag.clone();
        tasks::resident_response(
            self,
            caller,
            "references",
            ct,
            move |session| {
                // Before the read that folds them: the name indexes' per-file halves,
                // warmed in chunks with a trim between, so a cold index is built from
                // memos instead of holding every workspace file's syntax tree at once.
                let cancel = std::sync::Arc::clone(session.cancel());
                let _ = session.read_fanout(|resident, _| resident.warm_name_indexes(&cancel));
                let run_with_graph = |wait: bool, allow_rescan: bool| {
                    graph.read_optional(wait, |snapshot| {
                        let graph_source =
                            worktree::graph::dictionary(index.as_deref(), &graph, snapshot);

                        let read = || {
                            session.read_fanout(|resident, _generation| {
                                let params = tools::references::Params {
                                    symbol: p.symbol.as_deref(),
                                    anchor_root_id: p.anchor_root_id.as_deref(),
                                    root_id: p.root_id.as_deref(),
                                    path: p.path.as_deref(),
                                    line: p.line,
                                    column: p.column,
                                    line_content: p.line_content.as_deref(),
                                    area_root_id: p.area_root_id.as_deref(),
                                    area_path_prefix: p.area_path_prefix.as_deref(),
                                    kinds: &p.kinds,
                                    include_declaration: p.include_declaration,
                                    limit: p.limit,
                                    max_files: p.max_files,
                                    include_preview: p.include_preview,
                                };
                                tools::references::answer(
                                    resident,
                                    &cancel,
                                    &params,
                                    max_output_tokens,
                                    &[&*graph_source],
                                )
                            })
                        };

                        let outcome = if allow_rescan {
                            session.read_retrying_a_stale_miss(read, |answer| {
                                matches!(answer, Ok(answer) if tools::references::warrants_rescan(answer))
                            })
                        } else {
                            read()
                        };

                        match outcome {
                            ResidentOutcome::Ready(answer, freshness) => {
                                let mut answer = answer?;
                                let retry_busy = index.is_none()
                                    && snapshot.is_handles_in_use()
                                    && answer.has_reason(tools::location::ReasonCode::GraphBusy);
                                if let Some(index) = &index {
                                    answer.project_graph(
                                        index,
                                        snapshot.snapshot().map(|s| &*s.graph),
                                    );
                                }
                                Ok((
                                    tools::references::finish(
                                        answer,
                                        freshness.revision,
                                        freshness.topology,
                                        freshness.stale,
                                    ),
                                    retry_busy,
                                ))
                            }
                            ResidentOutcome::Loading => {
                                Ok((tools::references::loading(&session.status_report()), false))
                            }
                            ResidentOutcome::Disabled => Err(McpError::invalid_params(
                                "references is only available in the workspace profile",
                                None,
                            )),
                            ResidentOutcome::Failed(msg) => match session.resident_failure(&msg) {
                                FailureAnswer::Failed { reason, data } => {
                                    Err(McpError::internal_error(
                                        format!("references database: {reason}"),
                                        Some(data),
                                    ))
                                }
                                FailureAnswer::Moved(report) => {
                                    Ok((tools::references::loading(&report), false))
                                }
                            },
                        }
                    })
                };
                match run_with_graph(false, true)? {
                    (result, false) => Ok(result),
                    (_, true) => run_with_graph(true, false).map(|(result, _)| result),
                }
            },
            move || tools::references::loading(&retry_diag.status_report()),
        )
        .await
    }

    /// Semantic analyzer findings the compiler and grep cannot give you — unreachable code,
    /// type mismatch, unresolved calls, and 180+ other rules. Use to check a file or the whole
    /// config for issues, or to discover which rules exist. Not for finding code (use `search`)
    /// and not for call relationships (use `graph`). Actions: `catalog` — list rules (start here
    /// to learn the codes); `schema` — response shape; `status` — analysis readiness; `file` —
    /// per-finding results for one `.bsl` path; `snippet` — the same for BSL text that is not
    /// a file (code to run or paste), analysed inside a host module of the config, ranges
    /// relative to the text; `workspace` — a bounded per-code aggregate sweep of the whole
    /// config. Honours `max_output_tokens`/`max_findings` and flags truncation.
    /// Reads the resident host; while it builds it returns a retry envelope.
    #[tool(
        name = "diagnostics",
        output_schema = rmcp::handler::server::tool::schema_for_type::<
            tools::diagnostics::DiagnosticsResponseSchema,
        >(),
        annotations(read_only_hint = true)
    )]
    async fn diagnostics(
        &self,
        params: Parameters<DiagnosticsParams>,
        ct: tokio_util::sync::CancellationToken,
        caller: tasks::TaskCapable,
    ) -> Result<CallToolResponse, McpError> {
        self.dispatch_diagnostics(McpProfile::Workspace, params.0, ct, caller).await
    }

    async fn dispatch_diagnostics(
        &self,
        profile: McpProfile,
        p: DiagnosticsParams,
        ct: tokio_util::sync::CancellationToken,
        caller: tasks::TaskCapable,
    ) -> Result<CallToolResponse, McpError> {
        // Only the actions that honour a budget are held to its minimum: `schema` and
        // `status` ignore `max_output_tokens` entirely, and refusing them for a value
        // they never read would be a refusal about nothing.
        let budgeted = matches!(p.action.as_str(), "catalog" | "file" | "snippet" | "workspace");
        if budgeted
            && p.max_output_tokens
                .is_some_and(|tokens| tokens < tools::diagnostics::MIN_OUTPUT_TOKENS)
        {
            return Err(McpError::invalid_params(
                format!(
                    "max_output_tokens must be at least {} for diagnostics",
                    tools::diagnostics::MIN_OUTPUT_TOKENS
                ),
                None,
            ));
        }
        match p.action.as_str() {
            // `catalog` and `schema` are static (compile-time metadata), so they need
            // no resident analysis database and answer in either profile.
            "schema" => Ok(if matches!(profile, McpProfile::Lite) {
                tools::diagnostics::lite_schema().into()
            } else {
                tools::diagnostics::schema().into()
            }),
            "catalog" => {
                let locale = match p.locale.as_deref() {
                    Some(s) => ide::Locale::from_config_str(s)
                        .map_err(|e| McpError::invalid_params(e.to_string(), None))?,
                    None => ide::Locale::default(),
                };
                Ok(tools::diagnostics::catalog(locale, &p.codes, p.max_output_tokens).into())
            }
            // `status` reports the resident lifecycle (and kicks the lazy build) so an
            // agent can start it and poll progress instead of a flat `loading`.
            "status" => {
                let diag = self.state.diagnostics();
                diag.ensure_loading();
                let owns_caches = if matches!(profile, McpProfile::Workspace) {
                    self.state.owns_caches_for_status()
                } else {
                    None
                };
                let standalone = if matches!(profile, McpProfile::Lite) {
                    self.state
                        .diagnostics()
                        .validated_project()
                        .as_deref()
                        .and_then(crate::state::standalone_notice_of)
                } else {
                    self.state.standalone_notice()
                };
                Ok(tools::resident::status(
                    &diag.status_report(),
                    owns_caches,
                    standalone.as_deref(),
                )
                .into())
            }
            "file" => self.diagnostics_file(profile, p, ct, caller).await,
            "snippet" => self.diagnostics_snippet(profile, p, ct, caller).await,
            "workspace" if matches!(profile, McpProfile::Workspace) => {
                self.diagnostics_workspace(p, ct, caller).await
            }
            other => Err(contract::unknown_action(profile, "diagnostics", other)),
        }
    }

    /// The `diagnostics file` action: build/serve per-file findings from the resident
    /// analysis database, behind the lazy-load lifecycle and freshness envelope.
    async fn diagnostics_file(
        &self,
        profile: McpProfile,
        p: DiagnosticsParams,
        ct: tokio_util::sync::CancellationToken,
        caller: tasks::TaskCapable,
    ) -> Result<CallToolResponse, McpError> {
        use tools::diagnostics::{parse_detail, parse_min_severity, FileFilters};

        let diag = self.state.diagnostics().clone();
        let graph = self.state.graph().clone();
        let worktree_index = match self.state.worktree_index() {
            Ok(index) => index,
            Err(message) if message == worktree::LOADING => {
                return Ok(tools::diagnostics::loading(&diag.status_report()).into());
            }
            Err(message) => return Err(graph_refusal("worktree_unavailable", message)),
        };
        let path = require(p.path, "path", "file")?;
        let path = std::path::PathBuf::from(path);
        let root_id = p.root_id;

        // Kicks the lazy build only: every outcome, `loading` included, is rendered from
        // the read, so an already-cancelled request is never handed a body.
        diag.ensure_loading();

        let min_severity = parse_min_severity(p.min_severity.as_deref())
            .map_err(|e| McpError::invalid_params(e, None))?;
        let detailed =
            parse_detail(p.detail.as_deref()).map_err(|e| McpError::invalid_params(e, None))?;
        tools::diagnostics::validate_codes(&p.codes)
            .map_err(|e| McpError::invalid_params(e, None))?;
        let range = match (p.range_start, p.range_end) {
            (Some(s), Some(e)) => Some((s, e)),
            (Some(s), None) => Some((s, usize::MAX)),
            (None, Some(e)) => Some((0, e)),
            (None, None) => None,
        };
        let filters = FileFilters {
            min_severity,
            codes: p.codes,
            range,
            max_findings: p.max_findings.unwrap_or(tools::diagnostics::DEFAULT_MAX_FINDINGS),
            max_output_tokens: p.max_output_tokens,
            detailed,
            mention_search_hint: matches!(profile, McpProfile::Workspace),
        };

        let retry_diag = diag.clone();
        let response_graph = graph.clone();
        let heal_diag = diag.clone();
        tasks::resident_response(
            self,
            caller,
            "diagnostics file",
            ct,
            move |session| {
                // A file the resident holds out of service as unreadable answers with an
                // error body and no findings. The client asked for THIS file, so it pays for
                // this file: one re-read, rather than being told about a repair it already
                // made for as long as the sweep's window lasts.
                heal_diag.retry_unread_request_path(root_id.as_deref(), &path);
                // `generation` is supplied by `read` under the lock (so `result_id` describes
                // the exact resident state queried), and the freshness verdict is computed
                // under that same lock and returned alongside — the envelope is atomic.
                let outcome = session.read(|resident, analysis, generation| {
                    tools::diagnostics::file_findings(
                        resident,
                        analysis,
                        root_id.as_deref(),
                        &path,
                        &filters,
                        generation,
                    )
                });
                use crate::diagnostics_state::ResidentOutcome;
                match outcome {
                    ResidentOutcome::Ready((mut result, completeness), mut freshness) => {
                        freshness.stale |= response_graph.is_reloading();
                        if let Some(index) = &worktree_index {
                            response_graph.read_optional(false, |snapshot| {
                                if let Some(findings) = result["findings"].as_array_mut() {
                                    index.graph.project_findings(
                                        findings,
                                        &index.files,
                                        snapshot.snapshot().map(|s| &*s.graph),
                                    );
                                }
                            });
                        }
                        Ok(tools::diagnostics::envelope(freshness, completeness, result))
                    }
                    ResidentOutcome::Loading => {
                        Ok(tools::diagnostics::loading(&session.status_report()))
                    }
                    ResidentOutcome::Disabled => Err(McpError::invalid_params(
                        "diagnostics 'file' is only available in the workspace profile",
                        None,
                    )),
                    ResidentOutcome::Failed(msg) => match session.resident_failure(&msg) {
                        FailureAnswer::Failed { reason, data } => Err(McpError::internal_error(
                            format!("diagnostics database: {reason}"),
                            Some(data),
                        )),
                        FailureAnswer::Moved(report) => Ok(tools::diagnostics::loading(&report)),
                    },
                }
            },
            move || tools::diagnostics::loading(&retry_diag.status_report()),
        )
        .await
    }

    /// The `diagnostics snippet` action: findings for BSL text that is not a file, analysed
    /// inside a host module overlaid in memory for the duration of the call.
    async fn diagnostics_snippet(
        &self,
        profile: McpProfile,
        p: DiagnosticsParams,
        ct: tokio_util::sync::CancellationToken,
        caller: tasks::TaskCapable,
    ) -> Result<CallToolResponse, McpError> {
        use tools::diagnostics::snippet::{CodeKind, Environment, SnippetFilters, SnippetRequest};
        use tools::diagnostics::{parse_detail, parse_min_severity};

        let invalid = |e: String| McpError::invalid_params(e, None);
        let code = require(p.code, "code", "snippet")?;
        let request = SnippetRequest::new(
            code,
            CodeKind::parse(p.code_kind.as_deref()).map_err(invalid)?,
            Environment::parse(p.environment.as_deref()).map_err(invalid)?,
            p.known_variables,
            p.path,
            p.root_id,
        )
        .map_err(invalid)?
        .with_search_hint(matches!(profile, McpProfile::Workspace));
        tools::diagnostics::validate_codes(&p.codes).map_err(invalid)?;
        let filters = SnippetFilters {
            min_severity: parse_min_severity(p.min_severity.as_deref()).map_err(invalid)?,
            codes: p.codes,
            max_findings: p.max_findings.unwrap_or(tools::diagnostics::DEFAULT_MAX_FINDINGS),
            max_output_tokens: p.max_output_tokens,
            detailed: parse_detail(p.detail.as_deref()).map_err(invalid)?,
        };

        let diag = self.state.diagnostics().clone();
        let graph = self.state.graph().clone();
        diag.ensure_loading();
        let retry_diag = diag.clone();
        tasks::resident_response(
            self,
            caller,
            "diagnostics snippet",
            ct,
            move |session| {
                use crate::diagnostics_state::ResidentOutcome;
                let max_output_tokens = filters.max_output_tokens;
                let outcome = session.read_overlaid(
                    |resident, analysis| {
                        tools::diagnostics::snippet::plan(
                            resident,
                            analysis,
                            &request,
                            max_output_tokens,
                        )
                        .map(|(file_id, text, prepared)| (file_id, text, (file_id, prepared)))
                    },
                    |resident, analysis, _generation, (file_id, prepared)| {
                        tools::diagnostics::snippet::findings(
                            resident,
                            analysis,
                            file_id,
                            prepared,
                            &request.code,
                            &filters,
                        )
                    },
                );
                match outcome {
                    ResidentOutcome::Ready((result, completeness), mut freshness) => {
                        freshness.stale |= graph.is_reloading();
                        Ok(tools::diagnostics::snippet_envelope(freshness, completeness, result))
                    }
                    ResidentOutcome::Loading => {
                        Ok(tools::diagnostics::loading(&session.status_report()))
                    }
                    ResidentOutcome::Disabled => Err(McpError::invalid_params(
                        "diagnostics 'snippet' is only available in the workspace profile",
                        None,
                    )),
                    ResidentOutcome::Failed(msg) => match session.resident_failure(&msg) {
                        FailureAnswer::Failed { reason, data } => Err(McpError::internal_error(
                            format!("diagnostics database: {reason}"),
                            Some(data),
                        )),
                        FailureAnswer::Moved(report) => Ok(tools::diagnostics::loading(&report)),
                    },
                }
            },
            move || tools::diagnostics::loading(&retry_diag.status_report()),
        )
        .await
    }

    /// The `diagnostics workspace` action: an opt-in, bounded whole-config sweep that
    /// returns per-code aggregates only (no per-finding detail). The rayon sweep runs
    /// under the resident lock (so no reload mutates the db mid-sweep), which serialises
    /// other diagnostics calls for its duration — acceptable for a capped, opt-in pass.
    ///
    /// `ct` is the rmcp per-request token, cancelled on MCP `notifications/cancelled`
    /// and on transport shutdown; on cancel the call answers immediately with an
    /// error while the sweep's per-worker salsa tokens unwind it early, releasing
    /// the resident lock instead of silently running to completion for minutes.
    async fn diagnostics_workspace(
        &self,
        p: DiagnosticsParams,
        ct: tokio_util::sync::CancellationToken,
        caller: tasks::TaskCapable,
    ) -> Result<CallToolResponse, McpError> {
        use crate::diagnostics_state::{ResidentOutcome, SweepOptions};
        use tools::diagnostics::{
            parse_min_severity, DEFAULT_MAX_SWEEP_FILES, MAX_SWEEP_FILES_CEILING,
        };

        let diag = self.state.diagnostics().clone();
        let graph = self.state.graph().clone();
        // Kicks the lazy build only: branching on the lifecycle here would answer before
        // the cancellation token is consulted, and a cancelled call would be handed a
        // `loading` body. The read renders every outcome, `loading` included.
        diag.ensure_loading();

        let min_severity = parse_min_severity(p.min_severity.as_deref())
            .map_err(|e| McpError::invalid_params(e, None))?;
        tools::diagnostics::validate_codes(&p.codes)
            .map_err(|e| McpError::invalid_params(e, None))?;
        let max_output_tokens = p.max_output_tokens;
        let opts = SweepOptions {
            min_severity,
            codes: p.codes,
            // Clamp to the ceiling: the sweep holds the resident lock throughout, so an
            // unbounded request would stall every other diagnostics call. A larger
            // config surfaces as `truncated` with the true `files_total`.
            max_files: p.max_files.unwrap_or(DEFAULT_MAX_SWEEP_FILES).min(MAX_SWEEP_FILES_CEILING),
        };

        // The sweep fans out to rayon, and each worker queries its OWN db clone with its
        // own salsa token. Those tokens register in the request's registry — the same one
        // the door uses for the request's handle — so one cancel reaches the request and
        // every worker it spawned. Only clones are ever cancelled: the master handle and
        // concurrent calls stay untouched.
        let started = std::time::Instant::now();
        let retry_diag = diag.clone();
        let response_graph = graph.clone();
        tasks::resident_response(
            self,
            caller,
            "diagnostics workspace",
            ct,
            move |session| {
                let sweep_cancel = std::sync::Arc::clone(session.cancel());
                let outcome = session.read_fanout(|resident, generation| {
                    // Cloned, not borrowed: the sweep trims the resident's caches as it
                    // goes, so it needs the resident mutably for its whole duration.
                    let config = resident.config().clone();
                    let sweep = resident.workspace_aggregates(&config, &opts, &sweep_cancel);
                    if sweep.cancelled {
                        tracing::info!(
                            tool = "diagnostics",
                            action = "workspace",
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            files_processed = sweep.files_swept,
                            files_total = sweep.files_total,
                            "MCP call cancelled, sweep unwound early"
                        );
                    }
                    tools::diagnostics::workspace_findings(&sweep, generation, max_output_tokens)
                });
                match outcome {
                    ResidentOutcome::Ready((result, completeness), mut freshness) => {
                        freshness.stale |= response_graph.is_reloading();
                        Ok(tools::diagnostics::envelope(freshness, completeness, result))
                    }
                    ResidentOutcome::Loading => {
                        Ok(tools::diagnostics::loading(&session.status_report()))
                    }
                    ResidentOutcome::Disabled => Err(McpError::invalid_params(
                        "diagnostics 'workspace' is only available in the workspace profile",
                        None,
                    )),
                    ResidentOutcome::Failed(msg) => match session.resident_failure(&msg) {
                        FailureAnswer::Failed { reason, data } => Err(McpError::internal_error(
                            format!("diagnostics database: {reason}"),
                            Some(data),
                        )),
                        FailureAnswer::Moved(report) => Ok(tools::diagnostics::loading(&report)),
                    },
                }
            },
            move || tools::diagnostics::loading(&retry_diag.status_report()),
        )
        .await
    }

    /// The map of ONE `.bsl` file: its `#Область` tree, the procedures, functions and module
    /// variables it declares, each with its export flag, compilation directives, parameters
    /// (with `Знач` and default values) and 0-based UTF-16 ranges. Method BODIES are never
    /// returned — read the file for those, or ask `search`; the regions inside them are listed in
    /// `body_regions`. Use it to get to know a module or to find a declaration. Params: `path`
    /// (required) with optional `root_id` naming the source root it is spelled against, `mode`
    /// (`full` | `regions` — the region skeleton alone, for a big module), `max_output_tokens`.
    /// Answers from one parse of that file: no index is built, nothing is ever `loading`, and
    /// the answer is the same whether or not the workspace has been analysed.
    #[tool(name = "outline", annotations(read_only_hint = true))]
    async fn outline(&self, params: Parameters<OutlineParams>) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let Some(workspace_root) = self.state.workspace_root().cloned() else {
            return Err(McpError::invalid_params(
                "`outline` is only available in the workspace profile",
                None,
            ));
        };
        let mode = tools::outline::parse_mode(p.mode.as_deref())
            .map_err(|e| McpError::invalid_params(e, None))?;
        let max_output_tokens =
            p.max_output_tokens.unwrap_or(tools::response::DEFAULT_OUTPUT_BUDGET_TOKENS);
        let path = std::path::PathBuf::from(p.path);

        // Off the async executor: parsing a 1 MB module takes tens of milliseconds, and the
        // whole answer is one such parse.
        let view = self.state.diagnostics().worktree.clone();
        // Syntax reads a file through the pinned opener, independently of
        // the session seed. Only a real disk transaction excludes it.
        let disk_gate = view
            .as_ref()
            .map_or_else(|| self.state.diagnostics().disk_gate.clone(), |view| view.syntax_gate());
        tokio::task::spawn_blocking(move || {
            let _disk_read = disk_gate.try_read().map_err(|error| {
                McpError::internal_error(
                    error.to_string(),
                    Some(serde_json::json!({"retry": !disk_gate.recovery_required()})),
                )
            })?;
            // Built per call, from the project alone. Milliseconds on real configurations, and
            // caching it would mean a second lifecycle to invalidate beside the resident's.
            let project = match &view {
                Some(view) => view.project().clone(),
                None => crate::project::at(&workspace_root).map_err(|e| {
                    McpError::internal_error(format!("workspace project failed to load: {e}"), None)
                })?,
            };
            let (roots, _rejected) = crate::project::workspace_roots(&project, &[]);
            tools::outline::answer(
                &roots,
                &workspace_root,
                p.root_id.as_deref(),
                &path,
                mode,
                max_output_tokens,
                view.as_deref(),
            )
        })
        .await
        .map_err(|e| McpError::internal_error(format!("Task error: {e}"), None))?
    }

    /// Make this server stop reading the workspace sources while an external tool rewrites
    /// them in bulk (a Designer configuration dump fails with a sharing violation on every file
    /// the server holds open). Actions: `pause` — stay away for `seconds` (default 120, at
    /// most 1800; a repeat call renews the deadline); `resume` — read again now, re-reading
    /// what changed meanwhile; `status` — whether a pause is in force and until when. The same
    /// switch is the file `<workspace>/.bsl-analyzer/watch-paused` (content: deadline in epoch
    /// seconds; empty = two minutes from the file's mtime), for a build step that cannot reach
    /// this tool. A pause ends by itself at its deadline. While paused, answers that need a
    /// fresh read of the sources wait for the end of the pause.
    #[tool(name = "source_pause")]
    async fn source_pause(
        &self,
        params: Parameters<SourcePauseParams>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let Some(workspace_root) = self.state.workspace_root().cloned() else {
            return Err(McpError::invalid_params(
                "`source_pause` is only available in the workspace profile",
                None,
            ));
        };
        let answered = tools::source_pause::answer(&workspace_root, &p.action, p.seconds);
        if answered.is_ok() {
            if let Some(wait) = tools::source_pause::settle_after(&p.action) {
                tokio::time::sleep(wait).await;
                // The answer reaches the client only now: report the pause state at this
                // moment, not the state captured before the settle wait.
                return tools::source_pause::answer(&workspace_root, "status", None);
            }
        }
        answered
    }
}

/// One rendering of a resident call's outcome, so no tool invents its own.
///
/// `retry` builds that tool's own retry envelope: it is what a caller gets when a WRITER
/// cut the call short, which is not the client's cancellation and must not be reported as
/// one. Everything else is the same sentence for every tool — the contract says the server
/// has one behaviour at cancellation, and one behaviour is easiest to keep by having one
/// place that spells it.
fn cancellable_answer(
    outcome: crate::diagnostics_state::CallOutcome<Result<CallToolResult, McpError>>,
    tool: &'static str,
    started: std::time::Instant,
    retry: impl FnOnce() -> CallToolResult,
) -> Result<CallToolResult, McpError> {
    use crate::diagnostics_state::CallOutcome;
    match outcome {
        CallOutcome::Ready(answer) => answer,
        CallOutcome::Cancelled => {
            tracing::info!(
                tool,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "MCP call cancelled, answer abandoned"
            );
            Err(McpError::internal_error("request cancelled", None))
        }
        CallOutcome::Superseded => Ok(retry()),
        CallOutcome::Frozen(reason) => Err(McpError::internal_error(reason, None)),
        CallOutcome::Panicked => Err(McpError::internal_error("internal handler panic", None)),
    }
}

#[tool_router(router = lite_tool_router)]
impl McpServer {
    /// Lite diagnostics: the selected file or snippet only, with the lite action surface.
    #[tool(
        name = "diagnostics",
        input_schema = lite_diagnostics_input_schema(),
        output_schema = rmcp::handler::server::tool::schema_for_type::<
            tools::diagnostics::DiagnosticsResponseSchema,
        >(),
        annotations(read_only_hint = true)
    )]
    async fn lite_diagnostics(
        &self,
        params: Parameters<serde_json::Value>,
        ct: tokio_util::sync::CancellationToken,
        caller: tasks::TaskCapable,
    ) -> Result<CallToolResponse, McpError> {
        let raw = params.0;
        let object = raw.as_object().ok_or_else(|| {
            McpError::invalid_params("diagnostics params must be an object", None)
        })?;
        if object.contains_key("max_files") {
            return Err(McpError::invalid_params(
                "`max_files` is not accepted by the lite profile",
                None,
            ));
        }
        let action = match object.get("action") {
            Some(serde_json::Value::String(action)) => action.clone(),
            Some(other) => {
                let error = serde_json::from_value::<String>(other.clone())
                    .expect_err("a non-string value cannot deserialize as String");
                return Err(McpError::invalid_params(error.to_string(), None));
            }
            None => return Err(McpError::invalid_params("missing field `action`", None)),
        };
        if !contract::declares_action(McpProfile::Lite, "diagnostics", &action) {
            return Err(contract::unknown_action(McpProfile::Lite, "diagnostics", &action));
        }
        let p: DiagnosticsParams = serde_json::from_value(raw).map_err(|e| {
            let message = e
                .to_string()
                .replace("`max_files`, ", "")
                .replace(", `max_files`", "")
                .replace("`max_files`", "");
            McpError::invalid_params(message, None)
        })?;
        self.dispatch_diagnostics(McpProfile::Lite, p, ct, caller).await
    }

    /// Lite search: platform documentation only, with the lite response projection.
    #[tool(
        name = "search",
        input_schema = rmcp::handler::server::common::schema_for_input::<ReferenceSearchParams>()
            .unwrap_or_else(|e| panic!("Invalid input schema for `ReferenceSearchParams`: {e}")),
        output_schema = tools::search::lite_search_output_schema(),
        annotations(read_only_hint = true)
    )]
    async fn lite_search(
        &self,
        params: Parameters<serde_json::Value>,
        ct: tokio_util::sync::CancellationToken,
    ) -> Result<CallToolResult, McpError> {
        let params: ReferenceSearchParams = serde_json::from_value(params.0)
            .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
        self.reference_search_dispatch(params, ct).await
    }
}

#[tool_router(router = reference_tool_router)]
impl McpServer {
    /// Search the platform reference documentation index (not project code). Use to find
    /// platform API documentation by keyword or meaning. For project code search use the
    /// workspace profile's `search`; for one platform member's signature use `syntax_help`.
    /// Actions: `find_docs` / `search_docs` — doc search (`query` required; `limit` default 10,
    /// max 50); `list_platform` — exact built-in entity listing; `status` — index readiness.
    /// While the index warms up a doc search returns a retry
    /// envelope. Hits arrive twice: a listing for people in the text block, and the same hits
    /// in `structuredContent` — `{schema_version, hits: [{rank, score, path, line_start,
    /// line_end, symbol, kind, snippet, snippet_truncated_lines}], shown, total,
    /// budget_exhausted?}`. Read the structured form: it is the versioned contract, whereas the
    /// text layout may be reformatted in any release. `score` is the ranker's own number —
    /// comparable within one response, meaningless across searches or backends.
    #[tool(
        name = "search",
        output_schema = tools::search::reference_search_output_schema(),
        annotations(read_only_hint = true)
    )]
    async fn reference_search(
        &self,
        params: Parameters<ReferenceSearchParams>,
        ct: tokio_util::sync::CancellationToken,
    ) -> Result<CallToolResult, McpError> {
        self.reference_search_dispatch(params.0, ct).await
    }

    async fn reference_search_dispatch(
        &self,
        params: ReferenceSearchParams,
        ct: tokio_util::sync::CancellationToken,
    ) -> Result<CallToolResult, McpError> {
        let started = std::time::Instant::now();
        let command = SearchCommand::from(params);
        let budget = indexed_search_budget(&command);
        if budget.is_some() && ct.is_cancelled() {
            return Err(McpError::internal_error("request cancelled", None));
        }
        let response = match command {
            SearchCommand::Status => {
                let engine = self.state.search_engine().clone();
                let progress = self.state.index_progress().clone();
                let semantic_runtime = self.state.reference_semantic_runtime();
                let baseline = self.state.baseline_view();
                // The reference/shared path runs no overlay warmup, so its state is always
                // `Pending`; the Summary block words this profile as a reference docs index.
                let overlay_warmup = crate::state::OverlayWarmupState::Pending;
                // Reference and lite run their own lifecycle, not the workspace init flag.
                let initialization = tools::search::index_initialization(&self.state, self.profile);
                let profile = self.profile;
                tokio::task::spawn_blocking(move || {
                    tools::search::search_status(
                        profile,
                        &engine,
                        &progress,
                        &semantic_runtime,
                        WorkspaceSearchMode::SqliteLocal,
                        overlay_warmup,
                        baseline.configured,
                        baseline.external,
                        baseline.pending,
                        initialization,
                    )
                })
                .await
                .map_err(|e| McpError::internal_error(format!("Task error: {e}"), None))?
            }
            command @ (SearchCommand::FindDocs { .. } | SearchCommand::SearchDocs { .. }) => {
                let semantic_runtime = self.state.reference_semantic_runtime();
                let semantic_failure =
                    semantic_runtime.lock().ok().and_then(|state| state.embedding_failure());
                if let crate::state::ReferenceSearchLifecycle::Failed { message, reason_code } =
                    self.state.reference_lifecycle()
                {
                    if let Some(failure) = semantic_failure {
                        return Err(tools::search::embedding_mcp_error(failure));
                    }
                    let failure = if matches!(self.profile, McpProfile::Lite) {
                        format!("lite platform help initialization failed: {message}")
                    } else {
                        format!("reference search initialization failed: {message}")
                    };
                    return Err(McpError::internal_error(
                        failure,
                        Some(serde_json::json!({"reasonCode": reason_code})),
                    ));
                }
                let semantic = matches!(&command, SearchCommand::SearchDocs { .. });
                let (query, limit, _max_output_tokens) = match command {
                    SearchCommand::FindDocs { query, limit, max_output_tokens }
                    | SearchCommand::SearchDocs { query, limit, max_output_tokens } => {
                        (query, limit, max_output_tokens)
                    }
                    _ => unreachable!(),
                };
                let limit = limit.unwrap_or(10).min(50);
                let max_output_tokens = usize::MAX;
                let engine = self.state.search_engine().clone();
                let platform = self.state.platform();
                let baseline = self.state.baseline_view();
                let configured_baseline = baseline.configured;
                let external_baseline = baseline.external;
                let outcome = tools::search::search_call(ct, move |cancel| {
                    let semantic_failure =
                        semantic_runtime.lock().ok().and_then(|state| state.embedding_failure());
                    if semantic {
                        tools::search::search_docs_with_runtime(
                            platform,
                            &engine,
                            cancel,
                            semantic_failure,
                            Some(&semantic_runtime),
                            configured_baseline.as_ref(),
                            external_baseline,
                            &query,
                            limit,
                            max_output_tokens,
                        )
                    } else {
                        tools::search::find_docs_with_runtime(
                            platform,
                            &engine,
                            cancel,
                            semantic_failure,
                            Some(&semantic_runtime),
                            configured_baseline.as_ref(),
                            external_baseline,
                            &query,
                            limit,
                            max_output_tokens,
                        )
                    }
                })
                .await;
                let action = if semantic { "search_docs" } else { "find_docs" };
                cancellable_answer(outcome, "search", started, || {
                    tools::search::docs_not_ready(action)
                })
            }
            SearchCommand::ListPlatform(params) => {
                let max_output_tokens = params
                    .max_output_tokens
                    .unwrap_or(tools::response::DEFAULT_OUTPUT_BUDGET_TOKENS);
                let platform = self.state.platform();
                tokio::task::spawn_blocking(move || {
                    tools::platform::list_platform(
                        platform,
                        params.kind,
                        params.name.as_deref(),
                        max_output_tokens,
                    )
                })
                .await
                .map_err(|e| McpError::internal_error(format!("Task error: {e}"), None))?
            }
            SearchCommand::SearchCode(_) => unreachable!("reference schema excludes search_code"),
        }?;
        let indexing = self.state.reference_indexing();
        finish_indexed_search(response, indexing, budget, self.state.graph().is_reloading())
    }

    /// Ask the ITS expert-help knowledge base a natural-language question about the 1C platform
    /// and development standards. Use for conceptual "how / why" questions. For one member's
    /// signature use `syntax_help`; for doc keyword search use `search`. Params: `question`
    /// (required), optional `max_output_tokens` bounding a long answer.
    #[tool(name = "its_help", annotations(read_only_hint = true))]
    async fn its_help(
        &self,
        params: Parameters<ItsHelpParams>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        tools::its_help::its_help(
            &p.question,
            p.max_output_tokens.unwrap_or(tools::response::DEFAULT_OUTPUT_BUDGET_TOKENS),
        )
        .await
    }
}

#[tool_router(router = shared_tool_router)]
impl McpServer {
    /// Look up one platform member's reference card — signature, parameters, and description —
    /// from the built-in platform data. Available in both profiles. Use `name` with optional
    /// `type_name` for the legacy lookup, or the mutually exclusive `reference_id` returned by
    /// `search(action="list_platform")` for an exact entity.
    #[tool(
        name = "syntax_help",
        input_schema = rmcp::handler::server::common::schema_for_input::<SyntaxHelpParams>()
            .unwrap_or_else(|e| panic!("Invalid input schema for `SyntaxHelpParams`: {e}")),
        output_schema = tools::platform::syntax_help_output_schema(),
        annotations(read_only_hint = true)
    )]
    async fn syntax_help(
        &self,
        params: Parameters<serde_json::Value>,
    ) -> Result<CallToolResult, McpError> {
        if matches!(self.profile, McpProfile::Lite) {
            if let Some(object) = params.0.as_object() {
                const ALLOWED: [&str; 4] =
                    ["name", "type_name", "reference_id", "max_output_tokens"];
                if let Some(field) = object.keys().find(|key| !ALLOWED.contains(&key.as_str())) {
                    return Err(McpError::invalid_params(format!("unknown field `{field}`"), None));
                }
            }
        }
        let params: SyntaxHelpParams = serde_json::from_value(params.0)
            .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
        let platform = self.state.platform();
        match params {
            SyntaxHelpParams::ByName(p) => tools::platform::bsl_syntax_help(
                platform,
                &p.name,
                p.type_name.as_deref(),
                p.max_output_tokens.unwrap_or(tools::response::DEFAULT_OUTPUT_BUDGET_TOKENS),
            ),
            SyntaxHelpParams::ByReferenceId(p) => {
                let max_output_tokens =
                    p.max_output_tokens.unwrap_or(tools::response::DEFAULT_OUTPUT_BUDGET_TOKENS);
                tokio::task::spawn_blocking(move || {
                    tools::platform::bsl_syntax_help_by_reference_id(
                        platform,
                        &p.reference_id,
                        max_output_tokens,
                    )
                })
                .await
                .map_err(|e| McpError::internal_error(format!("Task error: {e}"), None))?
            }
        }
    }
}

/// The routing prose a client is handed at `initialize`. It names the tools of the
/// profile's default surface; an opt-in tool must never appear here, or a client would be
/// told to reach for something this process does not serve.
fn profile_instructions(profile: McpProfile) -> &'static str {
    match profile {
        McpProfile::Workspace => {
            "BSL Analyzer workspace MCP server for a 1C:Enterprise (BSL) configuration. \
             Route by task (each tool's own description carries the full contract):\n\
             - find code by meaning or unknown name → `search`;\n\
             - who-calls-whom / change impact → `graph` (durable ids; start at overview);\n\
             - one symbol's kind/signature/type/doc/definition/usages by name → `symbol_info`;\n\
             - one file's map (regions, declarations, parameters) → `outline`;\n\
             - analyzer findings (unreachable, type mismatch, unresolved) → `diagnostics` \
             (start at catalog to learn the codes);\n\
             - metadata objects / structure / forms → `metadata`;\n\
             - SDBL query validate/run → `query`; run/check BSL code → `execute`;\n\
             - one platform member's signature by name or `reference_id` → `syntax_help`;\n\
             - platform docs → `search` (`find_docs` by keyword, `search_docs` by meaning, \
             `list_platform` for the catalog);\n\
             - an external tool is about to rewrite the sources in bulk → `source_pause`;\n\
             - live infobase runtime events → `event_log`; live debugger session → `debug`.\n\
             Tools whose data is built lazily (metadata, graph, diagnostics, search) return a \
             retry envelope while indexing rather than an error; every response is bounded \
             by `max_output_tokens` (and, where one exists, the action's own count cap) — \
             JSON tools (graph, diagnostics, event_log) flag `budget_exhausted` with a \
             `budget_hint`, text tools (search, metadata, query, execute, debug) append a \
             truncation note. When a count cap fired too, the hint says so: raising \
             `max_output_tokens` alone will not return more."
        }
        McpProfile::Reference => {
            "BSL Analyzer reference MCP server for the 1C platform (no project code). \
             Route by task (each tool's own description carries the full contract):\n\
             - one platform member's signature by name → `syntax_help`;\n\
             - platform docs by keyword or meaning → `search`;\n\
             - conceptual how/why question on the platform or standards → `its_help`.\n\
             Tools: search, syntax_help, its_help. Every response is bounded by \
             `max_output_tokens`; a truncated one appends a continuation note."
        }
        McpProfile::Lite => {
            "BSL Analyzer lite MCP server: direct stdio, file-only diagnostics for a selected \
             project path or snippet, and platform help for the configured project. \
             Tools:\n\
             - `diagnostics` — `catalog`, `schema`, `status`, `file` (path required), \
               `snippet` (code required); one selected file or snippet per call;\n\
             - `search` — `find_docs`, `search_docs` (query required), `status`, `list_platform`;\n\
             - `syntax_help` — one platform member by name or reference_id.\n\
             No project code index, graph or workspace sweep is built or served. \
             `bsl-analyzer://platform-help` reports the loaded help provenance."
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for McpServer {
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let read = worktree::request_view(&self.state, &request)?;
        let call = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        let answer = self.tool_router.call(call).await;
        // A negative lookup is as generation-dependent as a positive one.
        match read {
            Some(read) => read.finish(answer),
            None => answer,
        }
    }

    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default();
        info.instructions = Some(profile_instructions(self.profile).into());
        let mut capabilities = ServerCapabilities::builder().enable_tools().enable_resources();
        // Declared only where it is served: without the declaration the dispatcher answers
        // `tasks/get` with `-32601`, and with it a client would read a promise of a branch
        // this build does not take. The handshake is thus the one place a caller learns
        // which of the two answers it can expect.
        if tasks::enabled() {
            capabilities = capabilities.enable_tasks();
        }
        let mut built = capabilities.build();
        built.logging = Some(rmcp::model::JsonObject::new());
        info.capabilities = built;
        // NOT `Implementation::from_build_env()`: that macro expands inside rmcp, so it
        // reports rmcp's own name and version — a consumer reading `serverInfo` to learn
        // which analyzer build it is talking to gets the transport library instead.
        info.server_info =
            rmcp::model::Implementation::new("bsl-analyzer", env!("CARGO_PKG_VERSION"));
        info
    }

    #[allow(
        deprecated,
        reason = "SEP-2577 deprecates the method; the declared logging capability needs it"
    )]
    async fn set_level(
        &self,
        _request: rmcp::model::SetLevelRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), rmcp::model::ErrorData> {
        Ok(())
    }

    /// The contract declaration is served as a resource rather than a tool on purpose: it
    /// is for feature detection by consumers, not work an agent does, and a tool would
    /// spend description tokens in every session to say so.
    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let mut resources = vec![Resource::new(contract::CONTRACT_URI, "contract")
            .with_title("Tool and CLI contract")
            .with_description(
                "Machine-readable declaration of this build's surfaces: MCP tools with their \
                 actions and parameters, the CLI commands and flags, and a contract version \
                 separate from the build version.",
            )
            .with_mime_type("application/json")];
        if matches!(self.profile, McpProfile::Lite) {
            resources.push(
                Resource::new(PLATFORM_HELP_URI, "platform-help")
                    .with_title("Loaded platform help provenance")
                    .with_description(
                        "The active platform help source, version, location, digest and any \
                         degradation reason for this process.",
                    )
                    .with_mime_type("application/json"),
            );
        }
        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        if request.uri == contract::CONTRACT_URI {
            let document = if self.state.diagnostics().worktree.is_some() {
                contract::worktree_document()
            } else {
                contract::document()
            };
            let body = serde_json::to_string_pretty(&document).map_err(|e| {
                McpError::internal_error(format!("contract serialization: {e}"), None)
            })?;
            return Ok(ReadResourceResult::new(vec![ResourceContents::text(
                body,
                contract::CONTRACT_URI,
            )
            .with_mime_type("application/json")])
            .into());
        }
        if request.uri == PLATFORM_HELP_URI && matches!(self.profile, McpProfile::Lite) {
            let platform = self.state.platform();
            let origin = platform.help_origin();
            let body = serde_json::to_string_pretty(&serde_json::json!({
                "source": origin.map(|origin| origin.source.as_str()),
                "version": origin.and_then(|origin| origin.platform_version.as_deref()),
                "path": origin.and_then(|origin| origin.location.as_deref()),
                "digest": origin.and_then(|origin| origin.digest.as_deref()),
                "reason": platform.help_missing_reason(),
            }))
            .map_err(|e| {
                McpError::internal_error(format!("platform-help serialization: {e}"), None)
            })?;
            return Ok(ReadResourceResult::new(vec![ResourceContents::text(
                body,
                PLATFORM_HELP_URI,
            )
            .with_mime_type("application/json")])
            .into());
        }
        Err(McpError::resource_not_found(format!("Unknown resource '{}'", request.uri), None))
    }

    /// The three task methods are pass-throughs on purpose: the registry is the only owner
    /// of a handle's state, and a second place deciding what a status means is a second
    /// place to get it wrong. The dispatcher has already refused a caller that did not
    /// declare the extension before any of them is reached.
    async fn get_task(
        &self,
        request: rmcp::model::GetTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::GetTaskResult, McpError> {
        Ok(rmcp::model::GetTaskResult::new(self.state.tasks().get_task(&request.task_id)?))
    }

    async fn update_task(
        &self,
        request: rmcp::model::UpdateTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        self.state.tasks().update_task(&request.task_id, request.input_responses)
    }

    async fn cancel_task(
        &self,
        request: rmcp::model::CancelTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        self.state.tasks().cancel_task(&request.task_id)
    }
}

#[cfg(test)]
mod session_config_tests {
    use super::*;

    #[test]
    fn sessions_keep_native_context_and_tool_gates_separate() {
        let shared = SharedState::shared(bsl_platform::ProcessPlatform::instance());
        let backend = McpServer::new(McpProfile::Workspace, shared.clone());

        let mut first_config = SessionConfig::default();
        first_config.set_onec_client(onec_client::Client::new(
            "http://session-a.invalid",
            "user-a",
            "secret-a",
        ));
        first_config.enable_tool("references");
        let first = backend.for_session(first_config);
        let second = backend.for_session(SessionConfig::default());

        assert!(first.state.onec_client().is_some());
        assert!(second.state.onec_client().is_none());
        assert!(shared.onec_client().is_none());
        assert!(
            !std::sync::Arc::ptr_eq(first.state.debug_session(), second.state.debug_session(),)
        );
        assert!(first.tool_router.list_all().iter().any(|tool| tool.name == "references"));
        assert!(!second.tool_router.list_all().iter().any(|tool| tool.name == "references"));
        assert!(
            std::sync::Arc::ptr_eq(first.state.search_engine(), second.state.search_engine(),),
            "session contexts share disk/search backend resources"
        );
    }

    #[test]
    fn dropping_one_workspace_handle_keeps_other_leases_attached() {
        use std::sync::atomic::Ordering;

        let state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
        let diagnostics = state.diagnostics().clone();
        let first = state.workspace_handle();
        let second = state.workspace_handle();
        assert_eq!(diagnostics.active_workspace_handles.load(Ordering::Acquire), 2);

        drop(first);
        assert_eq!(diagnostics.active_workspace_handles.load(Ordering::Acquire), 1);
        drop(second);
        assert_eq!(diagnostics.active_workspace_handles.load(Ordering::Acquire), 0);

        // Handle detach is session-local; it does not call SharedState::shutdown.
        assert!(matches!(
            state.diagnostics().status(),
            crate::diagnostics_state::DiagnosticsStatus::Disabled
        ));
    }
}

#[cfg(test)]
mod surface_guards {
    use super::*;

    #[tokio::test]
    async fn metadata_source_only_actions_refuse_infobase_mode_before_selecting_connection() {
        let server = McpServer::new(
            McpProfile::Workspace,
            SharedState::shared(bsl_platform::ProcessPlatform::instance()),
        );
        for action in ["info", "form", "template"] {
            for (mode, connection) in [("infobase", None), ("auto", Some("absent"))] {
                let params = serde_json::from_value::<MetadataParams>(
                    serde_json::json!({"action":action,"mode":mode,"connection":connection}),
                )
                .unwrap();
                let error = server
                    .metadata(
                        Parameters(params),
                        tokio_util::sync::CancellationToken::new(),
                        tasks::TaskCapable(false),
                    )
                    .await
                    .unwrap_err();
                assert_eq!(error.code.0, -32602);
                assert!(
                    error.message.contains(&format!(
                        "Metadata action '{action}' is unavailable in infobase mode"
                    )),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn metadata_schema_describes_source_only_info_and_exact_account_code() {
        let schema = tool_input_schema(McpProfile::Workspace, "metadata");
        assert!(schema["properties"]["action"]["description"]
            .as_str()
            .unwrap()
            .contains("info (source only)"));
        assert!(schema["properties"]["predefined_code"]["description"]
            .as_str()
            .unwrap()
            .contains("exact predefined account code"));
        assert!(schema["properties"]["root_id"]["description"]
            .as_str()
            .unwrap()
            .contains("ChartOfAccounts"));
    }

    fn tool_input_schema(profile: McpProfile, name: &str) -> serde_json::Value {
        let router = McpServer::gated_router(profile, &ToolGate::for_launch(profile, &[]));
        let tools = router.list_all();
        let tool = tools
            .iter()
            .find(|tool| tool.name == name)
            .unwrap_or_else(|| panic!("{name} is not served by {}", profile.as_str()));
        serde_json::Value::Object(tool.input_schema.as_ref().clone())
    }

    /// A hint is a call the reader repeats as written, so the tool and the action it names are
    /// checked against what the server publishes.
    #[test]
    fn debug_hints_name_a_published_tool_and_its_action() {
        use tools::debug::{EMPTY_MODULE_INDEX, NO_SESSION_TO_BREAK_IN, SESSION_ALREADY_ACTIVE};

        for (hint, action) in [
            (SESSION_ALREADY_ACTIVE, "disconnect"),
            (NO_SESSION_TO_BREAK_IN, "attach"),
            (EMPTY_MODULE_INDEX, "attach"),
        ] {
            let (tool, rest) = hint
                .split_once('`')
                .and_then(|(_, rest)| rest.split_once('`'))
                .unwrap_or_else(|| panic!("no tool is named in {hint:?}"));
            let _ = tool_input_schema(McpProfile::Workspace, tool);
            assert!(rest.contains(&format!("action=\"{action}\"")), "{hint:?}");
            assert!(
                contract::declares_action(McpProfile::Workspace, tool, action),
                "{tool} does not declare action {action:?}"
            );
        }

        let refused = tools::debug::debug_set_breakpoint(&Default::default(), "М", 1, None);
        assert_eq!(refused.unwrap_err().message, NO_SESSION_TO_BREAK_IN);
    }

    fn tool_output_schema(profile: McpProfile, name: &str) -> serde_json::Value {
        let router = McpServer::gated_router(profile, &ToolGate::for_launch(profile, &[]));
        let tool = router
            .list_all()
            .iter()
            .find(|tool| tool.name == name)
            .unwrap_or_else(|| panic!("{name} is not served by {}", profile.as_str()))
            .clone();
        serde_json::Value::Object(
            tool.output_schema.expect("published outputSchema").as_ref().clone(),
        )
    }

    fn string_values<'a>(value: &'a serde_json::Value, key: &str, out: &mut Vec<&'a str>) {
        match value {
            serde_json::Value::Object(object) => {
                if let Some(value) = object.get(key).and_then(serde_json::Value::as_str) {
                    out.push(value);
                }
                for value in object.values() {
                    string_values(value, key, out);
                }
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    string_values(value, key, out);
                }
            }
            _ => {}
        }
    }

    /// Every string value a published discriminator may take.
    ///
    /// A single-variant vocabulary is rendered as a `const` and a multi-variant one as an
    /// `enum` array, which is a rendering detail, not a difference in contract — a guard
    /// that read only `const` would call a WIDENED vocabulary missing, and the widening is
    /// exactly what it has to see.
    fn discriminator_values<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a str>) {
        string_values(value, "const", out);
        enum_values(value, out);
    }

    fn enum_values<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a str>) {
        match value {
            serde_json::Value::Object(object) => {
                if let Some(values) = object.get("enum").and_then(serde_json::Value::as_array) {
                    out.extend(values.iter().filter_map(serde_json::Value::as_str));
                }
                for value in object.values() {
                    enum_values(value, out);
                }
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    enum_values(value, out);
                }
            }
            _ => {}
        }
    }

    fn array_for_key<'a>(
        value: &'a serde_json::Value,
        key: &str,
    ) -> Option<&'a Vec<serde_json::Value>> {
        match value {
            serde_json::Value::Object(object) => object
                .get(key)
                .and_then(serde_json::Value::as_array)
                .or_else(|| object.values().find_map(|value| array_for_key(value, key))),
            serde_json::Value::Array(values) => {
                values.iter().find_map(|value| array_for_key(value, key))
            }
            _ => None,
        }
    }

    fn required_sets<'a>(value: &'a serde_json::Value, out: &mut Vec<Vec<&'a str>>) {
        match value {
            serde_json::Value::Object(object) => {
                if let Some(required) = object.get("required").and_then(serde_json::Value::as_array)
                {
                    out.push(required.iter().filter_map(serde_json::Value::as_str).collect());
                }
                for value in object.values() {
                    required_sets(value, out);
                }
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    required_sets(value, out);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn profile_search_inputs_are_tagged_and_reject_unknown_keys() {
        let workspace_schema = tool_input_schema(McpProfile::Workspace, "search");
        let reference_schema = tool_input_schema(McpProfile::Reference, "search");
        assert_eq!(workspace_schema["oneOf"].as_array().map(Vec::len), Some(5));
        assert_eq!(reference_schema["oneOf"].as_array().map(Vec::len), Some(4));

        let mut workspace_actions = Vec::new();
        string_values(&workspace_schema, "const", &mut workspace_actions);
        for action in ["search_code", "status", "list_platform", "find_docs", "search_docs"] {
            assert!(workspace_actions.contains(&action), "missing {action}: {workspace_schema}");
        }
        let mut reference_actions = Vec::new();
        string_values(&reference_schema, "const", &mut reference_actions);
        assert!(!reference_actions.contains(&"search_code"));
        for action in ["status", "list_platform", "find_docs", "search_docs"] {
            assert!(reference_actions.contains(&action), "missing {action}: {reference_schema}");
        }
        assert!(workspace_schema.to_string().contains("\"minLength\":1"));
        for kind in ["type", "method", "property", "constructor", "global_function"] {
            assert!(workspace_schema.to_string().contains(&format!("\"{kind}\"")));
        }

        assert!(serde_json::from_value::<WorkspaceSearchParams>(serde_json::json!({
            "action": "search_code", "query": "x", "future": true
        }))
        .is_err());
        assert!(serde_json::from_value::<ReferenceSearchParams>(serde_json::json!({
            "action": "find_docs", "query": "x", "future": true
        }))
        .is_err());
        assert!(serde_json::from_value::<WorkspaceSearchParams>(serde_json::json!({
            "action": "list_platform", "future": true
        }))
        .is_err());
        assert!(serde_json::from_value::<WorkspaceSearchParams>(serde_json::json!({
            "action": "find_docs", "query": "x", "future": true
        }))
        .is_err());
        assert!(serde_json::from_value::<WorkspaceSearchParams>(serde_json::json!({
            "action": "search_code", "query": ""
        }))
        .is_err());
        assert!(serde_json::from_value::<ReferenceSearchParams>(serde_json::json!({
            "action": "search_code", "query": "x"
        }))
        .is_err());
    }

    #[test]
    fn profile_search_outputs_publish_every_discriminated_branch() {
        let workspace = tool_output_schema(McpProfile::Workspace, "search");
        let reference = tool_output_schema(McpProfile::Reference, "search");
        assert_ne!(workspace, reference, "search_code's own version is the workspace's alone");
        for (profile, schema) in [("workspace", &workspace), ("reference", &reference)] {
            let encoded = schema.to_string();
            for value in [
                "search_code",
                "find_docs",
                "search_docs",
                "list_platform",
                "status",
                "not_ready",
                "ready",
                "loading",
                "busy",
                "failed",
            ] {
                let quoted = format!("\"{value}\"");
                assert!(encoded.contains(&quoted), "{profile} misses {value}: {encoded}");
            }
            assert!(encoded.contains("\"schema_version\""));
        }
        let version_of_hits = |schema: &serde_json::Value, action: &str| {
            let action = format!("#/$defs/{action}");
            let definitions = schema["$defs"].as_object().expect("definitions");
            let hits = definitions.values().find(|definition| {
                let properties = &definition["properties"];
                properties["action"]["$ref"] == action.as_str() && properties.get("hits").is_some()
            });
            hits.expect("a hits branch per action")["properties"]["schema_version"]["$ref"].clone()
        };
        let code = "SearchCodeAction";
        let docs = "FindDocsAction";
        assert_eq!(version_of_hits(&workspace, code), "#/$defs/SearchCodeSchemaVersion");
        assert_eq!(version_of_hits(&workspace, docs), "#/$defs/SearchSchemaVersion");
        assert_eq!(version_of_hits(&reference, code), "#/$defs/SearchSchemaVersion");
        assert_eq!(
            workspace["$defs"]["SearchCodeSchemaVersion"]["enum"],
            serde_json::json!(["10"])
        );
        assert_eq!(reference["$defs"]["SearchSchemaVersion"]["enum"], serde_json::json!(["6"]));
        for profile in [McpProfile::Lite, McpProfile::Reference] {
            let router = McpServer::profile_router(profile);
            let input_schema =
                serde_json::to_string(&router.map["search"].attr.input_schema).unwrap();
            assert!(
                !input_schema.contains("search_code"),
                "{profile:?} search input_schema must not advertise search_code"
            );
        }
    }

    /// The values published for the not-ready envelope's `status` field, read from the node
    /// that field actually IS.
    ///
    /// Named rather than swept: `failed` appearing anywhere in a nested enum is not this
    /// vocabulary, and a guard that reads every `enum` in the document would stay green while
    /// the `status` node lost the value — which is the only thing a consumer branches on.
    fn loading_status_values(schema: &serde_json::Value) -> Vec<String> {
        schema["$defs"]["LoadingStatus"]["enum"]
            .as_array()
            .map(|values| {
                values.iter().filter_map(|value| value.as_str()).map(str::to_owned).collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn symbol_info_output_schema_requires_discriminators_and_member_branches() {
        let schema = tool_output_schema(McpProfile::Workspace, "symbol_info");
        assert_eq!(array_for_key(&schema, "oneOf").map(Vec::len), Some(4), "{schema}");

        let mut constants = Vec::new();
        discriminator_values(&schema, &mut constants);
        for value in ["1", "ok", "not_found", "ambiguous"] {
            assert!(constants.contains(&value), "missing const {value}: {schema}");
        }
        // The readiness verdict is the OTHER `status` this tool serves, and its two values are
        // the whole contract a poller branches on: read off the node itself, not off a sweep.
        assert_eq!(
            loading_status_values(&schema),
            ["loading", "failed"],
            "the not-ready envelope's status vocabulary moved: {schema}",
        );

        let mut required = Vec::new();
        required_sets(&schema, &mut required);
        assert!(required.iter().any(|keys| {
            ["availability", "type", "type_variants"].iter().all(|key| keys.contains(key))
        }));
        assert!(required
            .iter()
            .any(|keys| ["availability", "signature"].iter().all(|key| keys.contains(key))));
    }

    /// Both tools that publish the not-ready envelope into a CLOSED schema must publish the
    /// same two readiness values, each read off its own node: a vocabulary that reached one
    /// tool and not the other is how a consumer's branch list becomes a guess. `references` is
    /// opt-in, so the published surface is read through a launch that enables it.
    #[test]
    fn both_resident_tool_schemas_publish_the_two_readiness_values() {
        let schema_of = |enabled: &[String], name: &str| -> serde_json::Value {
            let router = McpServer::gated_router(
                McpProfile::Workspace,
                &ToolGate::for_launch(McpProfile::Workspace, enabled),
            );
            let tool = router
                .list_all()
                .iter()
                .find(|tool| tool.name == name)
                .unwrap_or_else(|| panic!("{name} is not served by this launch"))
                .clone();
            serde_json::Value::Object(
                tool.output_schema.expect("published outputSchema").as_ref().clone(),
            )
        };

        let symbol_info = schema_of(&[], "symbol_info");
        assert_eq!(
            loading_status_values(&symbol_info),
            ["loading", "failed"],
            "symbol_info: {symbol_info}",
        );
        let references = schema_of(&["references".to_owned()], "references");
        assert_eq!(
            loading_status_values(&references),
            ["loading", "failed"],
            "references: {references}",
        );
    }

    #[test]
    fn syntax_help_input_is_an_xor_with_closed_branches() {
        for profile in [McpProfile::Workspace, McpProfile::Reference, McpProfile::Lite] {
            let schema = tool_input_schema(profile, "syntax_help");
            assert_eq!(array_for_key(&schema, "oneOf").map(Vec::len), Some(2), "{schema}");
            assert!(schema.to_string().contains("reference_id"));
            assert!(schema.to_string().contains("additionalProperties"));
            assert!(schema.to_string().contains("max_output_tokens"));
            let validator = jsonschema::validator_for(&schema).unwrap();
            assert!(validator.is_valid(&serde_json::json!({"name": "Массив"})));
            assert!(
                !validator.is_valid(&serde_json::json!({"name": "Массив", "future": true})),
                "{profile:?}: {schema}"
            );
            assert!(validator.is_valid(&serde_json::json!({"reference_id": "type::x~digest"})));
            assert!(!validator.is_valid(&serde_json::json!({
                "name": "Массив", "reference_id": "type::x~digest"
            })));
            assert!(!validator.is_valid(&serde_json::json!({})));
            assert!(!validator.is_valid(&serde_json::json!({"type_name": "Массив"})));
        }

        assert!(serde_json::from_value::<SyntaxHelpParams>(serde_json::json!({
            "name": "Массив", "future": true
        }))
        .is_err());
        assert!(serde_json::from_value::<SyntaxHelpParams>(serde_json::json!({
            "reference_id": "type::x~digest", "max_output_tokens": 100
        }))
        .is_ok());
        assert!(serde_json::from_value::<SyntaxHelpParams>(serde_json::json!({
            "reference_id": "type::x~digest", "future": true
        }))
        .is_err());
        assert!(serde_json::from_value::<SyntaxHelpParams>(serde_json::json!({
            "name": "Массив", "reference_id": "type::x~digest"
        }))
        .is_err());
        assert!(serde_json::from_value::<SyntaxHelpParams>(serde_json::json!({})).is_err());
        assert!(serde_json::from_value::<SyntaxHelpParams>(serde_json::json!({
            "type_name": "Массив"
        }))
        .is_err());
    }

    #[test]
    fn diagnostics_params_refuse_an_unknown_key_and_name_it_in_the_error() {
        let invented = serde_json::json!({
            "action": "snippet",
            "code": "Процедура Проверка() Экспорт\n\tА = 1;\nКонецПроцедуры",
            "module_kind": "ManagerModule",
            "nonsense_key_12345": "абракадабра"
        });
        let error = serde_json::from_value::<DiagnosticsParams>(invented)
            .err()
            .expect("unknown keys must be refused");
        assert!(error.to_string().contains("module_kind"), "{error}");
        // The refusal also lists the keys that ARE accepted, so a typo is answerable from
        // the error alone, without a round of reading the findings.
        assert!(error.to_string().contains("range_start"), "{error}");
    }

    #[test]
    fn diagnostics_params_refuse_a_misspelled_range_instead_of_sweeping_the_whole_file() {
        let typo = serde_json::json!({
            "action": "file",
            "path": "src/cf/CommonModules/Payments/Ext/Module.bsl",
            "line_start": 470,
            "line_end": 505
        });
        let error = serde_json::from_value::<DiagnosticsParams>(typo)
            .err()
            .expect("a misspelled range must be refused, not ignored");
        // serde names ONE unknown field — the first one in key order, not in call order —
        // so a call carrying several invented keys is answered about one of them. What has
        // to hold is that the refusal names a misspelled key and lists the accepted ones.
        let message = error.to_string();
        assert!(message.contains("line_end") || message.contains("line_start"), "{message}");
        assert!(message.contains("range_start"), "{message}");
        let correct = serde_json::json!({
            "action": "file",
            "path": "src/cf/CommonModules/Payments/Ext/Module.bsl",
            "range_start": 470,
            "range_end": 505
        });
        assert!(serde_json::from_value::<DiagnosticsParams>(correct).is_ok());
    }

    #[test]
    fn diagnostics_params_accept_the_same_request_without_invented_keys() {
        let valid = serde_json::json!({
            "action": "snippet",
            "code": "Процедура Проверка() Экспорт\n\tА = 1;\nКонецПроцедуры"
        });
        assert!(serde_json::from_value::<DiagnosticsParams>(valid).is_ok());
    }

    #[test]
    fn metadata_params_refuse_an_unknown_key_and_accept_the_valid_request() {
        let valid = serde_json::json!({
            "action": "object", "object_type": "Документ", "object_name": "X"
        });
        assert!(serde_json::from_value::<MetadataParams>(valid).is_ok());
        let invented = serde_json::json!({
            "action": "object", "object_type": "Документ", "object_name": "X",
            "nonsense_key_12345": "абракадабра"
        });
        let error = serde_json::from_value::<MetadataParams>(invented)
            .err()
            .expect("unknown keys must be refused");
        assert!(error.to_string().contains("nonsense_key_12345"), "{error}");
    }

    #[test]
    fn search_params_keep_valid_calls_parsing_and_reject_unknown_keys() {
        assert!(serde_json::from_value::<WorkspaceSearchParams>(serde_json::json!({
            "action": "search_code", "query": "needle"
        }))
        .is_ok());
        assert!(serde_json::from_value::<WorkspaceSearchParams>(serde_json::json!({
            "action": "status"
        }))
        .is_ok());
        assert!(serde_json::from_value::<WorkspaceSearchParams>(serde_json::json!({
            "action": "search_code", "query": "needle", "module_kind": "x"
        }))
        .is_err());
    }

    #[test]
    fn symbol_info_input_schema_accepts_name_with_optional_complete_position() {
        let schema = tool_input_schema(McpProfile::Workspace, "symbol_info");
        let branches = schema["anyOf"].as_array().expect("symbol_info anyOf");
        assert_eq!(branches.len(), 2);
        assert_eq!(branches[0]["required"], serde_json::json!(["symbol"]));
        assert_eq!(branches[1]["required"], serde_json::json!(["path", "line"]));
        assert!(branches.iter().all(|branch| branch.get("not").is_none()));
        let validator = jsonschema::validator_for(&schema).unwrap();
        for accepted in [
            serde_json::json!({"symbol": "Справочник.Товары"}),
            serde_json::json!({"path": "a.bsl", "line": 0}),
            serde_json::json!({"symbol": "Справочник.Товары", "path": "a.bsl", "line": 0}),
            serde_json::json!({"root_id": "", "path": "a.bsl", "line": 0, "column": 1}),
        ] {
            assert!(validator.is_valid(&accepted), "must accept {accepted}: {schema}");
        }
        for rejected in [
            serde_json::json!({}),
            serde_json::json!({"path": "a.bsl"}),
            serde_json::json!({"line": 0}),
            serde_json::json!({"symbol": "Справочник.Товары", "root_id": ""}),
            serde_json::json!({"symbol": "Справочник.Товары", "path": "a.bsl"}),
            serde_json::json!({"symbol": "Справочник.Товары", "line": 0}),
            serde_json::json!({"symbol": "Справочник.Товары", "column": 1}),
        ] {
            assert!(!validator.is_valid(&rejected), "must reject {rejected}: {schema}");
        }
        assert!(schema["properties"].get("root_id").is_some());
        assert!(schema["properties"].get("column").is_some());
        let encoded = schema.to_string();
        for kind in [
            "attribute",
            "tabular_section",
            "method",
            "variable",
            "property",
            "form_attribute",
            "form_element",
            "handler",
        ] {
            assert!(encoded.contains(&format!("\"{kind}\"")), "missing {kind}: {schema}");
        }
        assert!(schema["properties"].get("member_name").is_some());
    }

    /// A tool the prose leaves out is served and not known about until a client reads the list.
    #[test]
    fn instructions_name_every_default_tool() {
        for profile in [McpProfile::Workspace, McpProfile::Reference, McpProfile::Lite] {
            let prose = profile_instructions(profile);
            let opt_in: Vec<_> = contract::opt_in_tools(profile).collect();
            for name in contract::declared_tools(profile).filter(|name| !opt_in.contains(name)) {
                assert!(prose.contains(&format!("`{name}`")), "{}: `{name}`", profile.as_str());
            }
        }
        let workspace = profile_instructions(McpProfile::Workspace);
        for action in ["find_docs", "search_docs", "list_platform"] {
            assert!(workspace.contains(&format!("`{action}`")), "`{action}`");
        }
    }

    /// One documentation request is accepted or refused alike by every profile that serves it.
    #[test]
    fn a_documentation_search_refuses_an_unknown_field_in_every_profile() {
        for action in ["find_docs", "search_docs"] {
            let known = serde_json::json!({"action": action, "query": "Массив", "limit": 5});
            let mut unknown = known.clone();
            unknown["surprise"] = serde_json::json!(true);
            for (request, accepted) in [(known, true), (unknown, false)] {
                let workspace = serde_json::from_value::<WorkspaceSearchParams>(request.clone());
                let reference = serde_json::from_value::<ReferenceSearchParams>(request.clone());
                assert_eq!(workspace.is_ok(), accepted, "workspace: {request}");
                assert_eq!(reference.is_ok(), accepted, "reference: {request}");
            }
        }
    }

    /// The routing prose must not send a client to a tool this process may not be serving.
    ///
    /// Forward guard: the build declares no opt-in tool yet, so the loop body does not run
    /// and this cannot fail today. It gains teeth with the first opt-in tool, whose author
    /// would otherwise have to remember that the reference profile's prose ends with a
    /// literal `Tools: search, syntax_help, its_help`.
    #[test]
    fn instructions_do_not_advertise_opt_in_tools() {
        for profile in [McpProfile::Workspace, McpProfile::Reference, McpProfile::Lite] {
            let prose = profile_instructions(profile);
            for name in contract::opt_in_tools(profile) {
                assert!(
                    !prose.contains(name),
                    "{}: instructions name the opt-in tool `{name}`",
                    profile.as_str()
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Bound on a status answer while the lease lock is held by the test: the call must answer
    /// at once, not after the lock's own wait, so the bound is the latency contract itself.
    /// Checked only under `timing_contract`; the ordinary run keeps the lock held past the
    /// calls, so a call that waits for it never answers and trips the shared watchdog.
    const HANG_GUARD: Duration = Duration::from_millis(500);

    /// Awaits `call` under the shared hang watchdog; under `timing_contract` it must also have
    /// answered within [`HANG_GUARD`].
    async fn answered_without_the_lock<T>(
        what: &str,
        call: impl std::future::Future<Output = T>,
    ) -> T {
        let started = std::time::Instant::now();
        let answer =
            tokio::time::timeout(test_utils::wait::hang_guard(Duration::from_secs(60)), call)
                .await
                .unwrap_or_else(|_| panic!("{what} must not wait for the lease lock"));
        if cfg!(timing_contract) {
            let waited = started.elapsed();
            assert!(waited < HANG_GUARD, "{what} answered only after {waited:?}");
        }
        answer
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn all_status_requests_are_cached_under_held_lease() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        let lease_path = cache.lease_path();
        let state = SharedState::workspace_with_cache(
            root.to_path_buf(),
            cache,
            bsl_platform::ProcessPlatform::instance(),
        )
        .unwrap();
        let lease = state.workspace_lease().clone();
        let server = McpServer::new(McpProfile::Workspace, state);
        let held_lease = lease.hold_file_lock_for_test();
        let fences_before = lease.disk_checks_on_this_thread();
        std::fs::remove_file(lease_path).unwrap();
        lease.invalidate_verdict_for_test();
        let token = || tokio_util::sync::CancellationToken::new();

        answered_without_the_lock(
            "metadata status",
            server.metadata(
                Parameters(MetadataParams {
                    action: "status".to_owned(),
                    filter: None,
                    meta_type: None,
                    name_mask: None,
                    max_items: None,
                    object_type: None,
                    object_name: None,
                    form_name: None,
                    root_id: None,
                    template_name: None,
                    predefined_code: None,
                    max_output_tokens: None,
                    connection: None,
                    mode: None,
                }),
                token(),
                tasks::TaskCapable(false),
            ),
        )
        .await
        .expect("metadata status response");

        answered_without_the_lock(
            "diagnostics status",
            server.diagnostics(
                Parameters(DiagnosticsParams {
                    action: "status".to_owned(),
                    path: None,
                    root_id: None,
                    code: None,
                    code_kind: None,
                    environment: None,
                    known_variables: Vec::new(),
                    codes: Vec::new(),
                    locale: None,
                    min_severity: None,
                    range_start: None,
                    range_end: None,
                    detail: None,
                    max_findings: None,
                    max_files: None,
                    max_output_tokens: None,
                }),
                token(),
                tasks::TaskCapable(false),
            ),
        )
        .await
        .expect("diagnostics status response");

        answered_without_the_lock(
            "graph status",
            server.graph(
                Parameters(GraphParams {
                    action: "status".to_owned(),
                    id: None,
                    query: None,
                    ids: Vec::new(),
                    max_output_tokens: None,
                    detail: None,
                    dir: None,
                    depth: None,
                    max_nodes: None,
                    provenance: Vec::new(),
                    edge_kinds: Vec::new(),
                    top: None,
                    call_sites: None,
                    max_call_sites: None,
                }),
                token(),
            ),
        )
        .await
        .expect("graph status response");

        // The status path answers from what the lease already knows, so it takes no fence. The
        // test body runs on the test's own thread (a current-thread block_on), and the status
        // calls answer inline there, so a fence they made is counted against this thread.
        // Background owners fence on threads of their own and are not counted here.
        assert_eq!(
            lease.disk_checks_on_this_thread(),
            fences_before,
            "a status call fenced the lease"
        );

        drop(held_lease);
        server.shutdown();
    }

    /// A superseded read is answered with the tool's retry envelope; a frozen owner's
    /// refusal reaches the client as an error carrying the owner's own text.
    #[test]
    fn a_superseded_read_retries_and_a_frozen_one_refuses() {
        use crate::diagnostics_state::{CallOutcome, StatusReport};
        let report = StatusReport {
            state: "ready",
            generation: 3,
            files: Some(1),
            unread_files: Some(0),
            reload: "none",
            error: None,
            elapsed_ms: None,
            failed_age_ms: None,
            attempts: 0,
            retry_after_ms: None,
            watch: None,
        };
        let retry = cancellable_answer(
            CallOutcome::Superseded,
            "diagnostics file",
            std::time::Instant::now(),
            || tools::diagnostics::loading(&report),
        )
        .expect("a superseded read is not an error");
        assert_eq!(retry.structured_content.unwrap()["status"], "loading");

        let reason = "the owner's refusal".to_owned();
        let refusal = cancellable_answer(
            CallOutcome::Frozen(reason.clone()),
            "diagnostics file",
            std::time::Instant::now(),
            || tools::diagnostics::loading(&report),
        )
        .expect_err("a frozen owner's refusal is an error");
        assert_eq!(refusal.message, reason);
    }
}

#[cfg(test)]
mod graph_supersession_contract {
    use super::*;
    use std::time::Duration;

    fn params(action: &str, id: Option<&str>) -> Parameters<GraphParams> {
        Parameters(GraphParams {
            action: action.to_owned(),
            id: id.map(str::to_owned),
            query: None,
            ids: Vec::new(),
            max_output_tokens: None,
            detail: None,
            dir: None,
            depth: None,
            max_nodes: None,
            provenance: Vec::new(),
            edge_kinds: Vec::new(),
            top: None,
            call_sites: None,
            max_call_sites: None,
        })
    }

    fn resolve_params(query: &str) -> Parameters<GraphParams> {
        let mut params = params("resolve", None).0;
        params.query = Some(query.to_owned());
        Parameters(params)
    }

    fn symbol_params(symbol: &str) -> Parameters<SymbolInfoParams> {
        Parameters(SymbolInfoParams {
            symbol: Some(symbol.to_owned()),
            root_id: None,
            path: None,
            line: None,
            column: None,
            include: Vec::new(),
            member_kind: None,
            member_name: None,
            locale: None,
            max_output_tokens: None,
        })
    }

    fn references_params(symbol: &str) -> Parameters<ReferencesParams> {
        Parameters(ReferencesParams {
            symbol: Some(symbol.to_owned()),
            anchor_root_id: None,
            root_id: None,
            path: None,
            line: None,
            column: None,
            line_content: None,
            area_root_id: None,
            area_path_prefix: None,
            kinds: Vec::new(),
            include_declaration: None,
            limit: None,
            max_files: None,
            include_preview: None,
            max_output_tokens: None,
        })
    }

    enum BusyGraphHandler {
        Graph,
        ResolveNames,
        SymbolInfo,
        References,
    }

    /// A second live process of this version over one cache directory never opens the graph:
    /// its graph requests are refused as unavailable — not as loading, not as an empty answer —
    /// naming the directory and the way out, and the first owner's files are left alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_directory_held_by_a_live_process_of_this_version_refuses_the_graph() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        cache.ensure().unwrap();
        let heartbeat =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        std::fs::write(
            cache.lease_path(),
            serde_json::json!({
                "generation": 1,
                "token": 7,
                "pid": 424242,
                "heartbeat_secs": heartbeat,
                "version": env!("CARGO_PKG_VERSION"),
            })
            .to_string(),
        )
        .unwrap();

        let state = SharedState::workspace_with_cache(
            root.to_path_buf(),
            cache.clone(),
            bsl_platform::ProcessPlatform::instance(),
        )
        .unwrap();
        let server = McpServer::new(McpProfile::Workspace, state.clone());
        let token = tokio_util::sync::CancellationToken::new;
        let refused = server
            .graph(params("overview", None), token())
            .await
            .expect_err("a graph this process may not open is refused");
        assert_eq!(
            refused.data.as_ref().and_then(|data| data["reason"].as_str()),
            Some("graph_unavailable")
        );
        assert!(refused.message.contains(&cache.root().display().to_string()), "{refused:?}");
        assert!(refused.message.contains("--cache-dir"), "{refused:?}");
        let status = server.graph(params("status", None), token()).await.unwrap();
        let body = status.structured_content.expect("status is structured");
        assert_eq!(body["state"], "failed");
        assert!(body["error"].as_str().unwrap_or_default().contains("graph busy"), "{body}");
        assert!(!cache.graph_db_path().exists(), "the graph file was neither opened nor built");

        // The search index lives in the same directory. Its boot waits for the directory, so the
        // answer is worth coming back for, and says what `graph` says of the holder.
        let search = serde_json::json!({"action": "search_code", "query": "x"});
        let search = Parameters(serde_json::from_value(search).unwrap());
        let waiting = server.workspace_search(search, token()).await.unwrap();
        let body = waiting.structured_content.expect("not_ready is structured");
        assert_eq!(body["status"], "not_ready");
        assert!(body["retry_after_ms"].is_u64(), "{body}");
        let index_held = refused.message.replacen("graph", "search index", 1);
        assert_eq!(body["detail"], index_held);

        // Every other answer that depends on the directory names the holder too. None of them
        // calls it a build: nothing is being built, so nothing is worth waiting for.
        state.diagnostics().ensure_loading();
        crate::diagnostics_state::test_support::wait_ready(state.diagnostics());
        let resolved = server.graph(resolve_params("Считать"), token()).await.unwrap();
        let body = resolved.structured_content.expect("resolve is structured");
        let names_the_holder = |body: &serde_json::Value, detail: &str| {
            let reasons = &body["freshness"]["completeness"]["reasons"];
            let degraded = serde_json::json!({"code": "modality_degraded", "detail": detail});
            assert!(reasons.as_array().unwrap().contains(&degraded), "{reasons}");
            assert!(!reasons.to_string().contains("index_building"), "{reasons}");
        };
        let unconsulted = format!(
            "some name sources could not be consulted (graph: failed): {}",
            refused.message
        );
        names_the_holder(&body, &unconsulted);

        let rmcp::model::CallToolResponse::Complete(card) = server
            .symbol_info(symbol_params("Сервер.Считать"), token(), tasks::TaskCapable(false))
            .await
            .unwrap()
        else {
            panic!("expected inline symbol_info response");
        };
        let body = card.structured_content.expect("the card is structured");
        assert_eq!(body["usages_unavailable"], "graph unavailable", "{body}");
        names_the_holder(&body, &refused.message);

        let asked =
            Parameters(serde_json::from_value(serde_json::json!({"action": "status"})).unwrap());
        let status = server.workspace_search(asked, token()).await.unwrap();
        let text = &status.content[0].as_text().expect("status is prose").text;
        assert!(text.contains(&format!("Lexical search: not ready - {index_held}")), "{text}");
        assert!(!text.contains("still building"), "{text}");
        let body = status.structured_content.as_ref().expect("status is structured");
        assert_eq!(body["state"], "loading", "the boot still waits for the directory");
        server.shutdown();
    }

    async fn assert_busy_graph_handler_never_asks_the_lease(handler: BusyGraphHandler) {
        let _serialised = crate::walk_probe::WALK_GATE.lock().await;
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        let state = SharedState::workspace_with_cache(
            root.to_path_buf(),
            cache.clone(),
            bsl_platform::ProcessPlatform::instance(),
        )
        .unwrap();
        state.diagnostics().ensure_loading();
        crate::diagnostics_state::test_support::wait_ready(state.diagnostics());
        let graph = state.graph().clone();
        graph.ensure_first_build();
        crate::graph::test_support::wait_ready(&graph);
        let held = crate::graph::test_support::hold_every_handle(&graph);
        // Held until this stand lets go, so what follows can say WHEN the answer came back
        // rather than how long it took.
        let (lock, release_the_lock) =
            crate::workspace_lease::WorkspaceLease::hold_cache_lock_until_released(&cache);
        let server = McpServer::new(McpProfile::Workspace, state.clone());

        // The handler runs as a task of its own, and the bound is awaited on its join handle:
        // a timeout wrapped around the future itself is only ever reached at an await the
        // handler may never make, so a first poll that blocks synchronously — which is exactly
        // what a lease read under a held lock does — used to be slept through and called fast.
        let lease_before = state.lease_disk_check_threads().len();
        let call = {
            let server = server.clone();
            tokio::spawn(async move {
                let token = || tokio_util::sync::CancellationToken::new();
                let inline = |response| match response {
                    rmcp::model::CallToolResponse::Complete(result) => result,
                    _ => panic!("a caller that declared no task extension is answered inline"),
                };
                let answer = match handler {
                    BusyGraphHandler::Graph => {
                        let refused = server
                            .graph(params("overview", None), token())
                            .await
                            .expect_err("an exhausted pool is a refusal to retry");
                        return refused.data.is_some_and(|data| data["reason"] == "graph_busy");
                    }
                    BusyGraphHandler::ResolveNames => server
                        .graph(resolve_params("Считать"), token())
                        .await
                        .expect("resolve still answers from its other providers"),
                    BusyGraphHandler::SymbolInfo => inline(
                        server
                            .symbol_info(
                                symbol_params("Сервер.Считать"),
                                token(),
                                tasks::TaskCapable(false),
                            )
                            .await
                            .expect("the resident card survives unavailable graph enrichment"),
                    ),
                    BusyGraphHandler::References => inline(
                        server
                            .references(
                                references_params("Сервер.Считать"),
                                token(),
                                tasks::TaskCapable(false),
                            )
                            .await
                            .expect("resident references survive unavailable graph enrichment"),
                    ),
                };
                answer.structured_content.is_some()
            })
        };
        // The answer has to come back while this stand still holds the lock. That ORDER does not,
        // by itself, show the handler kept away from the lock: every lease wait is bounded by
        // `LOCK_WAIT`, so a handler that waited would give up after it and still answer before
        // the release — slower, not stuck. The bound below is only a hang guard, not the
        // discriminator: a budget in the hundreds of milliseconds measured the runtime's
        // scheduling as much as the handler, and a loaded suite fails it for neither reason.
        let answered =
            tokio::time::timeout(test_utils::wait::hang_guard(Duration::from_secs(60)), call)
                .await
                .expect("the handler never answered while the lease lock was held")
                .expect("the handler did not panic");
        assert!(answered, "neither a structured answer nor a busy refusal");
        // The discriminator, which no clock can make untrue: the handler took neither of the two
        // lease paths that note the thread asking — an ownership check or a publication fence.
        // `release` reaches the lock file too and is not noted; it runs on shutdown, not while
        // a request is served. Read by THREAD, because the background owners go on using the
        // lease while this runs — that is their work, and it is not this handler's.
        let strangers = lease_reads_off_the_owners(&state, lease_before);
        assert!(
            strangers.is_empty(),
            "the handler went to the lease's disk while it was held: {strangers:?}",
        );

        drop(held);
        release_the_lock.send(()).expect("the lock holder is still there to be released");
        crate::test_wait::join(lock, "lease lock holder exits").unwrap();
        server.shutdown();
    }

    fn status_params() -> Parameters<MetadataParams> {
        Parameters(MetadataParams {
            action: "status".to_owned(),
            filter: None,
            meta_type: None,
            name_mask: None,
            max_items: None,
            object_type: None,
            object_name: None,
            form_name: None,
            root_id: None,
            template_name: None,
            predefined_code: None,
            max_output_tokens: None,
            connection: None,
            mode: Some("auto".to_owned()),
        })
    }

    /// Every thread this workspace's background owners run on. A lease read from one of these
    /// is the design — it is how the verdict this daemon serves stays current; a read from
    /// anywhere else is a request path reading the lease.
    const BACKGROUND_OWNERS: &[&str] = &[
        "bsl-cache-lease",
        "bsl-graph-watch",
        "bsl-graph-init",
        "bsl-graph-reload",
        "bsl-graph-first-build",
        "bsl-search-init",
        "bsl-search-overlay-watch",
        "bsl-search-embed",
        "bsl-overlay-backlog",
        "bsl-embed-retry",
        "bsl-change-hub",
        "bsl-change-poll",
    ];

    /// The lease reads made since `from` that no background owner made.
    ///
    /// A COUNT cannot say this: the owners read the lease while a request is being served, and
    /// a total that moved says nothing about who moved it.
    fn lease_reads_off_the_owners(state: &SharedState, from: usize) -> Vec<String> {
        state
            .lease_disk_check_threads()
            .split_off(from)
            .into_iter()
            .filter(|thread| !BACKGROUND_OWNERS.contains(&thread.as_str()))
            .collect()
    }

    /// A request answers without asking the lease anything.
    ///
    /// Not "it answered quickly": a lease read that beats a bound on an idle machine is the
    /// same read on a loaded one, and the bound is what moves. The lease records the THREAD
    /// each of its disk answers was asked on, and none of them may be the one serving a
    /// request — so this fails on the read itself rather than on how long it took, and a
    /// background owner reading the lease beside the request is not mistaken for one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn request_paths_ask_the_lease_nothing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        let state = SharedState::workspace_with_cache(
            root.to_path_buf(),
            cache.clone(),
            bsl_platform::ProcessPlatform::instance(),
        )
        .unwrap();
        state.diagnostics().ensure_loading();
        crate::diagnostics_state::test_support::wait_ready(state.diagnostics());
        let graph = state.graph().clone();
        graph.ensure_first_build();
        crate::graph::test_support::wait_ready(&graph);
        let server = McpServer::new(McpProfile::Workspace, state.clone());
        let token = || tokio_util::sync::CancellationToken::new();

        for (what, strangers) in [
            ("graph resolve", {
                let before = state.lease_disk_check_threads().len();
                assert!(server
                    .graph(resolve_params("Считать"), token())
                    .await
                    .expect("resolve answers")
                    .structured_content
                    .is_some());
                lease_reads_off_the_owners(&state, before)
            }),
            ("graph overview", {
                let before = state.lease_disk_check_threads().len();
                assert!(server
                    .graph(params("overview", None), token())
                    .await
                    .expect("overview answers")
                    .structured_content
                    .is_some());
                lease_reads_off_the_owners(&state, before)
            }),
            ("metadata status", {
                let before = state.lease_disk_check_threads().len();
                assert!(matches!(
                    server
                        .metadata(status_params(), token(), tasks::TaskCapable(false))
                        .await
                        .expect("status answers"),
                    rmcp::model::CallToolResponse::Complete(_)
                ));
                lease_reads_off_the_owners(&state, before)
            }),
        ] {
            assert!(
                strangers.is_empty(),
                "{what} went to the lease on the thread serving it: {strangers:?}",
            );
        }
        server.shutdown();
    }

    /// A request answers without asking the lease anything — on a graph with nothing published
    /// yet, and on one whose last build failed with a retry that is due.
    ///
    /// The previous statement of this warmed the graph to Ready first, where no build can be
    /// claimed whatever the lease says. Those are the two states where one CAN: an idle graph
    /// owes its first build, and a failed one owes a retry whose moment has come — and reaching
    /// that decision from the request thread is what put a lease read, and its lock wait, on
    /// every such call.
    ///
    /// Attributed by THREAD, not by a count: the background owners read the lease, and must —
    /// that is how the verdict this daemon serves stays current. What may not happen is a read
    /// on the thread serving the request.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_on_an_unbuilt_or_failed_graph_asks_the_lease_nothing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        // The graph's first build is held by the stand, so the request below meets a graph that
        // has nothing published and has not started building either.
        let (state, held) = crate::graph::test_support::holding_the_first_build(|| {
            SharedState::workspace_with_cache(
                root.to_path_buf(),
                cache.clone(),
                bsl_platform::ProcessPlatform::instance(),
            )
            .unwrap()
        });
        let graph = state.graph().clone();
        // The boot's own init is the other claimant. It is refused while the hold stands, and
        // it does not come back — so the hold is given up only once that thread has gone, and
        // the graph then stays idle for as long as this test needs it to.
        assert!(
            crate::change_hub::test_support::eventually(|| !state.search_initializing()),
            "the boot's workspace-search init never finished",
        );
        drop(held);
        crate::graph::test_support::wait_until(&graph, "the graph to fall back to idle", || {
            matches!(graph.status(), crate::graph::GraphStatus::Idle)
        });
        state.diagnostics().ensure_loading();
        crate::diagnostics_state::test_support::wait_ready(state.diagnostics());
        let server = McpServer::new(McpProfile::Workspace, state.clone());

        for (what, status) in [
            ("an idle graph", crate::graph::GraphStatus::Idle),
            // And the other state a build can be claimed in: failed, with a retry that is due
            // right now. `ensure_loading` reaches the schedule for this one too.
            (
                "a failed graph whose retry is due",
                crate::graph::GraphStatus::Failed("t".to_owned()),
            ),
        ] {
            if matches!(status, crate::graph::GraphStatus::Failed(_)) {
                // The ask above is answered by a real build, so this leg waits for it to end
                // before putting the graph where a retry — not a first build — is what is owed.
                crate::graph::test_support::wait_until(
                    &graph,
                    "the asked-for build to end",
                    || {
                        !matches!(graph.status(), crate::graph::GraphStatus::Loading)
                            && !graph.build_in_flight()
                    },
                );
                graph.fail_with_retry_held_until(std::time::Instant::now());
            }
            assert!(
                matches!(
                    graph.status(),
                    crate::graph::GraphStatus::Idle | crate::graph::GraphStatus::Failed(_)
                ),
                "{what}: the stand needs a graph a build could still be claimed on: {:?}",
                graph.status(),
            );
            let before = state.lease_disk_check_threads().len();
            for action in ["status", "overview", "resolve"] {
                // Each call is a task of its own with a bound on its join handle: a first poll
                // that blocks synchronously — which is what a lease read under a held lock does
                // — is caught rather than slept through.
                let calling = {
                    let server = server.clone();
                    tokio::spawn(async move {
                        let asked = if action == "resolve" {
                            resolve_params("Считать")
                        } else {
                            params(action, None)
                        };
                        server.graph(asked, tokio_util::sync::CancellationToken::new()).await
                    })
                };
                let answered = tokio::time::timeout(
                    test_utils::wait::hang_guard(Duration::from_secs(60)),
                    calling,
                )
                .await
                .unwrap_or_else(|_| panic!("{what}: graph {action} never came back"))
                .expect("the request task did not panic");
                // A failed graph answers some actions with an error, and that IS the answer:
                // what this test is about is the thread it came back on, not its shape.
                let _ = answered;
            }
            let strangers = lease_reads_off_the_owners(&state, before);
            assert!(
                strangers.is_empty(),
                "{what}: the lease was read on the thread serving the request: {strangers:?}",
            );
        }
        server.shutdown();
    }

    /// A verdict nobody has established is not published as one.
    ///
    /// The startup claim can fail — a peer holds the lock, or the record could not be written —
    /// and the cached verdict then still carries its initial value. Publishing that value as
    /// `owns_caches` tells a client this daemon does NOT own the workspace's caches, in the one
    /// state where nobody has asked the question yet; it is indistinguishable from a checked
    /// answer, and a status tool's whole point is to be believed. The field is simply not there
    /// until a background check has established it — the same shape every other
    /// present-when-known field in this envelope already has.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unestablished_ownership_verdict_is_not_published_as_one() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        // Held until this stand ends it: the boot's claim cannot go through, and neither can
        // the background check that would answer the question afterwards. A hold measured in
        // seconds ends on its own where the stand runs slowly, and everything it was standing
        // for then quietly becomes false.
        let (lock, release_the_lock) =
            crate::workspace_lease::WorkspaceLease::hold_cache_lock_until_released(&cache);
        let state = SharedState::workspace_with_cache(
            root.to_path_buf(),
            cache.clone(),
            bsl_platform::ProcessPlatform::instance(),
        )
        .unwrap();
        assert!(
            !state.ownership_verdict_established(),
            "the stand needs a daemon whose claim did not go through",
        );
        let server = McpServer::new(McpProfile::Workspace, state.clone());

        let answered = |response| match response {
            rmcp::model::CallToolResponse::Complete(result) => result,
            _ => panic!("a caller that declared no task extension is answered inline"),
        };
        // Run as a task of its own with the bound on the join handle, and with the lease's own
        // thread attribution around it: this stand states what the answer SAYS, and it states
        // it about an answer that neither waited on the held lock nor went to disk for it.
        let before = state.lease_disk_check_threads().len();
        let asked = {
            let server = server.clone();
            tokio::spawn(async move {
                server
                    .metadata(
                        status_params(),
                        tokio_util::sync::CancellationToken::new(),
                        tasks::TaskCapable(false),
                    )
                    .await
                    .expect("status answers whatever the claim is doing")
            })
        };
        let body = answered(
            tokio::time::timeout(test_utils::wait::hang_guard(Duration::from_secs(60)), asked)
                .await
                .expect("the status request waited on the claim this test holds the lock against")
                .expect("the status task did not panic"),
        )
        .structured_content
        .expect("a structured body");
        let strangers = lease_reads_off_the_owners(&state, before);
        assert!(strangers.is_empty(), "the status request went to the lease: {strangers:?}");
        assert!(
            body.get("owns_caches").is_none(),
            "an unestablished verdict was published as a checked one: {body}",
        );

        // And the control: once the lock is free and a background check has run, the field is
        // there — the absence above is the unknown window, not the field going away.
        release_the_lock.send(()).expect("the lock holder is still there to be released");
        crate::test_wait::join(lock, "lease lock holder exits").unwrap();
        assert!(
            crate::change_hub::test_support::eventually(|| state.ownership_verdict_established()),
            "no background check ever established the verdict",
        );
        let body = answered(
            server
                .metadata(
                    status_params(),
                    tokio_util::sync::CancellationToken::new(),
                    tasks::TaskCapable(false),
                )
                .await
                .expect("status answers"),
        )
        .structured_content
        .expect("a structured body");
        assert_eq!(
            body.get("owns_caches"),
            Some(&serde_json::json!(true)),
            "an established verdict is not published: {body}",
        );
        server.shutdown();
    }

    /// A status answer does not WAIT on the lease either.
    ///
    /// Making no I/O of its own is not the statement: the verdict a request renders is kept
    /// under the same lifecycle lock a background check holds across its file lock and its
    /// record read, so a request that merely reads it queues behind that I/O — seconds of it,
    /// on the thread serving the call, with nothing in the thread attribution to show for it.
    /// What a request may read is a published snapshot, and reading one takes no lock at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_status_answer_does_not_queue_behind_a_background_ownership_check() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        // A peer holds the lock file until this stand ends it, so every claim attempt spends
        // its whole wait inside the lifecycle lock — the real shape of a check that is under
        // way, and one a slow stand cannot outlive.
        let (lock, release_the_lock) =
            crate::workspace_lease::WorkspaceLease::hold_cache_lock_until_released(&cache);
        let state = SharedState::workspace_with_cache(
            root.to_path_buf(),
            cache.clone(),
            bsl_platform::ProcessPlatform::instance(),
        )
        .unwrap();
        let server = McpServer::new(McpProfile::Workspace, state.clone());

        // A background owner doing exactly what the heartbeat does, on a thread named like one.
        let checking = {
            let state = state.clone();
            std::thread::Builder::new()
                .name("bsl-cache-lease".to_owned())
                .spawn(move || state.owns_caches())
                .expect("the background check starts")
        };
        assert!(
            crate::change_hub::test_support::eventually(|| state.lease_lifecycle_is_busy()),
            "the background check never reached the lock this test is about",
        );

        let before = state.lease_disk_check_threads().len();
        let asked = {
            let server = server.clone();
            tokio::spawn(async move {
                server
                    .metadata(
                        status_params(),
                        tokio_util::sync::CancellationToken::new(),
                        tasks::TaskCapable(false),
                    )
                    .await
                    .expect("status answers whatever the background is doing")
            })
        };
        let answer =
            tokio::time::timeout(test_utils::wait::hang_guard(Duration::from_secs(60)), asked)
                .await
                .expect("the status request queued behind the background ownership check")
                .expect("the status task did not panic");
        assert!(matches!(answer, rmcp::model::CallToolResponse::Complete(_)));
        let strangers = lease_reads_off_the_owners(&state, before);
        assert!(strangers.is_empty(), "the status request went to the lease: {strangers:?}");

        release_the_lock.send(()).expect("the lock holder is still there to be released");
        crate::test_wait::join(lock, "lease lock holder exits").unwrap();
        let _ = crate::test_wait::join(checking, "background ownership check finishes");
        server.shutdown();
    }

    /// An attempt that produced no answer establishes nothing.
    ///
    /// Pacing and verdict are different facts. A refresh that could not take the lock has still
    /// been attempted — that is what throttles the next one — but it answered nothing, and
    /// recording the attempt as the answer republishes the initial `false` as a checked verdict:
    /// the very thing the unknown window exists to avoid, restored by the first refresh.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refresh_that_answered_nothing_leaves_the_verdict_unknown() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        // Held until this stand ends it: what follows is about refreshes that cannot take the
        // lock, and a hold that ends on a clock takes that premise with it.
        let (lock, release_the_lock) =
            crate::workspace_lease::WorkspaceLease::hold_cache_lock_until_released(&cache);
        let state = SharedState::workspace_with_cache(
            root.to_path_buf(),
            cache.clone(),
            bsl_platform::ProcessPlatform::instance(),
        )
        .unwrap();
        let server = McpServer::new(McpProfile::Workspace, state.clone());
        let published = |server: &McpServer| {
            let server = server.clone();
            async move {
                let answer = server
                    .metadata(
                        status_params(),
                        tokio_util::sync::CancellationToken::new(),
                        tasks::TaskCapable(false),
                    )
                    .await
                    .expect("status answers");
                match answer {
                    rmcp::model::CallToolResponse::Complete(result) => {
                        result.structured_content.expect("a structured body")
                    }
                    _ => panic!("a caller that declared no task extension is answered inline"),
                }
            }
        };
        // The premise is read off DISK, not off the answer this stand is about: a defect that
        // publishes attempts as verdicts must reach the assertion after the refresh instead of
        // failing the setup before it.
        assert!(!cache.lease_path().exists(), "the boot's claim wrote a record after all");

        // Refreshes that cannot take the lock, on the thread a background owner uses.
        let before = state.lease_disk_check_threads().len();
        for _ in 0..2 {
            let state = state.clone();
            let check = std::thread::Builder::new()
                .name("bsl-cache-lease".to_owned())
                .spawn(move || state.owns_caches())
                .expect("the background check starts");
            crate::test_wait::join(check, "background ownership check returns")
                .expect("the background check did not panic");
        }
        let attempted: Vec<String> = state
            .lease_disk_check_threads()
            .split_off(before)
            .into_iter()
            .filter(|thread| thread == "bsl-cache-lease")
            .collect();
        assert!(
            !attempted.is_empty(),
            "no refresh reached the claim it retries, so nothing was attempted to answer",
        );
        assert!(!cache.lease_path().exists(), "a refresh wrote a record after all");
        assert!(
            !state.ownership_verdict_established(),
            "an attempt that answered nothing was recorded as the answer",
        );
        let body = published(&server).await;
        assert!(
            body.get("owns_caches").is_none(),
            "a failed refresh republished the initial value as a checked verdict: {body}",
        );

        // And the transition out of unknown, once a check can actually answer.
        release_the_lock.send(()).expect("the lock holder is still there to be released");
        crate::test_wait::join(lock, "lease lock holder exits").unwrap();
        assert!(
            crate::change_hub::test_support::eventually(|| state.ownership_verdict_established()),
            "no background check ever established the verdict",
        );
        assert_eq!(
            published(&server).await.get("owns_caches"),
            Some(&serde_json::json!(true)),
            "an established verdict is not published",
        );
        server.shutdown();
    }

    /// A failed refresh does not unpublish the verdict a check established.
    ///
    /// The claimed half of the same line, where the damage runs the other way: this daemon
    /// claimed the workspace and a client has been told so. The record then goes missing — a
    /// deleted `.build`, a peer's cleanup — and the refresh that would re-claim it cannot take
    /// the lock. Recording that attempt as the answer makes `status` say this daemon does not
    /// own caches it is still maintaining, on the strength of a check that answered nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_refresh_keeps_publishing_the_verdict_a_check_established() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        cache.ensure().unwrap();
        let lease = crate::workspace_lease::WorkspaceLease::claim_cache_without_heartbeat(&cache);
        let state = SharedState::leased_workspace_for_test(root.to_path_buf(), lease.clone());
        let server = McpServer::new(McpProfile::Workspace, state.clone());
        let published = |server: &McpServer| {
            let server = server.clone();
            async move {
                let answer = server
                    .metadata(
                        status_params(),
                        tokio_util::sync::CancellationToken::new(),
                        tasks::TaskCapable(false),
                    )
                    .await
                    .expect("status answers");
                match answer {
                    rmcp::model::CallToolResponse::Complete(result) => {
                        result.structured_content.expect("a structured body")
                    }
                    _ => panic!("a caller that declared no task extension is answered inline"),
                }
            }
        };
        // Premise off disk: the claim really went through and a check established it, so what
        // follows is a refresh of an established verdict and not the unknown window.
        assert!(cache.lease_path().exists(), "the claim wrote no record");
        assert!(state.refresh_ownership_now(), "the stand needs a check that answered");
        assert_eq!(
            published(&server).await.get("owns_caches"),
            Some(&serde_json::json!(true)),
            "the stand needs a daemon that has been published as the owner",
        );

        // The lock a re-claim needs is taken, and only THEN does the record go missing: the
        // refresh completes, and it answers nothing. No owner of this backend runs and the lease
        // has no heartbeat, so nothing puts the record back in between — before the refusal or
        // before the control below — and the lock wait plays its whole budget out on a held
        // clock.
        let clock = std::sync::Arc::new(crate::test_clock::TestClock::default());
        let virtual_wait = crate::workspace_lease::VirtualLockWait::install(clock.clone());
        let held = lease.hold_file_lock_once_for_test();
        std::fs::remove_file(cache.lease_path()).expect("the record is this daemon's to remove");
        let this_thread = std::thread::current().name().map(str::to_owned);
        let before = state.lease_disk_check_threads().len();
        let started = clock.now();
        let refreshed = state.refresh_ownership_now();
        assert!(
            !refreshed,
            "the refresh took the lock after all, so it answered instead of failing"
        );
        let attempted = state
            .lease_disk_check_threads()
            .split_off(before)
            .into_iter()
            .filter(|thread| Some(thread) == this_thread.as_ref())
            .count();
        assert!(
            attempted >= 2,
            "the refresh made {attempted} attempts: it never reached the re-claim whose failure \
             this stand is about",
        );
        assert!(
            clock.now() - started >= crate::workspace_lease::LOCK_WAIT,
            "the re-claim gave up before the production lock wait ran out",
        );

        let body = published(&server).await;
        assert_eq!(
            body.get("owns_caches"),
            Some(&serde_json::json!(true)),
            "a refresh that answered nothing replaced the verdict a check established: {body}",
        );

        // Control: once the lock is free the same refresh does answer, and writes the record
        // back — the refusal above was the held lock and nothing else.
        drop(held);
        drop(virtual_wait);
        assert!(state.refresh_ownership_now(), "a refresh with the lock free did not re-claim");
        assert!(cache.lease_path().exists(), "the re-claim wrote no record");
        assert_eq!(published(&server).await.get("owns_caches"), Some(&serde_json::json!(true)),);

        // And a refresh that does answer replaces the verdict with its own typed answer.
        let newer = crate::workspace_lease::WorkspaceLease::claim_cache_without_heartbeat(&cache);
        assert!(!state.refresh_ownership_now(), "a superseded lease still reads as owner");
        assert_eq!(
            published(&server).await.get("owns_caches"),
            Some(&serde_json::json!(false)),
            "a superseded verdict is not published",
        );
        newer.release();
        server.shutdown();

        let released_dir = stdx::test_temp::tempdir().unwrap();
        let released_cache = crate::cache::WorkspaceCacheLayout::for_workspace(released_dir.path());
        released_cache.ensure().unwrap();
        let released =
            crate::workspace_lease::WorkspaceLease::claim_cache_without_heartbeat(&released_cache);
        let state = SharedState::leased_workspace_for_test(
            released_dir.path().to_path_buf(),
            released.clone(),
        );
        let server = McpServer::new(McpProfile::Workspace, state.clone());
        assert!(state.refresh_ownership_now());
        released.release();
        assert!(!state.refresh_ownership_now(), "a released lease still reads as owner");
        assert_eq!(
            published(&server).await.get("owns_caches"),
            Some(&serde_json::json!(false)),
            "a released verdict is not published",
        );
        server.shutdown();
    }

    /// The same statement where the answer is not free: the lease lock is held, so a request
    /// that reads the lease at all waits on a file lock this test owns.
    ///
    /// The handler runs as a task of its own and the bound is awaited on its join handle, so a
    /// first poll that blocks synchronously is caught rather than slept through — a timeout
    /// wrapped around the future itself only fires at an await the handler may never reach.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_does_not_wait_on_a_held_lease_lock() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        // Claimed by nobody: the lock is taken first and held until this stand ends it, so this
        // backend's own startup claim does not go through and its ownership verdict is genuinely
        // unknown — the window the status path used to close with a synchronous read of its own.
        let (lock, release_the_lock) =
            crate::workspace_lease::WorkspaceLease::hold_cache_lock_until_released(&cache);
        let state = SharedState::workspace_with_cache(
            root.to_path_buf(),
            cache.clone(),
            bsl_platform::ProcessPlatform::instance(),
        )
        .unwrap();
        let server = McpServer::new(McpProfile::Workspace, state.clone());

        let before = state.lease_disk_check_threads().len();
        let started = std::time::Instant::now();
        let asked = {
            let server = server.clone();
            tokio::spawn(async move {
                server
                    .metadata(
                        status_params(),
                        tokio_util::sync::CancellationToken::new(),
                        tasks::TaskCapable(false),
                    )
                    .await
                    .expect("status answers whatever the lease is doing")
            })
        };
        // The lock stays held until after the answer, so a request that waited on it never
        // answers and the shared watchdog runs out.
        let answer =
            tokio::time::timeout(test_utils::wait::hang_guard(Duration::from_secs(60)), asked)
                .await
                .expect("the status request waited on the held lease lock")
                .expect("the status task did not panic");
        let waited = started.elapsed();
        assert!(matches!(answer, rmcp::model::CallToolResponse::Complete(_)));
        if cfg!(timing_contract) {
            assert!(
                waited < Duration::from_millis(500),
                "the status request waited {waited:?} on the held lease lock"
            );
        }
        let strangers = lease_reads_off_the_owners(&state, before);
        assert!(
            strangers.is_empty(),
            "the status request answered an ownership question from disk: {strangers:?}",
        );

        release_the_lock.send(()).expect("the lock holder is still there to be released");
        crate::test_wait::join(lock, "lease lock holder exits").unwrap();
        server.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[allow(
        clippy::await_holding_lock,
        reason = "serialize environment-dependent fixture across its async calls"
    )]
    async fn indexing_graph_responses() {
        let env = crate::state::test_support::env_lock();
        let _model = crate::state::test_support::EnvVarGuard::unset("EMBEDDING_MODEL");
        let dir = stdx::test_temp::tempdir().unwrap();
        crate::graph::test_support::sample_workspace(dir.path());
        std::fs::write(dir.path().join("Configuration.xml"), "<Configuration/>").unwrap();
        let state = SharedState::workspace(
            dir.path().to_path_buf(),
            bsl_platform::ProcessPlatform::instance(),
        )
        .unwrap();
        let graph = state.graph().clone();
        graph.ensure_loading();
        crate::graph::test_support::wait_ready(&graph);
        let server = McpServer::new(McpProfile::Workspace, state);
        let token = tokio_util::sync::CancellationToken::new;
        let schema =
            serde_json::Value::Object(tools::graph::graph_output_schema().as_ref().clone());
        let validator = jsonschema::validator_for(&schema).unwrap();
        for action in ["status", "schema", "overview"] {
            let mut request = params(action, None);
            request.0.max_output_tokens = Some(0);
            let body = server.graph(request, token()).await.unwrap().structured_content.unwrap();
            assert!(validator.is_valid(&body), "{body}");
            assert_eq!(body.get("indexing").is_some(), action == "status");
            if action == "status" {
                assert_eq!(body["indexing"]["targets"][0]["kind"], "graph");
                assert_eq!(body["indexing"]["targets"][0]["state"], "ready");
                let mut missing = body.clone();
                missing.as_object_mut().unwrap().remove("indexing");
                assert!(!validator.is_valid(&missing));
            }
        }
        let ready = server
            .graph(params("status", None), token())
            .await
            .unwrap()
            .structured_content
            .unwrap();
        let mut loading = serde_json::json!({"status":"loading", "indexing":ready["indexing"]});
        assert!(validator.is_valid(&loading), "optional ETA omitted: {loading}");
        loading["eta_seconds"] = serde_json::json!(3);
        assert!(validator.is_valid(&loading), "positive ETA accepted: {loading}");
        for invalid_eta in [serde_json::json!(0), serde_json::json!(-1), serde_json::json!("3")] {
            loading["eta_seconds"] = invalid_eta;
            assert!(!validator.is_valid(&loading), "invalid ETA accepted: {loading}");
        }
        let cold = crate::graph::GraphState::for_workspace(dir.path().to_path_buf());
        assert!(cold.try_begin_external_build(), "the stand owns the cold graph's build");
        let cold_server = McpServer::new(
            McpProfile::Workspace,
            server.state.clone().with_graph_for_test(cold.clone()),
        );
        for action in ["overview", "node", "source", "neighbors", "callers", "callees"] {
            let request = params(action, Some("method/common/Сервер/Считать"));
            let body =
                cold_server.graph(request, token()).await.unwrap().structured_content.unwrap();
            assert_eq!(body["status"], "loading");
            assert_ne!(body["indexing"]["targets"][0]["state"], "ready");
            assert!(validator.is_valid(&body), "{body}");
            let mut missing = body;
            missing.as_object_mut().unwrap().remove("indexing");
            assert!(!validator.is_valid(&missing));
            let mut tiny = params(action, Some("method/common/Сервер/Считать"));
            tiny.0.max_output_tokens = Some(0);
            let result = cold_server.graph(tiny, token()).await;
            if action == "overview" {
                assert!(result.is_ok());
            } else {
                assert_eq!(result.unwrap_err().message, "budget_too_small");
            }
        }
        // A resident read meets PendingWrite when a file changed on disk after its revision
        // was recorded. Exercise its actual retry renderer and the graph boundary with live
        // graph evidence.
        let retry = cancellable_answer(
            crate::diagnostics_state::CallOutcome::Superseded,
            "graph resolve",
            std::time::Instant::now(),
            || tools::metadata::loading(&server.state.diagnostics().status_report()),
        )
        .unwrap();
        let retry = finish_indexed_search(
            retry,
            indexing::Indexing::single(graph.indexing_snapshot()),
            None,
            false,
        )
        .unwrap();
        let body = retry.structured_content.unwrap();
        assert_eq!(body["status"], "loading");
        assert_eq!(body["indexing"]["targets"][0]["state"], "ready");
        assert!(validator.is_valid(&body));
        let response = server.graph(resolve_params("Массив"), token()).await.unwrap();
        assert!(response.structured_content.unwrap().get("indexing").is_none());
        server.shutdown();
        drop(env);
    }

    /// Requests that take every read handle say nothing about the build: a client told `loading`
    /// would poll a status that already reads `ready`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_ready_graph_whose_handles_are_all_in_use_is_busy_and_not_loading() {
        let dir = stdx::test_temp::tempdir().unwrap();
        crate::graph::test_support::sample_workspace(dir.path());
        std::fs::write(dir.path().join("Configuration.xml"), "<Configuration/>").unwrap();
        let state = SharedState::workspace(
            dir.path().to_path_buf(),
            bsl_platform::ProcessPlatform::instance(),
        )
        .unwrap();
        // The bounded wait for a handle plays out on the held clock.
        let graph = state
            .graph()
            .clone()
            .with_clock(std::sync::Arc::new(crate::test_clock::TestClock::default()));
        graph.ensure_loading();
        crate::graph::test_support::wait_settled(&graph);
        let server = McpServer::new(McpProfile::Workspace, state);
        let token = tokio_util::sync::CancellationToken::new;
        let request = |action| params(action, Some("method/common/Сервер/Считать"));
        let actions = ["overview", "node", "neighbors", "callers", "callees"];

        let held = crate::graph::test_support::hold_every_handle(&graph);
        for action in actions {
            let refused = server
                .graph(request(action), token())
                .await
                .expect_err("a graph being read is not a graph being built");
            assert_eq!(refused.data.expect("a reason")["reason"], "graph_busy", "{action}");
            assert!(refused.message.contains("retry"), "{action}: {}", refused.message);
            // `status` samples its locks with `try_lock`, so a single poll can briefly see
            // `loading` without `revision` while the background watcher or poll holds a lock.
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            let status_state = loop {
                let status = server.graph(params("status", None), token()).await.unwrap();
                let body = status.structured_content.unwrap();
                if body["revision"].is_number() || tokio::time::Instant::now() >= deadline {
                    break body["state"].clone();
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            };
            assert_eq!(status_state, "ready", "{action}");
        }

        drop(held);
        for action in actions {
            let body = server.graph(request(action), token()).await.unwrap();
            let body = body.structured_content.unwrap();
            assert!(body.get("status").is_none() && body["result"].is_object(), "{action}: {body}");
        }
        server.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn symbol_info_and_resolve_report_graph_busy_not_index_building_when_handles_are_in_use()
    {
        let _serialised = crate::walk_probe::WALK_GATE.lock().await;
        let dir = stdx::test_temp::tempdir().unwrap();
        crate::graph::test_support::sample_workspace(dir.path());
        std::fs::write(dir.path().join("Configuration.xml"), "<Configuration/>").unwrap();
        let state = SharedState::workspace(
            dir.path().to_path_buf(),
            bsl_platform::ProcessPlatform::instance(),
        )
        .unwrap();
        state.diagnostics().ensure_loading();
        crate::diagnostics_state::test_support::wait_ready(state.diagnostics());
        let clock = std::sync::Arc::new(crate::test_clock::TestClock::default());
        let graph = state.graph().clone().with_clock(std::sync::Arc::clone(&clock));
        graph.ensure_loading();
        crate::graph::test_support::wait_settled(&graph);
        let server = McpServer::new(McpProfile::Workspace, state);
        let token = tokio_util::sync::CancellationToken::new;

        assert_eq!(crate::contract::document()["contract_version"], "3.19");
        let held = crate::graph::test_support::hold_every_handle(&graph);

        // Requests that do not consult the graph must not wait for a handle.
        let before_refs = clock.now();
        let _ = server
            .references(references_params("Сервер.Считать"), token(), tasks::TaskCapable(false))
            .await
            .unwrap();
        assert_eq!(
            clock.now() - before_refs,
            Duration::ZERO,
            "unambiguous references must not wait on graph handles"
        );
        let before_empty = clock.now();
        let _ = server.graph(resolve_params(""), token()).await.unwrap();
        assert_eq!(
            clock.now() - before_empty,
            Duration::ZERO,
            "empty resolve query must not wait on graph handles"
        );
        let mut pos_miss = symbol_params("");
        pos_miss.0.symbol = None;
        pos_miss.0.path = Some("CommonModules/Сервер/Ext/Module.bsl".into());
        pos_miss.0.line = Some(99);
        let before_pos = clock.now();
        let _ = server.symbol_info(pos_miss, token(), tasks::TaskCapable(false)).await.unwrap();
        assert_eq!(
            clock.now() - before_pos,
            Duration::ZERO,
            "positional symbol_info miss must not wait on graph handles"
        );

        let rmcp::model::CallToolResponse::Complete(sym_busy) = server
            .symbol_info(symbol_params("Сервер.Считать"), token(), tasks::TaskCapable(false))
            .await
            .unwrap()
        else {
            panic!("expected inline symbol_info response");
        };
        let sym_body = sym_busy.structured_content.unwrap();
        assert_eq!(sym_body["usages_unavailable"], "graph busy", "{sym_body}");
        assert_eq!(sym_body["freshness"]["completeness"]["status"], "partial", "{sym_body}");
        let sym_codes: Vec<&str> = sym_body["freshness"]["completeness"]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["code"].as_str())
            .collect();
        assert!(sym_codes.contains(&"graph_busy"), "{sym_body}");
        assert!(!sym_codes.contains(&"index_building"), "{sym_body}");

        let resolve_busy = server.graph(resolve_params("Считать"), token()).await.unwrap();
        let resolve_body = resolve_busy.structured_content.unwrap();
        let graph_provider = resolve_body["result"]["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["provider"] == "graph")
            .unwrap();
        assert_eq!(graph_provider["state"], "busy", "{resolve_body}");
        assert_eq!(
            resolve_body["freshness"]["completeness"]["status"], "partial",
            "{resolve_body}"
        );
        let resolve_codes: Vec<&str> = resolve_body["freshness"]["completeness"]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["code"].as_str())
            .collect();
        assert!(resolve_codes.contains(&"graph_busy"), "{resolve_body}");
        assert!(!resolve_codes.contains(&"index_building"), "{resolve_body}");

        drop(held);

        let rmcp::model::CallToolResponse::Complete(sym_ok) = server
            .symbol_info(symbol_params("Сервер.Считать"), token(), tasks::TaskCapable(false))
            .await
            .unwrap()
        else {
            panic!("expected inline symbol_info response");
        };
        let sym_ok_body = sym_ok.structured_content.unwrap();
        assert!(sym_ok_body.get("usages_unavailable").is_none(), "{sym_ok_body}");
        assert!(sym_ok_body["usages"].is_object(), "{sym_ok_body}");
        assert_eq!(sym_ok_body["freshness"]["completeness"]["status"], "complete", "{sym_ok_body}");

        let resolve_ok = server.graph(resolve_params("Считать"), token()).await.unwrap();
        let resolve_ok_body = resolve_ok.structured_content.unwrap();
        let graph_provider = resolve_ok_body["result"]["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["provider"] == "graph")
            .unwrap();
        assert_eq!(graph_provider["state"], "answered", "{resolve_ok_body}");
        let resolve_ok_codes: Vec<&str> = resolve_ok_body["freshness"]["completeness"]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["code"].as_str())
            .collect();
        assert!(
            !resolve_ok_codes.contains(&"graph_busy")
                && !resolve_ok_codes.contains(&"index_building"),
            "{resolve_ok_body}"
        );

        server.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "необязательный тест: ждёт событие наблюдателя ядра без надёжного срока; при неработающем наблюдателе зависает; запуск: cargo test -p mcp-server --lib -- --ignored --exact graph_supersession_contract::stale_snapshot_served_during_loading"]
    #[allow(
        clippy::await_holding_lock,
        reason = "serialize environment-dependent fixture across its async calls"
    )]
    async fn stale_snapshot_served_during_loading() {
        let env = crate::state::test_support::env_lock();
        let _model = crate::state::test_support::EnvVarGuard::unset("EMBEDDING_MODEL");
        let dir = stdx::test_temp::tempdir().unwrap();
        crate::graph::test_support::sample_workspace(dir.path());
        std::fs::write(dir.path().join("Configuration.xml"), "<Configuration/>").unwrap();
        std::fs::write(
            dir.path().join("bsl-analyzer.toml"),
            "[diagnostics.baseline]\npath = \"baseline.json\"\n",
        )
        .unwrap();
        let baseline = ide::diagnostics_baseline::DiagnosticsBaseline {
            schema_version: ide::diagnostics_baseline::DIAGNOSTICS_BASELINE_SCHEMA_VERSION,
            scope: ide::diagnostics_baseline::DiagnosticsBaselineScope {
                source_root: None,
                extensions: vec![],
            },
            diagnostics: vec![],
        };
        std::fs::write(
            dir.path().join("baseline.json"),
            ide::diagnostics_baseline::diagnostics_baseline_json(&baseline).unwrap(),
        )
        .unwrap();
        let state = SharedState::workspace(
            dir.path().to_path_buf(),
            bsl_platform::ProcessPlatform::instance(),
        )
        .unwrap();
        let graph = state.graph().clone();
        let diagnostics = state.diagnostics().clone();
        let hub = state.change_hub().expect("workspace installs its watcher").clone();
        // A resident built before the watch arms reads drift by a throttled scan on a clock,
        // not from the event stream this test waits on. Arm the watch before anything is built.
        assert!(hub.wait_until_watching(), "the hub must arm before the residents are built");
        graph.ensure_loading();
        crate::graph::test_support::wait_ready(&graph);
        state.diagnostics().ensure_loading();
        crate::diagnostics_state::test_support::wait_ready(state.diagnostics());

        assert!(graph.has_installed_snapshot());

        let server = McpServer::new(McpProfile::Workspace, state);
        let token = tokio_util::sync::CancellationToken::new;
        let workspace_diagnostics = || {
            Parameters(DiagnosticsParams {
                action: "workspace".to_owned(),
                path: None,
                root_id: None,
                code: None,
                code_kind: None,
                environment: None,
                known_variables: Vec::new(),
                codes: Vec::new(),
                locale: None,
                min_severity: None,
                range_start: None,
                range_end: None,
                detail: None,
                max_findings: None,
                max_files: None,
                max_output_tokens: None,
            })
        };
        let search_status = server
            .workspace_search(
                Parameters(
                    serde_json::from_value::<WorkspaceSearchParams>(
                        serde_json::json!({"action":"status"}),
                    )
                    .unwrap(),
                ),
                token(),
            )
            .await
            .expect("search status before stale snapshot test");
        let status_body = search_status.structured_content.expect("search status body");
        assert_eq!(status_body["state"], "ready", "precondition: search resident is ready");
        let search_params = || {
            Parameters(
                serde_json::from_value::<WorkspaceSearchParams>(
                    serde_json::json!({"action":"search_code","query":"Считать","limit":5}),
                )
                .unwrap(),
            )
        };
        let warmed_search = server
            .workspace_search(search_params(), token())
            .await
            .expect("warm lexical/hybrid search before graph reload");
        assert!(
            warmed_search.structured_content.as_ref().unwrap().to_string().contains("Считать"),
            "precondition: warmed search has a positive hit"
        );
        let baseline_full = server
            .diagnostics(workspace_diagnostics(), token(), tasks::TaskCapable(false))
            .await
            .expect("full diagnostics baseline before graph reload");
        let rmcp::model::CallToolResponse::Complete(baseline_full) = baseline_full else {
            panic!("the baseline response was incomplete before graph reload");
        };
        let baseline_full = baseline_full.structured_content.expect("baseline response body");
        assert_eq!(baseline_full["result"]["baseline"]["state"], "full");
        assert_eq!(baseline_full["result"]["baseline"]["complete"], true);

        let resident_symbol = server
            .symbol_info(symbol_params("Сервер.Считать"), token(), tasks::TaskCapable(false))
            .await
            .expect("warm the target symbol in the installed resident before disk drift");
        let rmcp::model::CallToolResponse::Complete(resident_symbol) = resident_symbol else {
            panic!("the preloaded symbol response was incomplete");
        };
        let resident_symbol = resident_symbol.structured_content.unwrap();
        assert_eq!(resident_symbol["status"], "ok");
        assert!(resident_symbol["definition"]["line"].is_number());
        assert!(resident_symbol["signature"].is_string());

        // Hold the graph in its reload state before delivering disk drift, so this test
        // exercises stale serving without racing the real watcher into ownership handoff.
        graph.set_reload_running_for_test();
        assert!(matches!(graph.status(), crate::graph::GraphStatus::Ready { .. }));
        assert!(graph.is_reloading(), "published Ready graph reports its active reload");
        let changed_path = dir.path().join("CommonModules/Сервер/Ext/Module.bsl");
        let old_text = std::fs::read_to_string(&changed_path).unwrap();
        std::fs::write(&changed_path, format!("// сдвиг координат\n{old_text}")).unwrap();
        // `file_text` is revision-guarded: an un-applied disk edit must be refused rather
        // than combined with the resident's old ranges. Each read runs the normal diagnostics
        // drift path, and a read that still sees the old text waits for the hub to take in
        // another event before it tries again. The graph publication stays installed
        // meanwhile, and the subsequent tool assertions compare each service to its own
        // coherent resident snapshot during graph reload.
        let shifted_resident = loop {
            let seen = hub.generation();
            let observed = diagnostics.read(|resident, _| {
                let file_id = resident.file_id_for(&changed_path).expect("resident module");
                resident.analysis().file_text(file_id).to_string()
            });
            if let crate::diagnostics_state::ResidentOutcome::Ready(text, _) = observed {
                if text.starts_with("// сдвиг координат\n") {
                    break text;
                }
            }
            let after =
                hub.wait_for_change(seen, test_utils::wait::hang_guard(Duration::from_secs(60)));
            assert!(
                after > seen,
                "the watcher delivered no event for the disk edit within the hang guard"
            );
        };
        assert_eq!(shifted_resident, format!("// сдвиг координат\n{old_text}"));
        let graph_snapshot = graph.snapshot().expect("published graph handle");
        assert!(
            graph.cached_freshness(&graph_snapshot).stale,
            "Ready+Running publication was reported fresh before serving: {}",
            crate::graph::test_support::graph_state_summary(&graph)
        );

        let mut published_bodies = None;
        for phase in 0..2 {
            if phase == 1 {
                graph.set_loading_for_test();
                assert_eq!(graph.status(), crate::graph::GraphStatus::Loading);
                assert!(graph.is_reloading());
            }

            // Each tool must keep serving the installed generation with a stale marker
            // for both Ready+Running and Loading. The disk edit above moves every old
            // range, so equality across phases proves each answer stays on its resident.
            let mut request = params("overview", None);
            request.0.max_output_tokens = Some(1000);
            let graph_body =
                server.graph(request, token()).await.unwrap().structured_content.unwrap();
            assert_ne!(graph_body.get("status"), Some(&serde_json::json!("loading")));
            assert_eq!(graph_body["freshness"]["stale"], true);
            assert!(graph_body.get("eta_seconds").is_none(), "stale snapshot: {graph_body}");

            let sym_response = server
                .symbol_info(symbol_params("Сервер.Считать"), token(), tasks::TaskCapable(false))
                .await
                .expect("symbol_info must serve the installed resident during reload");
            let rmcp::model::CallToolResponse::Complete(sym_response) = sym_response else {
                panic!("symbol_info returned an incomplete response during reload");
            };
            let sym_body = sym_response.structured_content.expect("symbol_info response body");
            assert_eq!(sym_body["status"], "ok");
            assert_eq!(sym_body["freshness"]["stale"], true);
            assert_eq!(sym_body["doc"], "сдвиг координат");
            assert_eq!(
                sym_body["definition"]["line"], 2,
                "directive and declaration moved together"
            );
            assert_eq!(sym_body["definition"]["snippet"], "&НаСервере");
            assert_eq!(sym_body["definitions"][0]["location"]["range"]["start_line"], 2);
            assert_eq!(sym_body["definitions"][0]["location"]["enclosing_range"]["start_line"], 1);

            let unchanged = server
                .symbol_info(symbol_params("Клиент.Главная"), token(), tasks::TaskCapable(false))
                .await
                .expect("unchanged symbol remains available during reload");
            let rmcp::model::CallToolResponse::Complete(unchanged) = unchanged else {
                panic!("unchanged symbol unexpectedly became incomplete during reload");
            };
            let unchanged_body = unchanged.structured_content.unwrap();
            assert_eq!(unchanged_body["freshness"]["stale"], true);
            assert!(unchanged_body.get("signature").is_some());
            assert!(unchanged_body["definition"]["line"].is_number());
            assert!(unchanged_body["definitions"][0]["location"].is_object());

            let search_response = server
                .workspace_search(search_params(), token())
                .await
                .expect("search must serve the warmed lexical snapshot during reload");
            let search_body = search_response.structured_content.expect("search response body");
            assert!(
                search_body.to_string().contains("Считать"),
                "search must return a positive hit"
            );
            assert_eq!(search_body["freshness"]["stale"], true);
            assert!(search_body.get("stale").is_none(), "undeclared search field: {search_body}");

            let diag_response = server
                .diagnostics(
                    Parameters(DiagnosticsParams {
                        action: "file".to_owned(),
                        path: Some(changed_path.to_string_lossy().into_owned()),
                        root_id: None,
                        code: None,
                        code_kind: None,
                        environment: None,
                        known_variables: Vec::new(),
                        codes: Vec::new(),
                        locale: None,
                        min_severity: None,
                        range_start: None,
                        range_end: None,
                        detail: None,
                        max_findings: None,
                        max_files: None,
                        max_output_tokens: Some(4096),
                    }),
                    token(),
                    tasks::TaskCapable(false),
                )
                .await
                .expect("diagnostics file response");
            let rmcp::model::CallToolResponse::Complete(diag_response) = diag_response else {
                panic!("diagnostics returned an incomplete response during reload");
            };
            let diag_body = diag_response.structured_content.expect("diagnostics response body");
            assert_ne!(diag_body["status"], "loading");
            assert_eq!(diag_body["freshness"]["stale"], true);
            let mirror = diag_response
                .content
                .iter()
                .find_map(|block| match block {
                    rmcp::model::ContentBlock::Text(text) => {
                        serde_json::from_str::<serde_json::Value>(&text.text).ok()
                    }
                    _ => None,
                })
                .expect("diagnostics JSON text mirror");
            assert_eq!(
                mirror["freshness"]["stale"], true,
                "JSON mirror matches structured stale flag"
            );

            let diag_workspace = server
                .diagnostics(workspace_diagnostics(), token(), tasks::TaskCapable(false))
                .await
                .expect("diagnostics workspace response during graph reload");
            let rmcp::model::CallToolResponse::Complete(diag_workspace) = diag_workspace else {
                panic!("workspace diagnostics returned an incomplete response during reload");
            };
            let diag_workspace =
                diag_workspace.structured_content.expect("diagnostics workspace body");
            assert_eq!(diag_workspace["freshness"]["stale"], true);
            assert_eq!(diag_workspace["result"]["baseline"]["state"], "partial");
            assert_eq!(diag_workspace["result"]["baseline"]["complete"], false);
            assert_eq!(diag_workspace["result"]["baseline"]["resolved"], 0);

            let old_method_line = shifted_resident
                [..shifted_resident.find("Функция Считать").unwrap()]
                .matches('\n')
                .count();
            let method_chunk_start = |source: &str| {
                bsl_search::Chunker::source_chunks(source)
                    .into_iter()
                    .find(|chunk| {
                        chunk.chunk.name == "Считать"
                            && chunk.chunk.kind == bsl_search::ChunkKind::Function
                    })
                    .expect("search target function chunk")
                    .chunk
                    .line_start as usize
                    + 1
            };
            let old_chunk_line = method_chunk_start(&old_text);
            let shifted_chunk_line = method_chunk_start(&shifted_resident);
            let first_hit = &search_body["hits"][0];
            assert_eq!(first_hit["symbol"], "Считать");
            assert_eq!(first_hit["kind"], "function");
            assert_eq!(
                std::path::Path::new(first_hit["path"].as_str().unwrap()),
                std::path::Path::new("CommonModules/Сервер/Ext/Module.bsl")
            );
            let search_line = first_hit["line_start"].as_u64().unwrap() as usize;
            assert!(
                search_line == old_chunk_line || search_line == shifted_chunk_line,
                "search location must match the old or shifted function chunk: {search_line} not in [{old_chunk_line}, {shifted_chunk_line}]"
            );
            let function_diagnostic = diag_body["result"]["findings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|finding| finding["code"] == "FunctionShouldHaveReturn")
                .expect("function diagnostic uses a source range");
            assert_eq!(
                function_diagnostic["range"]["start_line"], old_method_line,
                "diagnostic source range follows the resident's shifted text"
            );
            let bodies = (
                graph_body["result"].clone(),
                sym_body["definition"].clone(),
                diag_body["result"]["findings"].clone(),
            );
            if let Some(published) = &published_bodies {
                assert_eq!(
                    &bodies, published,
                    "each tool keeps its published payload across reload states"
                );
            } else {
                published_bodies = Some(bodies);
            }
        }

        server.shutdown();
        drop(env);
    }

    /// Immediately as far as the lease goes: the handler waits for a handle to come back, for
    /// a bounded time, and never for the lock another process may hold.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn graph_handler_misses_immediately_when_preopened_handles_are_busy() {
        assert_busy_graph_handler_never_asks_the_lease(BusyGraphHandler::Graph).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resolve_names_misses_immediately_when_preopened_handles_are_busy() {
        assert_busy_graph_handler_never_asks_the_lease(BusyGraphHandler::ResolveNames).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn symbol_info_misses_immediately_when_preopened_handles_are_busy() {
        assert_busy_graph_handler_never_asks_the_lease(BusyGraphHandler::SymbolInfo).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn references_misses_immediately_when_preopened_handles_are_busy() {
        assert_busy_graph_handler_never_asks_the_lease(BusyGraphHandler::References).await;
    }

    /// A superseded process answers that its owner changed, whatever else is wrong with its
    /// graph: the client is told to open a new session rather than that the graph is gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_superseded_process_with_an_unusable_graph_says_its_owner_changed() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        let state = SharedState::workspace_with_cache(
            root.to_path_buf(),
            cache.clone(),
            bsl_platform::ProcessPlatform::instance(),
        )
        .unwrap();
        let graph = state.graph().clone();
        graph.ensure_first_build();
        crate::graph::test_support::wait_ready(&graph);
        crate::graph::test_support::mark_graph_unusable(
            &graph,
            "graph unavailable: the file in place could not be opened; it is rebuilt",
        );
        let server = McpServer::new(McpProfile::Workspace, state);
        let newer = crate::workspace_lease::WorkspaceLease::claim_cache(&cache);
        assert!(graph.is_superseded());

        let error = server
            .graph(params("overview", None), tokio_util::sync::CancellationToken::new())
            .await
            .expect_err("a superseded process serves no graph");
        assert_eq!(
            error.data.as_ref().and_then(|data| data["reason"].as_str()),
            Some("owner_changed"),
            "{error:?}"
        );
        newer.release();
        server.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn graph_actions_fail_when_superseded_snapshot_is_gone() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        let state = SharedState::workspace_with_cache(
            root.to_path_buf(),
            cache.clone(),
            bsl_platform::ProcessPlatform::instance(),
        )
        .unwrap();
        let graph = state.graph().clone();
        graph.ensure_first_build();
        crate::graph::test_support::wait_ready(&graph);
        let held = graph.snapshot().expect("the old daemon owns one open descriptor");
        let server = McpServer::new(McpProfile::Workspace, state);
        let newer = crate::workspace_lease::WorkspaceLease::claim_cache(&cache);
        assert!(graph.is_superseded(), "background ownership probing latches takeover");
        std::fs::write(cache.graph_db_path(), b"replacement").unwrap();

        let schema = server
            .graph(params("schema", None), tokio_util::sync::CancellationToken::new())
            .await
            .expect("schema stays static");
        assert!(schema.structured_content.is_some());

        let resolved = server
            .graph(resolve_params("Считать"), tokio_util::sync::CancellationToken::new())
            .await
            .expect("resolve still answers from non-graph providers");
        let resolved_body = resolved.structured_content.expect("resolve is structured");
        let graph_provider = resolved_body["result"]["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["provider"] == "graph")
            .expect("graph provider entry");
        assert_eq!(graph_provider["state"], "failed", "{resolved_body}");
        let reasons = &resolved_body["freshness"]["completeness"]["reasons"];
        assert!(
            reasons.as_array().unwrap().iter().any(|r| {
                r["code"] == "modality_degraded"
                    && r["detail"]
                        .as_str()
                        .is_some_and(|d| d.contains(crate::graph::SUPERSEDED_GRAPH_ERROR))
            }),
            "superseded resolve must report modality_degraded with owner_changed detail: {reasons}"
        );

        for (action, id) in
            [("overview", None), ("node", Some("method/CommonModule.X.Y")), ("overview", None)]
        {
            let error = server
                .graph(params(action, id), tokio_util::sync::CancellationToken::new())
                .await
                .expect_err(action);
            assert_eq!(error.message, crate::graph::SUPERSEDED_GRAPH_ERROR, "{action}");
        }

        assert!(graph.is_superseded());
        drop(held);
        newer.release();
        server.shutdown();
    }
}

#[cfg(test)]
mod tool_descriptions {
    use super::*;
    use expect_test::expect;
    use std::fmt::Write;

    /// Render a profile's `tools/list` into a stable text contract: every tool (sorted by
    /// name) with its description and each parameter field's description. A refactor that
    /// drops a tool description or a field doc changes this snapshot loudly, instead of
    /// silently shipping an empty contract to agents. The machine-readable declaration
    /// consumers read lives in [`crate::contract`]; this guards the prose agents read.
    /// Rebase with `UPDATE_EXPECT=1 cargo test -p mcp-server tool_descriptions`.
    fn render(tools: &[rmcp::model::Tool]) -> String {
        let mut tools: Vec<&rmcp::model::Tool> = tools.iter().collect();
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        let mut out = String::new();
        for tool in tools {
            let _ = writeln!(out, "## {}", tool.name);
            let _ =
                writeln!(out, "{}", tool.description.as_deref().unwrap_or("<MISSING DESCRIPTION>"));
            let props = contract::schema_properties(&tool.input_schema);
            if !props.is_empty() {
                let mut keys: Vec<&String> = props.keys().collect();
                keys.sort();
                for key in keys {
                    let desc = props[key]
                        .get("description")
                        .and_then(|d| d.as_str())
                        .unwrap_or("<no doc>");
                    let _ = writeln!(out, "  - {key}: {desc}");
                }
            }
            out.push('\n');
        }
        out
    }

    /// The description is what an agent reads BEFORE any outcome, so it must not name an
    /// axis the answer may contradict: an object module and its manager module are one
    /// `ambiguous` in one root, where `anchor_root_id` separates nothing. The clause points
    /// at the field that names the axis per answer, and this gate reads that clause alone —
    /// `anchor_root_id` is a legitimate word elsewhere in the same text.
    #[test]
    fn the_references_description_defers_to_the_answers_own_hint() {
        let enabled = vec!["references".to_string()];
        let router = McpServer::gated_router(
            McpProfile::Workspace,
            &ToolGate::for_launch(McpProfile::Workspace, &enabled),
        );
        let tools = router.list_all();
        let references = tools
            .iter()
            .find(|tool| tool.name == "references")
            .expect("the workspace router declares `references`");
        let description = references.description.as_deref().expect("a description");
        let start = description.find("`ambiguous`").expect("the description names `ambiguous`");
        let end = description[start..]
            .find("`not_found`")
            .map(|offset| start + offset)
            .expect("the description names `not_found`");
        let clause = &description[start..end];

        let zero = description
            .find("proven zero")
            .map(|at| &description[at..])
            .expect("the description promises a proven zero");
        assert!(
            zero.starts_with("proven zero unless")
                || zero[..80.min(zero.len())].contains("total_is_lower_bound"),
            "a walk cut short by `max_files` counts a floor, so the zero it reports proves \
             nothing: {zero}",
        );

        assert!(
            clause.contains("resolution_hint"),
            "the ambiguity clause must send the agent to the field that names the axis: {clause}",
        );
        assert!(
            !clause.contains("anchor_root_id"),
            "one axis cannot be promised for every ambiguity — same-root declarations have \
             none: {clause}",
        );
    }

    #[test]
    fn workspace_tools_contract() {
        let router = McpServer::gated_router(
            McpProfile::Workspace,
            &ToolGate::for_launch(McpProfile::Workspace, &[]),
        );
        let rendered = render(&router.list_all());
        assert!(!rendered.contains("<no doc>"), "every published parameter needs prose docs");
        expect![[r###"
            ## debug
            Drive a live 1C debugger session: attach, set breakpoints, step, and inspect state. Use
            to debug a running infobase — attach, break, then step and read locals/eval. Not for
            static analysis (use `diagnostics`) and not for running standalone code (use `execute`).
            Actions: `attach`/`disconnect`; `set_breakpoint`/`remove_breakpoint`; `continue`/`step`;
            `wait_stop`; `stack_trace`; `locals`; `eval`. State-reading actions are bounded by
            `max_output_tokens` and append a truncation note. Requires a reachable debug endpoint
            (`host` + `infobase`, default port 1550).
              - action: attach | disconnect | set_breakpoint | remove_breakpoint | continue | step |
            wait_stop | stack_trace | locals | eval.
              - auto_attach: `attach`: debug TARGET TYPES to attach, default `Client`, `ManagedClient`, `Server`,
            `ServerEmulation`, `HTTPService`; an empty or omitted list means that default (optional).
              - condition: `set_breakpoint`: conditional-breakpoint expression (optional).
              - config_root: `attach`: configuration source root (optional).
              - direction: `step`: `over`/`next`, `in`/`into`, or `out` (required).
              - expression: `eval`: BSL expression to evaluate in the current stop (required).
              - extensions: `attach`: `[name, root]` pairs for loaded extensions (optional).
              - host: `attach`: debugger host (required).
              - infobase: `attach`: infobase name (required).
              - line: `set_breakpoint`/`remove_breakpoint`: 1-based line (required).
              - max_output_tokens: Output budget in tokens (~4 chars each) for the state-reading actions `stack_trace`,
            `locals`, `wait_stop` and `eval`: a deep stack or a wide frame is truncated at a line
            boundary with a continuation note (default 6000).
              - module: `set_breakpoint`/`remove_breakpoint`: target module id (required).
              - port: `attach`: debugger port (default 1550).
              - stack_level: `locals`/`eval`: stack frame to evaluate in — frame 0 is the current frame, and the
            numbering matches the printed stack (optional, default 0).
              - target: `continue`/`step`: id of the halted target to act on, as `attach` or `wait_stop` print it
            (optional; default the target of the latest stop).
              - timeout_secs: `wait_stop`: max seconds to wait for a stop event (optional).

            ## diagnostics
            Semantic analyzer findings the compiler and grep cannot give you — unreachable code,
            type mismatch, unresolved calls, and 180+ other rules. Use to check a file or the whole
            config for issues, or to discover which rules exist. Not for finding code (use `search`)
            and not for call relationships (use `graph`). Actions: `catalog` — list rules (start here
            to learn the codes); `schema` — response shape; `status` — analysis readiness; `file` —
            per-finding results for one `.bsl` path; `snippet` — the same for BSL text that is not
            a file (code to run or paste), analysed inside a host module of the config, ranges
            relative to the text; `workspace` — a bounded per-code aggregate sweep of the whole
            config. Honours `max_output_tokens`/`max_findings` and flags truncation.
            Reads the resident host; while it builds it returns a retry envelope.
              - action: catalog | schema | status | file | snippet | workspace.
              - code: `snippet`: BSL text to analyse — statements or whole methods — that is not a file.
              - code_kind: `snippet`: statements | module (default: module when `code` declares a method, a
            variable section or a directive, else statements — wrapped into a procedure).
              - codes: `catalog`: narrow to these codes. `file`/`snippet`: keep only these codes.
              - detail: `file`/`snippet`: concise | detailed (default concise).
              - environment: `snippet`: server | client (default server) — picks the host when `path` is omitted,
            and the directive of the wrapper in a form module.
              - known_variables: `snippet`: names `code` reads that the runner provides (e.g. `Результат`), so they
            are not reported as unresolved or unused.
              - locale: `catalog`: ru | en (default ru) — title language.
              - max_files: `workspace`: cap on files swept (default 1000).
              - max_findings: `file`/`snippet`: cap on returned findings (default 200).
              - max_output_tokens: `catalog`/`file`/`snippet`/`workspace`: output budget in tokens (~4 chars each), minimum 256;
            a truncated response carries `budget_exhausted: true` and a `budget_hint` on how to narrow it
            (tighten `codes`/`min_severity`/range or raise the budget). When omitted, no token
            budget applies — only the action's own count caps (`max_findings`/`max_files`).
              - min_severity: `file`/`snippet`: inclusive severity floor error|warning|info|hint (default warning).
              - path: `file`: absolute or workspace-relative `.bsl` path, or a path relative to `root_id`.
            `snippet`: the host module whose context `code` is analysed in (optional).
              - range_end: `file`: 0-based last line to include (optional).
              - range_start: `file`: 0-based first line to include (optional).
              - root_id: `file`/`snippet`: the source root `path` is spelled against, as carried by every
            `search` code hit. Omit for a path already spelled against the workspace; `""` names
            the configuration.

            ## event_log
            Read the 1C infobase event log (журнал регистрации) through the deployed BSL_Analyzer
            extension. Use to inspect runtime events — errors, authentications, data changes —
            filtered by time, user, event, metadata object, or severity. Not for static analysis of
            source (use `diagnostics`): this reads live runtime records from a running infobase.
            Filters: `date_from`/`date_to`, `level`, `user`, `event`, `metadata`, and `contains`
            (post-read substring over the newest `limit` window). `limit` is newest-first (default
            100, max 1000) and bounds the record COUNT; `max_output_tokens` bounds the response
            SIZE and flags `budget_exhausted`. Requires the extension deployed with event-log read
            rights.
              - connection: Named live 1C connection (optional when only one/default connection exists).
              - contains: Case-insensitive substring filter over the comment/data columns, applied AFTER the
            platform read — so it narrows the already-`limit`-capped newest window, it does not
            scan the whole log. Widen `limit` if a match may lie deeper.
              - date_from: Lower time bound (inclusive), ISO-8601, e.g. `2026-07-05T00:00:00` or `2026-07-05`.
              - date_to: Upper time bound (inclusive), ISO-8601; a date without time (e.g. `2026-07-05`) covers
            the end of that day (`23:59:59`).
              - event: Event name, e.g. `_$Session$_.Authentication` or a metadata event like `_$Data$_.Post`.
              - level: Severity: Информация/Предупреждение/Ошибка/Примечание or Information/Warning/Error/Note.
              - limit: Max records (newest first), default 100, minimum 1, capped at 1000.
              - max_output_tokens: Output budget in tokens (~4 chars each) on top of the `limit` record cap — `limit`
            counts records, it does not bound their size. An over-budget read drops the oldest
            records, flags `budget_exhausted: true` and carries a `budget_hint` (default 6000);
            when the record cap fired too, the hint says raising the budget alone will not help.
            In the response, `returned` counts the records actually delivered and `total` the ones
            the platform read for this `limit` window — neither is the whole matching population,
            which the platform never reports.
              - metadata: Full metadata name to filter by, e.g. `Документ.ЗаказКлиента`.
              - user: Infobase user name (deleted users can only be matched by name).

            ## execute
            Run or syntax-check BSL code in an embedded interpreter. Use to confirm a snippet
            compiles, run a small script, or evaluate a single expression. Not for querying the
            database (use `query` for SDBL) and not for analyzer findings (use `diagnostics`).
            Actions: `check` — syntax-check `code`; `run` — execute `code`; `eval` — evaluate the
            single expression in `code`. `run`/`eval` execute code, so this tool is not read-only.
            `run` returns user messages in their original order, with explicit unavailable/truncated state.
            Interrupted transport reports `unknown_execution_state`; execution is never retried automatically.
            `max_output_tokens` bounds text and structured output together.
            For complete modules, a configured check_executor retains priority and never falls back.
            With no executor, epf_module_check explicitly enables only an admitted synthetic server
            Object module through HTTP; declarations are checked without invoking their bodies.
            Real metadata owners and unsupported/client contexts require the external executor.
              - action: check | run | eval.
              - code: BSL source to `check`/`run`, or the single expression to `eval`.
              - connection: Named live 1C connection (optional when only one/default connection exists).
              - context: Metadata owner or explicit synthetic context for module checks.
              - input_kind: Source kind for `check`: snippet (default) or complete module.
              - max_output_tokens: Output budget in tokens (~4 UTF-8 bytes each) for text and structured content together
            (default 6000). Truncated values or user messages are marked explicitly.
              - module_type: Expected module kind when `input_kind` is `module`.

            ## graph
            Whole-config semantic call graph: traverse who-calls-whom and object/metadata usage by
            durable node id. Use to understand call relationships and change impact — start with
            `overview` on an unfamiliar project, then `node`/`callers`/`callees`/`neighbors` on the
            ids it returns. Not for finding code by meaning (use `search`) and not for analyzer
            findings (use `diagnostics`). Actions: `overview`, `schema`, `status`, `resolve`
            (imprecise name → candidates, each with every address that works), `node`, `source`,
            `neighbors`, `callers`, `callees`. Source-bearing actions honour `max_output_tokens`
            and flag `budget_exhausted` on truncation. Lazily indexes on first use; while it
            builds, traversal returns a retry envelope — but `resolve` answers anyway, from the
            name dictionary, and names every source it could not consult.
              - action: overview | schema | status | node | source | neighbors | callers | callees | resolve
              - call_sites: Ask each edge where its call is written — for `neighbors`/`callers`/`callees`
            (default: false). Off, an edge carries no `call_site*` key at all, which is how an
            edge nobody asked about is told apart from one that has no place.
              - depth: Traversal depth for neighbors (default: 1).
              - detail: names | signatures | bodies (default: signatures).
              - dir: in | out | both — only for `neighbors` (default: in).
              - edge_kinds: Keep only edges of these kinds (call/manager_creates/manager_access/query_ref/
            contains/data_binding) — lets metadata-impact queries isolate e.g. only `query_ref`.
              - id: Durable node id (required for node/neighbors/callers/callees).
              - ids: Durable node ids (required for `source`).
              - max_call_sites: Cap on places per edge when `call_sites` is on (default: 20, max: 200). What the cap
            cuts is declared: `call_sites_total` counts the places before any are shown.
              - max_nodes: Server-side cap on returned neighbour nodes (default: 50).
              - max_output_tokens: Output budget in tokens (~4 chars each) for source-bearing actions: `source`
            (default 4000) and `node`/`neighbors` at `detail=bodies` (default 6000). When the
            body output is truncated the response carries `budget_exhausted: true`.
              - provenance: Keep only edges with these provenances (resolved/inferred/visibility_blocked/unresolved).
              - query: Imprecise lookup string (required for `resolve`): wrong casing, a bare method/object
            name, or a partial id.
              - top: How many top-centrality methods to include in `overview` (default: 20).

            ## metadata
            Browse source/live metadata, managed and ordinary forms, report schemas and templates.
            Use to answer "what objects exist / what does object X contain / what is on form Y" —
            attributes, tabular sections, forms, types — straight from the metadata substrate. Not
            for call relationships (use `graph`) and not for finding code by meaning (use `search`).
            Actions: `info` — source-only configuration summary; `tree` — the metadata object tree (filterable);
            `object` — one object's structure (needs `object_type` + `object_name`); `form` — a
            source-only form layout (needs `object_type`); `template` — source template contents; `status` — resident readiness.
            For `object`, use a singular analyzer type (`Документ`) in source mode or auto without
            `connection`, and a plural live-service collection (`Документы`) in infobase mode or auto
            with `connection`; the server does not convert between the forms. Reads the
            resident analysis host; while it builds it returns a retry envelope, not an error —
            `structuredContent.status == "loading"`, same field `diagnostics`/`graph` set, so retry
            shortly instead of reading the answer as "no such object".
              - action: info (source only) | tree | object | form | template (source only) | status.
              - connection: Named live 1C connection for `mode=infobase` (optional).
              - filter: `tree`: case-insensitive substring to narrow the returned tree (optional).
              - form_name: `form`: form name (optional; omit to list the owner's forms).
              - max_items: `tree` in infobase mode: maximum returned objects (default 100, max 1000).
              - max_output_tokens: `tree`/`object`/`info`: output budget in tokens (~4 UTF-8 bytes each)
            for `content` and `structuredContent` together (default 6000).
              - meta_type: `tree` in infobase mode: metadata collection, e.g. `Справочники`/`Documents`.
              - mode: auto | source | infobase (default auto).
              - name_mask: `tree` in infobase mode: case-insensitive object name/synonym substring.
              - object_name: Metadata object name, e.g. `ЗаказКлиента`. Required for `object`; for `form` it
            selects the owner object (omit for a configuration-level common form).
              - object_type: Mode-dependent metadata object type. Use a singular analyzer type for `mode=source`
            and `mode=auto` without `connection`, e.g. `Документ`/`Справочник`/`ОбщийМодуль`.
            Use a plural live-service collection for `mode=infobase` and `mode=auto` with
            `connection`, e.g. `Документы`/`Справочники`. Forms are source-only. Required for
            `object`, `form` and `template`; values are passed through without singular/plural conversion.
              - predefined_code: `object`: exact predefined account code in the selected chart of accounts (optional).
              - root_id: Source `form`/`template`/Role or ChartOfAccounts object: empty for base, extension label for its visible scope; omit for `form`/`template` to include extensions.
              - template_name: `template`: template name (optional; omit to list the owner's templates).

            ## outline
            The map of ONE `.bsl` file: its `#Область` tree, the procedures, functions and module
            variables it declares, each with its export flag, compilation directives, parameters
            (with `Знач` and default values) and 0-based UTF-16 ranges. Method BODIES are never
            returned — read the file for those, or ask `search`; the regions inside them are listed in
            `body_regions`. Use it to get to know a module or to find a declaration. Params: `path`
            (required) with optional `root_id` naming the source root it is spelled against, `mode`
            (`full` | `regions` — the region skeleton alone, for a big module), `max_output_tokens`.
            Answers from one parse of that file: no index is built, nothing is ever `loading`, and
            the answer is the same whether or not the workspace has been analysed.
              - max_output_tokens: Output budget in tokens (~4 chars each); an over-budget map stops partway through the
            file and the response carries `truncated: true` with a `budget_hint` (default 6000).
              - mode: `full` (default) — every region and declaration; `regions` — the regions alone, for a
            module too big to read method by method.
              - path: Absolute or workspace-relative `.bsl` path, or a path relative to `root_id`.
              - root_id: The source root `path` is spelled against, as carried by every `search` code hit. Omit
            for a path already spelled against the workspace; `""` names the configuration. An
            extension repeats the configuration's layout, so the same relative path exists under
            several roots and the pair is what names one file.

            ## query
            Validate or execute SDBL (the 1C query language) against the configuration schema. Use
            to check a query for errors before shipping it, to run a read-only query, or to fetch
            the query-language schema. Not for browsing metadata structure (use `metadata`) and not
            for BSL code (use `execute`). Actions: `validate` — parse and type-check a query (`query`
            required); `execute` — run it (`query` required; optional `limit`, `parameters`);
            `schema` — the SDBL schema reference. `execute` output is bounded by `max_output_tokens`
            on top of `limit` and appends a truncation note.
              - action: validate | execute | schema.
              - connection: Named live 1C connection (optional when only one/default connection exists).
              - limit: `execute`: cap on returned rows (optional, minimum 1).
              - max_output_tokens: `execute`: output budget in tokens (~4 chars each) on top of the `limit` row cap —
            `limit` bounds how many rows come back, nothing bounds how wide they are. An
            over-budget table is truncated at a row boundary with a note (default 6000); when the
            row cap fired too, the note says raising the budget alone will not help.
              - parameters: `execute`: named SDBL query parameters (`Param` or `&Param` → value; for dates pass
            `{"type": "date", "value": "YYYY-MM-DD[THH:MM:SS]"}` or use `ДАТАВРЕМЯ(...)` in SQL) (optional).
              - query: SDBL text — required for `validate`/`execute`, omitted for `schema`.
              - root_id: `validate`: the configuration root the query is meant for — `""` for the configuration,
            an extension's id otherwise. An assertion about context, not a narrowing knob: an id
            that is not registered fails the call, a registered one is echoed back in `context`.

            ## search
            Search project code or the built-in platform reference from the workspace profile.
            Actions: `search_code` searches project source; `find_docs`/`search_docs` search platform
            reference text; `list_platform` lists exact platform entities; `status` reports project
            code-index readiness. Not for walking call relationships — use `graph` — or analyzer
            findings — use `diagnostics`. While an index warms up its search action returns a retry
            envelope; retry shortly. Hits arrive twice: a listing for people in the text block, and
            the same hits in `structuredContent` — `{schema_version, hits: [{rank, modality, root_id, path,
            line_start, line_end, location, symbol, kind, graph_id, snippet, snippet_truncated_lines,
            snippet_truncated}], shown, total, budget_exhausted?, degraded?, freshness}`.
            `location` is the shared location contract (0-based, end-exclusive, UTF-16 columns,
            `(root_id, path)` as the file key) and `freshness` carries machine-readable completeness; the 1-based `line_start`/`line_end`
            stay as they were. Read the structured form: it is the versioned
            contract, whereas the text layout may be reformatted in any release. Absent fields mean
            absent facts — no `symbol` is a file/header chunk, no `graph_id` means the hit has no
            durable id to pass to `graph`. `total` is the ranked list before the output budget cut
            it (already bounded by `limit`), not the configuration-wide match count.
              - action: Requested search, platform-listing, or lifecycle action.
              - kind: Optional platform entity kind: type, method, property, constructor, or global_function.
              - limit: Cap on returned platform-reference hits (default 10, max 50).
              - max_output_tokens: Output budget in tokens (~4 chars each) for text and structured content together.
              - name: Optional case-insensitive substring of the Russian or English platform entity name.
              - query: Free-text query for the selected search action.

            ## source_pause
            Make this server stop reading the workspace sources while an external tool rewrites
            them in bulk (a Designer configuration dump fails with a sharing violation on every file
            the server holds open). Actions: `pause` — stay away for `seconds` (default 120, at
            most 1800; a repeat call renews the deadline); `resume` — read again now, re-reading
            what changed meanwhile; `status` — whether a pause is in force and until when. The same
            switch is the file `<workspace>/.bsl-analyzer/watch-paused` (content: deadline in epoch
            seconds; empty = two minutes from the file's mtime), for a build step that cannot reach
            this tool. A pause ends by itself at its deadline. While paused, answers that need a
            fresh read of the sources wait for the end of the pause.
              - action: status | pause | resume.
              - seconds: `pause`: how long to stay away from the sources, in seconds (default 120, at most
            1800). Calling `pause` again renews the deadline.

            ## symbol_info
            One symbol's consolidated card: kind, signature, type, doc, definition site, and a
            usages summary — by qualified name. Use to answer "what is X / where is it defined / what
            does it return / who calls it" for a single symbol in ONE call, instead of chaining
            hover + definition + references. Pass `symbol` (a common-module method
            `ОбщегоНазначения.ЗначениеРеквизитаОбъекта`, a metadata object `Справочник.Товары` or its
            attribute `Справочник.Товары.Артикул`, an object/manager method
            `Документ.ЗаказКлиента.Провести`, or a platform member `СтрНайти`); for a local/parameter
            with no qualified name pass `path`+`line` instead. An imprecise `symbol` returns candidate
            ids (not an error) — resolve one, or open it in `graph`. Not for finding code by meaning
            (use `search`), whole-object browsing (use `metadata`), or the full caller list (use
            `graph` with the returned `graph_id`). Reads the resident host; while it builds it returns
            a retry envelope. The `usages` summary needs the call graph; if it is still indexing the
            core card is still served with `usages_unavailable`.
              - column: `path`: 0-based offset within the line of the symbol occurrence, counted in UTF-16
            units — the unit every column this server publishes is counted in, so a
            `range.start_character` out of any answer goes straight back in (default 0).
              - include: Card sections to include: any of `definition` | `type` | `doc`. Empty = all. `usages`
            is always a summary and is added when the call graph is ready.
              - line: `path`: 0-based line of the symbol occurrence.
              - locale: Type/label language: `ru` (default) or `en`.
              - max_output_tokens: Output budget in tokens (~4 chars each); an over-budget member list is trimmed and the
            response carries `truncated: true` with a `budget_hint` (default 6000).
              - member_kind: Keep only members of this machine kind; does not affect symbol resolution or `include`.
              - member_name: Keep only members with this exact case-insensitive name.
              - path: Positional fallback for locals/parameters that have no qualified name: absolute or
            workspace-relative `.bsl` path, or a path relative to `root_id`. Requires `line`.
              - root_id: `path`: the source root that path is spelled against, as carried by every `search`
            code hit. Omit for a path already spelled against the workspace; `""` names the
            configuration. An extension repeats the configuration's layout, so the same relative
            path exists under several roots and the pair is what names one file.
              - symbol: Qualified name of the symbol (primary input): a common-module method
            (`ОбщегоНазначения.ЗначениеРеквизитаОбъекта`), a metadata object (`Справочник.Товары`)
            or its attribute (`Справочник.Товары.Артикул`), an object/manager module method
            (`Документ.ЗаказКлиента.Провести`), or a platform member (`СтрНайти`, `Массив.Добавить`).
            Case-insensitive; the MdoType keyword accepts singular or plural, RU or EN.

            ## syntax_help
            Look up one platform member's reference card — signature, parameters, and description —
            from the built-in platform data. Available in both profiles. Use `name` with optional
            `type_name` for the legacy lookup, or the mutually exclusive `reference_id` returned by
            `search(action="list_platform")` for an exact entity.
              - max_output_tokens: Output budget in tokens (~4 chars each) for Markdown and structured content together.
              - name: Platform member name to look up, e.g. `СтрНайти` or a type method.
              - reference_id: Exact stable identifier returned by `search(action="list_platform")`.
              - type_name: Owning platform type when `name` is a member of a specific type (optional).

        "###]].assert_eq(&rendered);
    }

    #[test]
    fn reference_tools_contract() {
        let router = McpServer::gated_router(
            McpProfile::Reference,
            &ToolGate::for_launch(McpProfile::Reference, &[]),
        );
        let rendered = render(&router.list_all());
        assert!(!rendered.contains("<no doc>"), "every published parameter needs prose docs");
        expect![[r###"
            ## its_help
            Ask the ITS expert-help knowledge base a natural-language question about the 1C platform
            and development standards. Use for conceptual "how / why" questions. For one member's
            signature use `syntax_help`; for doc keyword search use `search`. Params: `question`
            (required), optional `max_output_tokens` bounding a long answer.
              - max_output_tokens: Output budget in tokens (~4 chars each); a long answer is truncated at a line boundary
            with a continuation note (default 6000).
              - question: Natural-language question for the ITS expert help.

            ## search
            Search the platform reference documentation index (not project code). Use to find
            platform API documentation by keyword or meaning. For project code search use the
            workspace profile's `search`; for one platform member's signature use `syntax_help`.
            Actions: `find_docs` / `search_docs` — doc search (`query` required; `limit` default 10,
            max 50); `list_platform` — exact built-in entity listing; `status` — index readiness.
            While the index warms up a doc search returns a retry
            envelope. Hits arrive twice: a listing for people in the text block, and the same hits
            in `structuredContent` — `{schema_version, hits: [{rank, score, path, line_start,
            line_end, symbol, kind, snippet, snippet_truncated_lines}], shown, total,
            budget_exhausted?}`. Read the structured form: it is the versioned contract, whereas the
            text layout may be reformatted in any release. `score` is the ranker's own number —
            comparable within one response, meaningless across searches or backends.
              - action: Requested search, platform-listing, or lifecycle action.
              - kind: Optional platform entity kind: type, method, property, constructor, or global_function.
              - limit: Cap on returned hits (default 10, max 50).
              - max_output_tokens: Output budget in tokens (~4 chars each) for text and structured content together.
              - name: Optional case-insensitive substring of the Russian or English platform entity name.
              - query: Free-text query.

            ## syntax_help
            Look up one platform member's reference card — signature, parameters, and description —
            from the built-in platform data. Available in both profiles. Use `name` with optional
            `type_name` for the legacy lookup, or the mutually exclusive `reference_id` returned by
            `search(action="list_platform")` for an exact entity.
              - max_output_tokens: Output budget in tokens (~4 chars each) for Markdown and structured content together.
              - name: Platform member name to look up, e.g. `СтрНайти` or a type method.
              - reference_id: Exact stable identifier returned by `search(action="list_platform")`.
              - type_name: Owning platform type when `name` is a member of a specific type (optional).

        "###]].assert_eq(&rendered);
    }
}

/// A `resolve` answer whose sources were not all consulted says so in its own envelope.
///
/// The reason travels from the dictionary's verdict through an envelope this action assembles
/// for itself — not the one `node` and its neighbours share — so nothing below the handler
/// covers it. A `resolve` that stopped carrying its `Completeness` would hand a consumer an
/// empty list with no hint that a source was never asked, which is exactly the emptiness that
/// cannot be told from a proven zero.
///
/// The graph's verdict is an INPUT here rather than something to wait for, and the stand makes
/// it one: it takes the graph's first build itself — production's own single flight, claimed
/// inside the boot before any thread that boot starts can claim it — and holds it across the
/// whole call. The source is unconsulted because nothing may build it, and the hold is read on
/// both sides of the handler rather than assumed.
///
/// A lease claimed before the constructor does NOT establish this: the constructor claims one of
/// its own, which is newer, so the graph is free to build from the moment it exists. That left
/// the verdict a race between the boot's publish and this call — about 15ms wide on an idle
/// machine — which is exactly the wager a lifecycle precondition has to replace.
///
/// The same answer is asked for a second way: an independent graph, claimed as an external
/// build before it is installed in the state, which no boot worker ever receives. One stand
/// holds production's own first build, the other hands the state a graph nobody can publish;
/// both must read as partial.
#[cfg(test)]
mod resolve_envelope {
    use super::*;
    use std::time::Duration;

    fn resolve_params(query: &str) -> Parameters<GraphParams> {
        Parameters(GraphParams {
            action: "resolve".to_owned(),
            id: None,
            query: Some(query.to_owned()),
            ids: Vec::new(),
            max_output_tokens: None,
            detail: None,
            dir: None,
            depth: None,
            max_nodes: None,
            provenance: Vec::new(),
            edge_kinds: Vec::new(),
            top: None,
            call_sites: None,
            max_call_sites: None,
        })
    }

    /// A backend shut down however the test leaves. An assertion that fires mid-answer would
    /// otherwise leave a boot working on a temporary directory the test is about to remove.
    struct ServerUnderTest(McpServer);

    impl std::ops::Deref for ServerUnderTest {
        type Target = McpServer;

        fn deref(&self) -> &McpServer {
            &self.0
        }
    }

    impl Drop for ServerUnderTest {
        fn drop(&mut self) {
            self.0.shutdown();
        }
    }

    /// What a `resolve` for a name no source holds must say while the graph is unconsulted: an
    /// empty list, the graph named as not ready, and a completeness that is partial for that
    /// reason.
    fn assert_partial_while_the_graph_is_unconsulted(body: &serde_json::Value) {
        let candidates = body["result"]["candidates"]
            .as_array()
            .unwrap_or_else(|| panic!("the answer carries a candidate list: {body}"));
        assert!(candidates.is_empty(), "no source holds this name: {body}");

        let graph_state = body["result"]["providers"]
            .as_array()
            .unwrap_or_else(|| panic!("the answer names its providers: {body}"))
            .iter()
            .find(|p| p["provider"] == "graph")
            .unwrap_or_else(|| panic!("`graph` is named among the sources: {body}"))["state"]
            .as_str()
            .unwrap_or_else(|| panic!("`graph` carries a state: {body}"))
            .to_owned();
        assert_eq!(graph_state, "not_ready", "{body}");
        assert_eq!(body["freshness"]["completeness"]["status"], "partial", "{body}");

        let codes: Vec<&str> = body["freshness"]["completeness"]["reasons"]
            .as_array()
            .unwrap_or_else(|| panic!("a partial answer carries reasons: {body}"))
            .iter()
            .filter_map(|r| r["code"].as_str())
            .collect();
        assert!(
            codes.contains(&"index_building"),
            "an empty list while a source is unconsulted must not read as complete: {body}",
        );
    }

    async fn resolve_nothing(server: &McpServer) -> serde_json::Value {
        server
            .graph(
                resolve_params("ЗаведомоНесуществующееИмяСимвола"),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .expect("resolve answers whatever the graph is doing")
            .structured_content
            .expect("a structured body")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unconsulted_source_makes_the_resolve_envelope_partial() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        let (state, held) = crate::graph::test_support::holding_the_first_build(|| {
            SharedState::workspace_with_cache(
                root.to_path_buf(),
                cache,
                bsl_platform::ProcessPlatform::instance(),
            )
            .expect("valid workspace project")
        });
        assert!(
            held.holds_unconsulted(),
            "the stand does not hold the graph's first build: {:?}",
            state.graph().status(),
        );
        state.diagnostics().ensure_loading();
        crate::diagnostics_state::test_support::wait_ready(state.diagnostics());
        let server = ServerUnderTest(McpServer::new(McpProfile::Workspace, state));

        let mut overview_request = resolve_params("ignored");
        overview_request.0.action = "overview".to_owned();
        overview_request.0.query = None;
        assert!(!server.0.state.graph().has_installed_snapshot());
        let overview = server
            .graph(overview_request, tokio_util::sync::CancellationToken::new())
            .await
            .expect("cold overview answers with a retry envelope");
        let overview_body = overview.structured_content.expect("structured loading body");
        assert_eq!(overview_body["status"], "loading");
        assert!(overview_body.get("eta_seconds").is_none());
        assert!(!server.0.state.graph().has_installed_snapshot());
        assert!(held.holds_unconsulted(), "overview released the first-build hold");

        let body = resolve_nothing(&server).await;

        // The whole answer was assembled with the build still held, so what it says about the
        // graph is what the graph was, not what it became.
        assert!(held.holds_unconsulted(), "the graph was built out from under the answer: {body}",);
        assert_partial_while_the_graph_is_unconsulted(&body);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[allow(
        clippy::await_holding_lock,
        reason = "serialize environment-dependent fixture across its async calls"
    )]
    async fn cold_loading_estimates_remaining_time_after_a_completed_build_interval() {
        let _env_lock = crate::state::test_support::env_lock();
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        let graph =
            crate::graph::GraphState::for_workspace_with_cache(root.to_path_buf(), cache.clone())
                .with_build_candidate_hook_for_test(std::sync::Arc::new(move |_| {
                    entered_tx.send(()).expect("test is waiting for the producer boundary");
                    let release = release_rx.lock().unwrap();
                    crate::test_wait::recv(&release, "test releases the producer boundary");
                }));

        let (state, _old_graph_hold) = crate::graph::test_support::holding_the_first_build(|| {
            SharedState::workspace_with_cache(
                root.to_path_buf(),
                cache,
                bsl_platform::ProcessPlatform::instance(),
            )
            .expect("valid workspace project")
        });
        let state = state.with_graph_for_test(graph.clone());
        let server = ServerUnderTest(McpServer::new(McpProfile::Workspace, state));
        let mut overview_request = resolve_params("ignored");
        overview_request.0.action = "overview".to_owned();
        overview_request.0.query = None;
        graph.ensure_loading();

        entered_rx
            .recv_timeout(test_utils::wait::hang_guard(Duration::from_secs(60)))
            .expect("real graph producer reached the post-persistence boundary");
        assert_eq!(graph.status(), crate::graph::GraphStatus::Loading);
        assert!(!graph.has_installed_snapshot());
        let response = server
            .graph(overview_request, tokio_util::sync::CancellationToken::new())
            .await
            .expect("cold overview remains a loading response before publication");
        let body = response.structured_content.expect("structured loading response");
        assert_eq!(body["status"], "loading");
        assert!(body["eta_seconds"].as_u64().is_some_and(|seconds| seconds > 0), "{body}");
        assert!(!graph.has_installed_snapshot());

        release_tx.send(()).expect("release the producer after observing its ETA");
        crate::graph::test_support::wait_ready(&graph);
        assert!(graph.cold_build_eta_seconds().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_externally_claimed_graph_makes_the_resolve_envelope_partial() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        let graph =
            crate::graph::GraphState::for_workspace_with_cache(root.to_path_buf(), cache.clone());
        assert!(graph.try_begin_external_build(), "the stand owns the graph's build");
        let state = SharedState::workspace_with_cache(
            root.to_path_buf(),
            cache,
            bsl_platform::ProcessPlatform::instance(),
        )
        .expect("valid workspace project")
        .with_graph_for_test(graph.clone());
        state.diagnostics().ensure_loading();
        crate::diagnostics_state::test_support::wait_ready(state.diagnostics());
        let server = ServerUnderTest(McpServer::new(McpProfile::Workspace, state));
        assert_eq!(graph.status(), crate::graph::GraphStatus::Loading);

        let body = resolve_nothing(&server).await;

        assert_eq!(graph.status(), crate::graph::GraphStatus::Loading);
        assert_partial_while_the_graph_is_unconsulted(&body);
    }
}

/// Each tool consults the stale-miss rescan hatch on ITS OWN miss and on nothing else.
///
/// What the consultation is worth is settled elsewhere, on stands where the answer itself
/// changes; what is settled here is that the tool asks — and that it does not ask for an
/// answer nobody doubted, which is what a policy applied unconditionally would do.
///
/// How MANY forces one consultation spends is not this module's statement: a force the storm
/// guard declines is waited out and asked again, so a miss spends one force or two depending
/// on whether a drift scan ran within the floor just before — which is the change hub's
/// health, not the tool's business. That count has its own deterministic gates beside the
/// policy, in `diagnostics_state::session`. Counted here are the CONSULTATIONS, of which the
/// contract admits exactly one; a tolerance over forces would accept a second consultation
/// as one whose first force happened to be declined.
#[cfg(test)]
mod rescan_hatch_consultations {
    use super::*;
    use crate::diagnostics_state::DiagnosticsState;

    const DECLARED: &str = "Сервер.Считать";
    const ABSENT: &str = "Сервер.НетТакогоИмени";

    fn stand() -> (tempfile::TempDir, McpServer, DiagnosticsState) {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        // Use a manual hub so post-ready disk writes do not race a live OS watcher
        // before the metadata miss exercises the rescan hatch.
        let state = SharedState::workspace_with_manual_hub(root.to_path_buf())
            .expect("valid workspace project");
        state.diagnostics().ensure_loading();
        crate::diagnostics_state::test_support::wait_ready(state.diagnostics());
        let diag = state.diagnostics().clone();
        (dir, McpServer::new(McpProfile::Workspace, state), diag)
    }

    fn token() -> tokio_util::sync::CancellationToken {
        tokio_util::sync::CancellationToken::new()
    }

    #[track_caller]
    fn assert_hatch_consulted(diag: &DiagnosticsState, before: usize, what: &str) {
        let consulted = diag.stale_miss_consultations() - before;
        assert_eq!(consulted, 1, "{what} consults the hatch exactly once");
    }

    fn metadata_params(object_type: &str, object_name: &str) -> Parameters<MetadataParams> {
        Parameters(MetadataParams {
            action: "object".to_owned(),
            filter: None,
            meta_type: None,
            name_mask: None,
            max_items: None,
            object_type: Some(object_type.to_owned()),
            object_name: Some(object_name.to_owned()),
            form_name: None,
            root_id: None,
            template_name: None,
            predefined_code: None,
            max_output_tokens: None,
            connection: None,
            mode: None,
        })
    }

    fn symbol_params(symbol: &str) -> Parameters<SymbolInfoParams> {
        Parameters(SymbolInfoParams {
            symbol: Some(symbol.to_owned()),
            root_id: None,
            path: None,
            line: None,
            column: None,
            include: Vec::new(),
            member_kind: None,
            member_name: None,
            locale: None,
            max_output_tokens: None,
        })
    }

    fn references_params(symbol: &str) -> Parameters<ReferencesParams> {
        Parameters(ReferencesParams {
            symbol: Some(symbol.to_owned()),
            anchor_root_id: None,
            root_id: None,
            path: None,
            line: None,
            column: None,
            line_content: None,
            area_root_id: None,
            area_path_prefix: None,
            kinds: Vec::new(),
            include_declaration: None,
            limit: None,
            max_files: None,
            include_preview: None,
            max_output_tokens: None,
        })
    }

    /// An absent object on disk must NOT trigger a full workspace tree walk (#1106, #1127),
    /// whereas a newly created descriptor on disk MUST trigger the rescan hatch and resolve.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn metadata_object_consults_the_rescan_hatch_on_a_resolvable_type_miss() {
        let (dir, server, diag) = stand();

        let before_consult = diag.stale_miss_consultations();
        let before_scans = diag.scan_count();
        let _ = server
            .metadata(
                metadata_params("Справочник", "НетТакогоОбъекта"),
                token(),
                tasks::TaskCapable(false),
            )
            .await;
        assert_eq!(
            diag.stale_miss_consultations(),
            before_consult,
            "absent descriptor on disk must skip the full rescan"
        );
        assert_eq!(
            diag.scan_count(),
            before_scans,
            "absent descriptor on disk must not walk the workspace tree"
        );

        let before = diag.stale_miss_consultations();
        let _ = server
            .metadata(
                metadata_params("НеизвестныйТип", "НетТакогоОбъекта"),
                token(),
                tasks::TaskCapable(false),
            )
            .await;
        assert_eq!(
            diag.stale_miss_consultations(),
            before,
            "control: an unresolvable type does not"
        );

        // Positive control: adding a catalog descriptor on disk after ready must be detected
        // by the targeted probe, trigger the rescan hatch, and return the object card.
        let catalogs = dir.path().join("Catalogs");
        std::fs::create_dir_all(&catalogs).unwrap();
        std::fs::write(
            catalogs.join("ПозднийСправочник.xml"),
            "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><Catalog uuid='00000000-0000-0000-0000-000000000099'><Properties><Name>ПозднийСправочник</Name></Properties></Catalog></MetaDataObject>",
        )
        .unwrap();
        let before = diag.stale_miss_consultations();
        let found = server
            .metadata(
                metadata_params("Справочник", "ПозднийСправочник"),
                token(),
                tasks::TaskCapable(false),
            )
            .await
            .expect("newly created descriptor must be found after targeted rescan");
        assert_hatch_consulted(&diag, before, "a descriptor present on disk");
        let rmcp::model::CallToolResponse::Complete(result) = found else {
            panic!("inline response expected");
        };
        assert_eq!(result.structured_content.unwrap()["object"]["name"], "ПозднийСправочник");

        server.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn metadata_object_returns_base_and_local_fields_for_a_partial_adopted_register() {
        fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_tree(&entry.path(), &target);
                } else {
                    std::fs::copy(entry.path(), target).unwrap();
                }
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../bsl-metadata/fixtures/extension_common_attributes");
        let base = root.join("src/cf");
        let extension = root.join("src/cfe/ext");
        copy_tree(&fixture.join("base"), &base);
        copy_tree(&fixture.join("extensions/explicit-use"), &extension);
        std::fs::write(
            root.join("bsl-analyzer.toml"),
            "[source]\nroot = \"src/cf\"\nextensions = [{ name = \"Ext\", path = \"src/cfe/ext\", scope = \"InfoBase\" }]\n",
        )
        .unwrap();

        let overlay_register = extension.join("InformationRegisters/BaseRegister.xml");
        let mut xml = std::fs::read_to_string(&overlay_register).unwrap();
        assert!(xml.contains("0974fddb-727e-5ee2-bbb2-f9896e3c8862"));
        xml = xml.replace(
            "0974fddb-727e-5ee2-bbb2-f9896e3c8862",
            "00000000-0000-0000-0000-000000000000",
        );
        let local_fields = "<Dimension uuid=\"f0000000-0000-0000-0000-000000000001\"><Properties><Name>LocalKey</Name><Type><v8:Type>xs:string</v8:Type><v8:StringQualifiers><v8:Length>20</v8:Length><v8:AllowedLength>Variable</v8:AllowedLength></v8:StringQualifiers></Type></Properties></Dimension><Resource uuid=\"f0000000-0000-0000-0000-000000000002\"><Properties><Name>LocalAmount</Name><Type><v8:Type>xs:decimal</v8:Type><v8:NumberQualifiers><v8:Digits>10</v8:Digits><v8:FractionDigits>0</v8:FractionDigits><v8:AllowedSign>Any</v8:AllowedSign></v8:NumberQualifiers></Type></Properties></Resource>";
        assert!(xml.contains("<ChildObjects/>"));
        xml =
            xml.replace("<ChildObjects/>", &format!("<ChildObjects>{local_fields}</ChildObjects>"));
        std::fs::write(&overlay_register, xml).unwrap();

        let project = crate::project::at(root).expect("base and extension project resolves");
        let cache = crate::cache::WorkspaceCacheLayout::for_project(
            &project,
            Some(&dir.path().join("cache")),
            root,
            None,
        )
        .unwrap();
        let state = SharedState::workspace_with_cache(
            root.to_path_buf(),
            cache,
            bsl_platform::ProcessPlatform::instance(),
        )
        .unwrap();
        state.diagnostics().ensure_loading();
        crate::diagnostics_state::test_support::wait_ready(state.diagnostics());
        let server = McpServer::new(McpProfile::Workspace, state.clone());
        let response = server
            .metadata(
                metadata_params("РегистрСведений", "BaseRegister"),
                token(),
                tasks::TaskCapable(false),
            )
            .await
            .expect("the metadata object consumer resolves the partial register");
        let rmcp::model::CallToolResponse::Complete(result) = response else {
            panic!("the metadata response is inline without task capability")
        };
        let body = serde_json::to_string(&result).unwrap();
        for field in ["Key", "Amount", "LocalKey", "LocalAmount"] {
            assert!(body.contains(field), "the tool preserves base and local fields: {body}");
        }
        for field_type in ["Строка(20)", "Число(10, 0)"] {
            assert!(body.contains(field_type), "the tool returns resolved field types: {body}");
        }
        state.shutdown();
    }

    /// An absent card for a request made BY NAME is a candidate; a name that resolved is
    /// not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn symbol_info_consults_the_rescan_hatch_on_a_named_symbol_miss() {
        let (_dir, server, diag) = stand();

        let before = diag.stale_miss_consultations();
        let _ = server.symbol_info(symbol_params(ABSENT), token(), tasks::TaskCapable(false)).await;
        assert_hatch_consulted(&diag, before, "a name that missed");

        let before = diag.stale_miss_consultations();
        let _ =
            server.symbol_info(symbol_params(DECLARED), token(), tasks::TaskCapable(false)).await;
        assert_eq!(
            diag.stale_miss_consultations(),
            before,
            "control: a name that resolved does not"
        );

        server.shutdown();
    }

    /// The same for the answer-shaped miss this tool decides by its outcome.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn references_consults_the_rescan_hatch_on_a_named_symbol_miss() {
        let _walk_serial = crate::walk_probe::WALK_GATE.lock().await;
        let (_dir, server, diag) = stand();

        let before = diag.stale_miss_consultations();
        let _ =
            server.references(references_params(ABSENT), token(), tasks::TaskCapable(false)).await;
        assert_hatch_consulted(&diag, before, "a name that missed");

        let before = diag.stale_miss_consultations();
        let _ = server
            .references(references_params(DECLARED), token(), tasks::TaskCapable(false))
            .await;
        assert_eq!(
            diag.stale_miss_consultations(),
            before,
            "control: an answer that resolved does not"
        );

        server.shutdown();
    }
}

/// `graph resolve` and a `symbol_info` miss fold `module_members` through `lookup_names`,
/// and both warm its symbol trees in chunks first, so a cold fold assembles from memos
/// instead of holding every file's syntax tree until it answers.
///
/// The handler is the layer that decides to warm, so this is its gate; the chunking and
/// the trim between chunks are gated on the resident (`trim_tests`). Every read trims after
/// itself, which leaves nothing of the trees to count once the handler has answered. What
/// the warm-up does leave, and a fold alone does not, is the resident's fan-out pool: only
/// a sweep or a warm-up raises it, and these stands never sweep.
#[cfg(test)]
mod module_members_warm_up {
    use super::*;
    use crate::diagnostics_state::{test_support, DiagnosticsState};

    const DECLARED: &str = "Сервер.Считать";
    const ABSENT: &str = "Сервер.НетТакогоИмени";

    fn stand() -> (tempfile::TempDir, McpServer, DiagnosticsState) {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        let state = SharedState::workspace_with_cache(
            root.to_path_buf(),
            cache,
            bsl_platform::ProcessPlatform::instance(),
        )
        .unwrap();
        test_support::join_load(state.diagnostics());
        let diag = state.diagnostics().clone();
        (dir, McpServer::new(McpProfile::Workspace, state), diag)
    }

    fn token() -> tokio_util::sync::CancellationToken {
        tokio_util::sync::CancellationToken::new()
    }

    fn resolve_params(query: &str) -> Parameters<GraphParams> {
        Parameters(GraphParams {
            action: "resolve".to_owned(),
            id: None,
            query: Some(query.to_owned()),
            ids: Vec::new(),
            max_output_tokens: None,
            detail: None,
            dir: None,
            depth: None,
            max_nodes: None,
            provenance: Vec::new(),
            edge_kinds: Vec::new(),
            top: None,
            call_sites: None,
            max_call_sites: None,
        })
    }

    fn symbol_params(symbol: &str) -> Parameters<SymbolInfoParams> {
        Parameters(SymbolInfoParams {
            symbol: Some(symbol.to_owned()),
            root_id: None,
            path: None,
            line: None,
            column: None,
            include: Vec::new(),
            member_kind: None,
            member_name: None,
            locale: None,
            max_output_tokens: None,
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn graph_resolve_warms_the_symbol_trees_before_it_folds() {
        let (_dir, server, diag) = stand();
        assert!(
            !test_support::fan_out_pool_is_raised(&diag),
            "the control: a stand that never swept has no fan-out pool"
        );

        server
            .graph(resolve_params("Считать"), token())
            .await
            .expect("resolve answers from the resident");

        assert!(
            test_support::fan_out_pool_is_raised(&diag),
            "resolve warmed the symbol trees before folding them"
        );
        server.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_symbol_info_miss_warms_the_symbol_trees_and_a_card_does_not() {
        let (_dir, server, diag) = stand();

        let _ =
            server.symbol_info(symbol_params(DECLARED), token(), tasks::TaskCapable(false)).await;
        assert!(
            !test_support::fan_out_pool_is_raised(&diag),
            "the control: a name that resolved is a card and folds no names"
        );

        let _ = server.symbol_info(symbol_params(ABSENT), token(), tasks::TaskCapable(false)).await;
        assert!(
            test_support::fan_out_pool_is_raised(&diag),
            "a name that missed warmed the symbol trees before folding them"
        );
        server.shutdown();
    }
}

/// The request's token reaches the search door from every handler cell.
///
/// The gates below the handlers drive the search functions directly and are green whatever
/// the handler does with `ct` — a bare `spawn_blocking` left in one branch, or a fresh token
/// handed to the door instead of the request's own, would pass them all. This is the one
/// gate at the handler layer: the engine lock is held from outside, the request is already
/// cancelled, and the answer must be the cancellation BEFORE the lock frees.
#[cfg(test)]
mod search_cancellation_matrix {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn cancelled_token() -> tokio_util::sync::CancellationToken {
        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();
        token
    }

    /// Hold `engine`'s lock from a thread of its own until the returned handle is dropped.
    /// A guard held in the async test itself would sit across the `await` (which clippy
    /// rightly refuses); a holder thread is also the production shape — some other caller.
    fn hold_lock(engine: &crate::state::SharedSearchEngine) -> std::sync::mpsc::Sender<()> {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let engine = engine.clone();
        std::thread::spawn(move || {
            let _guard = engine.lock().unwrap();
            let _ = held_tx.send(());
            assert!(
                !matches!(
                    release_rx.recv_timeout(test_utils::wait::hang_guard(Duration::from_secs(60))),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ),
                "hang guard: search lock holder was not released"
            );
        });
        crate::test_wait::recv(&held_rx, "search lock holder takes the lock");
        release_tx
    }

    /// How long a cancelled call may take to come back. Well above one poll (25 ms) and well
    /// below every wait it must not sit out (a 2 s held lock, a 12 s embed, a latched actor).
    /// Checked only under `timing_contract`: the ordinary run holds the lock until the call
    /// has answered, so a call that sat the lock out never answers at all.
    const BOUND: std::time::Duration = std::time::Duration::from_millis(500);

    fn assert_cancelled(
        answer: Result<CallToolResult, McpError>,
        elapsed: std::time::Duration,
        cell: &str,
    ) {
        let error =
            answer.err().unwrap_or_else(|| panic!("{cell}: a cancelled call produced a body"));
        assert_eq!(error.message, "request cancelled", "{cell}: {error:?}");
        if cfg!(timing_contract) {
            assert!(
                elapsed < BOUND,
                "{cell}: answered only after {elapsed:?}, i.e. after the held lock"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_workspace_search_cell_answers_a_cancelled_request_before_the_lock_frees() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let state =
            SharedState::workspace(root.to_path_buf(), bsl_platform::ProcessPlatform::instance())
                .expect("valid workspace project");
        let code_engine = state.search_engine().clone();
        let docs_engine = state.reference_search_engine();
        let server = McpServer::new(McpProfile::Workspace, state);

        let cells = [
            ("search_code", json!({"action": "search_code", "query": "Процедура"}), &code_engine),
            ("find_docs", json!({"action": "find_docs", "query": "Массив"}), &docs_engine),
            ("search_docs", json!({"action": "search_docs", "query": "Массив"}), &docs_engine),
        ];
        for (cell, arguments, engine) in cells {
            let held = hold_lock(engine);
            let params =
                Parameters(serde_json::from_value::<WorkspaceSearchParams>(arguments).unwrap());
            let started = std::time::Instant::now();
            let answer = tokio::time::timeout(
                test_utils::wait::hang_guard(Duration::from_secs(60)),
                server.workspace_search(params, cancelled_token()),
            )
            .await
            .expect("a cancelled request answers while the lock is still held");
            assert_cancelled(answer, started.elapsed(), cell);
            drop(held);
        }
        server.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_reference_search_cell_answers_a_cancelled_request_before_the_lock_frees() {
        let state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
        let engine = state.search_engine().clone();
        let server = McpServer::new(McpProfile::Reference, state);

        for action in ["find_docs", "search_docs"] {
            let held = hold_lock(&engine);
            let params = Parameters(
                serde_json::from_value::<ReferenceSearchParams>(
                    json!({"action": action, "query": "Массив"}),
                )
                .unwrap(),
            );
            let started = std::time::Instant::now();
            let answer = tokio::time::timeout(
                test_utils::wait::hang_guard(Duration::from_secs(60)),
                server.reference_search(params, cancelled_token()),
            )
            .await
            .expect("a cancelled request answers while the lock is still held");
            assert_cancelled(answer, started.elapsed(), action);
            drop(held);
        }
        server.shutdown();
    }
}

/// Every resident-reading tool that cannot answer says the SAME thing about the failure: a
/// machine-readable `state: "failed"`, the reason the build gave, and the retry contract.
///
/// A failure that reached a client as an opaque internal error is a state it cannot act on:
/// the resident retries itself on a backoff, and only `retry_after_ms` tells the client when
/// to ask again — without it, "come back later" and "this will never be answered" are one
/// sentence. One helper renders the data for all four tools, so these gates read the wire
/// shape each tool actually produces rather than the helper alone.
#[cfg(test)]
mod resident_failed_answers {
    use super::*;
    use crate::diagnostics_state::DiagnosticsState;
    use std::time::Duration;

    const REASON: &str = "synthetic resident failure";

    /// A workspace whose resident built and then failed, with retries held off so every call
    /// below meets the FAILURE rather than the retry it would otherwise start. The pacing is
    /// stated instead of slept through: the subject is the answer a failed resident gives.
    fn failed_stand() -> (tempfile::TempDir, McpServer, DiagnosticsState) {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let state =
            SharedState::workspace(root.to_path_buf(), bsl_platform::ProcessPlatform::instance())
                .expect("valid workspace project");
        state.diagnostics().ensure_loading();
        crate::diagnostics_state::test_support::wait_ready(state.diagnostics());
        // The pacing is stated on the SERVER's own handle, and the gates below read it back
        // off the answer (`retry_after_ms` in the hundreds of thousands of ms): pacing that
        // lived on a clone would leave the server on the 5-second default, and every gate
        // built on it measuring a race against a real retry instead of a stated schedule.
        state
            .diagnostics()
            .with_retry_pacing_for_test(Duration::from_secs(3600), Duration::from_secs(3600));
        state.diagnostics().fail_for_test(REASON);
        let diag = state.diagnostics().clone();
        (dir, McpServer::new(McpProfile::Workspace, state), diag)
    }

    fn token() -> tokio_util::sync::CancellationToken {
        tokio_util::sync::CancellationToken::new()
    }

    #[track_caller]
    fn assert_failed_data(error: &McpError, tool: &str) {
        let data = error.data.as_ref().unwrap_or_else(|| panic!("{tool}: no structured data"));
        assert_eq!(data["state"], "failed", "{tool}: {data}");
        assert_eq!(data["reason"], REASON, "{tool}: {data}");
        assert_eq!(data["attempts"], 1, "{tool}: {data}");
        assert!(
            data["retry_after_ms"].as_u64().is_some_and(|owed| owed > 0),
            "{tool}: the failure must say it is retryable and when: {data}",
        );
        // The wait is the schedule the stand stated, read off the server's own answer: a
        // pacing the server never saw would answer with the five-second default instead.
        assert!(
            data["retry_after_ms"].as_u64().is_some_and(|owed| owed > 60_000),
            "{tool}: the answer does not carry the pacing the test stated: {data}",
        );
        assert!(
            error.message.contains(REASON),
            "{tool}: the human sentence keeps the cause: {error:?}",
        );
    }

    fn metadata_params(action: &str) -> Parameters<MetadataParams> {
        Parameters(MetadataParams {
            action: action.to_owned(),
            filter: None,
            meta_type: None,
            name_mask: None,
            max_items: None,
            object_type: None,
            object_name: None,
            form_name: None,
            root_id: None,
            template_name: None,
            predefined_code: None,
            max_output_tokens: None,
            connection: None,
            mode: None,
        })
    }

    fn symbol_params(symbol: &str) -> Parameters<SymbolInfoParams> {
        Parameters(SymbolInfoParams {
            symbol: Some(symbol.to_owned()),
            root_id: None,
            path: None,
            line: None,
            column: None,
            include: Vec::new(),
            member_kind: None,
            member_name: None,
            locale: None,
            max_output_tokens: None,
        })
    }

    fn references_params(symbol: &str) -> Parameters<ReferencesParams> {
        Parameters(ReferencesParams {
            symbol: Some(symbol.to_owned()),
            anchor_root_id: None,
            root_id: None,
            path: None,
            line: None,
            column: None,
            line_content: None,
            area_root_id: None,
            area_path_prefix: None,
            kinds: Vec::new(),
            include_declaration: None,
            limit: None,
            max_files: None,
            include_preview: None,
            max_output_tokens: None,
        })
    }

    fn diagnostics_params(action: &str) -> Parameters<DiagnosticsParams> {
        Parameters(DiagnosticsParams {
            action: action.to_owned(),
            path: Some("CommonModules/Сервер/Ext/Module.bsl".to_owned()),
            root_id: None,
            code: None,
            code_kind: None,
            environment: None,
            known_variables: Vec::new(),
            codes: Vec::new(),
            locale: None,
            min_severity: None,
            range_start: None,
            range_end: None,
            detail: None,
            max_findings: None,
            max_files: None,
            max_output_tokens: None,
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_resident_answers_every_reading_tool_with_the_same_structured_failure() {
        let _serialised = crate::walk_probe::WALK_GATE.lock().await;
        let (_dir, server, _diag) = failed_stand();

        let error = match server
            .metadata(metadata_params("info"), token(), tasks::TaskCapable(false))
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("metadata answered over a failed resident"),
        };
        assert_failed_data(&error, "metadata");

        let error = match server
            .symbol_info(symbol_params("Сервер.Считать"), token(), tasks::TaskCapable(false))
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("symbol_info answered over a failed resident"),
        };
        assert_failed_data(&error, "symbol_info");

        let error = match server
            .references(references_params("Сервер.Считать"), token(), tasks::TaskCapable(false))
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("references answered over a failed resident"),
        };
        assert_failed_data(&error, "references");

        let error = match server
            .diagnostics(diagnostics_params("file"), token(), tasks::TaskCapable(false))
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("diagnostics file answered over a failed resident"),
        };
        assert_failed_data(&error, "diagnostics file");

        let error = match server
            .diagnostics(diagnostics_params("workspace"), token(), tasks::TaskCapable(false))
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("diagnostics workspace answered over a failed resident"),
        };
        assert_failed_data(&error, "diagnostics workspace");

        // The status action is the poller's own door on the same state: it must not leave the
        // caller guessing whether a retry is coming.
        let status = server
            .metadata(metadata_params("status"), token(), tasks::TaskCapable(false))
            .await
            .expect("status answers without a resident");
        let CallToolResponse::Complete(result) = status else {
            panic!("a synchronous call does not create a task");
        };
        let body = result.structured_content.expect("status is structured");
        assert_eq!(body["state"], "failed");
        assert_eq!(body["error"], REASON);
        assert!(body["retry_after_ms"].as_u64().is_some_and(|owed| owed > 0), "{body}");
        assert_eq!(body["attempts"], 1);

        server.shutdown();
    }

    /// A read can come back failed while the lifecycle has already moved on: the retry starts
    /// between the read and the snapshot that words the answer. Serving the failure THEN would
    /// publish `state: "failed"` with the new attempt's numbers — or with none — and the caller
    /// would wait for a failure that is no longer there.
    ///
    /// The window is entered from the seam, not raced for: the probe fires inside the snapshot
    /// step, which is exactly where a retry starting early lands.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failure_answered_after_the_lifecycle_moved_on_is_not_served_as_one() {
        let (_dir, server, diag) = failed_stand();
        // The retry is parked in the gate, so the state stays `loading` while the answer is
        // built: without the hold this test would race a build that takes milliseconds.
        let gate = diag.arm_build_gate_for_test();
        // The retry starts INSIDE the snapshot step and nowhere earlier: the stand holds it an
        // hour out, so the READ still finds `failed` and the Failed arm is the one under test.
        // A retry already running before the read would answer `loading` from the ordinary
        // not-ready arm, and this gate would pass without exercising anything.
        let retry = diag.clone();
        diag.set_failure_probe(move || {
            retry.with_retry_pacing_for_test(Duration::ZERO, Duration::ZERO);
            retry.ensure_loading();
        });

        let answer =
            server.metadata(metadata_params("info"), token(), tasks::TaskCapable(false)).await;
        let result = match answer {
            Ok(CallToolResponse::Complete(result)) => result,
            Ok(_) => panic!("a synchronous call does not create a task"),
            Err(error) => panic!("a lifecycle that moved on was served as a failure: {error:?}"),
        };
        let body = result.structured_content.expect("the not-ready envelope is structured");
        assert_eq!(body["state"], "loading", "{body}");
        assert_eq!(
            body["status"], "loading",
            "the envelope must follow the state it was snapshotted from: {body}",
        );
        assert_eq!(body["error"], REASON, "and the retry still names the cause it answers: {body}",);
        assert!(body.get("retry_after_ms").is_none(), "a build in flight owes no wait: {body}");

        gate.release();
        server.shutdown();
    }
}

/// `search(action = "list_platform")` and `syntax_help(reference_id = …)` through a server answer
/// what the catalog functions answer when called with the arguments the client sent, in both
/// profiles, and they do their catalog work off the runtime's worker threads.
#[cfg(test)]
mod platform_catalog_calls {
    use super::*;
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn token() -> tokio_util::sync::CancellationToken {
        tokio_util::sync::CancellationToken::new()
    }

    fn wire(result: &CallToolResult) -> String {
        serde_json::to_string(result).expect("a result serializes")
    }

    fn body(result: &CallToolResult) -> &Value {
        result.structured_content.as_ref().expect("structured content")
    }

    /// The catalog branches read nothing from a workspace, so both servers stand on the state
    /// that has none: it admits no owner, so `shutdown` finds nothing to wait for. A server over
    /// a real workspace starts a watcher, and the shutdown would wait for it to leave.
    fn workspace_server() -> McpServer {
        McpServer::new(
            McpProfile::Workspace,
            SharedState::shared(bsl_platform::ProcessPlatform::instance()),
        )
    }

    fn reference_server() -> McpServer {
        McpServer::new(
            McpProfile::Reference,
            SharedState::shared(bsl_platform::ProcessPlatform::instance()),
        )
    }

    fn list_platform_params(arguments: &Value) -> (WorkspaceSearchParams, ReferenceSearchParams) {
        (
            serde_json::from_value(arguments.clone()).unwrap(),
            serde_json::from_value(arguments.clone()).unwrap(),
        )
    }

    fn syntax_help_params(reference_id: &str, max_output_tokens: Option<usize>) -> Value {
        let mut arguments = json!({"reference_id": reference_id});
        if let Some(budget) = max_output_tokens {
            arguments["max_output_tokens"] = json!(budget);
        }
        arguments
    }

    fn reference_id_of_the_type_array() -> String {
        let listing = tools::platform::list_platform(
            bsl_platform::PlatformDataInner::instance(),
            Some(tools::platform::PlatformReferenceKind::Type),
            Some("массив"),
            usize::MAX,
        )
        .unwrap();
        body(&listing)["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["name"] == "Массив")
            .expect("the type Массив is listed")["reference_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_catalog_calls_answer_what_the_functions_answer_for_the_arguments_sent() {
        let workspace = workspace_server();
        let reference = reference_server();

        let platform = bsl_platform::PlatformDataInner::instance();
        let default_budget = tools::response::DEFAULT_OUTPUT_BUDGET_TOKENS;
        let direct = tools::platform::list_platform(platform, None, None, default_budget).unwrap();
        assert_eq!(
            body(&direct)["budget_exhausted"],
            true,
            "the catalog does not fit the default budget, so a changed default shows",
        );
        let (for_workspace, for_reference) =
            list_platform_params(&json!({"action": "list_platform"}));
        let through_workspace =
            workspace.workspace_search(Parameters(for_workspace), token()).await.unwrap();
        let through_reference =
            reference.reference_search(Parameters(for_reference), token()).await.unwrap();
        assert_eq!(wire(&through_workspace), wire(&direct), "workspace, unfiltered");
        assert_eq!(wire(&through_reference), wire(&direct), "reference, unfiltered");

        let direct = tools::platform::list_platform(
            platform,
            Some(tools::platform::PlatformReferenceKind::Method),
            Some("массив"),
            100,
        )
        .unwrap();
        assert!(body(&direct)["total"].as_u64().unwrap() > 0, "{}", body(&direct));
        assert!(
            body(&direct)["shown"].as_u64() < body(&direct)["total"].as_u64(),
            "the budget cuts the answer, so a dropped budget shows",
        );
        let (for_workspace, for_reference) = list_platform_params(&json!({
            "action": "list_platform",
            "kind": "method",
            "name": "массив",
            "max_output_tokens": 100,
        }));
        let through_workspace =
            workspace.workspace_search(Parameters(for_workspace), token()).await.unwrap();
        let through_reference =
            reference.reference_search(Parameters(for_reference), token()).await.unwrap();
        assert_eq!(wire(&through_workspace), wire(&direct), "workspace, filtered and cut");
        assert_eq!(wire(&through_reference), wire(&direct), "reference, filtered and cut");

        let reference_id = reference_id_of_the_type_array();
        for (budget, sent) in [(default_budget, None), (100, Some(100))] {
            let direct =
                tools::platform::bsl_syntax_help_by_reference_id(platform, &reference_id, budget)
                    .unwrap();
            if budget == 100 {
                assert_eq!(
                    body(&direct)["budget_exhausted"],
                    true,
                    "the card does not fit 100 tokens, so a dropped budget shows",
                );
            }
            for (profile, server) in [("workspace", &workspace), ("reference", &reference)] {
                let through = server
                    .syntax_help(Parameters(syntax_help_params(&reference_id, sent)))
                    .await
                    .unwrap();
                assert_eq!(wire(&through), wire(&direct), "{profile}, budget {sent:?}");
            }
        }

        workspace.shutdown();
        reference.shutdown();
    }

    /// A fresh single-thread runtime has no blocking threads until a call asks for one, and a
    /// thread it starts afterwards can only be one that call started.
    fn blocking_threads_started_by<F, Fut>(call: F) -> usize
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future,
    {
        let started = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = started.clone();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .on_thread_start(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            })
            .build()
            .unwrap();
        assert_eq!(started.load(Ordering::SeqCst), 0);
        runtime.block_on(call());
        started.load(Ordering::SeqCst)
    }

    #[test]
    fn the_catalog_branches_leave_the_runtime_worker() {
        let workspace = workspace_server();
        let reference = reference_server();
        let (for_workspace, for_reference) =
            list_platform_params(&json!({"action": "list_platform"}));
        let reference_id = reference_id_of_the_type_array();

        let started = blocking_threads_started_by(|| async {
            workspace.workspace_search(Parameters(for_workspace), token()).await.unwrap()
        });
        assert_eq!(started, 1, "workspace_search list_platform");
        let started = blocking_threads_started_by(|| async {
            reference.reference_search(Parameters(for_reference), token()).await.unwrap()
        });
        assert_eq!(started, 1, "reference_search list_platform");
        let started = blocking_threads_started_by(|| async {
            workspace
                .syntax_help(Parameters(syntax_help_params(&reference_id, None)))
                .await
                .unwrap()
        });
        assert_eq!(started, 1, "syntax_help by reference_id");

        workspace.shutdown();
        reference.shutdown();
    }

    #[test]
    fn event_log_and_query_limit_schemas_require_at_least_one() {
        for (name, schema) in [
            ("event_log", serde_json::to_value(schemars::schema_for!(EventLogParams)).unwrap()),
            ("query", serde_json::to_value(schemars::schema_for!(QueryParams)).unwrap()),
        ] {
            let minimum = schema["properties"]["limit"]["minimum"].as_u64();
            assert_eq!(minimum, Some(1), "{name}.limit schema must have minimum: 1: {schema}");
        }
    }
}

#[cfg(test)]
mod payload_smoke_tests;
