//! `check-config` on a rule parameter that nothing reads.

use std::process::{Command, Output};

fn check_config(parameters: &str) -> Output {
    let project = stdx::test_temp::tempdir().unwrap();
    std::fs::write(
        project.path().join("bsl-analyzer.toml"),
        format!("[diagnostics.parameters]\n{parameters}\n"),
    )
    .unwrap();
    Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .current_dir(project.path())
        .env("BSL_LOG", "warn")
        .env_remove("BSL_LOG_FILE")
        .args(["check-config", "--config", "bsl-analyzer.toml"])
        .output()
        .unwrap()
}

#[test]
fn an_ignored_rule_parameter_is_not_called_valid() {
    for (parameters, warning) in [
        ("LineLength.maxLineLenght = 5", "unknown parameter `maxLineLenght`"),
        ("LineLength.maxLineLength = \"сто\"", "invalid value of `maxLineLength`"),
        ("LineLenght = false", "unknown diagnostic code `LineLenght`"),
        ("LineLength = 5", "invalid value for diagnostic code `LineLength`"),
        ("DeprecatedPlatformApi.exclude = \"ТекущаяДата\"", "must be an array of names"),
        ("DeprecatedPlatformApi.exclude = [\"ТекущаДата\"]", "`ТекущаДата`"),
    ] {
        let output = check_config(parameters);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "the exit code stays: {stderr}");
        assert!(!stdout.contains("Configuration is valid"), "{parameters}: {stdout}");
        assert!(
            stdout.contains("entries in [diagnostics.parameters] that are ignored"),
            "{parameters}: {stdout}"
        );
        assert!(stderr.contains(warning), "{parameters}: {stderr}");
    }
}

#[test]
fn a_parameter_the_rule_takes_is_valid() {
    for parameters in [
        "LineLength.maxLineLength = 140",
        "LineLength = false",
        "DeprecatedPlatformApi.exclude = [\"ТекущаяДата\"]",
    ] {
        let output = check_config(parameters);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success());
        assert!(stdout.contains("Configuration is valid."), "{parameters}: {stdout}");
    }
}
