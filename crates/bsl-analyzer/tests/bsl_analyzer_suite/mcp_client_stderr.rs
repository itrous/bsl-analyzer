//! `mcp serve` keeps answering, and ends, when its client never reads stderr.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

use serde_json::{json, Value};

const HANG_WATCHDOG: Duration = test_utils::wait::hang_guard(Duration::from_secs(60));
const STEP: Duration = Duration::from_millis(50);

fn workspace() -> tempfile::TempDir {
    let temp = stdx::test_temp::tempdir().unwrap();
    let source = temp.path().join("src");
    let module = source.join("CommonModules/Модуль/Ext");
    fs::create_dir_all(&module).unwrap();
    fs::write(
        source.join("Configuration.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core">
	<Configuration uuid="11111111-0000-0000-0000-000000000001">
		<Properties><Name>Тест</Name><Synonym/><Comment/><DefaultRunMode>ManagedApplication</DefaultRunMode></Properties>
		<ChildObjects><CommonModule>Модуль</CommonModule></ChildObjects>
	</Configuration>
</MetaDataObject>"#,
    )
    .unwrap();
    fs::write(
        module.join("Module.bsl"),
        "Процедура Первая() Экспорт\n\tВторая();\nКонецПроцедуры\n\nПроцедура Вторая()\nКонецПроцедуры\n",
    )
    .unwrap();
    temp
}

fn serve(root: &Path, bsl_log: Option<&str>) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"));
    command
        .args(["mcp", "serve", "--profile", "workspace", "--mode", "stdio", "-s"])
        .arg(root.join("src"))
        .current_dir(root)
        .env("BSL_MCP_BROKER", "0")
        .env("BSL_CACHE_DIR", root.join("cache"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env_remove("BSL_LOG")
        .env_remove("BSL_LOG_FILE")
        .env_remove("BSL_MCP_DAEMON_LOG")
        .env_remove("BSL_PROFILE")
        .env_remove("BSL_PROFILE_JSON")
        .env_remove("BSL_ONEC_CONNECTIONS_FILE")
        .env_remove("BSL_ONEC_PASSWORD")
        .env_remove("EMBEDDING_URL")
        .env_remove("EMBEDDING_MODEL");
    if let Some(filter) = bsl_log {
        command.env("BSL_LOG", filter);
    }
    command
}

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    answers: mpsc::Receiver<Value>,
    last_id: u64,
}

impl Server {
    fn start(mut command: Command, stderr: Stdio) -> Self {
        let mut child =
            command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(stderr).spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, answers) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let message: Value = serde_json::from_str(&line).expect("protocol-only stdout");
                if message.get("id").is_some() && sender.send(message).is_err() {
                    break;
                }
            }
        });
        let stdin = child.stdin.take();
        let mut server = Self { child, stdin, answers, last_id: 0 };
        server.request(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "stderr-fixture", "version": "1"}}),
        );
        server.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        server
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.last_id += 1;
        let id = self.last_id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let answer = self
                .answers
                .recv_timeout(HANG_WATCHDOG)
                .unwrap_or_else(|error| panic!("no answer to `{method}`: {error}"));
            if answer["id"] == id {
                return answer;
            }
        }
    }

    fn wait_for_graph(&mut self) {
        let ready = test_utils::wait::poll_until(HANG_WATCHDOG, STEP, || {
            let answer = self
                .request("tools/call", json!({"name": "graph", "arguments": {"action": "status"}}));
            let state = &answer["result"]["structuredContent"]["state"];
            assert_ne!(state, "failed", "{answer}");
            state == "ready"
        });
        assert!(ready, "the graph never became ready");
    }

    /// End the session the way a client does and wait for a clean exit.
    fn finish(mut self) {
        drop(self.stdin.take());
        let status = wait_for_exit(&mut self.child);
        assert!(status.success(), "mcp serve did not exit cleanly: {status}");
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for_exit(child: &mut Child) -> std::process::ExitStatus {
    let mut status = None;
    test_utils::wait::poll_until(HANG_WATCHDOG, STEP, || {
        status = child.try_wait().unwrap();
        status.is_some()
    });
    status.unwrap_or_else(|| {
        let _ = child.kill();
        let _ = child.wait();
        panic!("the process did not end")
    })
}

/// A pipe with no room left: the first direct write into it waits for the reader. The reader is
/// returned to keep it open.
#[cfg(unix)]
fn full_pipe() -> (std::io::PipeReader, std::io::PipeWriter) {
    use std::os::fd::AsRawFd;

    let (reader, mut writer) = std::io::pipe().unwrap();
    let fd = writer.as_raw_fd();
    // SAFETY: `fd` is owned by `writer`, which outlives both calls.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert!(flags >= 0);
    // SAFETY: as above.
    assert!(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0);
    let error = loop {
        if let Err(error) = writer.write(b".") {
            break error;
        }
    };
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    // The flag belongs to the pipe end the child inherits, so it is taken back.
    // SAFETY: as above.
    assert!(unsafe { libc::fcntl(fd, libc::F_SETFL, flags) } >= 0);
    (reader, writer)
}

#[cfg(unix)]
#[test]
fn a_full_stderr_stops_neither_the_graph_build_nor_the_exit() {
    let temp = workspace();
    let (_unread, stderr) = full_pipe();
    let mut server = Server::start(serve(temp.path(), Some("info,bsl_graph=info")), stderr.into());
    server.wait_for_graph();
    server.finish();
}

#[cfg(unix)]
#[test]
fn json_profile_does_not_block_a_full_stderr() {
    let temp = workspace();
    let (_unread, stderr) = full_pipe();
    let mut command = serve(temp.path(), Some("info"));
    command.env("BSL_PROFILE_JSON", "*");
    let mut server = Server::start(command, stderr.into());
    server.wait_for_graph();
    server.finish();
}

#[cfg(unix)]
#[test]
fn a_refused_start_ends_with_a_full_stderr() {
    let temp = workspace();
    let (_unread, stderr) = full_pipe();
    let mut child = serve(temp.path(), None)
        .args(["--port", "10001"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .unwrap();
    assert_eq!(wait_for_exit(&mut child).code(), Some(1));
}

#[cfg(unix)]
#[test]
fn stdio_flag_refusal_ends_with_a_full_stderr() {
    let temp = workspace();
    let (_unread, stderr) = full_pipe();
    let mut child = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .args(["--stdio", "mcp", "serve", "--profile", "workspace", "--mode", "stdio", "-s"])
        .arg(temp.path().join("src"))
        .env("BSL_MCP_BROKER", "0")
        .env("BSL_LOG_FILE", temp.path().join("app.log"))
        .env_remove("BSL_LOG")
        .env_remove("BSL_PROFILE_JSON")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .unwrap();
    assert_eq!(wait_for_exit(&mut child).code(), Some(1));
}

#[cfg(unix)]
#[test]
fn daemon_without_log_file_refusal_ends_with_a_full_stderr() {
    let temp = workspace();
    let (_unread, stderr) = full_pipe();
    let mut child = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .args([
            "mcp",
            "serve",
            "--profile",
            "workspace",
            "--mode",
            "daemon",
            "--port",
            "10001",
            "-s",
        ])
        .arg(temp.path().join("src"))
        .env_clear()
        .env("BSL_LOG", "warn")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .unwrap();
    assert_eq!(wait_for_exit(&mut child).code(), Some(1));
}

#[cfg(unix)]
#[test]
fn invalid_log_filter_ends_with_a_full_stderr() {
    let temp = workspace();
    let (_unread, stderr) = full_pipe();
    let mut child = serve(temp.path(), Some("bsl_graph=["))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .unwrap();
    assert_eq!(wait_for_exit(&mut child).code(), Some(1));
}

#[cfg(unix)]
#[test]
fn invalid_profile_filter_ends_with_a_full_stderr() {
    let temp = workspace();
    let (_unread, stderr) = full_pipe();
    let mut child = serve(temp.path(), None)
        .env("BSL_PROFILE", "*@bad")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .unwrap();
    assert_eq!(wait_for_exit(&mut child).code(), Some(1));
}

#[cfg(unix)]
#[test]
fn invalid_mcp_serve_cli_arg_ends_with_a_full_stderr() {
    let temp = workspace();
    for args in [
        &["mcp", "serve", "--mode", "nonexistent"][..],
        &["--trace-profile", "--trace-profile-json", "*", "mcp", "serve", "--mode", "stdio"][..],
    ] {
        let (_unread, stderr) = full_pipe();
        let mut child = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
            .args(args)
            .current_dir(temp.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .unwrap();
        assert_eq!(wait_for_exit(&mut child).code(), Some(2), "args={args:?}");
    }
}

#[test]
fn a_refused_start_names_its_reason() {
    let temp = workspace();
    let output = serve(temp.path(), None).args(["--port", "10001"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Error: ") && stderr.contains("--port"), "{stderr}");
}

#[test]
fn the_graph_heartbeat_reaches_a_client_only_on_request() {
    for (bsl_log, expected) in [(None, false), (Some("warn,bsl_graph=info"), true)] {
        let temp = workspace();
        let log = temp.path().join("stderr.txt");
        let stderr = fs::File::create(&log).unwrap();
        let mut server = Server::start(serve(temp.path(), bsl_log), stderr.into());
        server.wait_for_graph();
        server.finish();
        let text = fs::read_to_string(&log).unwrap();
        assert_eq!(text.contains("graph build: "), expected, "BSL_LOG={bsl_log:?}:\n{text}");
    }
}
