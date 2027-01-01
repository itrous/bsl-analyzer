//! `mcp serve` started while reading of the sources is paused tells its client so.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::{json, Value};

/// Shorter than [`LONG_PAUSE`]: an answer within it did not wait for the pause to end.
const HANG_WATCHDOG: Duration = test_utils::wait::hang_guard(Duration::from_secs(60));
const LONG_PAUSE: Duration = Duration::from_secs(25 * 60);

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

/// Starts a server and returns it with its answer to `initialize`; stdin stays open.
fn initialize(root: &Path, mode: &[&str]) -> (Child, Value) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .args(["mcp", "serve", "--profile", "workspace", "-s"])
        .arg(root.join("src"))
        .args(mode)
        .current_dir(root)
        .env("BSL_CACHE_DIR", root.join("cache"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env_remove("BSL_MCP_BROKER")
        .env_remove("BSL_LOG")
        .env_remove("BSL_LOG_FILE")
        .env_remove("BSL_ONEC_CONNECTIONS_FILE")
        .env_remove("EMBEDDING_URL")
        .env_remove("EMBEDDING_MODEL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "paused-fixture", "version": "1"}}});
    writeln!(child.stdin.as_mut().unwrap(), "{request}").unwrap();
    let stdout = child.stdout.take().unwrap();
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

        let status = test_utils::wait::poll_until(HANG_WATCHDOG, Duration::from_millis(50), || {
            child.try_wait().unwrap().is_some()
        });
        assert!(status, "a refused server must not stay while its client keeps stdin open");
        assert!(!child.wait().unwrap().success());
    }
}

#[test]
fn a_pause_that_ends_soon_only_delays_the_start() {
    let (project, _) = project_paused_for(Duration::from_secs(2));
    let (mut child, answer) = initialize(project.path(), &["--mode", "stdio"]);
    assert!(answer["result"]["serverInfo"].is_object(), "{answer}");
    drop(child.stdin.take());
    child.wait().unwrap();
}
