//! Workspace code-intelligence tool handlers (`graph`, `symbol_info`, `references`).

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResponse, CallToolResult};
use rmcp::{tool, tool_router, ErrorData as McpError};

use crate::graph::GraphStatus;
use crate::params::{
    given_name, require, GraphParams, ReferencesParams, SymbolInfoParams, SymbolMemberKindFilter,
};
use crate::tools::resident::FailureAnswer;
use crate::{
    cancellable_answer, contract, fallback_workspace_state, finish_indexed_search, graph_refusal,
    indexing, resident_provider_state, tasks, tools, worktree, McpProfile, McpServer,
    GRAPH_ADMISSION_WAIT,
};

#[tool_router(router = workspace_code_intel_router, vis = "pub(crate)")]
impl McpServer {
    /// The name dictionary behind `graph action=resolve`.
    ///
    /// Five providers, each of which may be missing for its own reason, and the
    /// answer says which were. Neither the graph nor the resident is required:
    /// a host with neither still answers from the platform, and each of the two
    /// says what it is actually doing — building, failed, or absent from this
    /// profile — instead of returning an empty list that would read as a proven
    /// zero.
    pub(crate) async fn resolve_names(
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
    pub(crate) async fn graph(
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
    pub(crate) async fn symbol_info(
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
        let member_name = given_name(p.member_name.as_deref()).map(str::to_owned);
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
    pub(crate) async fn references(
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
}
