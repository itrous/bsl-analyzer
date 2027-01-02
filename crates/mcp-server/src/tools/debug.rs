use crate::tools::response::text_within_budget;
use bsl_debug::session::{DebugConfig, DebugSession, DEFAULT_AUTO_ATTACH};
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::ErrorData as McpError;
use std::fmt::Write;
use std::sync::{Arc, Mutex};

/// A deep stack, a frame full of locals, or an evaluated collection has no size of its own,
/// so the state-reading actions render through the output budget.
const STACK_NOTE: &str =
    "\n-- stack truncated to fit max_output_tokens; raise the budget to see deeper frames --\n";
const LOCALS_NOTE: &str = "\n-- locals truncated to fit max_output_tokens; raise the budget, or \
                           read single names with action=eval --\n";
const EVAL_NOTE: &str = "\n-- value truncated to fit max_output_tokens; raise the budget or \
                         evaluate a narrower expression --\n";
const TARGETS_NOTE: &str = "\n-- target list truncated to fit max_output_tokens; raise the \
                            budget to see the rest --\n";

/// Hints name the call as the client makes it: there is one `debug` tool, and `attach` is its
/// action, not a tool of its own.
pub(crate) const SESSION_ALREADY_ACTIVE: &str =
    "Debug session already active. Call `debug` with action=\"disconnect\" first.";
pub(crate) const NO_SESSION_TO_BREAK_IN: &str =
    "No active debug session. Call `debug` with action=\"attach\" first.";
pub(crate) const EMPTY_MODULE_INDEX: &str =
    "Module index is empty — check config_root in the call of `debug` with action=\"attach\".";

pub struct AttachParams<'a> {
    pub host: &'a str,
    pub port: u16,
    pub infobase: &'a str,
    pub config_root: Option<&'a str>,
    pub workspace_root: Option<&'a std::path::Path>,
    pub extensions: &'a [[String; 2]],
    pub auto_attach: &'a [String],
}

pub fn debug_attach(
    session_mutex: &Arc<Mutex<Option<DebugSession>>>,
    params: AttachParams<'_>,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    let mut guard = session_mutex.lock().unwrap();
    if guard.is_some() {
        return Err(McpError::invalid_params(SESSION_ALREADY_ACTIVE, None));
    }

    let AttachParams { host, port, infobase, config_root, workspace_root, extensions, auto_attach } =
        params;

    // The workspace root is not the configuration root whenever the configuration lives in a
    // subdirectory — the normal layout, and the one `--configuration-root` declares.
    let (root, root_origin) = resolve_config_root(config_root, workspace_root);

    let ext_pairs: Vec<(String, std::path::PathBuf)> =
        extensions.iter().map(|e| (e[0].clone(), std::path::PathBuf::from(&e[1]))).collect();

    let attach_types: Vec<String> = if auto_attach.is_empty() {
        DEFAULT_AUTO_ATTACH.iter().map(|s| s.to_string()).collect()
    } else {
        auto_attach.to_vec()
    };

    let config = DebugConfig {
        host: host.to_string(),
        port,
        infobase: infobase.to_string(),
        config_root: root.clone(),
        extensions: ext_pairs,
        auto_attach: attach_types.clone(),
        // The takeover is per user — a session may inherit only a registration the same user's
        // dead session left behind — so the lease lives in the user's own cache directory, not
        // in the temp directory, which Unix shares between users.
        lease_dir: dirs::cache_dir().map(|d| d.join("bsl-analyzer").join("debug-leases")),
    };
    let session = DebugSession::connect(config)
        .map_err(|e| McpError::internal_error(format!("Failed to connect: {e}"), None))?;
    let targets = session.known_targets().to_vec();
    // `attachDebugUI` answers `registered` for any alias, a misspelled one included, so this
    // line says what was registered and claims nothing about reaching that infobase.
    let mut out =
        format!("Debugger registered on {host}:{port} under infobase alias '{infobase}'\n");
    let _ = writeln!(out, "Config root: {} ({root_origin})", root.display());
    let _ = writeln!(out, "Modules indexed: {}", session.module_count());
    let _ = writeln!(out, "Auto-attach: {}", attach_types.join(", "));
    if session.reclaimed_dead_session() {
        let lease = session.lease_path().map(|p| p.display().to_string()).unwrap_or_default();
        let _ = writeln!(
            out,
            "Took over the registration of an earlier session of this user that ended without \
             disconnect (lease {lease})"
        );
    }
    for warning in session.setup_warnings() {
        let _ = writeln!(out, "Warning: {warning}");
    }
    out.push('\n');
    if targets.is_empty() {
        out.push_str(
            "No debug targets found: either no session of this infobase is running, or the \
             alias does not match the one its sessions report. The debug server accepts any \
             alias, so registration alone does not confirm it — a file infobase is always \
             `DefAlias`, a cluster infobase uses its name in the cluster.\n",
        );
    } else {
        let _ = writeln!(out, "Available targets: {}", targets.len());
        for t in &targets {
            // The state comes from `getDbgAllTargetStates`; when that was refused it is empty,
            // and printing it would invent a field no answer had.
            let state =
                if t.state.is_empty() { String::new() } else { format!(", state {}", t.state) };
            let _ =
                writeln!(out, "- {} {} (alias {}{state})", t.target_type, t.id, t.infobase_alias);
        }
        let _ = writeln!(out, "Attached: {} of {}", session.attached_count(), targets.len());
    }
    let halted = session.suspended_at_attach();
    if !halted.is_empty() {
        let _ = writeln!(
            out,
            "\nHalted before this attach: {} — its client is frozen until resumed. wait_stop \
             shows where; continue resumes it (`target` picks one by id).",
            halted.len()
        );
        for id in halted {
            let kind = session.target_type_of(id).unwrap_or("type unknown");
            let _ = writeln!(out, "- {id} ({kind})");
        }
    }
    *guard = Some(session);
    Ok(text_within_budget(out, max_output_tokens, TARGETS_NOTE))
}

/// Where the module index should be rooted, and which of the three sources said so.
fn resolve_config_root(
    config_root: Option<&str>,
    workspace_root: Option<&std::path::Path>,
) -> (std::path::PathBuf, &'static str) {
    if let Some(cr) = config_root {
        return (std::path::PathBuf::from(cr), "explicit config_root");
    }
    let Some(workspace_root) = workspace_root else {
        return (std::path::PathBuf::from("."), "workspace root — no Configuration.xml found");
    };
    // A project that cannot be built is a project without a configuration root, not a reason to
    // refuse the attach.
    let from_project = crate::project::at(workspace_root)
        .ok()
        .and_then(|p| p.configuration_path().map(|c| c.to_path_buf()));
    match from_project {
        Some(path) => (plain_path(path), "project configuration root"),
        None => (
            plain_path(workspace_root.to_path_buf()),
            "workspace root — no Configuration.xml found",
        ),
    }
}

/// The workspace root arrives canonicalized, and the module index is built by joining onto it, so
/// a `\\?\` prefix left in place would prefix every path this tool prints back. Only a drive path
/// is unwrapped: stripping the prefix from `\\?\UNC\...` would produce a path to nowhere.
fn plain_path(path: std::path::PathBuf) -> std::path::PathBuf {
    let Some(rest) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) else {
        return path;
    };
    let is_drive = rest.as_bytes().get(1) == Some(&b':');
    if is_drive {
        std::path::PathBuf::from(rest)
    } else {
        path
    }
}

pub fn debug_disconnect(
    session_mutex: &Arc<Mutex<Option<DebugSession>>>,
) -> Result<CallToolResult, McpError> {
    let mut guard = session_mutex.lock().unwrap();
    let session =
        guard.take().ok_or_else(|| McpError::invalid_params("No active debug session", None))?;
    let report = session.disconnect();
    let mut out = String::from("Debug session disconnected");
    // The session is gone either way, so a refused detach is reported, not failed: the server
    // refuses it when it has already dropped this debugger, and a registration that is still
    // alive expires once nothing polls for it.
    if let Some(e) = &report.detach_error {
        let _ = write!(
            out,
            "\nWarning: the debug server refused detachDebugUI: {e}; a registration it still \
             keeps expires after about a minute without polling"
        );
    }
    if !report.resumed.is_empty() {
        let _ = write!(
            out,
            "\nResumed {} halted target(s) first, so their clients are not left frozen: {}",
            report.resumed.len(),
            report.resumed.join(", ")
        );
    }
    for warning in &report.warnings {
        let _ = write!(out, "\nWarning: {warning}");
    }
    Ok(CallToolResult::success(vec![ContentBlock::text(out)]))
}

pub fn debug_set_breakpoint(
    session_mutex: &Arc<Mutex<Option<DebugSession>>>,
    module: &str,
    line: u32,
    condition: Option<&str>,
) -> Result<CallToolResult, McpError> {
    let mut guard = session_mutex.lock().unwrap();
    let session =
        guard.as_mut().ok_or_else(|| McpError::invalid_params(NO_SESSION_TO_BREAK_IN, None))?;
    if let Err(e) = session.set_breakpoint(module, line, condition) {
        let mut msg = format!("Failed to set breakpoint: {e}");
        let names = session.module_names();
        if names.is_empty() {
            msg.push_str(&format!("\n\n{EMPTY_MODULE_INDEX}"));
        } else {
            msg.push_str(&format!("\n\nAvailable modules ({}):", names.len()));
            for name in names.iter().take(20) {
                msg.push_str(&format!("\n  - {name}"));
            }
            if names.len() > 20 {
                msg.push_str(&format!("\n  ... and {} more", names.len() - 20));
            }
        }
        return Err(McpError::internal_error(msg, None));
    }
    let msg = if let Some(cond) = condition {
        format!("Breakpoint set: {module}:{line} (condition: {cond})")
    } else {
        format!("Breakpoint set: {module}:{line}")
    };
    Ok(CallToolResult::success(vec![ContentBlock::text(msg)]))
}

pub fn debug_remove_breakpoint(
    session_mutex: &Arc<Mutex<Option<DebugSession>>>,
    module: &str,
    line: u32,
) -> Result<CallToolResult, McpError> {
    let mut guard = session_mutex.lock().unwrap();
    let session =
        guard.as_mut().ok_or_else(|| McpError::invalid_params("No active debug session", None))?;
    let removed = session
        .remove_breakpoint(module, line)
        .map_err(|e| McpError::internal_error(format!("Failed to remove breakpoint: {e}"), None))?;
    if removed {
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "Breakpoint removed: {module}:{line}"
        ))]))
    } else {
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "Breakpoint not found: {module}:{line}"
        ))]))
    }
}

pub fn debug_continue(
    session_mutex: &Arc<Mutex<Option<DebugSession>>>,
    target: Option<&str>,
) -> Result<CallToolResult, McpError> {
    let mut guard = session_mutex.lock().unwrap();
    let session =
        guard.as_mut().ok_or_else(|| McpError::invalid_params("No active debug session", None))?;
    session
        .continue_target(target)
        .map_err(|e| McpError::internal_error(format!("Failed to continue: {e}"), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text("Execution continued")]))
}

pub fn debug_step(
    session_mutex: &Arc<Mutex<Option<DebugSession>>>,
    action: &str,
    target: Option<&str>,
) -> Result<CallToolResult, McpError> {
    let mut guard = session_mutex.lock().unwrap();
    let session =
        guard.as_mut().ok_or_else(|| McpError::invalid_params("No active debug session", None))?;
    let step_action = match action.to_lowercase().as_str() {
        "next" | "over" => bsl_debug::types::base::StepAction::Next,
        "in" | "into" | "stepin" => bsl_debug::types::base::StepAction::StepIn,
        "out" | "stepout" => bsl_debug::types::base::StepAction::StepOut,
        _ => {
            return Err(McpError::invalid_params(
                format!("Unknown step action: '{action}'. Use: next, in, out"),
                None,
            ))
        }
    };
    session
        .step_target(step_action, target)
        .map_err(|e| McpError::internal_error(format!("Failed to step: {e}"), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(format!("Step {action}"))]))
}

pub fn debug_wait_stop(
    session_mutex: &Arc<Mutex<Option<DebugSession>>>,
    timeout_secs: Option<u64>,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    let timeout = std::time::Duration::from_secs(timeout_secs.unwrap_or(30));
    // Checked before the session is taken: a deadline that overflows panics with the session
    // locked, and every later action, `disconnect` included, would then fail until a restart.
    if std::time::Instant::now().checked_add(timeout).is_none() {
        return Err(McpError::invalid_params(
            format!("timeout_secs is too large: {}", timeout.as_secs()),
            None,
        ));
    }
    let mut guard = session_mutex.lock().unwrap();
    let session =
        guard.as_mut().ok_or_else(|| McpError::invalid_params("No active debug session", None))?;
    let stop = session
        .wait_for_stop(timeout)
        .map_err(|e| McpError::internal_error(format!("Error waiting for stop: {e}"), None))?;
    match stop {
        Some(event) => {
            let mut out = String::new();
            let reason = match &event.reason {
                bsl_debug::session::StopReason::Breakpoint => "breakpoint",
                bsl_debug::session::StopReason::Step => "step",
                bsl_debug::session::StopReason::Exception { message } => {
                    let _ = writeln!(out, "Exception: {message}\n");
                    "exception"
                }
                bsl_debug::session::StopReason::Suspended => "halted before this attach",
            };
            let _ = writeln!(out, "Stopped (reason: {reason})");
            if let Some(detail) = &event.detail {
                let _ = writeln!(out, "- Position unknown: {detail}");
            } else {
                let _ = writeln!(out, "- Module: {}", event.module);
                let _ = writeln!(out, "- Line: {}", event.line);
            }
            let target_kind =
                session.target_type_of(&event.target_id).unwrap_or("type unknown").to_string();
            let _ = writeln!(out, "- Target: {} ({target_kind})", event.target_id);
            let stopped = session.stopped_count();
            if stopped > 1 {
                let _ = writeln!(
                    out,
                    "- {stopped} targets are stopped; the commands below act on this one."
                );
            }
            if !event.stack.is_empty() {
                let _ = writeln!(out, "\nCall stack:");
                for (i, frame) in event.stack.iter().enumerate() {
                    let _ = writeln!(out, "  {}: {} (line {})", i, frame.presentation, frame.line);
                }
            }
            append_runtime_warnings(session, &mut out);
            Ok(text_within_budget(out, max_output_tokens, STACK_NOTE))
        }
        None => {
            let mut out = String::from("Timeout — no stop event received");
            append_runtime_warnings(session, &mut out);
            // A debugger the server no longer counts as registered receives no event at all; a
            // bare timeout would read as "the code did not run".
            if let Some(error) = session.event_channel_error() {
                let _ = write!(
                    out,
                    "\nThe debug server refuses this debugger's event channel, so no stop can \
                     arrive: {error}\nDisconnect and attach again."
                );
            }
            Ok(CallToolResult::success(vec![ContentBlock::text(out)]))
        }
    }
}

pub fn debug_stack_trace(
    session_mutex: &Arc<Mutex<Option<DebugSession>>>,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    let mut guard = session_mutex.lock().unwrap();
    let session =
        guard.as_mut().ok_or_else(|| McpError::invalid_params("No active debug session", None))?;

    let call_stack_result = session.call_stack();
    let frames = match call_stack_result {
        Ok(ref f) if !f.is_empty() => f.clone(),
        _ => {
            let err_info = match &call_stack_result {
                Ok(f) => format!("call_stack returned {} frames", f.len()),
                Err(e) => format!("call_stack error: {e}"),
            };
            let has_stopped = session.stopped_target().is_some();
            let has_last_stop = session.last_stop().is_some();
            let last_stop_stack_len = session.last_stop().map(|s| s.stack.len()).unwrap_or(0);

            if let Some(stop) = session.last_stop() {
                if !stop.stack.is_empty() {
                    stop.stack.clone()
                } else {
                    return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                        "Call stack is empty.\nDiag: {err_info}, stopped_target={has_stopped}, \
                         last_stop={has_last_stop}, last_stop_stack={last_stop_stack_len}"
                    ))]));
                }
            } else {
                return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Call stack is empty.\nDiag: {err_info}, stopped_target={has_stopped}, \
                     last_stop={has_last_stop}"
                ))]));
            }
        }
    };

    let mut out = format!("# Call Stack ({} frames)\n\n", frames.len());
    for (i, frame) in frames.iter().enumerate() {
        let _ = writeln!(out, "{}. {} (line {})", i, frame.presentation, frame.line);
    }
    Ok(text_within_budget(out, max_output_tokens, STACK_NOTE))
}

fn append_runtime_warnings(session: &mut bsl_debug::session::DebugSession, out: &mut String) {
    for warning in session.take_runtime_warnings() {
        let _ = writeln!(out, "Warning: {warning}");
    }
}

pub fn debug_locals(
    session_mutex: &Arc<Mutex<Option<DebugSession>>>,
    stack_level: Option<u32>,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    let mut guard = session_mutex.lock().unwrap();
    let session =
        guard.as_mut().ok_or_else(|| McpError::invalid_params("No active debug session", None))?;
    let level = stack_level.unwrap_or(0);
    let vars = session
        .locals(level)
        .map_err(|e| McpError::internal_error(format!("Failed to get locals: {e}"), None))?;
    let mut warnings = String::new();
    append_runtime_warnings(session, &mut warnings);
    if vars.is_empty() {
        let mut out = String::from("No local variables");
        if !warnings.is_empty() {
            out.push('\n');
            out.push_str(&warnings);
        }
        return Ok(CallToolResult::success(vec![ContentBlock::text(out)]));
    }
    let mut out = format_locals(level, &vars);
    if !warnings.is_empty() {
        out.push_str(&warnings);
    }
    Ok(text_within_budget(out, max_output_tokens, LOCALS_NOTE))
}

/// A value is any text of the running program: a pipe or a line break in it would split the row
/// into extra columns or lines, and the budget's row-boundary cut would land inside a value.
fn format_locals(level: u32, vars: &[bsl_debug::session::Variable]) -> String {
    use crate::tools::metadata::escape_markdown;

    let mut out = format!("# Local Variables (stack level {level})\n\n");
    let _ = writeln!(out, "| Name | Type | Value |");
    let _ = writeln!(out, "|------|------|-------|");
    for v in vars {
        let _ = writeln!(
            out,
            "| {}{} | {} | {} |",
            escape_markdown(&v.name),
            if v.expandable { " >" } else { "" },
            escape_markdown(&v.type_name),
            escape_markdown(&v.value)
        );
    }
    out
}

pub fn debug_eval(
    session_mutex: &Arc<Mutex<Option<DebugSession>>>,
    expression: &str,
    stack_level: Option<u32>,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    let mut guard = session_mutex.lock().unwrap();
    let session =
        guard.as_mut().ok_or_else(|| McpError::invalid_params("No active debug session", None))?;
    let level = stack_level.unwrap_or(0);
    let result = session
        .eval(expression, level)
        .map_err(|e| McpError::internal_error(format!("Failed to evaluate: {e}"), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(format_eval(
        expression,
        &result.value,
        &result.type_name,
        max_output_tokens,
    ))]))
}

/// Both the evaluated value and the echoed expression are caller/runtime-sized. The value is
/// clipped first with the type suffix reserved out of the budget — a clipped value must not
/// cost the reader the type it evaluated to — and the composed body then passes a hard ceiling
/// that also catches an oversized expression.
fn format_eval(expression: &str, value: &str, type_name: &str, max_output_tokens: usize) -> String {
    let suffix = if type_name.is_empty() { String::new() } else { format!(" ({type_name})") };
    let reserved = (format!("**{expression}** = ``{suffix}").len() + EVAL_NOTE.len()).div_ceil(4);
    let mut clipped = value.to_string();
    let cut = crate::tools::response::truncate_text_to_budget(
        &mut clipped,
        max_output_tokens.saturating_sub(reserved).max(1),
        " …",
    );
    let mut out = format!("**{expression}** = `{clipped}`{suffix}");
    let ceiling_hit =
        crate::tools::response::truncate_text_to_budget(&mut out, max_output_tokens, EVAL_NOTE);
    if cut && !ceiling_hit {
        out.push_str(EVAL_NOTE);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_keeps_its_row_whatever_its_value_holds() {
        let local =
            |name: &str, type_name: &str, value: &str, expandable| bsl_debug::session::Variable {
                name: name.into(),
                type_name: type_name.into(),
                value: value.into(),
                expandable,
            };
        let out = format_locals(
            1,
            &[
                local("Строка", "Строка", "\"Кресло | офисное\nсерое\"", false),
                local("Путь", "Строка", "\"C:\\Обмен\"", false),
                local("Сумма", "Число", "12,3", false),
                local("Данные", "Структура", "Структура", true),
            ],
        );
        let rows: Vec<&str> = out.lines().skip(4).collect();
        assert_eq!(
            rows,
            [
                "| Строка | Строка | \"Кресло \\| офисное серое\" |",
                "| Путь | Строка | \"C:\\\\Обмен\" |",
                "| Сумма | Число | 12,3 |",
                "| Данные > | Структура | Структура |",
            ]
        );
    }

    #[test]
    fn eval_within_budget_is_untouched() {
        assert_eq!(format_eval("Итог", "42", "Число", 6000), "**Итог** = `42` (Число)");
    }

    #[test]
    fn eval_clips_a_huge_value_but_never_the_type() {
        let out = format_eval("Таблица", &"v".repeat(10_000), "ТаблицаЗначений", 200);
        assert!(out.contains("` (ТаблицаЗначений)"), "type must survive: {out}");
        assert!(out.ends_with(EVAL_NOTE), "must say it clipped: {out}");
        assert!(out.len() <= 200 * 4, "must stay inside the budget: {}", out.len());
    }

    #[test]
    fn eval_ceiling_also_catches_an_oversized_expression() {
        // A short result leaves the value untouched, so only the echoed expression can blow
        // the budget — it must still be cut and marked, never read as a complete answer.
        let out = format_eval(&"э".repeat(10_000), "1", "Число", 100);
        assert!(out.len() <= 100 * 4, "must stay inside the budget: {}", out.len());
        assert!(out.ends_with(EVAL_NOTE), "an expression-driven cut must be marked: {out}");
    }

    #[test]
    fn a_wait_that_no_clock_can_hold_is_refused_before_the_session_is_taken() {
        let session = Arc::new(Mutex::new(None));
        let refusal = |secs| {
            debug_wait_stop(&session, Some(secs), 6000).expect_err("there is no session").message
        };
        assert_eq!(refusal(u64::MAX), format!("timeout_secs is too large: {}", u64::MAX));
        assert_eq!(refusal(86_400), "No active debug session", "a long wait is not refused");
    }
}
