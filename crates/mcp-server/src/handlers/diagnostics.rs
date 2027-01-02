//! Workspace `diagnostics`, `outline`, and `source_pause` tool handlers.

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResponse, CallToolResult};
use rmcp::{tool, tool_router, ErrorData as McpError};

use crate::params::{require, DiagnosticsParams, OutlineParams, SourcePauseParams};
use crate::tools::resident::FailureAnswer;
use crate::{contract, graph_refusal, tasks, tools, worktree, McpProfile, McpServer};

#[tool_router(router = workspace_diagnostics_router, vis = "pub(crate)")]
impl McpServer {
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
    pub(crate) async fn diagnostics(
        &self,
        params: Parameters<DiagnosticsParams>,
        ct: tokio_util::sync::CancellationToken,
        caller: tasks::TaskCapable,
    ) -> Result<CallToolResponse, McpError> {
        self.dispatch_diagnostics(McpProfile::Workspace, params.0, ct, caller).await
    }

    pub(crate) async fn dispatch_diagnostics(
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
    pub(crate) async fn outline(
        &self,
        params: Parameters<OutlineParams>,
    ) -> Result<CallToolResult, McpError> {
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
    pub(crate) async fn source_pause(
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
