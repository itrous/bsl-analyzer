use super::*;

pub(super) fn load_snapshot_file_rows(
    client: &mut impl GenericClient,
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
) -> Result<Vec<VisibleSnapshotFile>, SearchError> {
    let query = format!(
        "SELECT collection, root_id, path, file_fingerprint, document_count, file_object_id
         FROM {}
         WHERE snapshot_id = $1
         ORDER BY collection, root_id, path",
        adapter.table("snapshot_files")
    );
    Ok(client
        .query(&query, &[&snapshot_id])?
        .into_iter()
        .map(|row| VisibleSnapshotFile {
            collection: row.get("collection"),
            root_id: row.get("root_id"),
            path: row.get("path"),
            file_fingerprint: row.get("file_fingerprint"),
            document_count: row.get::<_, i32>("document_count") as usize,
            file_object_id: row.get("file_object_id"),
        })
        .collect())
}

/// Refuses a corpus whose root identifiers cannot mean the same thing on another machine.
///
/// A root inside the project directory is identified by its path relative to that directory, so
/// two checkouts agree on it. A root OUTSIDE gets its absolute canonical path
/// (`workspace_roots.rs:319-338`), which names a place on one machine and nothing anywhere else.
///
/// In a shared baseline that is not a cosmetic defect. The consumer keys files by
/// `(root_id, path)`, so every file of such a root misses its manifest entry and is re-indexed
/// whole as an overlay — the baseline silently stops being reusable, and the symptom reads as
/// slowness rather than as a wrong identity. Refusing to store it is the honest answer, and the
/// name of the extension cannot stand in: several entries are allowed to share one.
pub fn ensure_the_roots_mean_the_same_elsewhere(
    documents: &[IndexedDocument],
) -> Result<(), SearchError> {
    ensure_root_ids_portable(documents.iter().map(|document| document.root_id.as_str()))
}

/// Validates that a sequence of `root_id` strings are portable across machines (not absolute host
/// paths).
pub fn ensure_root_ids_portable<'a>(
    root_ids: impl IntoIterator<Item = &'a str>,
) -> Result<(), SearchError> {
    let unportable: BTreeSet<&str> =
        root_ids.into_iter().filter(|root_id| names_an_absolute_place(root_id)).collect();
    if unportable.is_empty() {
        return Ok(());
    }
    Err(SearchError::ExternalBaseline(format!(
        "root_id_not_portable: these source roots lie outside the project directory, so they are \
         identified by an absolute path that names nothing on any other machine: {}. A shared \
         baseline keyed by such an id cannot be reused by anyone else. Move the extension inside \
         the project directory, or publish the configuration alone.",
        unportable.into_iter().collect::<Vec<_>>().join(", ")
    )))
}

/// Whether a root id, read as the platform-independent string it is, names an absolute place.
///
/// Not `Path::is_absolute`: that judges the HOST, and an id is spelled with `/` on every host.
/// On Windows `/srv/extensions/X` has no drive prefix and passes as relative, so the gate
/// would let through exactly the Unix-absolute id it exists to stop; on Unix `C:/Users/x` is
/// an ordinary relative path, and the Windows-absolute id slips through the other way. A `cfg`
/// would fix one direction only. So the id's own spelling decides: a leading `/` or `\` (which
/// covers UNC), or a drive letter followed by `:` at the very start.
pub(super) fn names_an_absolute_place(root_id: &str) -> bool {
    let bytes = root_id.as_bytes();
    matches!(bytes.first(), Some(b'/' | b'\\'))
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

#[cfg(test)]
thread_local! {
    /// The isolation level actually in force inside the planning transaction.
    ///
    /// Recorded from production's own transaction rather than asserted about the source, because
    /// the property that matters — one snapshot of the data for every read the plan is built
    /// from — is a property of the connection at runtime. A structural check ("the same
    /// `&mut Transaction`") is green for a READ COMMITTED transaction, which is exactly the case
    /// this guards against.
    pub(super) static OBSERVED_PLANNING_ISOLATION: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn observe_planning_isolation(
    client: &mut impl GenericClient,
) -> Result<(), SearchError> {
    let level: String = client.query_one("SHOW transaction_isolation", &[])?.get(0);
    OBSERVED_PLANNING_ISOLATION.with(|cell| *cell.borrow_mut() = Some(level));
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// How many statements reading the visible map has sent on this thread.
    ///
    /// Counted from production's own calls: one statement is the property that makes the map one
    /// committed state of the data, and the source alone cannot show how many round-trips a
    /// helper hides.
    pub(super) static MAP_READ_STATEMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn note_map_read_statement() {
    MAP_READ_STATEMENTS.with(|cell| cell.set(cell.get() + 1));
}

/// An identifier as PostgreSQL will store it: cut to `limit` BYTES, never mid-character.
pub(super) fn truncate_identifier(name: &str, limit: usize) -> String {
    if name.len() <= limit {
        return name.to_owned();
    }
    let mut end = limit;
    while end > 0 && !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_owned()
}

/// `['a', 'b']` as a PostgreSQL text array, for comparing against a catalog composition.
pub(super) fn sql_text_array(columns: &[&str]) -> String {
    let items: Vec<String> = columns.iter().map(|column| format!("'{column}'")).collect();
    format!("ARRAY[{}]", items.join(", "))
}

/// `['a', 'b']` as the parenthesised column list of a key or index declaration.
pub(super) fn sql_column_list(columns: &[&str]) -> String {
    format!("({})", columns.join(", "))
}

pub(super) fn load_snapshot_deletion_keys(
    client: &mut impl GenericClient,
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
) -> Result<Vec<VisibleFileKey>, SearchError> {
    let query = format!(
        "SELECT collection, root_id, path FROM {} WHERE snapshot_id = $1
          ORDER BY collection, root_id, path",
        adapter.table("snapshot_deletions")
    );
    Ok(client
        .query(&query, &[&snapshot_id])?
        .into_iter()
        .map(|row| (row.get("collection"), row.get("root_id"), row.get("path")))
        .collect())
}

pub(super) fn pool_connection_reason_code(message: &str) -> ReasonCode {
    let message = message.to_ascii_lowercase();
    if message.contains("password authentication failed")
        || message.contains("authentication failed")
        || message.contains("invalid password")
        || message.contains("saslauth")
    {
        reason::POSTGRES_AUTH_FAILED
    } else {
        reason::POSTGRES_CONNECT_FAILED
    }
}

pub(super) fn validate_identifier(identifier: &str) -> Result<(), SearchError> {
    if identifier.is_empty()
        || !identifier.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return Err(SearchError::ExternalBaseline(format!(
            "invalid postgres schema identifier: {identifier}"
        )));
    }
    Ok(())
}

pub(super) fn snapshot_record_from_metadata_row(row: Row) -> BaselineSnapshotRecord {
    BaselineSnapshotRecord {
        snapshot_id: row.get("id"),
        corpus: row.get("corpus"),
        fingerprint: row.get("fingerprint"),
        parent_snapshot_id: row.get("parent_snapshot_id"),
        branch: row.get("branch"),
        commit: row.get("commit_sha"),
        created_at: row.get("created_at"),
        files: 0,
        documents: 0,
    }
}

pub(super) fn file_object_record_from_row(row: Row) -> BaselineFileObjectRecord {
    BaselineFileObjectRecord {
        file_object_id: row.get("id"),
        collection: row.get("collection"),
        fingerprint: row.get("file_fingerprint"),
        documents: row.get::<_, i32>("document_count") as usize,
        snapshots: row.get::<_, i64>("snapshots") as usize,
    }
}

pub(super) fn collect_active_embedding_keys(
    client: &mut impl GenericClient,
    adapter: &PostgresBaselineAdapter,
) -> Result<HashSet<String>, SearchError> {
    let shared_query = format!(
        "SELECT sf.path,
                foi.kind,
                foi.symbol_name,
                foi.graph_context,
                co.text
         FROM {} sf
         JOIN {} foi ON foi.file_object_id = sf.file_object_id
         JOIN {} co ON co.content_hash = foi.content_hash
         WHERE sf.file_object_id IS NOT NULL",
        adapter.table("snapshot_files"),
        adapter.table("file_object_items"),
        adapter.table("content_objects")
    );

    let mut active_keys = HashSet::new();
    for row in client.query(&shared_query, &[])? {
        active_keys.insert(semantic_key_for_semantic_row(row));
    }
    Ok(active_keys)
}

/// Counts visible files per collection with one server-side aggregate instead of
/// materializing every visible `snapshot_files` row over the wire (25k+ rows on large
/// corpora) just to count them in Rust. The aggregate mirrors the visibility rules of
/// `materialize_visible_snapshot_file_map`: the first occurrence of a
/// `(collection, root_id, path)` key in child-first ancestry order wins, and on a position tie
/// a deletion shadows a file published by the same snapshot (`is_deletion DESC`).
pub(super) fn effective_snapshot_summary(
    client: &mut impl GenericClient,
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
) -> Result<EffectiveSnapshotSummary, SearchError> {
    let query = format!(
        "{chain},
         entries AS (
             SELECT f.collection, f.root_id, f.path, f.document_count, FALSE AS is_deletion,
                    c.depth AS ancestry_position
             FROM chain c
             JOIN {files} f ON f.snapshot_id = c.snapshot_id
             WHERE NOT c.is_cycle AND NOT c.missing
             UNION ALL
             SELECT d.collection, d.root_id, d.path, 0 AS document_count, TRUE AS is_deletion,
                    c.depth AS ancestry_position
             FROM chain c
             JOIN {deletions} d ON d.snapshot_id = c.snapshot_id
             WHERE NOT c.is_cycle AND NOT c.missing
         ),
         winners AS (
             SELECT DISTINCT ON (collection, root_id, path) collection, document_count, is_deletion
             FROM entries
             ORDER BY collection, root_id, path, ancestry_position, is_deletion DESC
         )
         SELECT 'total'::TEXT AS row_kind, collection,
                COUNT(*)::BIGINT AS files,
                COALESCE(SUM(document_count), 0)::BIGINT AS documents,
                NULL::INTEGER AS depth, NULL::TEXT AS snapshot_id
         FROM winners
         WHERE NOT is_deletion
         GROUP BY collection
         UNION ALL
         SELECT CASE WHEN c.is_cycle THEN 'cycle' ELSE 'missing' END, NULL::TEXT,
                NULL::BIGINT, NULL::BIGINT, c.depth, c.snapshot_id
         FROM chain c
         WHERE c.is_cycle OR c.missing",
        chain = single_snapshot_chain(adapter),
        files = adapter.table("snapshot_files"),
        deletions = adapter.table("snapshot_deletions"),
    );

    let mut total_files = 0usize;
    let mut total_documents = 0usize;
    let mut collections = Vec::new();
    let mut failure = ChainFailure::default();
    for row in client.query(&query, &[&snapshot_id])? {
        let row_kind: String = row.get("row_kind");
        if row_kind != "total" {
            failure.note(row.get("depth"), row_kind, row.get("snapshot_id"));
            continue;
        }
        let files = row.get::<_, i64>("files").max(0) as usize;
        let documents = row.get::<_, i64>("documents").max(0) as usize;
        total_files += files;
        total_documents += documents;
        collections.push(BaselineCollectionRecord {
            collection: row.get("collection"),
            files,
            documents,
        });
    }
    failure.into_result()?;
    // Byte-order sort in Rust, not SQL ORDER BY: the materialized path grouped through a
    // BTreeMap and SQL collation order can disagree with it on non-ASCII names.
    collections.sort_by(|left, right| left.collection.cmp(&right.collection));

    Ok(EffectiveSnapshotSummary { total_files, total_documents, collections })
}

/// The ancestry of one snapshot as a recursive CTE named `chain`, seeded from `$1`.
///
/// Seeded from the parameter rather than from `snapshots`, so an absent seed is a `missing` row
/// instead of no rows at all — which a reader would otherwise take for an empty snapshot. A
/// parent that is not there is a `missing` row at its depth, a repeated id an `is_cycle` row;
/// neither is expanded further.
pub(super) fn single_snapshot_chain(adapter: &PostgresBaselineAdapter) -> String {
    format!(
        "WITH RECURSIVE chain(snapshot_id, next_parent, depth, missing) AS (
             SELECT seed.id, s.parent_snapshot_id, 0, s.id IS NULL
             FROM (SELECT $1::TEXT AS id) seed
             LEFT JOIN {snapshots} s ON s.id = seed.id
             UNION ALL
             SELECT c.next_parent, s.parent_snapshot_id, c.depth + 1, s.id IS NULL
             FROM chain c
             LEFT JOIN {snapshots} s ON s.id = c.next_parent
             WHERE c.next_parent IS NOT NULL
         ) CYCLE snapshot_id SET is_cycle USING cycle_path",
        snapshots = adapter.table("snapshots"),
    )
}

/// The damage a `chain` read reports, closest to the seed first.
#[derive(Default)]
pub(super) struct ChainFailure(Option<(i32, String, String)>);

impl ChainFailure {
    pub(super) fn note(&mut self, depth: i32, kind: String, snapshot_id: String) {
        if self.0.as_ref().is_none_or(|(known, _, _)| depth < *known) {
            self.0 = Some((depth, kind, snapshot_id));
        }
    }

    pub(super) fn into_result(self) -> Result<(), SearchError> {
        let Some((_, kind, snapshot_id)) = self.0 else {
            return Ok(());
        };
        Err(SearchError::ExternalBaseline(match kind.as_str() {
            "cycle" => format!("snapshot parent chain contains cycle at '{snapshot_id}'"),
            _ => format!("snapshot '{snapshot_id}' was not found"),
        }))
    }
}

/// Per-seed effective (visible) file/document totals for a batch of snapshots, computed in one
/// round-trip instead of walking each snapshot's ancestry and summarising it separately (which
/// `effective_snapshot_summary` does per call — `list_snapshots` over N snapshots of depth D would
/// otherwise issue `1 + N*(D+1)` queries). A `RECURSIVE` CTE expands every seed's ancestry keyed by
/// the seed it belongs to, so the child-first visibility rule
/// (`DISTINCT ON (seed, collection, root_id, path)`
/// by ancestry depth, a same-position deletion shadowing its file) matches the single-snapshot path.
/// Only totals are returned: `list_snapshots` does not use the per-collection breakdown.
///
/// The delicate error semantics of `snapshot_ancestry_ids` are preserved: a parent that points at a
/// missing snapshot and a parent chain that cycles are both surfaced as the same errors, emitted as
/// discriminated rows in the same result so a corrupt chain still fails the listing instead of
/// silently under-counting. Seeds with no visible files simply have no aggregate row (totals 0/0).
pub(super) fn effective_snapshot_totals_batch(
    client: &mut impl GenericClient,
    adapter: &PostgresBaselineAdapter,
    seed_ids: &[String],
) -> Result<HashMap<String, (usize, usize)>, SearchError> {
    if seed_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let query = format!(
        "WITH RECURSIVE chain(seed_id, snapshot_id, next_parent, depth, missing) AS (
             SELECT id, id, parent_snapshot_id, 0, FALSE
             FROM {snapshots}
             WHERE id = ANY($1)
             UNION ALL
             SELECT c.seed_id, c.next_parent, s.parent_snapshot_id, c.depth + 1, s.id IS NULL
             FROM chain c
             LEFT JOIN {snapshots} s ON s.id = c.next_parent
             WHERE c.next_parent IS NOT NULL
         ) CYCLE snapshot_id SET is_cycle USING cycle_path,
         entries AS (
             SELECT c.seed_id, f.collection, f.root_id, f.path, f.document_count,
                    FALSE AS is_deletion, c.depth AS ancestry_position
             FROM chain c
             JOIN {files} f ON f.snapshot_id = c.snapshot_id
             WHERE NOT c.is_cycle AND NOT c.missing
             UNION ALL
             SELECT c.seed_id, d.collection, d.root_id, d.path, 0,
                    TRUE AS is_deletion, c.depth AS ancestry_position
             FROM chain c
             JOIN {deletions} d ON d.snapshot_id = c.snapshot_id
             WHERE NOT c.is_cycle AND NOT c.missing
         ),
         winners AS (
             SELECT DISTINCT ON (seed_id, collection, root_id, path)
                    seed_id, document_count, is_deletion
             FROM entries
             ORDER BY seed_id, collection, root_id, path, ancestry_position, is_deletion DESC
         ),
         totals AS (
             SELECT seed_id,
                    COUNT(*)::BIGINT AS files,
                    COALESCE(SUM(document_count), 0)::BIGINT AS documents
             FROM winners
             WHERE NOT is_deletion
             GROUP BY seed_id
         ),
         failures AS (
             SELECT DISTINCT seed_id, snapshot_id AS offending, 'cycle' AS reason
             FROM chain WHERE is_cycle
             UNION
             SELECT DISTINCT seed_id, snapshot_id AS offending, 'missing' AS reason
             FROM chain WHERE missing
         )
         SELECT 'total'::TEXT AS row_kind, seed_id, files, documents,
                NULL::TEXT AS offending, NULL::TEXT AS reason
         FROM totals
         UNION ALL
         SELECT 'failure'::TEXT AS row_kind, seed_id, NULL::BIGINT, NULL::BIGINT, offending, reason
         FROM failures",
        snapshots = adapter.table("snapshots"),
        files = adapter.table("snapshot_files"),
        deletions = adapter.table("snapshot_deletions"),
    );

    let rows = client.query(&query, &[&seed_ids])?;
    let mut totals = HashMap::with_capacity(seed_ids.len());
    let mut failures: HashMap<String, (String, String)> = HashMap::new();
    for row in rows {
        let row_kind: String = row.get("row_kind");
        if row_kind == "failure" {
            failures.insert(row.get("seed_id"), (row.get("offending"), row.get("reason")));
            continue;
        }
        let files = row.get::<_, i64>("files").max(0) as usize;
        let documents = row.get::<_, i64>("documents").max(0) as usize;
        totals.insert(row.get::<_, String>("seed_id"), (files, documents));
    }

    // A corrupt ancestry chain fails the whole listing, as the per-snapshot path did. Report the
    // first seed in listing order that is corrupt so the error is deterministic when several seeds
    // are corrupt at once (the batch result set has no inherent order).
    for seed_id in seed_ids {
        if let Some((offending, reason)) = failures.get(seed_id) {
            return Err(SearchError::ExternalBaseline(match reason.as_str() {
                "cycle" => format!("snapshot parent chain contains cycle at '{offending}'"),
                _ => format!("snapshot '{offending}' was not found"),
            }));
        }
    }
    Ok(totals)
}

/// The files a snapshot serves, read in ONE statement.
///
/// One statement sees one committed state of the whole chain. Read link by link, a reader could
/// take an ancestor's files before compaction made a descendant standalone and deleted the
/// ancestor, and that ancestor's deletions after — and a file deleted in it would come back.
pub(super) fn materialize_visible_snapshot_file_map(
    client: &mut impl GenericClient,
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
) -> Result<BTreeMap<VisibleFileKey, VisibleSnapshotFile>, SearchError> {
    let query = format!(
        "{chain}
         SELECT 'link'::TEXT AS row_kind, c.depth, c.snapshot_id,
                NULL::TEXT AS collection, NULL::TEXT AS root_id, NULL::TEXT AS path,
                NULL::TEXT AS file_fingerprint, NULL::INTEGER AS document_count,
                NULL::TEXT AS file_object_id
         FROM chain c
         WHERE NOT c.is_cycle AND NOT c.missing
         UNION ALL
         SELECT 'file', c.depth, c.snapshot_id, f.collection, f.root_id, f.path,
                f.file_fingerprint, f.document_count, f.file_object_id
         FROM chain c
         JOIN {files} f ON f.snapshot_id = c.snapshot_id
         WHERE NOT c.is_cycle AND NOT c.missing
         UNION ALL
         SELECT 'deletion', c.depth, c.snapshot_id, d.collection, d.root_id, d.path,
                NULL, NULL, NULL
         FROM chain c
         JOIN {deletions} d ON d.snapshot_id = c.snapshot_id
         WHERE NOT c.is_cycle AND NOT c.missing
         UNION ALL
         SELECT CASE WHEN c.is_cycle THEN 'cycle' ELSE 'missing' END, c.depth, c.snapshot_id,
                NULL, NULL, NULL, NULL, NULL, NULL
         FROM chain c
         WHERE c.is_cycle OR c.missing",
        chain = single_snapshot_chain(adapter),
        files = adapter.table("snapshot_files"),
        deletions = adapter.table("snapshot_deletions"),
    );

    #[cfg(test)]
    note_map_read_statement();
    let mut links = Vec::<(i32, String)>::new();
    let mut failure = ChainFailure::default();
    let mut files_by_snapshot = HashMap::<String, Vec<VisibleSnapshotFile>>::new();
    let mut deletions_by_snapshot = HashMap::<String, Vec<VisibleFileKey>>::new();
    for row in client.query(&query, &[&snapshot_id])? {
        let row_kind: String = row.get("row_kind");
        let depth: i32 = row.get("depth");
        let snapshot_id: String = row.get("snapshot_id");
        match row_kind.as_str() {
            "link" => links.push((depth, snapshot_id)),
            "file" => files_by_snapshot.entry(snapshot_id).or_default().push(VisibleSnapshotFile {
                collection: row.get("collection"),
                root_id: row.get("root_id"),
                path: row.get("path"),
                file_fingerprint: row.get("file_fingerprint"),
                document_count: row.get::<_, i32>("document_count") as usize,
                file_object_id: row.get("file_object_id"),
            }),
            "deletion" => deletions_by_snapshot.entry(snapshot_id).or_default().push((
                row.get("collection"),
                row.get("root_id"),
                row.get("path"),
            )),
            _ => failure.note(depth, row_kind, snapshot_id),
        }
    }
    failure.into_result()?;
    links.sort();
    let ancestry: Vec<String> = links.into_iter().map(|(_, snapshot_id)| snapshot_id).collect();

    Ok(fold_visible_files(&ancestry, &mut files_by_snapshot, &mut deletions_by_snapshot))
}

/// Which file of an ancestry is the one a snapshot serves, walking child-first.
///
/// A pure function over rows the caller already read, because this is where the whole
/// visibility rule lives: the first occurrence of a key wins, and a deletion recorded closer
/// to the child shadows every ancestor's file under that same key. Reachable only through a
/// live database in its caller, it would be observable nowhere else — and a rule this central
/// must be answerable without one.
pub(super) fn fold_visible_files(
    ancestry: &[String],
    files_by_snapshot: &mut HashMap<String, Vec<VisibleSnapshotFile>>,
    deletions_by_snapshot: &mut HashMap<String, Vec<VisibleFileKey>>,
) -> BTreeMap<VisibleFileKey, VisibleSnapshotFile> {
    let mut seen_paths = HashSet::<VisibleFileKey>::new();
    let mut visible_files = BTreeMap::<VisibleFileKey, VisibleSnapshotFile>::new();
    for snapshot_id in ancestry {
        if let Some(deletions) = deletions_by_snapshot.remove(snapshot_id) {
            for key in deletions {
                seen_paths.insert(key);
            }
        }
        if let Some(files) = files_by_snapshot.remove(snapshot_id) {
            for file in files {
                let key = file.key();
                if seen_paths.insert(key.clone()) {
                    visible_files.insert(key, file);
                }
            }
        }
    }
    visible_files
}

pub(super) fn materialize_visible_snapshot_files(
    client: &mut impl GenericClient,
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
) -> Result<Vec<VisibleSnapshotFile>, SearchError> {
    Ok(materialize_visible_snapshot_file_map(client, adapter, snapshot_id)?.into_values().collect())
}

pub(super) fn snapshot_ancestry_ids(
    client: &mut impl GenericClient,
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
) -> Result<Vec<String>, SearchError> {
    let query = format!(
        "SELECT id, parent_snapshot_id
         FROM {}
         WHERE id = $1
         LIMIT 1",
        adapter.table("snapshots")
    );

    let mut ancestry = Vec::new();
    let mut seen = HashSet::new();
    let mut current = Some(snapshot_id.to_owned());
    while let Some(snapshot_id) = current.take() {
        if !seen.insert(snapshot_id.clone()) {
            return Err(SearchError::ExternalBaseline(format!(
                "snapshot parent chain contains cycle at '{}'",
                snapshot_id
            )));
        }
        let Some(row) = client.query_opt(&query, &[&snapshot_id])? else {
            return Err(SearchError::ExternalBaseline(format!(
                "snapshot '{}' was not found",
                snapshot_id
            )));
        };
        ancestry.push(row.get::<_, String>("id"));
        current = row.get("parent_snapshot_id");
    }

    Ok(ancestry)
}

pub(super) fn semantic_key_for_semantic_row(row: Row) -> String {
    let path: String = row.get("path");
    let kind: String = row.get("kind");
    let symbol_name: String = row.get("symbol_name");
    let graph_context: Option<String> = row.get("graph_context");
    let text: String = row.get("text");
    crate::document::semantic_key_from_parts(
        &path,
        &kind,
        &symbol_name,
        graph_context.as_deref().unwrap_or(""),
        &text,
    )
}

pub(super) fn query_string_column(
    client: &mut impl GenericClient,
    query: &str,
    params: &[&(dyn postgres::types::ToSql + Sync)],
) -> Result<Vec<String>, SearchError> {
    Ok(client.query(query, params)?.into_iter().map(|row| row.get(0)).collect())
}
