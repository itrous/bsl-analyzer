use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;

use ide_db::RootDatabaseImpl;

use super::targets::TargetFilter;

/// Names printed for one extension; the rest are counted.
const LISTED: usize = 10;

/// Name the borrowed objects the run says nothing about: their sources are not in the dump, their
/// ownership could not be determined, or the extension has no module to carry the finding.
/// Silence would read as "nothing is wrong".
pub(super) fn warn_unreported(
    db: &RootDatabaseImpl,
    config: &ide::DiagnosticsConfig,
    analyzed_files: &[(vfs::FileId, PathBuf)],
    target_filter: Option<&TargetFilter>,
    has_scope: bool,
) {
    if config.is_disabled(ide::DiagnosticCode::BorrowedObjectMismatch)
        || matches!(target_filter, Some(TargetFilter::OnlyExternals))
    {
        return;
    }
    // Extensions without analyzed BSL modules trigger their first metadata XML read here;
    // isolate transient file-read panics or cancellations so CLI output still completes.
    let Ok(extensions) = catch_unwind(AssertUnwindSafe(|| match (target_filter, has_scope) {
        (None, false) => db.borrowed_objects(base_db::BSL_SOURCE_ROOT),
        (Some(filter), false) => db.borrowed_objects_for_paths(
            filter.targeted_roots().iter().map(PathBuf::as_path),
            base_db::BSL_SOURCE_ROOT,
        ),
        (_, true) => {
            let resolved: Vec<PathBuf> = analyzed_files
                .iter()
                .map(|(_, path)| std::fs::canonicalize(path).unwrap_or_else(|_| path.clone()))
                .collect();
            db.borrowed_objects_for_paths(
                resolved.iter().map(PathBuf::as_path),
                base_db::BSL_SOURCE_ROOT,
            )
        }
    })) else {
        eprintln!(
            "warning: borrowed objects could not be compared with the base configuration \
             (metadata sources changed or became unavailable during analysis)"
        );
        return;
    };
    for (extension, borrowed) in extensions {
        let without_module = borrowed.mismatches.iter().filter(|it| it.module.is_none());
        let without_module: Vec<&str> = without_module.map(|it| it.full_name.as_str()).collect();
        let unchecked: Vec<&str> = borrowed.unchecked.iter().map(String::as_str).collect();
        for (names, problem) in [
            (unchecked, "were not compared with the base configuration"),
            (without_module, "do not match the base configuration, no module can carry a finding"),
        ] {
            if names.is_empty() {
                continue;
            }
            let more = match names.len().saturating_sub(LISTED) {
                0 => String::new(),
                rest => format!(" and {rest} more"),
            };
            let listed = names[..names.len().min(LISTED)].join(", ");
            eprintln!(
                "warning: borrowed objects of extension '{extension}' {problem}: {listed}{more}"
            );
        }
    }
}
