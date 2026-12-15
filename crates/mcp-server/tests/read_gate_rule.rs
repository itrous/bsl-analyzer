//! The rule that makes the pause gate checkable (`stdx::read_gate`): a raw content read in this
//! crate's production code is either gated or carries a `gate-exempt:` reason. A new call site
//! that is neither fails here instead of leaking a read while a writer holds the sources.

#[test]
fn every_source_read_goes_through_the_gate() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let found = stdx::read_gate::unmarked_raw_reads(&src, &["broker"]);
    assert!(
        found.is_empty(),
        "raw content reads that neither use stdx::read_gate nor say `gate-exempt: <why>`:\n{}",
        found.join("\n")
    );
}
