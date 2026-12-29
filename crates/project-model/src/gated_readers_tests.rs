//! The readers of project files that go through the pause gate (`stdx::read_gate`), each as a
//! pair: with a pause in force over the root the reader is still waiting and has touched
//! nothing, and with none it returns at once with the same answer.

use std::path::Path;

use test_utils::read_gate::{assert_reads_unpaused, assert_waits_for_pause};

fn pair<T: Send + PartialEq + std::fmt::Debug + 'static>(
    root: &Path,
    reader: impl Fn() -> T + Send + Clone + 'static,
) -> T {
    let plain = assert_reads_unpaused(root, reader.clone());
    let held = assert_waits_for_pause(root, reader);
    assert_eq!(held, plain, "the wait changes when the file is read, never what it says");
    plain
}

const MAIN_CONFIGURATION: &str = "<MetaDataObject><Configuration uuid=\"00000000-0000-0000-0000-000000000001\"><Properties><DefaultRunMode>ManagedApplication</DefaultRunMode></Properties></Configuration></MetaDataObject>";

#[test]
fn the_configuration_header_readers_wait_out_a_pause() {
    let dir = stdx::test_temp::tempdir().unwrap();
    std::fs::write(dir.path().join("Configuration.xml"), MAIN_CONFIGURATION).unwrap();

    let root = dir.path().to_path_buf();
    let mode = pair(dir.path(), {
        let root = root.clone();
        move || crate::configuration_default_run_mode(&root)
    });
    assert_eq!(mode.as_deref(), Some("ManagedApplication"));

    let kind = pair(dir.path(), {
        let root = root.clone();
        move || format!("{:?}", crate::configuration_kind(&root))
    });
    assert!(!kind.contains("Unknown"), "the header was really read: {kind}");

    let owner = pair(dir.path(), {
        let root = root.clone();
        move || {
            crate::resolve_external_configuration_owner(&root, Some("."), None)
                .map(|owner| owner.proven_root().is_some())
        }
    });
    assert_eq!(owner, Ok(true));
}

#[test]
fn the_external_object_scan_waits_out_a_pause() {
    let dir = stdx::test_temp::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Report.xml"),
        "<MetaDataObject><ExternalReport uuid=\"00000000-0000-0000-0000-000000000002\"/></MetaDataObject>",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("Report")).unwrap();
    let root = dir.path().to_path_buf();
    let object = pair(dir.path(), move || {
        crate::classify_external_root(&root, &bsl_conventions::RealFs).ok().map(|(_, _, name)| name)
    });
    assert_eq!(object.as_deref(), Some("Report"));
}

#[test]
fn the_edt_external_object_scan_waits_out_a_pause() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let obj_dir = dir.path().join("src/ExternalDataProcessors/Tool");
    std::fs::create_dir_all(&obj_dir).unwrap();
    std::fs::write(
        obj_dir.join("Tool.mdo"),
        r#"<mdclass:ExternalDataProcessor xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000002"><name>Tool</name></mdclass:ExternalDataProcessor>"#,
    )
    .unwrap();
    let root = dir.path().to_path_buf();
    let object = pair(dir.path(), move || {
        crate::classify_external_root(&root, &bsl_conventions::RealFs).ok().map(|(_, _, name)| name)
    });
    assert_eq!(object.as_deref(), Some("Tool"));
}

#[test]
fn the_project_config_readers_wait_out_a_pause() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let config = dir.path().join("bsl-analyzer.toml");
    std::fs::write(&config, "extends = \"parent.toml\"\n").unwrap();
    std::fs::write(dir.path().join("parent.toml"), "[source]\nroot = \"src\"\n").unwrap();

    let loaded = pair(dir.path(), {
        let config = config.clone();
        move || crate::ProjectConfig::load_from_file(&config).is_ok()
    });
    assert!(loaded, "the parent was followed");

    let root = dir.path().to_path_buf();
    let chain = pair(dir.path(), move || crate::workspace_config_extends_paths(&root));
    assert_eq!(chain.len(), 1, "{chain:?}");
    assert!(chain[0].ends_with("parent.toml"), "{chain:?}");

    let env_file = dir.path().join(".env");
    std::fs::write(&env_file, "BSL_X=1\n").unwrap();
    let value = pair(dir.path(), move || crate::dotenv_value(&env_file, "BSL_X"));
    assert_eq!(value, Ok(Some("1".to_owned())));
}

#[test]
fn the_external_search_baseline_waits_out_a_pause() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let file = dir.path().join("baseline.toml");
    std::fs::write(&file, "[search.baseline]\n").unwrap();
    let answer = pair(dir.path(), move || {
        crate::ExternalSearchBaseline::load(&file).map(|_| ()).map_err(|error| error.message)
    });
    // Whatever the verdict on the content, it was reached after the wait.
    drop(answer);
}
