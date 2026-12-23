use std::fs;

use super::*;

struct Stand {
    dir: tempfile::TempDir,
    owner: WorkspaceBackend,
    project: WorktreeProject,
}

/// The spelling the host catalogs a root under. On Windows `canonicalize` answers
/// a `\\?\` path, which never equals the one `tempdir` returned.
fn canonical_root(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().canonicalize().unwrap()
}

fn write(path: &Path, contents: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn fixture() -> Stand {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = &canonical_root(&dir);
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
    let root = canonical_root(&stand.dir).join("new");
    write(&root.join("descriptor.txt"), "<Catalog/>");
    symlink("../descriptor.txt", root.join("Catalogs/Phantom.xml")).unwrap();
    let local = prepare(&stand);
    let listing = local.database().metadata_listing_snapshot(&root.to_string_lossy()).unwrap();
    assert!(!listing.entries.iter().any(|entry| entry.name == "Phantom"));
}

#[cfg(unix)]
#[test]
fn cyclic_symlink_does_not_abort_worktree_prepare() {
    let stand = fixture();
    let root = canonical_root(&stand.dir).join("new");
    std::os::unix::fs::symlink("Loop.bsl", root.join("Loop.bsl")).unwrap();
    let local = prepare(&stand);
    assert!(local.file_id(&root.join("body.bsl")).is_some());
}

#[test]
fn excluded_common_module_directory_is_omitted_in_worktree_extension() {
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
exclude = ["old/private", "old/CommonModules/M"]
"#,
    );
    write(&root.join("new/CommonModules/M/Ext/Module.bsl"), "// body");
    write(
        &root.join("new/CommonModules/M.xml"),
        "<MetaDataObject><CommonModule uuid='00000000-0000-0000-0000-000000000011'><Properties><Name>M</Name><Server>true</Server></Properties></CommonModule></MetaDataObject>",
    );
    let base = project_model::Project::new(root).unwrap();
    let view = base.with_worktree_extensions(&[("Extra".into(), "new".into())]).unwrap();
    let mut backend = WorkspaceBackend::new(AnalysisHost::default());
    backend.database_mut().set_workspace_configs_snapshot(
        WorkspaceConfigsSnapshot::from_project(&base).canonicalized(),
    );
    let catalog = backend.catalog();
    backend.apply_source_batch(Vec::new(), |db, _| {
        crate::bootstrap_metadata_substrate(db, &catalog);
        true
    });
    backend.database_mut().set_workspace_load_complete(true);
    let stand = Stand { dir, owner: backend, project: view };
    assert!(stand
        .project
        .project
        .is_source_excluded(&stand.dir.path().join("new/CommonModules/M")));
    let local = prepare(&stand);
    assert!(local.database().resolve_common_module_across_roots("M").is_none());
}

#[cfg(unix)]
#[test]
fn worktree_refresh_updates_common_module_when_bodyless_dir_symlink_toggles_exclusion() {
    let stand = fixture();
    let root = canonical_root(&stand.dir).join("new");
    let dir_link = root.join("CommonModules/M");
    write(
        &dir_link.with_extension("xml"),
        "<MetaDataObject><CommonModule uuid='00000000-0000-0000-0000-000000000011'><Properties><Name>M</Name><Server>true</Server></Properties></CommonModule></MetaDataObject>",
    );
    std::os::unix::fs::symlink(root.join("private"), &dir_link).unwrap();
    let mut local = prepare(&stand);
    assert!(local.database().resolve_common_module_across_roots("M").is_none());

    fs::remove_file(&dir_link).unwrap();
    WorktreeBackend::refresh(
        &mut local,
        &stand.project,
        std::slice::from_ref(&dir_link),
        |_| Ok(()),
        || false,
    )
    .unwrap();
    assert!(local.database().resolve_common_module_across_roots("M").is_some());

    std::os::unix::fs::symlink(root.join("private"), &dir_link).unwrap();
    WorktreeBackend::refresh(
        &mut local,
        &stand.project,
        std::slice::from_ref(&dir_link),
        |_| Ok(()),
        || false,
    )
    .unwrap();
    assert!(local.database().resolve_common_module_across_roots("M").is_none());
}

#[test]
fn refresh_child_under_a_file_replacement_does_not_fail() {
    let stand = fixture();
    let sub = canonical_root(&stand.dir).join("new/sub");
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
    assert!(backend.file_id(&canonical_root(&stand.dir).join("new/body.bsl")).is_some());
}

#[cfg(unix)]
#[test]
fn excluded_dangling_link_does_not_abort_worktree_prepare() {
    let stand = fixture();
    let path = canonical_root(&stand.dir).join("new/private");
    fs::remove_dir_all(&path).unwrap();
    std::os::unix::fs::symlink("missing", &path).unwrap();
    assert!(stand.project.project.is_source_excluded(&path));
    let local = prepare(&stand);
    assert!(local.file_id(&canonical_root(&stand.dir).join("new/body.bsl")).is_some());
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
    let root = &canonical_root(&stand.dir);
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
    let root = &canonical_root(&stand.dir);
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
    let root = &canonical_root(&stand.dir);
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
    let path = canonical_root(&stand.dir).join("new/added.bsl");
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
    let root = &canonical_root(&stand.dir);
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
    let root = &canonical_root(&stand.dir);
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
    let common = canonical_root(&stand.dir).join("base/common.bsl");
    let hidden = canonical_root(&stand.dir).join("old/vanished.bsl");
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
    let root = canonical_root(&stand.dir).join("new");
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
    let path = canonical_root(&stand.dir).join("new");
    if let Err(error) = fs::rename(&path, canonical_root(&stand.dir).join("previous")) {
        // Windows may prevent renaming the directory for as long as it is pinned.
        // The refusal is an access denial or a sharing violation (32).
        let pinned =
            error.kind() == io::ErrorKind::PermissionDenied || error.raw_os_error() == Some(32);
        assert!(cfg!(windows) && pinned, "{error}");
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

#[test]
fn worktree_edt_form_oform_refresh_invalidates_ordinary_sidecar_and_keeps_snapshot_owner_consistent(
) {
    use std::time::{Duration, UNIX_EPOCH};

    // 1. Touching Form.oform (mtime only) under Russian `ОбщиеФормы` does NOT invalidate the
    //    existing snapshot BEFORE refresh, and DOES trigger refresh + Stale AFTER refresh.
    let s = fixture();
    let r = canonical_root(&s.dir).join("new");
    fs::remove_file(r.join("Configuration.xml")).unwrap();
    write(
        &r.join("Configuration/Configuration.mdo"),
        r#"<m:Configuration xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Extra</name></m:Configuration>"#,
    );
    let d = r.join("ОбщиеФормы/F");
    let bin = d.join("Form.oform");
    let json = d.join("Form.json");
    let bsl = d.join("Module.bsl");
    write(&bsl, "");
    write(&bin, "one");
    write(&json, r#"{"schema":2,"form":{"boundHandlers":["H"]}}"#);
    let set = |p: &Path, n: u64| {
        fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(n))
            .unwrap();
    };
    set(&bin, 100);
    set(&json, 200);
    let mut w = prepare(&s);
    let id = w.file_id(&bsl).unwrap();
    let form = |db: &ide_db::RootDatabaseImpl| {
        ide_db::module_metadata_query(db, base_db::FileIdInput::new(db, id)).form.clone().unwrap()
    };
    // Touching Form.oform on disk BEFORE the first query (without refresh) must still read
    // the snapshot's captured BinaryFingerprint (fresh -> H bound).
    set(&bin, 300);
    assert!(form(w.database()).is_handler("H"));
    let change =
        WorktreeBackend::refresh(&mut w, &s.project, &[bin], |_| Ok(()), || false).unwrap();
    assert!(change.is_some_and(|c| c.metadata_changed));
    assert!(!form(w.database()).ordinary_dialog_known());
    // ReferenceSnapshot batches must preserve ordinary form fingerprints from the parent DB.
    let ref_snapshot = w.database().reference_snapshot();
    let batch = ref_snapshot.open_batch();
    assert_eq!(form(&batch), form(w.database()));

    // 2. Single Salsa snapshot must never mix generations of EDT owner `.mdo` and `Form.form`
    //    (even when Form.form did not exist at prepare time and appears later on disk),
    //    and must never hijack an archived duplicate under `archive/Catalogs/C`.
    let s2 = fixture();
    let root = canonical_root(&s2.dir).join("new");
    fs::remove_file(root.join("Configuration.xml")).unwrap();
    write(
        &root.join("Configuration/Configuration.mdo"),
        r#"<m:Configuration xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Extra</name></m:Configuration>"#,
    );
    let cat = root.join("Catalogs/C");
    let write_owner = |a: u8, b: u8| {
        write(
            &cat.join("C.mdo"),
            format!(
                r#"<m:Catalog xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>C</name><forms uuid="00000000-0000-0000-0000-00000000000{a}"><name>A</name></forms><forms uuid="00000000-0000-0000-0000-00000000000{b}"><name>B</name></forms></m:Catalog>"#
            ),
        );
    };
    write_owner(1, 2);
    for f in ["A", "B"] {
        let p = cat.join("Forms").join(f);
        write(&p.join("Module.bsl"), "");
        if f == "A" {
            write(&p.join("Form.form"), r#"<f:Form xmlns:f="http://g5.1c.ru/v8/dt/form"/>"#);
        }
    }
    let archive_cat = root.join("archive/Catalogs/C");
    write(
        &archive_cat.join("C.mdo"),
        r#"<m:Catalog xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>C</name><forms uuid="00000000-0000-0000-0000-000000000009"><name>A</name></forms></m:Catalog>"#,
    );
    let archive_bsl = archive_cat.join("Forms/A/Module.bsl");
    write(&archive_bsl, "");
    write(
        &archive_cat.join("Forms/A/Form.form"),
        r#"<f:Form xmlns:f="http://g5.1c.ru/v8/dt/form"/>"#,
    );

    let w2 = prepare(&s2);
    let db = w2.database();
    let get_opt = |f: &str| {
        let fid = w2.file_id(&cat.join("Forms").join(f).join("Module.bsl")).unwrap();
        ide_db::module_metadata_query(db, base_db::FileIdInput::new(db, fid)).form.clone()
    };
    assert_eq!(get_opt("A").unwrap().uuid().as_u128(), 1);
    let archive_id = w2.file_id(&archive_bsl).unwrap();
    assert_eq!(
        ide_db::module_metadata_query(db, base_db::FileIdInput::new(db, archive_id))
            .form
            .as_ref()
            .unwrap()
            .uuid()
            .as_u128(),
        9
    );

    // Mutate owner C.mdo AND create B/Form.form on disk without refresh: B must stay None
    // in the frozen snapshot (never mix old owner UUID 2 with newly-created dialog H).
    write_owner(3, 4);
    write(
        &cat.join("Forms/B/Form.form"),
        r#"<f:Form xmlns:f="http://g5.1c.ru/v8/dt/form"><handlers><event>OnOpen</event><name>H</name></handlers></f:Form>"#,
    );
    assert!(get_opt("B").is_none());

    // 3. Shared-base Designer object commands stay readable in a prepared worktree.
    let dir = stdx::test_temp::tempdir().unwrap();
    let root3 = &canonical_root(&dir);
    for config in ["base", "old", "new"] {
        write(
            &root3.join(config).join("Configuration.xml"),
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><Configuration uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Sample</Name></Properties></Configuration></MetaDataObject>"#,
        );
    }
    write(
        &root3.join("bsl-analyzer.toml"),
        "[source]\nroot = \"base\"\nextensions = [{name=\"Extra\",path=\"old\"}]\n",
    );
    let cmd_bsl = root3.join("base/Catalogs/Shared/Commands/Print/Ext/CommandModule.bsl");
    write(&cmd_bsl, "");
    write(
        &root3.join("base/Catalogs/Shared/Commands/Print.xml"),
        r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><Command uuid="11111111-1111-1111-1111-111111111111"><Properties><Name>Print</Name></Properties></Command></MetaDataObject>"#,
    );
    let base3 = project_model::Project::new(root3).unwrap();
    let view3 = base3.with_worktree_extensions(&[("Extra".into(), "new".into())]).unwrap();
    let mut owner3 = WorkspaceBackend::new(AnalysisHost::default());
    owner3.database_mut().set_workspace_configs_snapshot(
        WorkspaceConfigsSnapshot::from_project(&base3).canonicalized(),
    );
    let cmd_id = owner3.catalog().intern_path(cmd_bsl.clone());
    let cat3 = owner3.catalog();
    owner3.apply_source_batch(
        vec![upsert(
            cmd_id,
            &cmd_bsl,
            DiskFileState::Readable { revision: base_db::content_revision("") },
        )],
        |db, _| {
            crate::bootstrap_metadata_substrate(db, &cat3);
            true
        },
    );
    owner3.database_mut().set_workspace_load_complete(true);
    let stand3 = Stand { dir, owner: owner3, project: view3 };
    let wt3 = prepare(&stand3);
    for backend in [&stand3.owner, &wt3] {
        let db = backend.database();
        let fid = backend.file_id(&cmd_bsl).unwrap();
        let cmd =
            ide_db::module_metadata_query(db, base_db::FileIdInput::new(db, fid)).command.clone();
        assert_eq!(
            cmd.as_ref().map(|c| c.uuid().to_string()).as_deref(),
            Some("11111111-1111-1111-1111-111111111111")
        );
    }

    // 4. Adopted EDT form keeps base form attributes in a frozen worktree even after
    //    the base Form.form is deleted on disk without a refresh.
    let dir4 = stdx::test_temp::tempdir().unwrap();
    let root4 = &canonical_root(&dir4);
    for config in ["base", "old", "new"] {
        write(
            &root4.join(config).join("Configuration/Configuration.mdo"),
            r#"<m:Configuration xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Sample</name></m:Configuration>"#,
        );
    }
    write(
        &root4.join("bsl-analyzer.toml"),
        "[source]\nroot = \"base\"\nextensions = [{name=\"Extra\",path=\"old\"}]\n",
    );
    write(
        &root4.join("base/Catalogs/C/C.mdo"),
        r#"<m:Catalog xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>C</name><forms><name>F</name></forms></m:Catalog>"#,
    );
    write(
        &root4.join("new/Catalogs/C/C.mdo"),
        r#"<m:Catalog xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>C</name><objectBelonging>Adopted</objectBelonging><forms><name>F</name></forms></m:Catalog>"#,
    );
    let b4_bsl = root4.join("base/Catalogs/C/Forms/F/Module.bsl");
    let b4_form = root4.join("base/Catalogs/C/Forms/F/Form.form");
    let e4_bsl = root4.join("new/Catalogs/C/Forms/F/Module.bsl");
    write(&b4_bsl, "");
    write(
        &b4_form,
        r#"<f:Form xmlns:f="http://g5.1c.ru/v8/dt/form"><attributes><name>A</name></attributes></f:Form>"#,
    );
    write(&e4_bsl, "");
    write(
        &root4.join("new/Catalogs/C/Forms/F/Form.form"),
        r#"<f:Form xmlns:f="http://g5.1c.ru/v8/dt/form"/>"#,
    );
    let base4 = project_model::Project::new(root4).unwrap();
    let view4 = base4.with_worktree_extensions(&[("Extra".into(), "new".into())]).unwrap();
    let mut owner4 = WorkspaceBackend::new(AnalysisHost::default());
    owner4.database_mut().set_workspace_configs_snapshot(
        WorkspaceConfigsSnapshot::from_project(&base4).canonicalized(),
    );
    let b4_id = owner4.catalog().intern_path(b4_bsl.clone());
    let cat4 = owner4.catalog();
    owner4.apply_source_batch(
        vec![upsert(
            b4_id,
            &b4_bsl,
            DiskFileState::Readable { revision: base_db::content_revision("") },
        )],
        |db, _| {
            crate::bootstrap_metadata_substrate(db, &cat4);
            true
        },
    );
    owner4.database_mut().set_workspace_load_complete(true);
    let stand4 = Stand { dir: dir4, owner: owner4, project: view4 };
    let wt4 = prepare(&stand4);
    let db4 = wt4.database();
    let b4_wt_id = wt4.file_id(&b4_bsl).unwrap();
    let e4_wt_id = wt4.file_id(&e4_bsl).unwrap();
    let _ = ide_db::module_metadata_query(db4, base_db::FileIdInput::new(db4, b4_wt_id));
    fs::remove_file(&b4_form).unwrap();
    let ext_form = ide_db::module_metadata_query(db4, base_db::FileIdInput::new(db4, e4_wt_id))
        .form
        .clone()
        .unwrap();
    let attr_names: Vec<&str> = ext_form.attributes().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(attr_names, vec!["A"]);

    // 5. Catalog literally named `CommonModules` must not bypass worktree snapshot boundaries,
    //    and shared-base DocumentJournal EDT owner `.mdo` must preserve form UUIDs.
    let dir5 = stdx::test_temp::tempdir().unwrap();
    let root5 = &canonical_root(&dir5);
    for config in ["base", "old", "new"] {
        write(
            &root5.join(config).join("Configuration/Configuration.mdo"),
            r#"<m:Configuration xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Sample</name></m:Configuration>"#,
        );
    }
    write(
        &root5.join("bsl-analyzer.toml"),
        "[source]\nroot = \"base\"\nextensions = [{name=\"Extra\",path=\"old\"}]\n",
    );
    write(
        &root5.join("base/DocumentJournals/J/J.mdo"),
        r#"<m:DocumentJournal xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>J</name><forms uuid="11111111-1111-1111-1111-111111111111"><name>F</name></forms></m:DocumentJournal>"#,
    );
    let j_bsl = root5.join("base/DocumentJournals/J/Forms/F/Module.bsl");
    write(&j_bsl, "");
    write(
        &root5.join("base/DocumentJournals/J/Forms/F/Form.form"),
        r#"<f:Form xmlns:f="http://g5.1c.ru/v8/dt/form"/>"#,
    );
    let cm_dir = root5.join("new/Catalogs/CommonModules/Forms/A");
    let cm_bsl = cm_dir.join("Module.bsl");
    write(&cm_bsl, "");
    let base5 = project_model::Project::new(root5).unwrap();
    let view5 = base5.with_worktree_extensions(&[("Extra".into(), "new".into())]).unwrap();
    let mut owner5 = WorkspaceBackend::new(AnalysisHost::default());
    owner5.database_mut().set_workspace_configs_snapshot(
        WorkspaceConfigsSnapshot::from_project(&base5).canonicalized(),
    );
    let j_id = owner5.catalog().intern_path(j_bsl.clone());
    let cat5 = owner5.catalog();
    owner5.apply_source_batch(
        vec![upsert(
            j_id,
            &j_bsl,
            DiskFileState::Readable { revision: base_db::content_revision("") },
        )],
        |db, _| {
            crate::bootstrap_metadata_substrate(db, &cat5);
            true
        },
    );
    owner5.database_mut().set_workspace_load_complete(true);
    let stand5 = Stand { dir: dir5, owner: owner5, project: view5 };
    let wt5 = prepare(&stand5);
    let db5 = wt5.database();
    let j_wt_id = wt5.file_id(&j_bsl).unwrap();
    assert_eq!(
        ide_db::module_metadata_query(db5, base_db::FileIdInput::new(db5, j_wt_id))
            .form
            .as_ref()
            .unwrap()
            .uuid()
            .to_string(),
        "11111111-1111-1111-1111-111111111111"
    );
    let cm_wt_id = wt5.file_id(&cm_bsl).unwrap();
    write(
        &cm_dir.join("Form.form"),
        r#"<f:Form xmlns:f="http://g5.1c.ru/v8/dt/form"><handlers><name>Later</name></handlers></f:Form>"#,
    );
    assert!(ide_db::module_metadata_query(db5, base_db::FileIdInput::new(db5, cm_wt_id))
        .form
        .is_none());

    // 6. Mode-000 Form.oform with older mtime than Form.json must stay fresh in a worktree.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let s6 = fixture();
        let r6 = canonical_root(&s6.dir).join("new");
        fs::remove_file(r6.join("Configuration.xml")).unwrap();
        write(
            &r6.join("Configuration/Configuration.mdo"),
            r#"<m:Configuration xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Extra</name></m:Configuration>"#,
        );
        let d6 = r6.join("CommonForms/F");
        let bin6 = d6.join("Form.oform");
        let json6 = d6.join("Form.json");
        let bsl6 = d6.join("Module.bsl");
        write(&bsl6, "");
        write(&bin6, "one");
        write(&json6, r#"{"schema":2,"form":{"boundHandlers":["H"]}}"#);
        set(&bin6, 100);
        set(&json6, 200);
        fs::set_permissions(&bin6, fs::Permissions::from_mode(0o000)).unwrap();
        let w6 = prepare(&s6);
        let id6 = w6.file_id(&bsl6).unwrap();
        let f6 = ide_db::module_metadata_query(
            w6.database(),
            base_db::FileIdInput::new(w6.database(), id6),
        )
        .form
        .clone()
        .unwrap();
        let _ = fs::set_permissions(&bin6, fs::Permissions::from_mode(0o644));
        assert!(f6.is_handler("H"), "fresh mode-000 binary must not be rejected as stale");
    }

    // 7. Localized Russian EDT owner dir (`Справочники/J/J.mdo`) preserves form UUID in
    //    shared-base worktree, and nested `archive/ОбщиеФормы/F/Form.oform` refreshes properly.
    let s7 = fixture();
    let r7 = canonical_root(&s7.dir).join("new");
    fs::remove_file(r7.join("Configuration.xml")).unwrap();
    write(
        &r7.join("Configuration/Configuration.mdo"),
        r#"<m:Configuration xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Extra</name></m:Configuration>"#,
    );
    let d7 = r7.join("archive/ОбщиеФормы/F");
    let bin7 = d7.join("Form.oform");
    let json7 = d7.join("Form.json");
    let bsl7 = d7.join("Module.bsl");
    write(&bsl7, "");
    write(&bin7, "one");
    write(&json7, r#"{"schema":2,"form":{"boundHandlers":["H"]}}"#);
    set(&bin7, 100);
    set(&json7, 200);
    let mut w7 = prepare(&s7);
    let id7 = w7.file_id(&bsl7).unwrap();
    assert!(ide_db::module_metadata_query(
        w7.database(),
        base_db::FileIdInput::new(w7.database(), id7),
    )
    .form
    .as_ref()
    .unwrap()
    .is_handler("H"));
    set(&bin7, 300);
    let ch7 =
        WorktreeBackend::refresh(&mut w7, &s7.project, &[bin7], |_| Ok(()), || false).unwrap();
    assert!(ch7.is_some_and(|c| c.metadata_changed));
    assert!(!ide_db::module_metadata_query(
        w7.database(),
        base_db::FileIdInput::new(w7.database(), id7),
    )
    .form
    .as_ref()
    .unwrap()
    .ordinary_dialog_known());

    let dir8 = stdx::test_temp::tempdir().unwrap();
    let root8 = &canonical_root(&dir8);
    for config in ["base", "old", "new"] {
        write(
            &root8.join(config).join("Configuration/Configuration.mdo"),
            r#"<m:Configuration xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Sample</name></m:Configuration>"#,
        );
    }
    write(
        &root8.join("bsl-analyzer.toml"),
        "[source]\nroot = \"base\"\nextensions = [{name=\"Extra\",path=\"old\"}]\n",
    );
    write(
        &root8.join("base/Справочники/J/J.mdo"),
        r#"<m:Catalog xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>J</name><forms uuid="11111111-1111-1111-1111-111111111111"><name>F</name></forms></m:Catalog>"#,
    );
    let ru_bsl = root8.join("base/Справочники/J/Формы/F/Module.bsl");
    write(&ru_bsl, "");
    write(
        &root8.join("base/Справочники/J/Формы/F/Form.form"),
        r#"<f:Form xmlns:f="http://g5.1c.ru/v8/dt/form"/>"#,
    );
    let base8 = project_model::Project::new(root8).unwrap();
    let view8 = base8.with_worktree_extensions(&[("Extra".into(), "new".into())]).unwrap();
    let mut owner8 = WorkspaceBackend::new(AnalysisHost::default());
    owner8.database_mut().set_workspace_configs_snapshot(
        WorkspaceConfigsSnapshot::from_project(&base8).canonicalized(),
    );
    let ru_id = owner8.catalog().intern_path(ru_bsl.clone());
    let cat8 = owner8.catalog();
    owner8.apply_source_batch(
        vec![upsert(
            ru_id,
            &ru_bsl,
            DiskFileState::Readable { revision: base_db::content_revision("") },
        )],
        |db, _| {
            crate::bootstrap_metadata_substrate(db, &cat8);
            true
        },
    );
    owner8.database_mut().set_workspace_load_complete(true);
    let stand8 = Stand { dir: dir8, owner: owner8, project: view8 };
    let wt8 = prepare(&stand8);
    let db8 = wt8.database();
    let ru_wt_id = wt8.file_id(&ru_bsl).unwrap();
    assert_eq!(
        ide_db::module_metadata_query(db8, base_db::FileIdInput::new(db8, ru_wt_id))
            .form
            .as_ref()
            .unwrap()
            .uuid()
            .to_string(),
        "11111111-1111-1111-1111-111111111111"
    );

    // 8. Localized Russian `ОбщиеКоманды` stays readable in shared-base worktree.
    let dir9 = stdx::test_temp::tempdir().unwrap();
    let root9 = &canonical_root(&dir9);
    for config in ["base", "old", "new"] {
        write(
            &root9.join(config).join("Configuration.xml"),
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><Configuration uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Sample</Name></Properties></Configuration></MetaDataObject>"#,
        );
    }
    write(
        &root9.join("bsl-analyzer.toml"),
        "[source]\nroot = \"base\"\nextensions = [{name=\"Extra\",path=\"old\"}]\n",
    );
    let ru_cmd_bsl = root9.join("base/ОбщиеКоманды/Print/Ext/CommandModule.bsl");
    write(&ru_cmd_bsl, "");
    write(
        &root9.join("base/ОбщиеКоманды/Print.xml"),
        r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><CommonCommand uuid="11111111-1111-1111-1111-111111111111"><Properties><Name>Print</Name></Properties></CommonCommand></MetaDataObject>"#,
    );
    let base9 = project_model::Project::new(root9).unwrap();
    let view9 = base9.with_worktree_extensions(&[("Extra".into(), "new".into())]).unwrap();
    let mut owner9 = WorkspaceBackend::new(AnalysisHost::default());
    owner9.database_mut().set_workspace_configs_snapshot(
        WorkspaceConfigsSnapshot::from_project(&base9).canonicalized(),
    );
    let ru_cmd_id = owner9.catalog().intern_path(ru_cmd_bsl.clone());
    let cat9 = owner9.catalog();
    owner9.apply_source_batch(
        vec![upsert(
            ru_cmd_id,
            &ru_cmd_bsl,
            DiskFileState::Readable { revision: base_db::content_revision("") },
        )],
        |db, _| {
            crate::bootstrap_metadata_substrate(db, &cat9);
            true
        },
    );
    owner9.database_mut().set_workspace_load_complete(true);
    let stand9 = Stand { dir: dir9, owner: owner9, project: view9 };
    let wt9 = prepare(&stand9);
    for backend in [&stand9.owner, &wt9] {
        let db = backend.database();
        let fid = backend.file_id(&ru_cmd_bsl).unwrap();
        let cmd =
            ide_db::module_metadata_query(db, base_db::FileIdInput::new(db, fid)).command.clone();
        assert_eq!(
            cmd.as_ref().map(|c| c.uuid().to_string()).as_deref(),
            Some("11111111-1111-1111-1111-111111111111")
        );
    }
}
