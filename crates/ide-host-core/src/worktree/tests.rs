use std::fs;

use super::*;

struct Stand {
    dir: tempfile::TempDir,
    owner: WorkspaceBackend,
    project: WorktreeProject,
}

fn write(path: &Path, contents: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn fixture() -> Stand {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    for config in ["base", "old", "new"] {
        write(
            &root.join(config).join("Configuration.xml"),
            r#"<MetaDataObject><Configuration uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Sample</Name></Properties></Configuration></MetaDataObject>"#,
        );
    }
    write(
        &root.join("bsl-analyzer.toml"),
        r#"
[source]
root = "base"
extensions = [{name="Extra",path="old"}]
exclude = ["old/private"]
"#,
    );
    let base = project_model::Project::new(root).unwrap();
    let view = base.with_worktree_extensions(&[("Extra".into(), "new".into())]).unwrap();
    let mut backend = WorkspaceBackend::new(AnalysisHost::default());
    backend.database_mut().set_workspace_configs_snapshot(
        WorkspaceConfigsSnapshot::from_project(&base).canonicalized(),
    );
    let mut batch = Vec::new();
    for (name, contents) in
        [("base/common.bsl", "common"), ("old/body.bsl", "old"), ("old/vanished.bsl", "vanished")]
    {
        let path = root.join(name);
        write(&path, contents);
        let id = backend.catalog().intern_path(path.clone());
        batch.push(upsert(
            id,
            &path,
            DiskFileState::Readable { revision: base_db::content_revision(contents) },
        ));
    }
    write(&root.join("new/body.bsl"), "worktree");
    write(&root.join("new/private/secret.bsl"), "excluded");
    write(&root.join("new/Catalogs/Local.xml"), "<Catalog/>");
    write(&root.join("old/Catalogs/Original.xml"), "<Catalog/>");
    write(&root.join("base/Catalogs/Shared.xml"), "<Catalog/>");
    let catalog = backend.catalog();
    backend.apply_source_batch(batch, |db, _| {
        crate::bootstrap_metadata_substrate(db, &catalog);
        true
    });
    backend.database_mut().set_workspace_load_complete(true);
    Stand { dir, owner: backend, project: view }
}

#[cfg(unix)]
#[test]
fn role_mismatch_symlink_metadata_is_skipped() {
    use std::os::unix::fs::symlink;
    let stand = fixture();
    let root = stand.dir.path().join("new");
    write(&root.join("descriptor.txt"), "<Catalog/>");
    symlink("../descriptor.txt", root.join("Catalogs/Phantom.xml")).unwrap();
    let local = prepare(&stand);
    let listing = local
        .database()
        .metadata_listing_snapshot(&root.to_string_lossy())
        .unwrap();
    assert!(!listing.entries.iter().any(|entry| entry.name == "Phantom"));
}

#[cfg(unix)]
#[test]
fn cyclic_symlink_does_not_abort_worktree_prepare() {
    let stand = fixture();
    let root = stand.dir.path().join("new");
    std::os::unix::fs::symlink("Loop.bsl", root.join("Loop.bsl")).unwrap();
    let local = prepare(&stand);
    assert!(local.file_id(&root.join("body.bsl")).is_some());
}

#[test]
fn refresh_child_under_a_file_replacement_does_not_fail() {
    let stand = fixture();
    let sub = stand.dir.path().join("new/sub");
    write(&sub.join("A.bsl"), "Procedure A()\nEndProcedure");
    let mut backend = prepare(&stand);
    fs::remove_dir_all(&sub).unwrap();
    fs::write(&sub, "not a directory").unwrap();
    WorktreeBackend::refresh(
        &mut backend,
        &stand.project,
        &[sub.clone(), sub.join("A.bsl")],
        |_| Ok(()),
        || false,
    )
    .unwrap();
    assert!(backend.file_id(&stand.dir.path().join("new/body.bsl")).is_some());
}

#[cfg(unix)]
#[test]
fn excluded_dangling_link_does_not_abort_worktree_prepare() {
    let stand = fixture();
    let path = stand.dir.path().join("new/private");
    fs::remove_dir_all(&path).unwrap();
    std::os::unix::fs::symlink("missing", &path).unwrap();
    assert!(stand.project.project.is_source_excluded(&path));
    let local = prepare(&stand);
    assert!(local.file_id(&stand.dir.path().join("new/body.bsl")).is_some());
}

fn prepare(stand: &Stand) -> WorkspaceBackend {
    WorktreeBackend::prepare(
        &stand.owner.snapshot(),
        &stand.project,
        WorkspaceCatalog::new(),
        |_| Ok(()),
        || false,
    )
    .unwrap()
}

fn refresh(backend: &mut WorkspaceBackend, stand: &Stand, path: &Path) -> PublishedChange {
    WorktreeBackend::refresh(backend, &stand.project, &[path.to_owned()], |_| Ok(()), || false)
        .unwrap()
        .unwrap()
}

#[test]
fn worktree_replaces_whole_roots_and_metadata_without_rereading_the_owner() {
    let stand = fixture();
    let root = stand.dir.path();
    let snapshot = stand.owner.snapshot();
    let shared = root.join("base/common.bsl");
    fs::remove_file(&shared).unwrap();
    let local = prepare(&stand);
    let db = local.database();
    let shared_id = local.file_id(&shared).unwrap();
    assert_eq!(db.file_revision_input(shared_id).revision(db), base_db::content_revision("common"));
    assert!(db.try_file_text_input(shared_id).is_none());
    for name in
        ["old/body.bsl", "old/vanished.bsl", "old/Catalogs/Original.xml", "new/private/secret.bsl"]
    {
        assert!(local.file_id(&root.join(name)).is_none(), "{name}");
    }
    let body = local.file_id(&root.join("new/body.bsl")).unwrap();
    assert_eq!(&*db.file_text(body), "worktree");
    assert!(db.try_file_text_input(body).is_none());
    assert!(db.metadata_listing_snapshot(&root.join("old").to_string_lossy()).is_none());
    for (directory, name) in [("base", "Shared"), ("new", "Local")] {
        let listing =
            db.metadata_listing_snapshot(&root.join(directory).to_string_lossy()).unwrap();
        let entry = listing.entries.iter().find(|row| row.name == name).unwrap();
        assert_eq!(
            local.catalog().path(entry.main).unwrap(),
            root.join(directory).join(format!("Catalogs/{name}.xml"))
        );
    }
    assert!(snapshot.catalog.iter().all(|f| !f.path.starts_with(root.join("new"))));
}

#[test]
fn worktree_changes_preserve_unreadable_members_and_editor_close_restores_disk() {
    let stand = fixture();
    let root = stand.dir.path();
    let mut local = prepare(&stand);
    let path = root.join("new/body.bsl");
    let id = local.file_id(&path).unwrap();
    let mut editor = crate::EditorView::new(local.snapshot());
    editor.open(id, path.clone(), "buffer".into());
    write(&path, [0xff]);
    let change = refresh(&mut local, &stand, &path);
    assert!(editor.catch_up_deltas(local.snapshot(), &[change]));
    assert!(local.database().file_is_unread(id));
    assert_eq!(&*editor.database().file_text(id), "buffer");
    fs::remove_file(&path).unwrap();
    let change = refresh(&mut local, &stand, &path);
    assert!(editor.catch_up_deltas(local.snapshot(), &[change]));
    assert!(local.snapshot().files.iter().all(|f| f.path != path));
    write(&path, "recovered");
    let change = refresh(&mut local, &stand, &path);
    assert!(editor.catch_up_deltas(local.snapshot(), &[change]));
    assert!(editor.close(id));
    assert_eq!(&*editor.database().file_text(id), "recovered");
    assert_eq!(local.file_id(&path), Some(id));
    let xml = root.join("new/Catalogs/Added.xml");
    write(&xml, "first");
    refresh(&mut local, &stand, &xml);
    let xml_id = local.file_id(&xml).unwrap();
    assert_eq!(&*local.database().file_text(xml_id), "first");
    write(&xml, [0xff]);
    refresh(&mut local, &stand, &xml);
    assert!(local.database().file_is_unread(xml_id));
    fs::remove_file(&xml).unwrap();
    refresh(&mut local, &stand, &xml);
    assert!(local.snapshot().files.iter().all(|f| f.path != xml));
    write(&xml, "second");
    refresh(&mut local, &stand, &xml);
    assert_eq!(&*local.database().file_text(xml_id), "second");
}

#[test]
fn worktree_replay_only_exposes_shared_versions_and_rejects_journal_gaps() {
    let mut stand = fixture();
    let root = stand.dir.path();
    let mut local = prepare(&stand);
    let common = root.join("base/common.bsl");
    let old = root.join("old/body.bsl");
    let mut batch = Vec::new();
    for path in [&common, &old] {
        write(path, "updated");
        batch.push(upsert(
            stand.owner.file_id(path).unwrap(),
            path,
            DiskFileState::Readable { revision: base_db::content_revision("updated") },
        ));
    }
    let delta = stand.owner.apply_source_batch(batch, |_, _| false).unwrap();
    let snapshot = stand.owner.snapshot();
    let replay = WorktreeBackend::replay(
        &mut local,
        &stand.project,
        &snapshot,
        std::slice::from_ref(&delta),
        |_| Ok(()),
        || false,
    )
    .unwrap()
    .unwrap();
    assert_eq!(replay.paths, std::slice::from_ref(&common));
    assert_eq!(&*local.database().file_text(local.file_id(&common).unwrap()), "updated");
    assert_eq!(
        &*local.database().file_text(local.file_id(&root.join("new/body.bsl")).unwrap()),
        "worktree"
    );
    assert!(WorktreeBackend::replay(
        &mut local,
        &stand.project,
        &snapshot,
        &[delta.clone(), delta],
        |_| Ok(()),
        || false
    )
    .is_err());
}

#[test]
fn worktree_reservation_precedes_growth_and_cancelled_seeds_are_discarded() {
    let stand = fixture();
    let mut requests = Vec::new();
    let result = WorktreeBackend::prepare(
        &stand.owner.snapshot(),
        &stand.project,
        WorkspaceCatalog::new(),
        |n| {
            requests.push(n);
            if n > STORAGE_BYTES {
                Err(io::Error::other("test budget exhausted"))
            } else {
                Ok(())
            }
        },
        || false,
    );
    assert!(result.is_err());
    assert_eq!(requests.len(), 2);
    let mut checks = 0;
    assert!(WorktreeBackend::prepare(
        &stand.owner.snapshot(),
        &stand.project,
        WorkspaceCatalog::new(),
        |_| Ok(()),
        || {
            checks += 1;
            checks > 4
        }
    )
    .is_err());
    let mut local = prepare(&stand);
    let path = stand.dir.path().join("new/added.bsl");
    write(&path, "new");
    let mut limit = None;
    let denied = WorktreeBackend::refresh(
        &mut local,
        &stand.project,
        std::slice::from_ref(&path),
        |n| {
            if n > *limit.get_or_insert(n) {
                Err(io::Error::other("budget"))
            } else {
                Ok(())
            }
        },
        || false,
    );
    assert!(denied.is_err());
    assert!(local.file_id(&path).is_none());
}

#[test]
fn worktree_ordinary_form_fingerprints_and_reseed_follow_only_the_selected_root() {
    let stand = fixture();
    let root = stand.dir.path();
    let bin = root.join("new/CommonForms/Local/Ext/Form.bin");
    write(&bin, "first");
    write(&root.join("old/CommonForms/Local/Ext/Form.bin"), "owner");
    let mut local = prepare(&stand);
    let first = local.database().ordinary_form_fingerprints();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].0, bin);
    assert!(first[0].1.is_some());
    write(&bin, "second");
    let change = refresh(&mut local, &stand, &bin);
    assert!(change.metadata_changed);
    assert_ne!(local.database().ordinary_form_fingerprints(), first);
    fs::remove_file(&bin).unwrap();
    refresh(&mut local, &stand, &bin);
    assert!(local.database().ordinary_form_fingerprints().is_empty());

    let path = root.join("new/body.bsl");
    let id = local.file_id(&path).unwrap();
    let mut editor = crate::EditorView::new(local.snapshot());
    editor.open(id, path.clone(), "unsaved".into());
    write(&path, "reseeded");
    let mut fresh = WorktreeBackend::prepare(
        &stand.owner.snapshot(),
        &stand.project,
        local.catalog(),
        |_| Ok(()),
        || false,
    )
    .unwrap();
    fresh.publish_full_rebuild_from(local.snapshot().generation);
    assert!(matches!(fresh.changes_since(editor.generation()), crate::CatchUp::Reseed(_)));
    assert!(editor.replace_from_prepared(crate::EditorView::new(fresh.snapshot())));
    assert_eq!(&*editor.database().file_text(id), "unsaved");
    assert!(editor.close(id));
    assert_eq!(&*editor.database().file_text(id), "reseeded");
}

#[cfg(unix)]
#[test]
fn worktree_lazy_reads_in_editor_and_reference_batches_keep_the_pinned_binding() {
    let stand = fixture();
    let root = stand.dir.path();
    let local = prepare(&stand);
    let path = root.join("new/body.bsl");
    let id = local.file_id(&path).unwrap();
    let editor = crate::EditorView::new(local.snapshot());
    let reference = editor.database().reference_snapshot();
    let batch = reference.open_batch();
    fs::rename(root.join("new"), root.join("previous")).unwrap();
    write(&path, "worktree");
    assert!(WorktreeBackend::validate_binding(&local).is_err());
    for db in [local.database(), editor.database(), &batch] {
        assert!(db.try_file_text_input(id).is_none());
        assert!(salsa::Cancelled::catch(std::panic::AssertUnwindSafe(|| db.file_text(id))).is_err());
    }
}

#[test]
#[cfg(unix)]
fn worktree_shared_lazy_read_cannot_follow_a_retargeted_file_outside_its_root() {
    let stand = fixture();
    let local = prepare(&stand);
    let common = stand.dir.path().join("base/common.bsl");
    let hidden = stand.dir.path().join("old/vanished.bsl");
    // Matching bytes would pass the ordinary revision guard.
    write(&hidden, "common");
    fs::remove_file(&common).unwrap();
    std::os::unix::fs::symlink(&hidden, &common).unwrap();
    let reader = local.snapshot().disk_file_opener().unwrap();
    assert_eq!(reader.open(&common).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(reader.open(&hidden).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
}

#[test]
#[cfg(unix)]
fn worktree_internal_directory_alias_keeps_one_body_and_tracks_physical_events() {
    let stand = fixture();
    let root = stand.dir.path().join("new");
    let actual = root.join("storage/Ext/Module.bsl");
    write(&actual, "initial");
    write(&root.join("CommonModules/Shared.xml"), "<CommonModule/>");
    std::os::unix::fs::symlink(root.join("storage"), root.join("CommonModules/Shared")).unwrap();
    let mut local = prepare(&stand);
    let id = local.file_id(&actual).unwrap();
    let listing = |backend: &WorkspaceBackend| {
        let listing =
            backend.database().metadata_listing_snapshot(&root.to_string_lossy()).unwrap();
        listing.common_modules.iter().find(|r| r.name == "Shared").unwrap().module_file
    };
    assert_eq!(listing(&local), Some(id));
    write(&actual, "updated");
    refresh(&mut local, &stand, &actual);
    assert_eq!(&*local.database().file_text(id), "updated");
    assert_eq!(listing(&local), Some(id));
    fs::remove_file(root.join("CommonModules/Shared")).unwrap();
    refresh(&mut local, &stand, &root.join("CommonModules/Shared"));
    assert_eq!(listing(&local), None);
    assert_eq!(&*local.database().file_text(id), "updated");
}

#[test]
fn worktree_reseed_reuses_the_root_handle_pinned_before_the_first_snapshot() {
    let stand = fixture();
    let catalog = WorkspaceCatalog::new();
    let reader = WorktreeBackend::pin(&catalog, &stand.project).unwrap();
    let path = stand.dir.path().join("new");
    if let Err(error) = fs::rename(&path, stand.dir.path().join("previous")) {
        // Windows may prevent renaming the directory for as long as it is pinned.
        assert!(cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied, "{error}");
        reader.validate_binding().unwrap();
        return;
    }
    fs::create_dir(&path).unwrap();
    write(&path.join("Configuration.xml"), "<Configuration/>");
    assert!(reader.validate_binding().is_err());
    assert!(WorktreeBackend::pin(&catalog, &stand.project).is_err());
    assert!(WorktreeBackend::prepare(
        &stand.owner.snapshot(),
        &stand.project,
        catalog,
        |_| Ok(()),
        || false
    )
    .is_err());
}

#[test]
fn worktree_editor_charge_follows_the_last_analysis_clone() {
    let stand = fixture();
    let local = prepare(&stand);
    let hold = Arc::new(());
    let observer = Arc::downgrade(&hold);
    let grow = Arc::new(move |bytes| {
        assert!(bytes >= STORAGE_BYTES);
        let _hold = &hold;
        Ok(())
    });
    let view = crate::EditorView::prepare_charged(local.snapshot(), Some(grow), || false).unwrap();
    view.reserve_growth(&local.catalog()).unwrap();
    let snapshot = view.analysis();
    drop(view);
    assert!(observer.upgrade().is_some());
    drop(snapshot);
    assert!(observer.upgrade().is_none());
}
