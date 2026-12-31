use std::{
    env, fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

mod bounded;
mod journal;
mod stderr_queue;
pub(crate) use journal::workspace_target as vector_journal_target;
use journal::JournalGuard;
pub use stderr_queue::StderrQueue;

/// Writes a single diagnostic message to stderr without blocking on an unread client pipe.
pub fn write_stderr_bounded(message: &str) {
    StderrQueue::write_once(message);
}

pub fn activate_vector_journal(source: Option<&std::path::Path>) {
    journal::activate(source);
}

/// Keeps the process's logging alive; dropping it lets the queued text leave, for a bounded time.
pub struct LoggingGuard {
    // Declared first to be dropped first: what the journal reports at its end still goes out.
    _journal: JournalGuard,
    stderr: Option<FlushOnDrop>,
}

impl LoggingGuard {
    /// The queue in front of stderr, when a client holds its other end. Text the process has
    /// for stderr outside the log goes here too: a direct write waits for the client.
    pub fn stderr_queue(&self) -> Option<&StderrQueue> {
        self.stderr.as_ref().map(|FlushOnDrop(queue)| queue)
    }
}

struct FlushOnDrop(StderrQueue);

impl Drop for FlushOnDrop {
    fn drop(&mut self) {
        self.0.flush_before_exit();
    }
}

/// Placeholder in `BSL_LOG_FILE` that is replaced with the current process id.
pub const PID_PLACEHOLDER: &str = "{pid}";

/// Expands every `{pid}` in an explicit `BSL_LOG_FILE` value to `pid`.
///
/// An explicit log file is appended to, so processes started with the same value
/// (several editor windows, an LSP server next to an MCP server) interleave their
/// lines in one file. The placeholder is an opt-in to one file per live process; a
/// value without it is returned unchanged. A pid is unique only among live processes:
/// a new process the OS hands a finished one's pid appends to that file, and the
/// earlier lines stay.
pub fn expand_log_file_path(path: PathBuf, pid: u32) -> PathBuf {
    match path.to_str() {
        Some(text) if text.contains(PID_PLACEHOLDER) => {
            PathBuf::from(text.replace(PID_PLACEHOLDER, &pid.to_string()))
        }
        _ => path,
    }
}

/// Reads an environment variable, treating a blanked-out value (`VAR=`) as unset.
///
/// A launcher that cannot remove a variable from a child's environment blanks it
/// instead, so an empty value means "no value", never a zero-length path or filter.
pub fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().and_then(non_empty)
}

fn non_empty(value: String) -> Option<String> {
    (!value.trim().is_empty()).then_some(value)
}

/// Set up the process's logging, failing the start when a log file the user named cannot
/// be set up. `default_log` marks the daemon's own default log instead: it falls back to
/// stderr. `bounded_file` selects the tighter daemon segment limit; non-daemon file logs
/// rotate through the same bounded writer at [`bounded::EXPLICIT_LOG_BYTES`].
/// `client_stderr` says that a client holds the other end of stderr: a log that goes there passes
/// a bounded queue and leaves the graph-build heartbeat out by default. When
/// `pid_log_pattern` is given for an explicit log, stale `{pid}` siblings of exited
/// processes are pruned once logging is active. A failure never truncates the file; the
/// reason is appended to it when it can be opened.
pub fn start_logging(
    log_file: Option<PathBuf>,
    default_log: bool,
    bounded_file: bool,
    client_stderr: bool,
    pid_log_pattern: Option<PathBuf>,
    profile_filter: Option<String>,
    json_profile_filter: Option<String>,
) -> anyhow::Result<LoggingGuard> {
    use std::io::Write;

    let limit = log_file_limit(bounded_file);
    match setup_logging(
        log_file.clone(),
        bounded_file,
        client_stderr,
        profile_filter.clone(),
        json_profile_filter.clone(),
    ) {
        Ok(guard) => {
            if !default_log {
                if let (Some(pattern), Some(path)) = (&pid_log_pattern, &log_file) {
                    prune_stale_pid_logs(pattern, path, mcp_server::ROTATED_LOG_RETENTION);
                }
            }
            Ok(guard)
        }
        Err(error) => {
            let notice = format!("Failed to setup logging: {error}\n");
            if default_log {
                let fallback =
                    setup_logging(None, false, client_stderr, profile_filter, json_profile_filter);
                match &fallback {
                    Ok(guard) => match guard.stderr_queue() {
                        Some(queue) => queue.push(notice.as_bytes()),
                        None => eprint!("{notice}"),
                    },
                    Err(_) if client_stderr => {}
                    Err(_) => eprint!("{notice}"),
                }
                return fallback;
            }
            if client_stderr {
                if let Some(path) = &log_file {
                    let _ =
                        bounded::BoundedLog::with_limit(path, true, limit).and_then(|mut file| {
                            writeln!(file, "ERROR: Failed to setup logging: {error}")
                        });
                }
                return Err(error);
            }
            eprint!("{notice}");
            if let Some(path) = &log_file {
                let _ = bounded::BoundedLog::with_limit(path, true, limit)
                    .and_then(|mut file| writeln!(file, "ERROR: Failed to setup logging: {error}"));
            }
            Err(error)
        }
    }
}

fn log_file_limit(bounded_file: bool) -> u64 {
    if bounded_file {
        bounded::LOG_BYTES
    } else {
        bounded::EXPLICIT_LOG_BYTES
    }
}

/// Deletes sibling logs of a `{pid}` pattern left by processes that have exited: every process
/// creates its own file and nothing else ever removes them.
///
/// Live processes (including the current one) are never pruned even when their log has been idle
/// longer than `retention`. Non-regular files and symlinks are skipped. Every filesystem error is
/// ignored and the scan is bounded, so this can neither fail nor stall the start.
fn prune_stale_pid_logs(pattern: &Path, own: &Path, retention: Duration) {
    prune_stale_pid_logs_with(pattern, own, retention, process_may_be_alive);
}

fn prune_stale_pid_logs_with(
    pattern: &Path,
    own: &Path,
    retention: Duration,
    is_alive: impl Fn(u32) -> bool,
) {
    const MAX_ENTRIES: usize = 10_000;

    let Some(pattern_name) = pattern.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let segments: Vec<&str> = pattern_name.split(PID_PLACEHOLDER).collect();
    if segments.len() < 2 {
        return;
    }
    // The pattern is the unexpanded setting and may be relative to a directory this process is
    // not in; the own path is already expanded, so the directory comes from it.
    let dir = match own.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let Some(own_name) = own.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let own_trail = format!("{own_name}.prev");
    let Ok(entries) = fs::read_dir(dir) else { return };

    for entry in entries.take(MAX_ENTRIES).flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else { continue };
        if name == own_name || name == own_trail {
            continue;
        }
        let Some(pid) = match_pid_segments(&segments, name).or_else(|| {
            name.strip_suffix(".prev").and_then(|stem| match_pid_segments(&segments, stem))
        }) else {
            continue;
        };
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let is_stale = meta
            .modified()
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > retention);
        if !is_stale || is_alive(pid) {
            continue;
        }
        let _ = fs::remove_file(entry.path());
    }
}

fn match_pid_segments(segments: &[&str], candidate: &str) -> Option<u32> {
    let mut rest = candidate.strip_prefix(segments[0])?;
    let last = *segments.last()?;
    rest = rest.strip_suffix(last)?;
    let mid_segments = &segments[1..segments.len() - 1];
    let pid_count = segments.len() - 1;
    let mid_len: usize = mid_segments.iter().map(|segment| segment.len()).sum();
    let pid_total = rest.len().checked_sub(mid_len)?;
    if !pid_total.is_multiple_of(pid_count) {
        return None;
    }
    let pid_len = pid_total / pid_count;
    if pid_len == 0 || !rest.is_char_boundary(pid_len) {
        return None;
    }
    let (pid_str, mut tail) = rest.split_at(pid_len);
    for sep in mid_segments {
        tail = tail.strip_prefix(sep)?;
        tail = tail.strip_prefix(pid_str)?;
    }
    if !tail.is_empty() {
        return None;
    }
    parse_canonical_pid(pid_str)
}

fn parse_canonical_pid(text: &str) -> Option<u32> {
    if text.is_empty() || text.starts_with('0') || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let pid = text.parse::<u32>().ok()?;
    #[cfg(unix)]
    if libc::pid_t::try_from(pid).ok().is_none_or(|raw| raw <= 0) {
        return None;
    }
    Some(pid)
}

#[cfg(unix)]
fn process_may_be_alive(pid: u32) -> bool {
    let Ok(raw) = libc::pid_t::try_from(pid) else {
        return true;
    };
    if raw <= 0 {
        return true;
    }
    // SAFETY: signal 0 only checks process existence without delivering a signal.
    if unsafe { libc::kill(raw, 0) } == 0 {
        return true;
    }
    // Only ESRCH proves the process is gone; EPERM means another user's live process, and any
    // unexpected error fails safe by keeping the file.
    io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(windows)]
fn process_may_be_alive(pid: u32) -> bool {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0},
        System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
    };

    if pid == 0 {
        return false;
    }
    // SAFETY: OpenProcess returns either null or a uniquely owned handle, wrapped immediately.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return io::Error::last_os_error().raw_os_error() != Some(ERROR_INVALID_PARAMETER as i32);
    }
    // SAFETY: `handle` is non-null and uniquely owned by this scope.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    // SAFETY: `handle` carries PROCESS_SYNCHRONIZE access.
    unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) != WAIT_OBJECT_0 }
}

#[cfg(not(any(unix, windows)))]
fn process_may_be_alive(_pid: u32) -> bool {
    true
}

fn setup_logging(
    log_file: Option<PathBuf>,
    bounded_file: bool,
    client_stderr: bool,
    profile_filter: Option<String>,
    json_profile_filter: Option<String>,
) -> anyhow::Result<LoggingGuard> {
    use tracing_subscriber::fmt::writer::BoxMakeWriter;

    // A file log is appended to and bounded in place (keeping the inode): a restart keeps
    // the previous run's trail, concurrent processes sharing `BSL_LOG_FILE` follow the same
    // live file, and losing broker spawn candidates do not truncate or rename the winner's log.
    // Every `mcp serve` with non-terminal stderr keeps a bounded queue ready for stderr logs,
    // JSON profiling, panics, and startup/exit errors even when `BSL_LOG_FILE` redirects text logs.
    let stderr = client_stderr.then(StderrQueue::start).transpose()?;
    let writer: BoxMakeWriter = match &log_file {
        Some(file) => BoxMakeWriter::new(Mutex::new(bounded::BoundedLog::with_limit(
            file,
            true,
            log_file_limit(bounded_file),
        )?)),
        None => match stderr.clone() {
            Some(queue) => BoxMakeWriter::new(move || queue.clone()),
            None => BoxMakeWriter::new(io::stderr),
        },
    };
    let json_writer: BoxMakeWriter = match stderr.clone() {
        Some(queue) => BoxMakeWriter::new(move || queue.clone()),
        None => BoxMakeWriter::new(io::stderr),
    };

    let user_filter = non_empty_env("BSL_LOG").unwrap_or_else(|| "warn".to_owned());
    let filter = text_filter(&user_filter, log_file.is_some() || !client_stderr);

    use tracing_subscriber::Layer;
    bsl_search::lifecycle::set_process_id(uuid::Uuid::new_v4().to_string());
    let (layer, guard) = journal::layer();
    bsl_analyzer::tracing::Config {
        writer,
        json_writer,
        filter,
        profile_filter,
        json_profile_filter,
    }
    .init_with_layer(layer.with_filter(journal::filter(&user_filter)))?;

    Ok(LoggingGuard { _journal: guard, stderr: stderr.map(FlushOnDrop) })
}

/// The graph-build heartbeat (target `bsl_graph`) stays visible at the default `warn` level: it
/// is the only trail that localises a wedged cold build. A client's stderr goes without it: a
/// line per batch is what fills the pipe, and a wedged build is still reported there as an error.
/// The directive precedes the user filter, so an explicit `bsl_graph` level wins either way.
fn text_filter(user_filter: &str, graph_heartbeat: bool) -> String {
    let heartbeat = if graph_heartbeat { "bsl_graph=info," } else { "" };
    format!("{heartbeat}{user_filter},salsa=warn")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_active_mcp_session_survives_repeated_log_rotation() {
        use mcp_server::{McpProfile, McpServer, SharedState};
        use rmcp::ServiceExt;
        use std::{io::Write, time::Duration};

        let directory = stdx::test_temp::tempdir().unwrap();
        let path = directory.path().join("daemon.log");
        let mut writer = bounded::BoundedLog::open(&path, true).unwrap();
        let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
        let server = McpServer::new(
            McpProfile::Reference,
            SharedState::reference(None, bsl_platform::ProcessPlatform::instance()),
        );
        let task = tokio::spawn(mcp_server::serve_stream(server, server_io));
        let budget = test_utils::wait::ceiling(Duration::from_secs(20));
        let client = tokio::time::timeout(budget, ().serve(client_io)).await.unwrap().unwrap();
        let payload = vec![b'x'; bounded::LOG_BYTES as usize];
        for _ in 0..6 {
            writer.write_all(&payload).unwrap();
            let tools =
                tokio::time::timeout(budget, client.list_all_tools()).await.unwrap().unwrap();
            assert!(!tools.is_empty());
            assert!(path.metadata().unwrap().len() <= bounded::LOG_BYTES);
            let previous = directory.path().join("daemon.log.prev");
            assert!(previous.metadata().map(|m| m.len()).unwrap_or(0) <= bounded::LOG_BYTES);
        }
        tokio::time::timeout(budget, client.cancel()).await.unwrap().unwrap();
        task.abort();
    }

    #[test]
    fn a_blank_value_is_read_as_no_value() {
        assert_eq!(non_empty(String::new()), None);
        assert_eq!(non_empty("   ".to_owned()), None);
        assert_eq!(non_empty("\t\n".to_owned()), None);
    }

    #[test]
    fn a_value_with_content_is_kept_verbatim() {
        assert_eq!(non_empty("warn".to_owned()), Some("warn".to_owned()));
        assert_eq!(non_empty(" warn ".to_owned()), Some(" warn ".to_owned()));
    }

    #[test]
    fn pid_placeholder_is_replaced_with_the_process_id() {
        assert_eq!(
            expand_log_file_path(PathBuf::from("logs/bsl-{pid}.log"), 4242),
            PathBuf::from("logs/bsl-4242.log")
        );
    }

    #[test]
    fn every_pid_placeholder_occurrence_is_replaced() {
        assert_eq!(
            expand_log_file_path(PathBuf::from("logs/{pid}/bsl-{pid}.log"), 7),
            PathBuf::from("logs/7/bsl-7.log")
        );
    }

    #[test]
    fn path_without_placeholder_is_unchanged() {
        for raw in ["logs/bsl.log", "logs/bsl-pid.log", "logs/{PID}.log", "logs/{pid.log"] {
            assert_eq!(expand_log_file_path(PathBuf::from(raw), 4242), PathBuf::from(raw));
        }
    }

    #[test]
    fn only_a_client_stderr_goes_without_the_graph_heartbeat() {
        assert_eq!(text_filter("warn", true), "bsl_graph=info,warn,salsa=warn");
        assert_eq!(text_filter("warn", false), "warn,salsa=warn");
        assert_eq!(text_filter("warn,bsl_graph=info", false), "warn,bsl_graph=info,salsa=warn");
    }

    /// Set in a child this module's tests start: what the child does with its one process-wide
    /// logging setup, `start:<marker>` or `default` / `explicit` for an unwritable destination.
    const CHILD_ROLE: &str = "BSL_LOGGING_TEST_CHILD";
    const CHILD_LOG: &str = "BSL_LOGGING_TEST_LOG";

    /// Run `test` again in a child process as `role` over `log`: a process installs its global
    /// subscriber once, so every start a test compares is a process of its own.
    fn run_child(
        test: &str,
        role: &str,
        log: &std::path::Path,
        bsl_log: &str,
    ) -> std::process::Output {
        let output = std::process::Command::new(env::current_exe().unwrap())
            .args(["--exact", &format!("cli::logging::tests::{test}"), "--nocapture"])
            .env(CHILD_ROLE, role)
            .env(CHILD_LOG, log)
            .env("BSL_LOG", bsl_log)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child {role} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    /// What a child of these tests does; `false` in the test's own process.
    fn act_as_child() -> bool {
        let Ok(role) = env::var(CHILD_ROLE) else { return false };
        if role == "exit" {
            return true;
        }
        let log = PathBuf::from(env::var_os(CHILD_LOG).unwrap());
        match role.split_once(':') {
            Some(("start", marker)) => {
                let _guard =
                    start_logging(Some(log), false, false, false, None, None, None).unwrap();
                tracing::warn!("{marker}");
            }
            Some(("fail", _)) => {
                assert!(start_logging(Some(log), false, false, false, None, None, None).is_err());
            }
            Some(("default", marker)) => {
                let _guard = start_logging(Some(log), true, true, false, None, None, None)
                    .expect("the daemon's default log falls back to stderr");
                tracing::warn!("{marker}");
            }
            Some(("explicit", _)) => {
                assert!(
                    start_logging(Some(log), false, false, false, None, None, None).is_err(),
                    "an explicit log that cannot be opened must fail the start"
                );
            }
            _ => panic!("unknown child role {role}"),
        }
        true
    }

    const SENTINEL: &str = "earlier run's last line\n";

    fn assert_appended(log: &Path, markers: &[&str]) -> String {
        let text = fs::read_to_string(log).unwrap();
        assert!(text.starts_with(SENTINEL), "the earlier bytes were truncated:\n{text}");
        let mut from = SENTINEL.len();
        for marker in markers {
            let at = text[from..]
                .find(marker)
                .unwrap_or_else(|| panic!("{marker} is not appended in order:\n{text}"));
            from += at + marker.len();
        }
        text
    }

    #[test]
    fn an_explicit_log_file_is_appended_across_starts() {
        if act_as_child() {
            return;
        }
        const TEST: &str = "an_explicit_log_file_is_appended_across_starts";
        let dir = stdx::test_temp::tempdir().unwrap();
        let log = dir.path().join("run.log");
        fs::write(&log, SENTINEL).unwrap();

        run_child(TEST, "start:first-start-line", &log, "warn");
        run_child(TEST, "start:second-start-line", &log, "warn");

        assert_appended(&log, &["first-start-line", "second-start-line"]);
    }

    #[test]
    fn a_pid_log_file_a_new_process_inherits_is_appended() {
        if act_as_child() {
            return;
        }
        const TEST: &str = "a_pid_log_file_a_new_process_inherits_is_appended";
        let dir = stdx::test_temp::tempdir().unwrap();
        // Two processes the OS gave the same pid, one after the other.
        let log = expand_log_file_path(dir.path().join("run-{pid}.log"), 4242);
        assert_eq!(log, dir.path().join("run-4242.log"));
        fs::write(&log, SENTINEL).unwrap();

        run_child(TEST, "start:first-owner-of-4242", &log, "warn");
        run_child(TEST, "start:second-owner-of-4242", &log, "warn");

        assert_appended(&log, &["first-owner-of-4242", "second-owner-of-4242"]);
    }

    /// The setup fails after the file is already open (the log filter is invalid): the start
    /// fails, and the file keeps its bytes with the reason appended.
    #[test]
    fn a_setup_error_after_the_file_is_opened_keeps_its_bytes() {
        if act_as_child() {
            return;
        }
        const TEST: &str = "a_setup_error_after_the_file_is_opened_keeps_its_bytes";
        let dir = stdx::test_temp::tempdir().unwrap();
        let log = dir.path().join("run.log");
        fs::write(&log, SENTINEL).unwrap();

        run_child(TEST, "fail:", &log, "bsl_graph=[");

        let text = assert_appended(&log, &["ERROR: Failed to setup logging"]);
        assert!(text.contains("invalid log filter"), "{text}");
    }

    /// A destination that cannot be opened at all: an explicit log fails the start, the
    /// daemon's default log falls back to stderr and the process runs on.
    #[test]
    fn an_unwritable_explicit_log_fails_and_a_default_one_falls_back_to_stderr() {
        if act_as_child() {
            return;
        }
        const TEST: &str =
            "an_unwritable_explicit_log_fails_and_a_default_one_falls_back_to_stderr";
        let dir = stdx::test_temp::tempdir().unwrap();
        let unwritable = dir.path().join("a-directory");
        fs::create_dir(&unwritable).unwrap();

        let explicit = run_child(TEST, "explicit:", &unwritable, "warn");
        let default = run_child(TEST, "default:served-from-stderr", &unwritable, "warn");

        assert!(String::from_utf8_lossy(&explicit.stderr).contains("Failed to setup logging"));
        let stderr = String::from_utf8_lossy(&default.stderr);
        assert!(stderr.contains("Failed to setup logging"), "{stderr}");
        assert!(stderr.contains("served-from-stderr"), "no stderr fallback:\n{stderr}");
        assert!(unwritable.is_dir(), "the destination was replaced");
    }

    /// Writes `len` real bytes ending with `tail` so content retained in `.prev` can be verified.
    fn write_log_with_tail(path: &Path, head: &str, tail: &str, len: u64) {
        let total = usize::try_from(len).unwrap();
        let mut bytes = vec![b'.'; total];
        bytes[..head.len()].copy_from_slice(head.as_bytes());
        bytes[total - tail.len()..].copy_from_slice(tail.as_bytes());
        fs::write(path, bytes).unwrap();
    }

    const OVER: u64 = bounded::EXPLICIT_LOG_BYTES + 1;

    #[test]
    fn a_log_over_the_threshold_is_rotated_to_its_trail() {
        if act_as_child() {
            return;
        }
        const TEST: &str = "a_log_over_the_threshold_is_rotated_to_its_trail";
        let dir = stdx::test_temp::tempdir().unwrap();
        let log = dir.path().join("run.log");
        let trail = dir.path().join("run.log.prev");
        write_log_with_tail(&log, SENTINEL, SENTINEL, OVER);

        run_child(TEST, "start:fresh-after-rotation", &log, "warn");

        let old = fs::read(&trail).unwrap();
        assert_eq!(u64::try_from(old.len()).unwrap(), bounded::EXPLICIT_LOG_BYTES);
        assert!(old.ends_with(SENTINEL.as_bytes()));
        let live = fs::read_to_string(&log).unwrap();
        assert!(!live.contains(SENTINEL), "the old bytes stayed in the live log");
        assert!(live.contains("fresh-after-rotation"), "{live}");
    }

    /// The control of the test above: a log below the threshold is appended in place.
    #[test]
    fn a_log_below_the_threshold_is_appended_and_leaves_no_trail() {
        if act_as_child() {
            return;
        }
        const TEST: &str = "a_log_below_the_threshold_is_appended_and_leaves_no_trail";
        let dir = stdx::test_temp::tempdir().unwrap();
        let log = dir.path().join("run.log");
        // Short of the threshold by more than the one line the child writes.
        write_log_with_tail(&log, SENTINEL, SENTINEL, bounded::EXPLICIT_LOG_BYTES - 4096);

        run_child(TEST, "start:appended-not-rotated", &log, "warn");

        assert!(!dir.path().join("run.log.prev").exists(), "a log under the threshold was rotated");
        let bytes = fs::read(&log).unwrap();
        assert!(bytes.starts_with(SENTINEL.as_bytes()));
        assert!(String::from_utf8_lossy(&bytes).contains("appended-not-rotated"));
    }

    /// The daemon's default log uses the tighter daemon limit and rotates through the bounded
    /// writer when it writes.
    #[test]
    fn the_daemon_default_log_rotates_at_the_daemon_limit() {
        if act_as_child() {
            return;
        }
        const TEST: &str = "the_daemon_default_log_rotates_at_the_daemon_limit";
        let dir = stdx::test_temp::tempdir().unwrap();
        let log = dir.path().join("run.log");
        write_log_with_tail(&log, SENTINEL, SENTINEL, bounded::LOG_BYTES + 128);

        run_child(TEST, "default:default-log-line", &log, "warn");

        let trail = fs::read(dir.path().join("run.log.prev")).unwrap();
        assert_eq!(u64::try_from(trail.len()).unwrap(), bounded::LOG_BYTES);
        assert!(trail.ends_with(SENTINEL.as_bytes()));
        let live = fs::read_to_string(&log).unwrap();
        assert!(live.contains("default-log-line"), "{live}");
        assert!(u64::try_from(live.len()).unwrap() < bounded::LOG_BYTES);
    }

    #[test]
    fn writing_past_the_threshold_rotates_while_running_and_replaces_existing_trail() {
        use std::io::Write;
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("run.log");
        let trail = dir.path().join("run.log.prev");
        fs::write(&trail, "an older trail").unwrap();
        let mut log = bounded::BoundedLog::with_limit(&path, true, 100).unwrap();

        log.write_all(&[b'a'; 60]).unwrap();
        log.write_all(&[b'b'; 60]).unwrap();
        log.flush().unwrap();

        assert_eq!(fs::read(&trail).unwrap(), vec![b'a'; 60]);
        assert_eq!(fs::read(&path).unwrap(), vec![b'b'; 60]);
        log.write_all(b"after").unwrap();
        assert_eq!(fs::read(&path).unwrap(), [vec![b'b'; 60], b"after".to_vec()].concat());
    }

    /// The control of the test above: writes staying under the threshold leave no trail.
    #[test]
    fn writing_below_the_threshold_leaves_no_trail() {
        use std::io::Write;
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("run.log");
        let mut log = bounded::BoundedLog::with_limit(&path, true, 100).unwrap();

        log.write_all(&[b'a'; 40]).unwrap();
        log.write_all(&[b'b'; 40]).unwrap();
        log.flush().unwrap();

        assert!(!dir.path().join("run.log.prev").exists());
        assert_eq!(fs::metadata(&path).unwrap().len(), 80);
    }

    #[test]
    fn shared_explicit_and_daemon_writers_follow_the_same_live_file_across_rotations() {
        use std::io::Write;
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("shared.log");
        let trail = dir.path().join("shared.log.prev");
        let mut explicit_a = bounded::BoundedLog::with_limit(&path, true, 128).unwrap();
        let mut explicit_b = bounded::BoundedLog::with_limit(&path, true, 128).unwrap();
        let mut daemon = bounded::BoundedLog::with_limit(&path, true, 64).unwrap();

        explicit_a.write_all(&[b'a'; 60]).unwrap();
        explicit_b.write_all(&[b'b'; 60]).unwrap();
        // Together the two explicit writers reach 120 bytes; the next write rotates in place.
        explicit_a.write_all(b"explicit-turn\n").unwrap();
        assert!(fs::metadata(&path).unwrap().len() <= 128);
        assert!(fs::metadata(&trail).unwrap().len() <= 128);

        // The daemon writer sharing the same path rotates at its own bound without breaking
        // either explicit writer's inode or wiping `.prev`.
        daemon.write_all(&[b'd'; 64]).unwrap();
        explicit_b.write_all(b"from-b-still-live\n").unwrap();
        assert!(fs::read_to_string(&path).unwrap().ends_with("from-b-still-live\n"));
        assert!(!fs::read(&trail).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn explicit_log_rejects_symlinks_without_modifying_the_target() {
        if act_as_child() {
            return;
        }
        const TEST: &str = "explicit_log_rejects_symlinks_without_modifying_the_target";
        let dir = stdx::test_temp::tempdir().unwrap();
        let target = dir.path().join("target.log");
        let link = dir.path().join("current.log");
        fs::write(&target, "untouched").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        run_child(TEST, "explicit:", &link, "warn");

        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "untouched");
        assert!(!dir.path().join("current.log.prev").exists());
    }

    /// The trail path is a directory, so rotation cannot open `.prev`: the start still succeeds,
    /// the trail directory is untouched, and the existing log keeps its bytes.
    #[test]
    fn a_rotation_that_cannot_happen_keeps_the_old_log_and_starts() {
        if act_as_child() {
            return;
        }
        const TEST: &str = "a_rotation_that_cannot_happen_keeps_the_old_log_and_starts";
        let dir = stdx::test_temp::tempdir().unwrap();
        let log = dir.path().join("run.log");
        let trail = dir.path().join("run.log.prev");
        fs::create_dir(&trail).unwrap();
        write_log_with_tail(&log, SENTINEL, SENTINEL, OVER);

        run_child(TEST, "start:cannot-rotate-into-dir", &log, "warn");

        assert!(trail.is_dir(), "the trail directory was replaced");
        let bytes = fs::read(&log).unwrap();
        assert_eq!(u64::try_from(bytes.len()).unwrap(), OVER);
        assert!(bytes.starts_with(SENTINEL.as_bytes()), "the old bytes were lost");
    }

    fn set_age(path: &Path, age: Duration) {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - age).unwrap();
    }

    #[test]
    fn pruning_removes_only_old_dead_siblings_of_the_pid_pattern() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let day = Duration::from_secs(24 * 60 * 60);
        let pattern = dir.path().join("run-{pid}.log");
        let own = dir.path().join("run-100.log");
        let old_match = dir.path().join("run-200.log");
        let old_trail = dir.path().join("run-201.log.prev");
        let live_sibling = dir.path().join("run-202.log");
        let live_trail = dir.path().join("run-202.log.prev");
        let fresh_match = dir.path().join("run-300.log");
        let zero = dir.path().join("run-0.log");
        let zero_padded = dir.path().join("run-001.log");
        let timestamped = dir.path().join("run-20261101123045.log");
        let unrelated = dir.path().join("run-abc.log");
        let other = dir.path().join("notes.txt");
        let subdir = dir.path().join("run-203.log");
        fs::create_dir(&subdir).unwrap();
        for file in [
            &own,
            &old_match,
            &old_trail,
            &live_sibling,
            &live_trail,
            &fresh_match,
            &zero,
            &zero_padded,
            &timestamped,
            &unrelated,
            &other,
        ] {
            fs::write(file, "x").unwrap();
        }
        for file in [
            &own,
            &old_match,
            &old_trail,
            &live_sibling,
            &live_trail,
            &zero,
            &zero_padded,
            &timestamped,
            &unrelated,
            &other,
        ] {
            set_age(file, day * 3);
        }

        prune_stale_pid_logs_with(&pattern, &own, day, |pid| pid == 202);

        assert!(!old_match.exists(), "an old dead sibling was kept");
        assert!(!old_trail.exists(), "an old dead sibling trail was kept");
        assert!(live_sibling.exists(), "a live sibling was deleted");
        assert!(live_trail.exists(), "a live sibling trail was deleted");
        assert!(own.exists(), "the current file was deleted");
        assert!(fresh_match.exists(), "a fresh sibling was deleted");
        assert!(zero.exists(), "pid 0 was deleted");
        assert!(zero_padded.exists(), "a zero-padded numeric file was deleted");
        assert!(timestamped.exists(), "an out-of-range numeric file was deleted");
        assert!(unrelated.exists(), "a non-digit name matched the pattern");
        assert!(other.exists(), "a file outside the pattern was deleted");
        assert!(subdir.is_dir(), "a directory matching the pattern was deleted");
    }

    fn exited_child_pid(test: &str) -> u32 {
        let mut child = std::process::Command::new(env::current_exe().unwrap())
            .args(["--exact", &format!("cli::logging::tests::{test}")])
            .env(CHILD_ROLE, "exit")
            .spawn()
            .unwrap();
        let pid = child.id();
        assert!(child.wait().unwrap().success());
        pid
    }

    #[test]
    fn pruning_preserves_real_live_process_log_and_removes_exited_child_log() {
        if act_as_child() {
            return;
        }
        const TEST: &str = "pruning_preserves_real_live_process_log_and_removes_exited_child_log";
        let dir = stdx::test_temp::tempdir().unwrap();
        let day = Duration::from_secs(24 * 60 * 60);

        let dead_pid = exited_child_pid(TEST);
        let live_pid = std::process::id();
        let own_pid = (1u32..).find(|&pid| pid != live_pid && pid != dead_pid).unwrap();
        let pattern = dir.path().join("run-{pid}.log");
        let own = dir.path().join(format!("run-{own_pid}.log"));
        let live_log = dir.path().join(format!("run-{live_pid}.log"));
        let dead_log = dir.path().join(format!("run-{dead_pid}.log"));
        for file in [&own, &live_log, &dead_log] {
            fs::write(file, "x").unwrap();
            set_age(file, day * 3);
        }
        #[cfg(unix)]
        let over_pid_t = {
            let file = dir.path().join("run-3000000000.log");
            fs::write(&file, "x").unwrap();
            set_age(&file, day * 3);
            file
        };

        prune_stale_pid_logs(&pattern, &own, day);

        assert!(live_log.exists(), "an idle live process's log was deleted");
        assert!(!dead_log.exists(), "an exited child process's stale log was kept");
        #[cfg(unix)]
        assert!(over_pid_t.exists(), "a number outside Unix pid_t range was deleted");
    }

    /// The configured pattern is often relative and unexpanded; the directory to scan comes from
    /// the process's own expanded log path, never from the process's working directory.
    #[test]
    fn pruning_scans_the_directory_of_the_own_log_not_of_the_pattern() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let day = Duration::from_secs(24 * 60 * 60);
        let own = dir.path().join("bsl-analyzer-100.log");
        let old_match = dir.path().join("bsl-analyzer-200.log");
        for file in [&own, &old_match] {
            fs::write(file, "x").unwrap();
        }
        set_age(&old_match, day * 3);

        prune_stale_pid_logs_with(Path::new("bsl-analyzer-{pid}.log"), &own, day, |_| false);

        assert!(!old_match.exists(), "the sibling next to the own log was not pruned");
        assert!(own.exists(), "the current file was deleted");
    }

    #[test]
    fn pruning_handles_repeated_pid_placeholders_and_prev_suffix_patterns() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let day = Duration::from_secs(24 * 60 * 60);

        let multi_pattern = dir.path().join("run-{pid}-{pid}.log");
        let multi_own = expand_log_file_path(multi_pattern.clone(), 100);
        let multi_old = expand_log_file_path(multi_pattern.clone(), 200);
        let multi_mismatch = dir.path().join("run-200-300.log");
        let multi_literal = dir.path().join("run-200-{pid}.log");
        for file in [&multi_own, &multi_old, &multi_mismatch, &multi_literal] {
            fs::write(file, "x").unwrap();
            set_age(file, day * 3);
        }
        prune_stale_pid_logs_with(&multi_pattern, &multi_own, day, |_| false);
        assert!(!multi_old.exists(), "repeated-placeholder sibling was kept");
        assert!(multi_mismatch.exists(), "mismatched pids were deleted");
        assert!(multi_literal.exists(), "literal placeholder file was deleted");

        let digit_sep_pattern = dir.path().join("{pid}1{pid}.log");
        let digit_sep_own = expand_log_file_path(digit_sep_pattern.clone(), 10);
        let digit_sep_old = expand_log_file_path(digit_sep_pattern.clone(), 20);
        for file in [&digit_sep_own, &digit_sep_old] {
            fs::write(file, "x").unwrap();
            set_age(file, day * 3);
        }
        prune_stale_pid_logs_with(&digit_sep_pattern, &digit_sep_own, day, |_| false);
        assert!(!digit_sep_old.exists(), "digit-separated repeated-placeholder sibling was kept");

        let prev_pattern = dir.path().join("run-{pid}.prev");
        let prev_own = dir.path().join("run-100.prev");
        let prev_old = dir.path().join("run-200.prev");
        let prev_old_trail = dir.path().join("run-200.prev.prev");
        for file in [&prev_own, &prev_old, &prev_old_trail] {
            fs::write(file, "x").unwrap();
            set_age(file, day * 3);
        }
        prune_stale_pid_logs_with(&prev_pattern, &prev_own, day, |_| false);
        assert!(!prev_old.exists(), "primary .prev-suffixed sibling was kept");
        assert!(!prev_old_trail.exists(), "rotated .prev.prev sibling was kept");
        assert!(prev_own.exists(), "own .prev-suffixed log was deleted");
    }

    #[cfg(unix)]
    #[test]
    fn pruning_skips_symlinks_matching_the_pid_pattern() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let day = Duration::from_secs(24 * 60 * 60);
        let pattern = dir.path().join("run-{pid}.log");
        let own = dir.path().join("run-100.log");
        let target = dir.path().join("keep.txt");
        let link = dir.path().join("run-200.log");
        fs::write(&own, "x").unwrap();
        fs::write(&target, "x").unwrap();
        set_age(&target, day * 3);
        std::os::unix::fs::symlink(&target, &link).unwrap();

        prune_stale_pid_logs_with(&pattern, &own, day, |_| false);

        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert!(target.exists());
    }

    #[test]
    fn start_logging_ignores_env_pid_pattern_when_caller_passes_none() {
        if act_as_child() {
            return;
        }
        const TEST: &str = "start_logging_ignores_env_pid_pattern_when_caller_passes_none";
        let dir = stdx::test_temp::tempdir().unwrap();
        let day = Duration::from_secs(24 * 60 * 60);
        let log = dir.path().join("other.log");
        let dead_pid = exited_child_pid(TEST);
        let sibling = dir.path().join(format!("run-{dead_pid}.log"));
        fs::write(&sibling, "x").unwrap();
        set_age(&sibling, day * 3);

        let output = std::process::Command::new(env::current_exe().unwrap())
            .args(["--exact", &format!("cli::logging::tests::{TEST}"), "--nocapture"])
            .env(CHILD_ROLE, "start:no-env-prune")
            .env(CHILD_LOG, &log)
            .env("BSL_LOG", "warn")
            .env("BSL_LOG_FILE", "/unrelated/run-{pid}.log")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(sibling.exists(), "start_logging pruned using an unrelated BSL_LOG_FILE env var");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod broker_rotation_tests;
