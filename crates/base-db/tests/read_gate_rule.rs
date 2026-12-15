//! The rule that makes the pause gate checkable (`stdx::read_gate`): a raw content read in this
//! crate's production code is either gated or carries a `gate-exempt:` reason. A new call site
//! that is neither fails here instead of leaking a read while a writer holds the sources.

#[test]
fn every_source_read_goes_through_the_gate() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let found = stdx::read_gate::unmarked_raw_reads(&src, &[]);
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
    let text = stdx::read_gate::assert_reads_unpaused(dir.path(), move || {
        base_db::read_disk_text(&control)
    })
    .unwrap();
    let paused =
        stdx::read_gate::assert_waits_for_pause(dir.path(), move || base_db::read_disk_text(&file))
            .unwrap();
    assert_eq!(paused, text);
}
