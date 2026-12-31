//! Deterministic graph-ID qualifiers for configuration extensions.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use stdx::case::fold_lower_per_char;

/// Deterministic graph-ID qualifier per extension entry `(name, path)`.
///
/// Unique extension names keep their exact declared spelling (`Расш`); only when legacy
/// entries share the same folded name (e.g. `vendor/A/Fix` and `vendor/B/Fix`) are they
/// disambiguated as `<name>~1`, `<name>~2`, … ordered by canonical path.
pub fn extension_graph_qualifiers(entries: &[(String, PathBuf)]) -> Vec<String> {
    let mut by_folded: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, (name, _)) in entries.iter().enumerate() {
        by_folded.entry(fold_lower_per_char(name)).or_default().push(idx);
    }
    // Reserve every declared folded name (both unique and duplicated) before generating
    // `~N` suffixes so adding a duplicate of `Fix~1` never frees `Fix~1` for `Fix`.
    let mut used: HashSet<String> = by_folded.keys().cloned().collect();
    let mut out = vec![String::new(); entries.len()];
    for indices in by_folded.values() {
        if indices.len() == 1 {
            let idx = indices[0];
            out[idx] = entries[idx].0.clone();
        }
    }
    let mut colliding: Vec<(&String, &Vec<usize>)> =
        by_folded.iter().filter(|(_, indices)| indices.len() > 1).collect();
    colliding.sort_by(|a, b| a.0.cmp(b.0));
    for (_, indices) in colliding {
        let mut sorted: Vec<(PathBuf, usize)> = indices
            .iter()
            .map(|&idx| {
                let canonical = std::fs::canonicalize(&entries[idx].1)
                    .unwrap_or_else(|_| entries[idx].1.clone());
                (canonical, idx)
            })
            .collect();
        sorted.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut next_ord = 1usize;
        for (_, idx) in sorted {
            loop {
                let candidate = format!("{}~{next_ord}", entries[idx].0);
                next_ord += 1;
                let key = fold_lower_per_char(&candidate);
                if used.insert(key) {
                    out[idx] = candidate;
                    break;
                }
            }
        }
    }
    out
}
