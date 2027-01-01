use anyhow::Context;
use rusqlite::{params, Connection, OptionalExtension};
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::{Path, PathBuf};
use stdx::case::CaseExt;
use vfs::FileId;

pub(super) fn durable_file_key(
    roots: Option<&bsl_search::WorkspaceRoots>,
    file: Option<&str>,
) -> (Option<String>, Option<String>) {
    let Some(file) = file else { return (None, None) };
    if let Some(roots) = roots {
        if let Some(key) = roots.key_of_path(Path::new(file)) {
            return (Some(key.root_id), Some(key.path));
        }
        // A source row outside the registered roots is deliberately not made
        // readable through a guessed absolute fallback.
        return (None, None);
    }
    // Unit fixtures that construct a writer without a project root use
    // already-relative paths. Keep the legacy column populated only for those
    // fixtures; production writers always install WorkspaceRoots.
    (Some(String::new()), Some(file.replace('\\', "/")))
}

pub(super) fn durable_file_key_with_aliases(
    roots: Option<&bsl_search::WorkspaceRoots>,
    file: Option<&str>,
    aliases: &FxHashMap<String, bsl_search::FileKey>,
) -> (Option<String>, Option<String>) {
    if let Some(file) = file {
        if let Some(key) = aliases.get(file).or_else(|| aliases.get(&file.replace('\\', "/"))) {
            return (Some(key.root_id.clone()), Some(key.path.clone()));
        }
    }
    durable_file_key(roots, file)
}

/// Resolves a patch file path (live scanned path or removed canonical walk path) to its
/// persisted `(root_id, path)` key without reopening the path on disk.
///
/// Live files hit `aliases` (from `ScannedUniverse::file_key_aliases`) first so a walked
/// symlink/junction alias never shadows the file's canonical root. Removed paths come from
/// `WorkspaceRoots::resolve_walked` and match directly via `WorkspaceRoots::root_of`
/// without disk canonicalization, keeping case-only renames attributable to the old key.
pub(super) fn changed_file_key_with_aliases(
    roots: Option<&bsl_search::WorkspaceRoots>,
    file: &str,
    aliases: Option<&FxHashMap<String, bsl_search::FileKey>>,
) -> (Option<String>, Option<String>) {
    if let Some(aliases) = aliases {
        if let Some(key) = aliases.get(file).or_else(|| aliases.get(&file.replace('\\', "/"))) {
            return (Some(key.root_id.clone()), Some(key.path.clone()));
        }
    }
    if let Some(roots) = roots {
        #[cfg(windows)]
        let native;
        #[cfg(windows)]
        let file = if file.contains('/') {
            native = file.replace('/', "\\");
            &native
        } else {
            file
        };
        let path = Path::new(file);
        if let Some(key) = roots.root_of(path, path) {
            return (Some(key.root_id), Some(key.path));
        }
    }
    durable_file_key(roots, Some(file))
}

pub(super) fn install_changed_file_keys(
    conn: &Connection,
    changed_files: &[String],
    roots: Option<&bsl_search::WorkspaceRoots>,
    aliases: Option<&FxHashMap<String, bsl_search::FileKey>>,
) -> anyhow::Result<()> {
    // A pooled read handle outlives one plan; the table from the last plan on it is dropped.
    conn.execute_batch(
        "DROP TABLE IF EXISTS temp.changed_file_keys;
         CREATE TEMP TABLE changed_file_keys (
             root_id TEXT NOT NULL,
             path TEXT NOT NULL,
             PRIMARY KEY (root_id, path)
         ) WITHOUT ROWID;",
    )?;
    let mut insert = conn.prepare_cached(
        "INSERT OR IGNORE INTO changed_file_keys (root_id, path) VALUES (?1, ?2)",
    )?;
    for file in changed_files {
        let (Some(root_id), Some(path)) = changed_file_key_with_aliases(roots, file, aliases)
        else {
            anyhow::bail!("incremental update: changed file is outside registered roots: {file}");
        };
        insert.execute(params![root_id, path])?;
    }
    Ok(())
}

/// The canonical spelling depends on cross-module order, which only a full scan preserves.
#[derive(Debug)]
pub(crate) struct UnsafeAuxCasing(pub(crate) String);

impl std::fmt::Display for UnsafeAuxCasing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnsafeAuxCasing {}

/// Reason code when an incremental patch error requires falling back to a full rebuild
/// rather than reporting a failed reload.
pub(crate) fn incremental_fallback_reason(err: &anyhow::Error) -> Option<&'static str> {
    if err.is::<super::ReadabilityChangedDuringPatch>() {
        Some("readability_changed_during_patch")
    } else if err.is::<UnsafeAuxCasing>() {
        Some("unsafe_aux_casing")
    } else {
        None
    }
}

type FoldedFormKey = (Option<(bsl_metadata::MdoType, String)>, String);

fn fold_form_key(
    owner: Option<(bsl_metadata::MdoType, String)>,
    form_name: String,
) -> FoldedFormKey {
    (owner.map(|(kind, name)| (kind, name.fold_lower())), form_name.fold_lower())
}

fn parse_form_owner_id(id: &str) -> Option<(&str, &str, &str)> {
    let rest = id.strip_prefix("form/")?;
    if rest.starts_with("common/") {
        return None;
    }
    let mut seg = rest.splitn(3, '/');
    Some((seg.next()?, seg.next()?, seg.next()?))
}

/// Extract `(english_type, object)` from an object-scoped `form/<Type>/<obj>/<form>` ID.
pub(super) fn form_owner_object(id: &str) -> Option<(&str, &str)> {
    let (etype, obj, _) = parse_form_owner_id(id)?;
    Some((etype, obj))
}

/// Formats a graph owner ID (`form/common/<form>` or `form/<Type>/<obj>/<form>`)
/// from the `(owner, form_name)` key produced by [`ide::form_key_for_path`].
pub(super) fn format_form_owner_id(
    owner: Option<(bsl_metadata::MdoType, String)>,
    form_name: &str,
) -> String {
    let scope = owner.map_or_else(
        || "common".to_owned(),
        |(kind, object)| format!("{}/{object}", kind.english_name()),
    );
    format!("form/{scope}/{form_name}")
}

/// The graph id of the form whose module is at the slash-normalized path `text`.
pub(super) fn form_owner_id_from_str(text: &str) -> Option<String> {
    let (owner, form) = ide::form_key_for_path(text)?;
    Some(format_form_owner_id(owner, &form))
}

/// The graph id of the form whose module is `module_path`.
pub(super) fn form_owner_id(module_path: &Path) -> Option<String> {
    form_owner_id_from_str(&module_path.to_string_lossy().replace('\\', "/"))
}

fn collect_touched_form_keys(owners: &[String]) -> FxHashSet<FoldedFormKey> {
    let mut touched = FxHashSet::default();
    for id in owners {
        if let Some(form_name) = id.strip_prefix("form/common/") {
            touched.insert((None, form_name.fold_lower()));
        } else if let Some((etype, obj, form_name)) = parse_form_owner_id(id) {
            if let Ok(kind) = etype.parse::<bsl_metadata::MdoType>() {
                touched.insert((Some((kind, obj.fold_lower())), form_name.fold_lower()));
            }
        }
    }
    touched
}

/// When any form module (or form owner prefix) is touched, deleting its durable prefix
/// removes rows contributed by sibling roots too. Expand `form_modules` and
/// `metadata_owner_ids` using the same walked `paths` map that `reproject_metadata_owners`
/// reads, so in-root symlinks resolve to the same form key as the projector.
pub(super) fn include_sibling_form_modules(
    paths: &FxHashMap<FileId, String>,
    metadata_owner_ids: &mut Vec<String>,
    form_modules: &mut Vec<ide::ModuleId>,
) {
    let touched = collect_touched_form_keys(metadata_owner_ids);
    if touched.is_empty() {
        return;
    }
    for (&file_id, text) in paths {
        let Some((owner, form_name)) = ide::form_key_for_path(text) else {
            continue;
        };
        if !touched.contains(&fold_form_key(owner.clone(), form_name.clone())) {
            continue;
        }
        metadata_owner_ids.push(format_form_owner_id(owner, &form_name));
        form_modules.push(ide::ModuleId::new(file_id));
    }
    metadata_owner_ids.sort();
    metadata_owner_ids.dedup();
    form_modules.sort_by_key(|module| module.file_id);
    form_modules.dedup();
}

/// Align `form/<Type>/<obj>/<form>` prefixes derived from filesystem paths with the
/// unambiguous declared spelling so deletions match the canonical IDs emitted by
/// `project_batch_form_edges`.
pub(super) fn canonicalize_form_owner_ids(
    declarations: &ide::graph_index::DeclaredNames,
    metadata_owner_ids: &mut Vec<String>,
) {
    for id in metadata_owner_ids.iter_mut() {
        let Some((etype, obj, form_name)) = parse_form_owner_id(id) else {
            continue;
        };
        let Ok(kind) = etype.parse::<bsl_metadata::MdoType>() else {
            continue;
        };
        if let Some(declared) = declarations.canonical_name(kind, obj) {
            if declared != obj {
                *id = format!("form/{etype}/{declared}/{form_name}");
            }
        }
    }
    metadata_owner_ids.sort();
    metadata_owner_ids.dedup();
}

/// Reject form-owner prefixes whose object segment is a recorded casing variant or
/// disagrees in casing with either the stored MDO node or any freshly reprojected node.
pub(super) fn check_form_owner_casing(
    metadata_owner_ids: &[String],
    rows: &ide::ReprojectedRows,
    variant_keys: &std::collections::HashSet<String>,
    stored_obj: &std::collections::HashMap<(String, String), String>,
) -> anyhow::Result<()> {
    let mut form_owners: std::collections::HashMap<(String, String), &str> =
        std::collections::HashMap::new();
    for id in metadata_owner_ids {
        if let Some((etype, obj)) = form_owner_object(id) {
            let key = (etype.to_lowercase(), obj.to_lowercase());
            if variant_keys.contains(&format!("{}/{}", key.0, key.1)) {
                return Err(super::UnsafeAuxCasing(format!(
                    "incremental update: touches casing-variant form owner {id}; full rebuild"
                ))
                .into());
            }
            if let Some(stored) = stored_obj.get(&key) {
                if stored != obj {
                    return Err(super::UnsafeAuxCasing(format!(
                        "incremental update: form owner casing drift ({obj} vs stored {stored}); full rebuild"
                    ))
                    .into());
                }
            }
            if let Some(&prev) = form_owners.get(&key) {
                if prev != obj {
                    return Err(super::UnsafeAuxCasing(format!(
                        "incremental update: conflicting form owner casing ({prev} vs {obj}); full rebuild"
                    ))
                    .into());
                }
            } else {
                form_owners.insert(key, obj);
            }
        }
    }
    if !form_owners.is_empty() {
        for node in &rows.nodes {
            let Some((etype, obj)) =
                super::aux_object(&node.id).or_else(|| form_owner_object(&node.id))
            else {
                continue;
            };
            let key = (etype.to_lowercase(), obj.to_lowercase());
            if let Some(&expected) = form_owners.get(&key) {
                if expected != obj {
                    return Err(super::UnsafeAuxCasing(format!(
                        "incremental update: form owner casing drift ({expected} vs projected {obj}); full rebuild"
                    ))
                    .into());
                }
            }
        }
    }
    Ok(())
}

/// Ensure every previously-stored form module touched by `changed_file_keys` proves its
/// stored form key is covered by `metadata_owner_ids`. Removing or retargeting a form
/// symlink can change a module's walked form key while leaving its canonical `file_path`
/// unchanged; an empty/comment-only stored form module has no `method`/`module` node to
/// prove its previous walked key, so it conservatively falls back to a full rebuild.
pub(super) fn check_stored_changed_form_keys(
    conn: &Connection,
    metadata_owner_ids: &[String],
) -> anyhow::Result<()> {
    let mut files_stmt = conn.prepare(
        "SELECT f.root_id, f.path FROM files f \
         JOIN changed_file_keys changed \
           ON changed.root_id = f.root_id AND changed.path = f.path",
    )?;
    let existing_files = files_stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if existing_files.is_empty() {
        return Ok(());
    }
    let mut node_stmt = conn.prepare(
        "SELECT DISTINCT n.file_root_id, n.file_path, n.id FROM nodes n \
         JOIN changed_file_keys changed \
           ON changed.root_id = n.file_root_id AND changed.path = n.file_path \
         WHERE n.kind IN ('method', 'module') \
           AND (n.id LIKE 'method/file/%' OR n.id LIKE 'module/file/%')",
    )?;
    let mut proved_form_files: FxHashSet<(String, String)> = FxHashSet::default();
    let rows = node_stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
    })?;
    for row in rows {
        let (root_id, file_path, id) = row?;
        let rel = match ide::classify_graph_id(&id) {
            Ok(ide::GraphIdKind::MethodFile { rel, .. } | ide::GraphIdKind::ModuleFile { rel }) => {
                rel
            }
            _ => continue,
        };
        let Some((stored_owner, stored_form)) = ide::form_key_for_path(&rel) else {
            continue;
        };
        let covered = metadata_owner_ids.iter().any(|owner_id| match &stored_owner {
            None => owner_id.strip_prefix("form/common/") == Some(stored_form.as_str()),
            Some((kind, obj)) => {
                parse_form_owner_id(owner_id).is_some_and(|(etype, cur_obj, cur_form)| {
                    etype == kind.english_name()
                        && stdx::case::eq_ignore_case(cur_obj, obj)
                        && cur_form == stored_form
                })
            }
        });
        if !covered {
            return Err(super::UnsafeAuxCasing(format!(
                "incremental update: stored form key changed for {id}; full rebuild"
            ))
            .into());
        }
        proved_form_files.insert((root_id, file_path));
    }
    for (root_id, path) in existing_files {
        let norm = path.replace('\\', "/");
        if bsl_metadata::module_path::parse_form_module_path(&norm).is_some()
            && !proved_form_files.contains(&(root_id, path.clone()))
        {
            return Err(super::UnsafeAuxCasing(format!(
                "incremental update: cannot prove previous form key for {path}; full rebuild"
            ))
            .into());
        }
    }
    Ok(())
}

/// Expand metadata owner IDs (`mdo/...`, `form/...`) into the SQLite node-ID prefixes
/// replaced by the metadata delta.
pub(super) fn build_metadata_node_prefixes(metadata_owner_ids: &[String]) -> Vec<String> {
    let mut prefixes = Vec::new();
    for owner in metadata_owner_ids {
        if let Some(rest) = owner.strip_prefix("mdo/") {
            prefixes.extend([
                owner.clone(),
                format!("attribute/{rest}"),
                format!("tabular_section/{rest}"),
                format!("ts_attr/{rest}"),
                format!("form/{rest}"),
                format!("form_item/{rest}"),
                format!("form_attr/{rest}"),
            ]);
        } else if let Some(rest) = owner.strip_prefix("form/") {
            prefixes.extend([
                owner.clone(),
                format!("form_item/{rest}"),
                format!("form_attr/{rest}"),
            ]);
        }
    }
    prefixes.sort();
    prefixes.dedup();
    prefixes
}

/// Verify that every touched `mdo/` owner ID still matches an exact metadata declaration,
/// including direct `<Name>` checks on edited Role/Subsystem/CommonModule descriptors so a
/// rename in one root cannot be masked by a namesake in another root.
pub(super) fn confirm_metadata_owners(
    db: &ide::RootDatabaseImpl,
    representative: FileId,
    declarations: &ide::graph_index::DeclaredNames,
    metadata_paths: &[PathBuf],
    owner_ids: &[String],
) -> anyhow::Result<()> {
    if let Some((etype, obj)) = declarations.first_unconfirmed_metadata_owner(
        db,
        representative,
        owner_ids.iter().filter_map(|id| super::aux_object(id)),
    ) {
        return Err(super::UnsafeAuxCasing(format!(
            "unconfirmed metadata owner mdo/{etype}/{obj}"
        ))
        .into());
    }
    for path in metadata_paths {
        if !bsl_metadata::descriptor_declared_name_matches_path(path) {
            return Err(super::UnsafeAuxCasing(format!(
                "changed descriptor name at {}",
                path.display()
            ))
            .into());
        }
    }
    Ok(())
}

/// Owners whose XML defines non-BSL handler edges or standalone external-object scopes
/// that incremental `local_metadata_delta` cannot reproject without a full rebuild.
pub(super) fn is_full_rebuild_only_mdo_owner(owner: &str) -> bool {
    owner.starts_with("mdo/EventSubscription/")
        || owner.starts_with("mdo/ScheduledJob/")
        || owner.starts_with("mdo/ExternalDataProcessor/")
        || owner.starts_with("mdo/ExternalReport/")
}

/// Whether any form module in `universe` is reached through a symlinked path (its walked
/// spelling differs from its canonical path and either spelling parses as a form module).
pub(super) fn universe_has_symlinked_form(
    universe: &crate::graph::universe::ScannedUniverse,
) -> bool {
    universe.files.iter().any(|(_, module_path)| {
        let walked = universe.walked_path_for(module_path).unwrap_or(module_path);
        !stdx::path_exclusion::same_path_ignoring_windows_verbatim(walked, module_path)
            && (ide::form_key_for_path(&walked.to_string_lossy().replace('\\', "/")).is_some()
                || ide::form_key_for_path(&module_path.to_string_lossy().replace('\\', "/"))
                    .is_some())
    })
}

/// Add every form sharing a graph node with a `form/` id already in `owners`, together with its
/// module. A base form and the extension form of the same name are one node, so replacing the
/// rows of one takes away the rows of the other unless both are projected again.
///
/// Returns `Ok(false)` if any form module is currently reached through a symlinked path or was
/// reached through one when the stored graph was built: creating, retargeting, or deleting a
/// symlink can shift a form's walked key without changing its canonical `.bsl` fingerprint, so
/// incremental prefix deletion must fall back to a full rebuild.
pub(super) fn append_namesake_forms(
    conn: &Connection,
    universe: &crate::graph::universe::ScannedUniverse,
    owners: &mut Vec<String>,
    forms: &mut Vec<PathBuf>,
) -> anyhow::Result<bool> {
    let touched = collect_touched_form_keys(owners);
    if touched.is_empty() {
        return Ok(true);
    }
    if universe_has_symlinked_form(universe) {
        return Ok(false);
    }
    let had_symlinked_forms = conn
        .query_row("SELECT value FROM meta WHERE key = 'has_symlinked_forms'", [], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
        .is_none_or(|value| value != "0");
    if had_symlinked_forms {
        return Ok(false);
    }
    for (_, module_path) in &universe.files {
        let text = module_path.to_string_lossy().replace('\\', "/");
        let Some((owner, form_name)) = ide::form_key_for_path(&text) else { continue };
        if touched.contains(&fold_form_key(owner.clone(), form_name.clone())) {
            owners.push(format_form_owner_id(owner, &form_name));
            forms.push(module_path.clone());
        }
    }
    Ok(true)
}

/// Collect form owners and BSL paths owned by the MDO owners of a single XML file.
pub(super) fn collect_mdo_owned_forms(
    files: &[(FileId, PathBuf)],
    current_owner: Option<&String>,
    previous_mdo_owners: &[String],
    owners: &mut Vec<String>,
    forms: &mut Vec<PathBuf>,
) {
    let xml_mdo_owners: Vec<&str> = current_owner
        .into_iter()
        .chain(previous_mdo_owners)
        .map(String::as_str)
        .filter(|o| o.starts_with("mdo/"))
        .collect();
    if xml_mdo_owners.is_empty() {
        return;
    }
    for (_, module_path) in files {
        let text = module_path.to_string_lossy().replace('\\', "/");
        let Some((Some((kind, object)), form_name)) = ide::form_key_for_path(&text) else {
            continue;
        };
        let owner_id = format!("mdo/{}/{}", kind.english_name(), object);
        if !xml_mdo_owners.iter().any(|o| stdx::case::eq_ignore_case(o, &owner_id)) {
            continue;
        }
        owners.push(format!("form/{}/{form_name}", owner_id.trim_start_matches("mdo/")));
        forms.push(module_path.clone());
    }
}

/// Append BSL modules owned by modified MDOs/forms (object, record-set, value-manager,
/// and form modules) so XML edits adding/renaming implicit members reproject their calls.
pub(super) fn append_owned_bsl_modules(
    files: &[(FileId, PathBuf)],
    changed_mdo_owners: &[&String],
    form_paths: &[PathBuf],
    out: &mut Vec<PathBuf>,
) {
    for path in form_paths {
        if files.iter().any(|(_, scanned)| scanned == path) && !out.contains(path) {
            out.push(path.clone());
        }
    }
    if changed_mdo_owners.is_empty() {
        return;
    }
    for (_, path) in files {
        if out.contains(path) {
            continue;
        }
        let norm = path.to_string_lossy().replace('\\', "/");
        let Some(scope) = ide::scope_for_path(&norm) else { continue };
        let Some(rest) = scope.strip_prefix("object/").or_else(|| scope.strip_prefix("recordset/"))
        else {
            continue;
        };
        let owner_id = format!("mdo/{rest}");
        if changed_mdo_owners.iter().any(|o| stdx::case::eq_ignore_case(o, &owner_id)) {
            out.push(path.clone());
        }
    }
}

pub(super) const DYNAMIC_TABLES_DDL: &str = "
    CREATE TABLE dynamic_calls (
        caller_id      TEXT NOT NULL,
        method_lower   TEXT NOT NULL,
        caller_root_id TEXT NOT NULL,
        caller_path    TEXT NOT NULL,
        count          INTEGER NOT NULL,
        PRIMARY KEY (caller_id, method_lower, caller_root_id, caller_path)
    ) WITHOUT ROWID;

    CREATE TABLE dynamic_queries (
        node_id      TEXT NOT NULL,
        file_root_id TEXT NOT NULL,
        file_path    TEXT NOT NULL,
        PRIMARY KEY (node_id, file_root_id, file_path)
    ) WITHOUT ROWID;
";

pub(super) const DYNAMIC_INDEXES_DDL: &str = "
    CREATE INDEX nodes_export_method_lower ON nodes(name_lower) WHERE kind = 'method' AND is_export = 1;
    CREATE INDEX dynamic_calls_method ON dynamic_calls(method_lower);
    CREATE INDEX dynamic_calls_file ON dynamic_calls(caller_root_id, caller_path);
    CREATE INDEX dynamic_queries_file ON dynamic_queries(file_root_id, file_path);
";

fn insert_unresolved_calls(
    conn: &Connection,
    rows: &[(String, String, String)],
    mut resolve_key: impl FnMut(&str) -> (Option<String>, Option<String>),
    label: &str,
) -> anyhow::Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT OR IGNORE INTO unresolved_calls \
         (target_scope, method_lower, caller_root_id, caller_path) \
         VALUES (?1, ?2, ?3, ?4)",
    )?;
    for (target_scope, method_lower, caller_file) in rows {
        let (Some(root_id), Some(path)) = resolve_key(caller_file) else {
            anyhow::bail!("{label} caller is outside registered workspace roots: {caller_file}");
        };
        stmt.execute(params![target_scope, method_lower, root_id, path])?;
    }
    Ok(())
}

fn insert_dynamic_calls(
    conn: &Connection,
    rows: &[(String, String, String, u32)],
    mut resolve_key: impl FnMut(&str) -> (Option<String>, Option<String>),
    label: &str,
) -> anyhow::Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO dynamic_calls \
         (caller_id, method_lower, caller_root_id, caller_path, count) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(caller_id, method_lower, caller_root_id, caller_path) \
         DO UPDATE SET count = count + excluded.count",
    )?;
    for (caller_id, method_lower, caller_file, count) in rows {
        let (Some(root_id), Some(path)) = resolve_key(caller_file) else {
            anyhow::bail!("{label} caller is outside registered workspace roots: {caller_file}");
        };
        stmt.execute(params![caller_id, method_lower, root_id, path, *count as i64])?;
    }
    Ok(())
}

fn insert_dynamic_queries(
    conn: &Connection,
    rows: &[(String, String)],
    mut resolve_key: impl FnMut(&str) -> (Option<String>, Option<String>),
    label: &str,
) -> anyhow::Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT OR IGNORE INTO dynamic_queries (node_id, file_root_id, file_path) \
         VALUES (?1, ?2, ?3)",
    )?;
    for (node_id, file) in rows {
        let (Some(root_id), Some(path)) = resolve_key(file) else {
            anyhow::bail!("{label} file is outside registered workspace roots: {file}");
        };
        stmt.execute(params![node_id, root_id, path])?;
    }
    Ok(())
}

pub(super) fn write_unresolved_calls(
    conn: &mut Connection,
    roots: Option<&bsl_search::WorkspaceRoots>,
    aliases: &FxHashMap<String, bsl_search::FileKey>,
    rows: &[(String, String, String)],
) -> anyhow::Result<()> {
    let tx = conn.transaction().context("begin unresolved_calls batch")?;
    insert_unresolved_calls(
        &tx,
        rows,
        |file| durable_file_key_with_aliases(roots, Some(file), aliases),
        "unresolved call",
    )?;
    tx.commit().context("commit unresolved_calls batch")?;
    Ok(())
}

pub(super) fn write_dynamic_calls(
    conn: &mut Connection,
    roots: Option<&bsl_search::WorkspaceRoots>,
    aliases: &FxHashMap<String, bsl_search::FileKey>,
    rows: &[(String, String, String, u32)],
) -> anyhow::Result<()> {
    let tx = conn.transaction().context("begin dynamic_calls batch")?;
    insert_dynamic_calls(
        &tx,
        rows,
        |file| durable_file_key_with_aliases(roots, Some(file), aliases),
        "dynamic call",
    )?;
    tx.commit().context("commit dynamic_calls batch")?;
    Ok(())
}

pub(super) fn write_dynamic_queries(
    conn: &mut Connection,
    roots: Option<&bsl_search::WorkspaceRoots>,
    aliases: &FxHashMap<String, bsl_search::FileKey>,
    rows: &[(String, String)],
) -> anyhow::Result<()> {
    let tx = conn.transaction().context("begin dynamic_queries batch")?;
    insert_dynamic_queries(
        &tx,
        rows,
        |file| durable_file_key_with_aliases(roots, Some(file), aliases),
        "dynamic query",
    )?;
    tx.commit().context("commit dynamic_queries batch")?;
    Ok(())
}

pub(super) fn refresh_auxiliary_tables_in_patch(
    tx: &Connection,
    roots: Option<&bsl_search::WorkspaceRoots>,
    unresolved_calls: &[(String, String, String)],
    dynamic_calls: &[(String, String, String, u32)],
    dynamic_queries: &[(String, String)],
) -> anyhow::Result<()> {
    tx.execute(
        "DELETE FROM unresolved_calls WHERE EXISTS (
             SELECT 1 FROM changed_file_keys changed
             WHERE changed.root_id = unresolved_calls.caller_root_id
               AND changed.path = unresolved_calls.caller_path
         )",
        [],
    )?;
    insert_unresolved_calls(
        tx,
        unresolved_calls,
        |file| durable_file_key(roots, Some(file)),
        "incremental unresolved call",
    )?;

    tx.execute(
        "DELETE FROM dynamic_calls WHERE EXISTS (
             SELECT 1 FROM changed_file_keys changed
             WHERE changed.root_id = dynamic_calls.caller_root_id
               AND changed.path = dynamic_calls.caller_path
         )",
        [],
    )?;
    insert_dynamic_calls(
        tx,
        dynamic_calls,
        |file| durable_file_key(roots, Some(file)),
        "incremental dynamic call",
    )?;

    tx.execute(
        "DELETE FROM dynamic_queries WHERE EXISTS (
             SELECT 1 FROM changed_file_keys changed
             WHERE changed.root_id = dynamic_queries.file_root_id
               AND changed.path = dynamic_queries.file_path
         )",
        [],
    )?;
    insert_dynamic_queries(
        tx,
        dynamic_queries,
        |file| durable_file_key(roots, Some(file)),
        "incremental dynamic query",
    )?;
    Ok(())
}
