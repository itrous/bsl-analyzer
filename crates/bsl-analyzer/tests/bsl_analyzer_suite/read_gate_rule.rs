//! The rule that makes the pause gate checkable (`stdx::read_gate`): a raw content read in this
//! crate's production code is either gated or carries a `gate-exempt:` reason. A new call site
//! that is neither fails here instead of leaking a read while a writer holds the sources.

#[test]
fn every_source_read_goes_through_the_gate() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let found = test_utils::read_gate::unmarked_raw_reads(&src, &["bin", "bench"]);
    assert!(
        found.is_empty(),
        "raw content reads that neither use stdx::read_gate nor say `gate-exempt: <why>`:\n{}",
        found.join("\n")
    );
}

/// An exemption covers exactly one read and says why in at least three words: a marker whose
/// read was gated or removed, or one written as a bare label, fails here, so a reason cannot
/// outlive what it excused.
#[test]
fn every_exemption_names_its_read_and_gives_a_reason() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let defects = test_utils::read_gate::exemption_defects(&src, &["bin", "bench"]);
    assert!(defects.is_empty(), "exemptions that do not hold up:\n{}", defects.join("\n"));
}
