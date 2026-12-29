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

fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Form XML is what the field failures landed on: the single-file form parser must hold back
/// while a pause covers its tree, and parse as before once it ends or when there is none.
#[test]
fn the_form_parser_waits_out_a_pause_and_reads_normally_without_one() {
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/designer");
    let tree = stdx::test_temp::tempdir().unwrap();
    copy_dir(&fixtures.join("CommonForms"), &tree.path().join("CommonForms"));
    let module = tree.path().join("CommonForms/ТестоваяФорма/Ext/Form/Module.bsl");

    let control = module.clone();
    let form = test_utils::read_gate::assert_reads_unpaused(tree.path(), move || {
        bsl_metadata::xml_parser::parse_form_from_bsl_path(&control)
    })
    .expect("the fixture form parses");

    let paused = test_utils::read_gate::assert_waits_for_pause(tree.path(), move || {
        bsl_metadata::xml_parser::parse_form_from_bsl_path(&module)
    })
    .expect("and parses after the pause");
    assert_eq!(paused.name(), form.name());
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
