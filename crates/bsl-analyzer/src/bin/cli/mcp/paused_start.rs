//! A server started while reading of the project sources is paused.
//!
//! A pause covers the project settings too, and those name the cache and the shared backend, so
//! a session cannot be served before it ends. A pause lasts up to half an hour while a client
//! gives a starting server some tens of seconds at most: kept waiting in silence, it reports a
//! broken server and has no reason to show.

use std::{
    io,
    path::Path,
    time::{Duration, Instant, SystemTime},
};

use super::McpServeMode;

/// How long a client waits for the pause to end before it is refused. The wait is followed by
/// the start itself, and some clients allow ten seconds for both.
const PAUSE_BUDGET: Duration = Duration::from_secs(5);

/// Returns once the sources may be read. When the pause outlasts [`PAUSE_BUDGET`], answers the
/// client's `initialize` with the reason and the deadline, and returns an error.
pub(super) fn admit(source: &Path, mode: McpServeMode) -> io::Result<()> {
    // Nobody is at the standard streams of the other two: a daemon is waited for by the process
    // that launched it, an HTTP client connects after the start.
    if matches!(mode, McpServeMode::Daemon | McpServeMode::Http) {
        return Ok(());
    }
    let Some(until) = pause_outlasting(source, PAUSE_BUDGET) else { return Ok(()) };
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let refused =
        runtime.block_on(mcp_server::refuse_stdio(mcp_server::InitializationFailure::Paused {
            until,
            source: Some(source.to_path_buf()),
        }));
    // The client may keep its end of stdin open, and a blocking read of it cannot be cancelled.
    runtime.shutdown_background();
    if let Err(error) = refused {
        tracing::warn!(%error, "the client was not told that the sources are paused");
    }
    let signal = stdx::read_gate::signal_path(source);
    let message = if fresh_deadline(source).is_some() {
        format!(
            "reading of the project sources is paused by {}; start the server when the pause ends",
            signal.display()
        )
    } else {
        format!(
            "reading of the project sources was paused by {}; the pause has ended, start the \
             server again",
            signal.display()
        )
    };
    Err(io::Error::new(io::ErrorKind::WouldBlock, message))
}

/// The end of a pause that is still in force after `budget`.
fn pause_outlasting(source: &Path, budget: Duration) -> Option<SystemTime> {
    let deadline = Instant::now() + budget;
    match stdx::read_gate::wait_until_open(source, &|| Instant::now() >= deadline) {
        stdx::read_gate::Wait::Open => None,
        stdx::read_gate::Wait::Cancelled => fresh_deadline(source),
    }
}

fn fresh_deadline(source: &Path) -> Option<SystemTime> {
    let gates = stdx::read_gate::gates_for(source);
    if !gates.is_empty() {
        gates.into_iter().filter_map(|gate| gate.deadline_fresh()).max()
    } else {
        stdx::read_gate::PauseGate::new(source).deadline_fresh()
    }
}
