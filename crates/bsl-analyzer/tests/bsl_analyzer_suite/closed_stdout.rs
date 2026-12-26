//! What a printing command does when the reader of its output is gone (`| head`).

use std::{
    fs,
    process::{Command, Output},
};

/// The reader is dropped before the command starts, so its first write already fails:
/// closing a live pipe would race with an output short enough to fit the pipe buffer.
fn run_with_closed_stdout(command: &mut Command) -> Output {
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    command
        .env_remove("BSL_LOG")
        .env_remove("BSL_LOG_FILE")
        .env_remove("BSL_PROFILE")
        .env_remove("BSL_PROFILE_JSON")
        .stdout(writer)
        .output()
        .expect("run bsl-analyzer")
}

#[test]
fn a_listing_ends_quietly_when_its_reader_is_gone() {
    let output = run_with_closed_stdout(
        Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app")).args(["rules", "list"]),
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr:\n{stderr}");
    assert!(stderr.is_empty(), "stderr:\n{stderr}");
}

#[test]
fn analyze_still_writes_its_report_files_when_the_console_reader_is_gone() {
    let temp = stdx::test_temp::tempdir().expect("tempdir");
    let source_dir = temp.path().join("src");
    let output_dir = temp.path().join("reports");
    fs::create_dir_all(&source_dir).expect("source dir");
    fs::write(source_dir.join("Module.bsl"), "Процедура Тест(\n").expect("fixture");

    let output = run_with_closed_stdout(
        Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
            .args(["analyze", "-s"])
            .arg(&source_dir)
            .args(["-r", "console,sarif", "-o"])
            .arg(&output_dir)
            .arg("-q"),
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr:\n{stderr}");
    assert!(output_dir.join("bsl-analyzer.sarif").exists(), "stderr:\n{stderr}");
}
