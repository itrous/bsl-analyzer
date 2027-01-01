//! Call-site freshness checks for `graph_query`: verifies that stored byte spans on disk
//! still point to calls naming the target edge, or to bare `ПродолжитьВызов(...)` calls inside
//! an `&Вместо` interceptor whose extension module pairs with the target's base module.

use std::path::PathBuf;

use super::{declaration_end_confirmed, names_whole, StoredNode};

/// Whether a call expression is an interceptor's `ПродолжитьВызов(…)`: it calls the original
/// method without naming it.
fn is_proceed_call(slice: &str) -> bool {
    slice.trim_end().ends_with(')')
        && slice
            .split_once('(')
            .is_some_and(|(callee, _)| hir::is_proceed_with_call(callee.trim_end()))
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

/// Whether `from`'s extension module pairs with `to`'s base configuration module and `from`
/// still carries `&Вместо(to.name)` with bare `ПродолжитьВызов` calls at `relative_spans`.
/// Computed lazily so ordinary call sites never parse BSL or inspect roots.
fn proceed_sites_confirmed(
    roots: &bsl_search::WorkspaceRoots,
    text: &str,
    from: &StoredNode,
    to: &StoredNode,
    relative_spans: &[(u32, u32)],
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
            ide::extension_module_pairs_with_base(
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
    declaration_end_confirmed(text, src_start, src_end)
        && text.get(src_start as usize..src_end as usize).is_some_and(|method_src| {
            ide::confirm_around_proceed_call_sites(method_src, &to.name, relative_spans)
        })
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
    let mut proceed_rel_spans = Vec::new();
    for &(start, end) in spans {
        let Some(slice) = text.get(start as usize..end as usize) else {
            return false;
        };
        if is_proceed_call(slice) {
            let Some((src_start, src_end)) = from.src_start.zip(from.src_end) else {
                return false;
            };
            if start < src_start || end > src_end {
                return false;
            }
            proceed_rel_spans.push((start - src_start, end - src_start));
        } else if !names_whole(&slice.to_lowercase(), &needle) {
            return false;
        }
    }
    proceed_rel_spans.is_empty()
        || proceed_sites_confirmed(roots, text, from, to_node, &proceed_rel_spans)
}
