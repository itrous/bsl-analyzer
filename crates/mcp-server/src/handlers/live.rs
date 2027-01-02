//! Live 1C infobase and debugger tool handlers (`query`, `execute`, `event_log`, `debug`).

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{tool, tool_router, ErrorData as McpError};

use crate::params::{
    default_debug_port, require, DebugParams, EventLogParams, ExecuteParams, QueryParams,
};
use crate::{contract, tools, McpProfile, McpServer};

#[tool_router(router = workspace_live_router, vis = "pub(crate)")]
impl McpServer {
    /// Validate or execute SDBL (the 1C query language) against the configuration schema. Use
    /// to check a query for errors before shipping it, to run a read-only query, or to fetch
    /// the query-language schema. Not for browsing metadata structure (use `metadata`) and not
    /// for BSL code (use `execute`). Actions: `validate` — parse and type-check a query (`query`
    /// required); `execute` — run it (`query` required; optional `limit`, `parameters`);
    /// `schema` — the SDBL schema reference. `execute` output is bounded by `max_output_tokens`
    /// on top of `limit` and appends a truncation note.
    #[tool(name = "query", annotations(read_only_hint = true))]
    pub(crate) async fn query(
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
    pub(crate) async fn execute(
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
    pub(crate) async fn event_log(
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
    pub(crate) async fn debug(
        &self,
        params: Parameters<DebugParams>,
    ) -> Result<CallToolResult, McpError> {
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
}
