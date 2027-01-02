//! Lite, reference, and shared (`syntax_help`) profile tool routers.

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResponse, CallToolResult};
use rmcp::{tool, tool_router, ErrorData as McpError};

use crate::params::{
    given_name, lite_diagnostics_input_schema, DiagnosticsParams, ItsHelpParams,
    ReferenceSearchParams, SearchCommand, SyntaxHelpParams,
};
use crate::state::WorkspaceSearchMode;
use crate::{
    cancellable_answer, contract, finish_indexed_search, indexed_search_budget, tasks, tools,
    McpProfile, McpServer,
};

#[tool_router(router = lite_tool_router, vis = "pub(crate)")]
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
    pub(crate) async fn lite_diagnostics(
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
    pub(crate) async fn lite_search(
        &self,
        params: Parameters<serde_json::Value>,
        ct: tokio_util::sync::CancellationToken,
    ) -> Result<CallToolResult, McpError> {
        let params: ReferenceSearchParams = serde_json::from_value(params.0)
            .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
        self.reference_search_dispatch(params, ct).await
    }
}

#[tool_router(router = reference_tool_router, vis = "pub(crate)")]
impl McpServer {
    /// Search the platform reference documentation index (not project code). Use to find
    /// platform API documentation by keyword or meaning. For project code search use the
    /// workspace profile's `search`; for one platform member's signature use `syntax_help`.
    /// Actions: `find_docs` / `search_docs` — doc search (`query` required; `limit` default 10,
    /// minimum 1, max 50); `list_platform` — exact built-in entity listing; `status` — index readiness.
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
    pub(crate) async fn reference_search(
        &self,
        params: Parameters<ReferenceSearchParams>,
        ct: tokio_util::sync::CancellationToken,
    ) -> Result<CallToolResult, McpError> {
        self.reference_search_dispatch(params.0, ct).await
    }

    pub(crate) async fn reference_search_dispatch(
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
                let semantic = matches!(&command, SearchCommand::SearchDocs { .. });
                let (query, limit, _max_output_tokens) = match command {
                    SearchCommand::FindDocs { query, limit, max_output_tokens }
                    | SearchCommand::SearchDocs { query, limit, max_output_tokens } => {
                        (query, limit, max_output_tokens)
                    }
                    _ => unreachable!(),
                };
                let limit = tools::search::hit_limit(limit)?;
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
    pub(crate) async fn its_help(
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

#[tool_router(router = shared_tool_router, vis = "pub(crate)")]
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
    pub(crate) async fn syntax_help(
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
                given_name(p.type_name.as_deref()),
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
