use std::path::{Path, PathBuf};
use std::sync::Arc;

use bsl_conventions::{ConventionalName, DirTree};
use ide::RootDatabaseImpl;

/// Binary identity is captured by the owner and transferred with source snapshots.
pub(super) fn bootstrap_fingerprints(
    db: &mut RootDatabaseImpl,
    paths: impl Iterator<Item = PathBuf>,
) {
    let mut values = paths
        .filter(|path| is_ordinary_binary(path))
        .map(|path| {
            let value = bsl_metadata::inspection_sources::binary_fingerprint(&path).ok();
            (path, value)
        })
        .collect::<Vec<_>>();
    values.sort_by(|a, b| a.0.cmp(&b.0));
    values.dedup_by(|a, b| a.0 == b.0);
    db.set_ordinary_form_fingerprints(Arc::new(values));
}

pub(super) fn is_binary(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        [
            ConventionalName::FormBin.canonical(),
            ConventionalName::FormOform.canonical(),
            ConventionalName::TemplateBin.canonical(),
        ]
        .iter()
        .any(|candidate| name.to_string_lossy().eq_ignore_ascii_case(candidate))
    })
}

pub(crate) fn is_ordinary_binary(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        [ConventionalName::FormBin.canonical(), ConventionalName::FormOform.canonical()]
            .iter()
            .any(|candidate| name.to_string_lossy().eq_ignore_ascii_case(candidate))
    })
}

/// Re-read only a changed/new container or one whose companion sidecar changed.
#[cfg(test)]
pub(super) fn refresh_fingerprints(
    db: &mut RootDatabaseImpl,
    roots: impl Iterator<Item = PathBuf>,
    tree: &dyn DirTree,
    changed: &[PathBuf],
) -> bool {
    let affected: Vec<(PathBuf, ide_db::metadata::RootKind)> =
        roots.map(|root| (root, ide_db::metadata::RootKind::Base)).collect();
    refresh_fingerprints_for_roots(db, &affected, tree, changed, None)
}

pub(super) fn refresh_fingerprints_for_roots(
    db: &mut RootDatabaseImpl,
    affected: &[(PathBuf, ide_db::metadata::RootKind)],
    tree: &dyn DirTree,
    changed: &[PathBuf],
    prepared_binaries: Option<&std::collections::HashSet<PathBuf>>,
) -> bool {
    use std::collections::{HashMap, HashSet};

    let previous = db.ordinary_form_fingerprints();
    let mut values = previous.as_ref().clone();
    // Lazily build an O(1) lookup set for `changed` only when an existing binary needs
    // a touched check — avoiding O(N * M) path comparisons and canonicalize calls on initial load.
    let mut changed_keys: Option<HashSet<String>> = None;
    let is_changed = |candidate: &Path, cache: &mut Option<HashSet<String>>| -> bool {
        if changed.is_empty() {
            return false;
        }
        let keys = cache.get_or_insert_with(|| {
            let mut set = HashSet::with_capacity(changed.len() * 2);
            for path in changed {
                set.insert(path.to_string_lossy().to_lowercase());
                if let Ok(canon) = path.canonicalize() {
                    set.insert(canon.to_string_lossy().to_lowercase());
                }
            }
            set
        });
        let matches_self_or_ancestor = |p: &Path| {
            p.ancestors().any(|anc| keys.contains(&anc.to_string_lossy().to_lowercase()))
        };
        if matches_self_or_ancestor(candidate) {
            return true;
        }
        candidate.canonicalize().ok().is_some_and(|canon| matches_self_or_ancestor(&canon))
    };

    let all_roots: Vec<PathBuf> = db
        .workspace_configs_snapshot()
        .prepared_roots()
        .into_iter()
        .map(|(_, path, _)| path)
        .collect();
    let owned_by_root =
        |root: &Path, kind: ide_db::metadata::RootKind, path: &Path, recursive: bool| -> bool {
            let in_root = if recursive || matches!(kind, ide_db::metadata::RootKind::External(_)) {
                path.starts_with(root)
            } else {
                bsl_metadata::inspection_sources::is_input(root, path)
            };
            if !in_root {
                return false;
            }
            all_roots
                .iter()
                .filter(|candidate| path.starts_with(candidate))
                .max_by_key(|candidate| candidate.components().count())
                .is_none_or(|owner| owner.as_path() == root)
        };

    for (root, kind) in affected {
        let mut discovered: Vec<PathBuf> = if let Some(binaries) = prepared_binaries {
            binaries.iter().filter(|p| p.starts_with(root)).cloned().collect()
        } else {
            let mut files = bsl_metadata::inspection_sources::discover(root, tree);
            if let ide_db::metadata::RootKind::External(external) = kind {
                if let Some(obj) =
                    bsl_metadata::discover_external_object_structure(root, tree, *external)
                {
                    if let Some(dir) = super::external_object_dir(&obj.main, tree) {
                        files.extend(bsl_metadata::inspection_sources::discover_object_dir(
                            &dir, tree,
                        ));
                    }
                }
            }
            files.into_iter().filter(|path| is_ordinary_binary(path)).collect()
        };
        discovered.sort();
        discovered.dedup();
        let discovered_set: HashSet<&Path> = discovered.iter().map(PathBuf::as_path).collect();
        let recursive = prepared_binaries.is_some();
        values.retain(|(path, _)| {
            !owned_by_root(root, *kind, path, recursive) || discovered_set.contains(path.as_path())
        });
        let mut existing_index: HashMap<PathBuf, usize> = HashMap::with_capacity(values.len());
        for (idx, (path, _)) in values.iter().enumerate() {
            existing_index.insert(path.clone(), idx);
        }
        for path in discovered {
            let existing = existing_index.get(&path).copied();
            let needs_read = existing.is_none()
                || is_changed(&path, &mut changed_keys)
                || bsl_metadata::xml_parser::find_ordinary_binary_companion_sidecar_in(&path, tree)
                    .or_else(|| bsl_metadata::xml_parser::ordinary_binary_companion_sidecar(&path))
                    .as_deref()
                    .is_some_and(|companion| is_changed(companion, &mut changed_keys));
            if needs_read {
                let value = match base_db::SourceDatabase::disk_file_opener(db) {
                    Some(opener) => bsl_metadata::inspection_sources::binary_fingerprint_with(
                        &path,
                        tree,
                        |path| opener.open(path),
                    ),
                    None => bsl_metadata::inspection_sources::binary_fingerprint(&path),
                }
                .ok();
                if let Some(index) = existing {
                    values[index].1 = value;
                } else {
                    let index = values.len();
                    existing_index.insert(path.clone(), index);
                    values.push((path, value));
                }
            }
        }
    }
    values.sort_by(|a, b| a.0.cmp(&b.0));
    if values == *previous {
        return false;
    }
    db.set_ordinary_form_fingerprints(Arc::new(values));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use bsl_metadata::xml_parser::form_inspection::parse_ordinary_form_inspection;
    use std::fs::{File, FileTimes};

    #[test]
    fn form_fingerprints_reject_changed_bytes_with_preserved_mtime_and_keep_other_roots() {
        let temporary = stdx::test_temp::tempdir().unwrap();
        let root = temporary.path().join("base");
        let other = temporary.path().join("other");
        let paths = [
            root.join("Documents/Order/Forms/One/Ext/Form.bin"),
            root.join("Documents/Order/Forms/Two/Ext/Form.bin"),
            other.join("CommonForms/Other/Ext/Form.bin"),
        ];
        for path in &paths {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"original").unwrap();
        }
        let mut db = RootDatabaseImpl::new();
        bootstrap_fingerprints(&mut db, paths.iter().cloned());
        let before = db.ordinary_form_fingerprints();
        let first = before.iter().find(|(path, _)| path == &paths[0]).unwrap().1.clone().unwrap();
        let sidecar=format!("{{\"schema\":3,\"source\":{{\"sha256\":\"{}\"}},\"form\":{{\"pages\":[]}},\"controls\":[]}}",first.sha256);
        assert!(
            parse_ordinary_form_inspection(&sidecar, "One", Some(&first.sha256), "base").is_ok()
        );
        let modified = std::fs::metadata(&paths[0]).unwrap().modified().unwrap();
        std::fs::write(&paths[0], b"changed").unwrap();
        File::options()
            .write(true)
            .open(&paths[0])
            .unwrap()
            .set_times(FileTimes::new().set_modified(modified))
            .unwrap();
        assert!(refresh_fingerprints(
            &mut db,
            std::iter::once(root.clone()),
            &bsl_conventions::RealFs,
            &[paths[0].clone()]
        ));
        let after = db.ordinary_form_fingerprints();
        let first_after =
            after.iter().find(|(path, _)| path == &paths[0]).unwrap().1.clone().unwrap();
        assert!(parse_ordinary_form_inspection(&sidecar, "One", Some(&first_after.sha256), "base")
            .is_err());
        assert_eq!(
            after.iter().find(|(path, _)| path == &paths[1]),
            before.iter().find(|(path, _)| path == &paths[1])
        );
        assert_eq!(
            after.iter().find(|(path, _)| path == &paths[2]),
            before.iter().find(|(path, _)| path == &paths[2])
        );
        assert_eq!(std::fs::metadata(&paths[0]).unwrap().modified().unwrap(), modified);
    }

    #[test]
    fn ordinary_fingerprint_snapshot_is_immutable_until_the_owner_publishes_again() {
        let temporary = stdx::test_temp::tempdir().unwrap();
        let root = temporary.path();
        let path = root.join("CommonForms/Dialog/Ext/Form.bin");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"first").unwrap();
        let mut db = RootDatabaseImpl::new();
        db.set_all_config_paths(vec![(None, root.to_path_buf())], None);
        bootstrap_fingerprints(&mut db, std::iter::once(path.clone()));
        let before = db.ordinary_form_fingerprints();
        let snapshot = crate::workspace::WorkspaceSnapshot::capture(&db, 1);
        std::fs::write(&path, b"second").unwrap();
        let view = crate::workspace::EditorView::new(snapshot);
        assert_eq!(view.database().ordinary_form_fingerprints(), before);
        assert!(refresh_fingerprints(
            &mut db,
            std::iter::once(root.to_path_buf()),
            &bsl_conventions::RealFs,
            &[path]
        ));
        assert_ne!(db.ordinary_form_fingerprints(), before);
        assert_eq!(view.database().ordinary_form_fingerprints(), before);
        let next =
            crate::workspace::EditorView::new(crate::workspace::WorkspaceSnapshot::capture(&db, 2));
        assert_eq!(next.database().ordinary_form_fingerprints(), db.ordinary_form_fingerprints());
    }

    #[test]
    fn refreshing_parent_root_does_not_evict_nested_root_fingerprints() {
        let temp = stdx::test_temp::tempdir().unwrap();
        let root = temp.path().to_owned();
        let nested = root.join("extensions/E/CommonForms/F/Form.oform");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::fs::write(&nested, b"bin").unwrap();
        let mut db = RootDatabaseImpl::new();
        bootstrap_fingerprints(&mut db, std::iter::once(nested.clone()));
        let before = db.ordinary_form_fingerprints();
        refresh_fingerprints(
            &mut db,
            std::iter::once(root.clone()),
            &bsl_conventions::RealFs,
            &[root.join("Configuration.xml")],
        );
        assert_eq!(db.ordinary_form_fingerprints(), before);
    }
}
