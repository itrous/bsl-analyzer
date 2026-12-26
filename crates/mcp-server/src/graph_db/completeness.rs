use anyhow::Context;
use rusqlite::{params, Connection};
use rustc_hash::FxHashMap;

use super::{durable_file_key, durable_file_key_with_aliases};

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
