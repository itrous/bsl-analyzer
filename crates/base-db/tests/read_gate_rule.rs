//! The rule that makes the pause gate checkable (`stdx::read_gate`): a raw content read in this
//! crate's production code is either gated or carries a `gate-exempt:` reason. A new call site
//! that is neither fails here instead of leaking a read while a writer holds the sources.

#[test]
fn every_source_read_goes_through_the_gate() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let found = test_utils::read_gate::unmarked_raw_reads(&src, &[]);
    assert!(
        found.is_empty(),
        "raw content reads that neither use stdx::read_gate nor say `gate-exempt: <why>`:\n{}",
        found.join("\n")
    );
}

#[test]
fn the_source_text_read_waits_out_a_pause_and_reads_normally_without_one() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let file = dir.path().join("Module.bsl");
    std::fs::write(&file, "Процедура А() КонецПроцедуры").unwrap();

    let control = file.clone();
    let text = test_utils::read_gate::assert_reads_unpaused(dir.path(), move || {
        base_db::read_disk_text(&control)
    })
    .unwrap();
    let paused = test_utils::read_gate::assert_waits_for_pause(dir.path(), move || {
        base_db::read_disk_text(&file)
    })
    .unwrap();
    assert_eq!(paused, text);
}

/// An exemption covers exactly one read and says why in at least three words: a marker whose
/// read was gated or removed, or one written as a bare label, fails here, so a reason cannot
/// outlive what it excused.
#[test]
fn every_exemption_names_its_read_and_gives_a_reason() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let defects = test_utils::read_gate::exemption_defects(&src, &[]);
    assert!(defects.is_empty(), "exemptions that do not hold up:\n{}", defects.join("\n"));
}
