//! The `source_pause` tool: the MCP face of the pause gate (`stdx::read_gate`).
//!
//! It does nothing the signal file does not: `pause` writes `<workspace>/.bsl-analyzer/
//! watch-paused` with a deadline, `resume` removes it. Keeping one mechanism means a client
//! with a session and a build step with only a shell are stopped, and released, by the same
//! rule and the same lease.
//!
//! A `pause` answer comes back only after [`settle_after`]: reads that began before the signal
//! cannot be cancelled and hold their file until they finish, so the caller that starts a dump on
//! receipt of the answer starts it after they have drained (`stdx::read_gate::SETTLE`).

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rmcp::{model::CallToolResult, ErrorData as McpError};
use serde_json::json;

use stdx::read_gate;

/// Pause length when the caller names none.
pub const DEFAULT_PAUSE_SECONDS: u64 = 120;

/// How long the answer to `action` is held back so that reads already in flight can finish.
pub fn settle_after(action: &str) -> Option<Duration> {
    (action == "pause").then_some(read_gate::SETTLE)
}

pub fn answer(
    workspace_root: &Path,
    action: &str,
    seconds: Option<u64>,
) -> Result<CallToolResult, McpError> {
    // Covered already when the cache layout was ensured; a workspace served without one is
    // covered here, before the first signal is written for it.
    let gate = read_gate::register(workspace_root);
    match action {
        "pause" => {
            // The answer is held back for SETTLE so reads already in flight drain before the
            // client starts its rewrite. The signal must still be in force when that answer
            // arrives, so the deadline covers both that wait and the requested duration.
            let requested = Duration::from_secs(seconds.unwrap_or(DEFAULT_PAUSE_SECONDS).max(1))
                .min(Duration::from_secs(30 * 60));
            let lasting = requested.saturating_add(read_gate::SETTLE);
            read_gate::pause(workspace_root, lasting).map_err(|error| {
                McpError::internal_error(format!("cannot write the pause signal: {error}"), None)
            })?;
        }
        "resume" => {
            let lifted = read_gate::resume(workspace_root).map_err(|error| {
                McpError::internal_error(format!("cannot remove the pause signal: {error}"), None)
            })?;
            let mut body = state_of(&gate, workspace_root);
            body["lifted"] = json!(lifted);
            return Ok(crate::tools::response::structured(body));
        }
        "status" => {}
        other => {
            return Err(McpError::invalid_params(
                format!("Unknown action '{other}'. Expected: status, pause, resume"),
                None,
            ))
        }
    }
    Ok(crate::tools::response::structured(state_of(&gate, workspace_root)))
}

fn state_of(gate: &read_gate::PauseGate, workspace_root: &Path) -> serde_json::Value {
    let deadline = gate.deadline();
    let epoch =
        |time: SystemTime| time.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
    json!({
        "paused": deadline.is_some(),
        "until_epoch_secs": deadline.map(epoch),
        "remaining_seconds": deadline
            .and_then(|time| time.duration_since(SystemTime::now()).ok())
            .map(|left| left.as_secs()),
        "signal_file": read_gate::signal_path(workspace_root),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(result: &CallToolResult) -> serde_json::Value {
        result.structured_content.clone().expect("a structured answer")
    }

    #[test]
    fn pause_and_resume_move_the_same_signal_file_a_build_step_would() {
        let root = stdx::test_temp::unique_dir("source-pause");
        let signal = read_gate::signal_path(&root);

        let idle = answer(&root, "status", None).unwrap();
        assert_eq!(body(&idle)["paused"], false);
        assert!(!signal.exists());

        let paused = answer(&root, "pause", Some(60)).unwrap();
        assert_eq!(body(&paused)["paused"], true);
        assert!(signal.exists(), "the tool writes the file, it keeps no state of its own");
        assert!(read_gate::is_paused(&root.join("src/Module.bsl")), "and readers obey it");

        let resumed = answer(&root, "resume", None).unwrap();
        assert_eq!(body(&resumed)["paused"], false);
        assert_eq!(body(&resumed)["lifted"], true);
        assert!(!signal.exists());
        assert!(!read_gate::is_paused(&root.join("src/Module.bsl")));
        read_gate::unregister(&root);
    }

    #[test]
    fn only_a_pause_is_answered_after_the_reads_in_flight_have_drained() {
        assert_eq!(settle_after("pause"), Some(read_gate::SETTLE));
        for action in ["resume", "status", "stop"] {
            assert_eq!(settle_after(action), None, "{action} has nothing to wait for");
        }
    }

    #[test]
    fn a_pause_signalled_by_hand_is_visible_to_status() {
        let root = stdx::test_temp::unique_dir("source-pause-hand");
        let signal = read_gate::signal_path(&root);
        std::fs::create_dir_all(signal.parent().unwrap()).unwrap();
        std::fs::write(&signal, "").unwrap();
        assert_eq!(body(&answer(&root, "status", None).unwrap())["paused"], true);
        read_gate::unregister(&root);
    }

    #[test]
    fn a_pause_longer_than_the_cap_is_cut_and_an_unknown_action_is_refused() {
        let root = stdx::test_temp::unique_dir("source-pause-cap");
        let paused = answer(&root, "pause", Some(24 * 3600)).unwrap();
        let left = body(&paused)["remaining_seconds"].as_u64().unwrap();
        assert!(left <= read_gate::MAX_PAUSE.as_secs() + 1, "{left}");
        assert!(answer(&root, "stop", None).is_err());
        read_gate::resume(&root).unwrap();
        let paused = answer(&root, "pause", Some(u64::MAX)).unwrap();
        assert_eq!(body(&paused)["paused"], true);
        read_gate::resume(&root).unwrap();
        read_gate::unregister(&root);
    }

    /// The daemon's own readers of source files, each held back by a pause and each reading
    /// normally without one: the drift fingerprint, the content hash of the graph scan, and the
    /// semantic hash of an XML descriptor.
    #[test]
    fn the_daemons_source_readers_wait_out_a_pause_and_read_without_one() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let file = dir.path().join("Form.xml");
        std::fs::write(&file, "<Form><a/></Form>").unwrap();

        let (control, paused) = (file.clone(), file.clone());
        let plain = test_utils::read_gate::assert_reads_unpaused(dir.path(), move || {
            crate::graph::scan::file_fingerprint(&control)
        });
        assert!(plain.is_some());
        let held = test_utils::read_gate::assert_waits_for_pause(dir.path(), move || {
            crate::graph::scan::file_fingerprint(&paused)
        });
        assert_eq!(held, plain);

        let (control, paused) = (file.clone(), file);
        let plain = test_utils::read_gate::assert_reads_unpaused(dir.path(), move || {
            crate::graph::scan::xml_semantic_hash_file(&control)
        });
        assert!(plain.is_some());
        let held = test_utils::read_gate::assert_waits_for_pause(dir.path(), move || {
            crate::graph::scan::xml_semantic_hash_file(&paused)
        });
        assert_eq!(held, plain);
    }
}
