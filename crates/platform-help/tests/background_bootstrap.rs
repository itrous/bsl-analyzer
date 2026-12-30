//! A lookup made while the help loads in the background waits for the configured source
//! and does not fix the default one. Runs in its own test binary because the snapshot is
//! process-wide.

use bsl_platform::{active_platform_help_request, PlatformData, PlatformHelpRequest};
use project_model::ProjectConfig;

const FIXTURE: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-platform/tests/fixtures/help/corpus.json");

#[test]
fn a_lookup_after_the_start_is_served_by_the_configured_source() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let corpus = dir.path().join("corpus.json");
    std::fs::copy(FIXTURE, &corpus).unwrap();
    std::fs::write(
        dir.path().join("bsl-analyzer.toml"),
        "[platform_help]\nsource = \"external\"\npath = \"corpus.json\"\n",
    )
    .unwrap();
    let config = ProjectConfig::load(dir.path()).unwrap();
    assert!(active_platform_help_request().is_none(), "nothing may fix the snapshot early");

    let (finished, wait) = std::sync::mpsc::channel();
    platform_help::bootstrap_in_background(config, dir.path().to_path_buf(), move || {
        finished.send(()).unwrap();
    });

    let request = PlatformData::instance().help_request();
    assert!(matches!(request, PlatformHelpRequest::ExternalPath(_)), "{request}");
    wait.recv().expect("the end of the load is announced");
}
