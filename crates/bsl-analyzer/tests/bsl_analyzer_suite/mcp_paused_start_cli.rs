//! `mcp serve` started while reading of the sources is paused tells its client so.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::{json, Value};

/// Shorter than [`LONG_PAUSE`]: an answer within it did not wait for the pause to end.
const HANG_WATCHDOG: Duration = test_utils::wait::hang_guard(Duration::from_secs(60));
const LONG_PAUSE: Duration = Duration::from_secs(25 * 60);

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn as_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child still owned")
    }

    fn wait_bounded(&mut self) -> ExitStatus {
        let child = self.as_mut();
        let exited = test_utils::wait::poll_until(HANG_WATCHDOG, Duration::from_millis(50), || {
            child.try_wait().unwrap().is_some()
        });
        assert!(exited, "child process did not exit within watchdog");
        let mut child = self.0.take().unwrap();
        child.wait().unwrap()
    }

    fn wait_output_bounded(&mut self) -> (ExitStatus, String, String) {
        let stdout = self.as_mut().stdout.take().expect("piped stdout");
        let stderr = self.as_mut().stderr.take().expect("piped stderr");
        let (out_tx, out_rx) = mpsc::channel();
        let (err_tx, err_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = out_tx.send(std::io::read_to_string(stdout).unwrap_or_default());
        });
        std::thread::spawn(move || {
            let _ = err_tx.send(std::io::read_to_string(stderr).unwrap_or_default());
        });
        let status = self.wait_bounded();
        let out = out_rx.recv_timeout(HANG_WATCHDOG).expect("stdout EOF after exit");
        let err = err_rx.recv_timeout(HANG_WATCHDOG).expect("stderr EOF after exit");
        (status, out, err)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn project_paused_for(pause: Duration) -> (tempfile::TempDir, u64) {
    let temp = stdx::test_temp::tempdir().unwrap();
    let source = temp.path().join("src");
    fs::create_dir_all(source.join(".bsl-analyzer")).unwrap();
    fs::write(
        source.join("Configuration.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core">
	<Configuration uuid="11111111-0000-0000-0000-000000000001">
		<Properties><Name>Тест</Name><Synonym/><Comment/><DefaultRunMode>ManagedApplication</DefaultRunMode></Properties>
		<ChildObjects/>
	</Configuration>
</MetaDataObject>"#,
    )
    .unwrap();
    let until = (SystemTime::now() + pause).duration_since(UNIX_EPOCH).unwrap().as_secs();
    fs::write(source.join(".bsl-analyzer/watch-paused"), until.to_string()).unwrap();
    (temp, until)
}

fn spawn_server(root: &Path, extra_args: &[&str], stderr: Stdio) -> ChildGuard {
    spawn_server_with_env(root, extra_args, &[], stderr)
}

fn spawn_server_with_env(
    root: &Path,
    extra_args: &[&str],
    extra_env: &[(&str, &str)],
    stderr: Stdio,
) -> ChildGuard {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"));
    command
        .args(["mcp", "serve", "--profile", "workspace", "-s"])
        .arg(root.join("src"))
        .args(extra_args)
        .current_dir(root)
        .env("BSL_CACHE_DIR", root.join("cache"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env_remove("BSL_MCP_BROKER")
        .env_remove("BSL_LOG")
        .env_remove("BSL_LOG_FILE")
        .env_remove("BSL_ONEC_CONNECTIONS_FILE")
        .env_remove("BSL_SEARCH_BASELINE_CONFIG")
        .env_remove("BSL_SEARCH_PG_POOL_MAX")
        .env_remove("EMBEDDING_URL")
        .env_remove("EMBEDDING_MODEL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(stderr);
    for (key, value) in extra_env {
        command.env(key, value);
    }
    ChildGuard::new(command.spawn().unwrap())
}

fn initialize_request(id: u64) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "paused-fixture", "version": "1"}}})
}

/// Starts a server and returns it with its answer to `initialize`; stdin stays open.
fn initialize(root: &Path, extra_args: &[&str]) -> (ChildGuard, Value) {
    let mut child = spawn_server(root, extra_args, Stdio::null());
    writeln!(child.as_mut().stdin.as_mut().unwrap(), "{}", initialize_request(1)).unwrap();
    let stdout = child.as_mut().stdout.take().unwrap();
    let (sender, answers) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        let _ = sender.send(line);
    });
    let line = answers.recv_timeout(HANG_WATCHDOG).expect("an answer to `initialize`");
    (child, serde_json::from_str(&line).expect("protocol-only stdout"))
}

#[test]
fn a_long_pause_is_named_to_the_client_instead_of_keeping_it_waiting() {
    for mode in [&["--mode", "stdio"][..], &[]] {
        let (project, until) = project_paused_for(LONG_PAUSE);
        let (mut child, answer) = initialize(project.path(), mode);

        let error = &answer["error"];
        assert_eq!(error["data"]["reason_code"], "owner_initialization_paused", "{answer}");
        assert_eq!(error["data"]["retryable"], true, "{answer}");
        assert_eq!(error["data"]["until_epoch_secs"], until, "{answer}");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains(".bsl-analyzer/watch-paused"), "{message}");

        assert!(!child.wait_bounded().success());
    }
}

#[test]
fn a_pause_that_ends_soon_only_delays_the_start() {
    let (project, _) = project_paused_for(Duration::from_secs(2));
    let (mut child, answer) = initialize(project.path(), &["--mode", "stdio"]);
    assert!(answer["result"]["serverInfo"].is_object(), "{answer}");
    drop(child.as_mut().stdin.take());
    child.wait_bounded();
}

#[test]
fn baseline_config_under_source_dir_and_invalid_cli_args_respect_pause_order() {
    // A baseline config beneath `--source-dir` must not hang in `read_gate` ahead of the 5 s
    // startup pause budget.
    let (project, until) = project_paused_for(LONG_PAUSE);
    fs::write(
        project.path().join("src/baseline.toml"),
        "[search.baseline]\nbackend = \"sqlite\"\n",
    )
    .unwrap();
    let (mut child, answer) =
        initialize(project.path(), &["--mode", "stdio", "--baseline-config", "src/baseline.toml"]);
    assert_eq!(answer["error"]["data"]["reason_code"], "owner_initialization_paused", "{answer}");
    assert_eq!(answer["error"]["data"]["until_epoch_secs"], until, "{answer}");
    assert!(!child.wait_bounded().success());

    // Static CLI/env errors and broken external baseline configs outside `--source-dir` must fail
    // immediately instead of being masked as a retryable pause.
    let (project_bad, _) = project_paused_for(LONG_PAUSE);
    let broken_outside = project_bad.path().join("broken-baseline.toml");
    fs::write(&broken_outside, "not = [toml\n").unwrap();
    let broken_outside_arg = broken_outside.to_string_lossy().into_owned();
    struct InvalidCase<'a> {
        args: &'a [&'a str],
        env: &'a [(&'a str, &'a str)],
        stderr: &'a str,
    }
    let invalid_cases = [
        InvalidCase {
            args: &["--mode", "stdio", "--external", "broken"],
            env: &[],
            stderr: "NAME=PATH",
        },
        InvalidCase {
            args: &["--mode", "stdio"],
            env: &[("BSL_SEARCH_BASELINE_CONFIG", "")],
            stderr: "BSL_SEARCH_BASELINE_CONFIG must not be empty",
        },
        InvalidCase {
            args: &["--mode", "stdio", "--baseline-config", broken_outside_arg.as_str()],
            env: &[],
            stderr: "broken-baseline.toml",
        },
    ];
    for case in invalid_cases {
        let mut bad_child =
            spawn_server_with_env(project_bad.path(), case.args, case.env, Stdio::piped());
        drop(bad_child.as_mut().stdin.take());
        let (status, stdout, stderr) = bad_child.wait_output_bounded();
        assert!(!status.success(), "expected failure for args={:?} env={:?}", case.args, case.env);
        assert!(stdout.is_empty(), "expected no JSON-RPC pause refusal on stdout, got: {stdout}");
        assert!(
            stderr.contains(case.stderr),
            "expected {:?} on stderr, got: {stderr}",
            case.stderr
        );
    }
}

#[test]
fn lifted_pause_before_delayed_initialize_reports_zero_remaining() {
    let (project, _) = project_paused_for(LONG_PAUSE);
    let mut child = spawn_server(project.path(), &["--mode", "stdio"], Stdio::piped());
    let stdout = child.as_mut().stdout.take().unwrap();
    let stderr = child.as_mut().stderr.take().unwrap();
    let (sender, lines) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        for _ in 0..2 {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let (err_tx, err_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = err_tx.send(std::io::read_to_string(stderr).unwrap_or_default());
    });

    // Wait for `refuse_stdio` to become active via `ping`, then lift the pause before `initialize`.
    writeln!(
        child.as_mut().stdin.as_mut().unwrap(),
        "{}",
        json!({"jsonrpc": "2.0", "id": 0, "method": "ping"})
    )
    .unwrap();
    let pong: Value =
        serde_json::from_str(&lines.recv_timeout(HANG_WATCHDOG).expect("pong before initialize"))
            .unwrap();
    assert_eq!(pong["id"], 0, "{pong}");

    fs::remove_file(project.path().join("src/.bsl-analyzer/watch-paused")).unwrap();
    writeln!(child.as_mut().stdin.as_mut().unwrap(), "{}", initialize_request(1)).unwrap();
    let answer: Value =
        serde_json::from_str(&lines.recv_timeout(HANG_WATCHDOG).expect("initialize refusal"))
            .unwrap();
    let error = &answer["error"];
    assert_eq!(error["data"]["reason_code"], "owner_initialization_paused", "{answer}");
    assert_eq!(error["data"]["remaining_seconds"], 0, "{answer}");
    assert!(error["data"]["until_epoch_secs"].is_null(), "{answer}");
    assert!(!child.wait_bounded().success());
    let stderr_text = err_rx.recv_timeout(HANG_WATCHDOG).expect("stderr EOF after exit");
    assert!(
        stderr_text.contains("the pause has ended"),
        "expected stderr to match lifted pause state, got: {stderr_text}"
    );
    assert!(
        !stderr_text.contains("start the server when the pause ends"),
        "stderr must not contradict lifted pause state: {stderr_text}"
    );
}
