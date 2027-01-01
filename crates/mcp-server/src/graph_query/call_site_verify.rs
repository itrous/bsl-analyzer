//! Call-site freshness checks for `graph_query`: verifies that stored byte spans on disk
//! still point to calls naming the target edge, or to live `ПродолжитьВызов(...)` calls inside
//! an `&Вместо` interceptor whose extension module pairs with the target's base module.

use std::path::PathBuf;

use syntax::TextRange;

use super::{names_whole, StoredNode};

/// Whether `slice` begins with the `ПродолжитьВызов` / `ProceedWithCall` identifier, regardless
/// of comments or whitespace between the identifier and `(`.
fn starts_with_proceed_ident(slice: &str) -> bool {
    let trimmed = slice.trim_start();
    let end = trimmed.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(trimmed.len());
    hir::is_proceed_with_call(&trimmed[..end])
}

fn pairing_roots(
    roots: &bsl_search::WorkspaceRoots,
    canonical: bool,
) -> Vec<(Option<String>, PathBuf)> {
    let exts = roots.extension_roots();
    let mut out = Vec::with_capacity(1 + exts.len());
    if let Some((_, declared, canon)) =
        roots.entries_with_canonical().find(|(id, _, _)| *id == bsl_search::CONFIGURATION_ROOT_ID)
    {
        out.push((None, if canonical { canon.to_path_buf() } else { declared.to_path_buf() }));
    }
    for (qualifier, declared, canon) in exts {
        out.push((
            Some(qualifier.clone()),
            if canonical { canon.clone() } else { declared.clone() },
        ));
    }
    out
}

/// Whether `from`'s extension module pairs with `to`'s base configuration module (using the same
/// `SegmentMatch` policy as `weaving_target`) and `file_text` still parses a live `&Вместо`
/// interceptor at `from.src_start..from.src_end` targeting `to.name` with live `ПродолжитьВызов`
/// calls at `proceed_ranges`. Computed lazily so ordinary call sites never parse BSL.
fn proceed_sites_confirmed(
    roots: &bsl_search::WorkspaceRoots,
    text: &str,
    from: &StoredNode,
    to: &StoredNode,
    proceed_ranges: &[TextRange],
) -> bool {
    let (Some(from_file), Some(to_file)) = (from.file.as_ref(), to.file.as_ref()) else {
        return false;
    };
    if roots.extension_name_for_key(from_file).is_none()
        || !to_file.is_configuration()
        || roots.extension_name_for_key(to_file).is_some()
    {
        return false;
    }
    let scoped = bsl_metadata::ScopedFs::new(roots.user_excluded());
    let paired = [false, true].into_iter().any(|canonical| {
        let (from_p, to_p) = if canonical {
            (roots.resolve_walked(from_file), roots.resolve_walked(to_file))
        } else {
            (roots.resolve(from_file), roots.resolve(to_file))
        };
        from_p.zip(to_p).is_some_and(|(fp, tp)| {
            hir::extension_module_pairs_with_base(
                &pairing_roots(roots, canonical),
                &fp,
                &tp,
                &scoped,
            )
        })
    });
    if !paired {
        return false;
    }
    let Some((src_start, src_end)) = from.src_start.zip(from.src_end) else {
        return false;
    };
    let method_range = TextRange::new(src_start.into(), src_end.into());
    hir::call_graph::confirm_around_proceed_call_sites(text, method_range, &to.name, proceed_ranges)
}

/// Confirm every stored call-site span of an edge `from -> to` against the current file `text`.
pub(super) fn call_sites_confirmed(
    roots: &bsl_search::WorkspaceRoots,
    text: &str,
    from: &StoredNode,
    to: Option<&StoredNode>,
    spans: &[(u32, u32)],
) -> bool {
    let Some(to_node) = to else {
        return false;
    };
    let needle = to_node.name.to_lowercase();
    if needle.is_empty() {
        return false;
    }
    let mut proceed_ranges = Vec::new();
    for &(start, end) in spans {
        let Some(slice) = text.get(start as usize..end as usize) else {
            return false;
        };
        if starts_with_proceed_ident(slice) {
            proceed_ranges.push(TextRange::new(start.into(), end.into()));
        } else if !names_whole(&slice.to_lowercase(), &needle) {
            return false;
        }
    }
    proceed_ranges.is_empty()
        || proceed_sites_confirmed(roots, text, from, to_node, &proceed_ranges)
}
