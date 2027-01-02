//! Workspace `metadata` and `search` tool handlers.

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResponse, CallToolResult};
use rmcp::{tool, tool_router, ErrorData as McpError};

use crate::params::{given_name, require, MetadataParams, SearchCommand, WorkspaceSearchParams};
use crate::tools::resident::FailureAnswer;
use crate::{
    cancellable_answer, contract, finish_indexed_answer, finish_indexed_search,
    indexed_search_budget, tasks, tools, worktree, McpProfile, McpServer,
};

#[tool_router(router = workspace_metadata_search_router, vis = "pub(crate)")]
impl McpServer {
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
    pub(crate) async fn metadata(
        &self,
        params: Parameters<MetadataParams>,
        ct: tokio_util::sync::CancellationToken,
        caller: tasks::TaskCapable,
    ) -> Result<CallToolResponse, McpError> {
        use crate::diagnostics_state::ResidentOutcome;

        let p = params.0;
        let mode = p.mode.as_deref().unwrap_or("auto");
        let connection = given_name(p.connection.as_deref());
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
        let live = mode == "infobase" || (mode == "auto" && connection.is_some());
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
                        connection,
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
                        connection,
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
    pub(crate) async fn workspace_search(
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
                let limit = tools::search::hit_limit(params.limit)?;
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
                let semantic = matches!(&command, SearchCommand::SearchDocs { .. });
                let (query, limit, _max_output_tokens) = match command {
                    SearchCommand::FindDocs { query, limit, max_output_tokens }
                    | SearchCommand::SearchDocs { query, limit, max_output_tokens } => {
                        (query, limit, max_output_tokens)
                    }
                    _ => unreachable!(),
                };
                let limit = tools::search::hit_limit(limit)?;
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
                let engine = self.state.reference_search_engine();
                let platform = self.state.platform();
                let baseline = self.state.reference_baseline_view();
                let configured = baseline.configured;
                let external = baseline.external;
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
}
