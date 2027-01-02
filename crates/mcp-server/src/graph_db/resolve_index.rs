//! Compact prefix-grouped chunk table (`resolve_chunks`) for fast bounded-memory
//! parallel `GraphDb::resolve`.
//!
//! Scanning `SELECT id, kind FROM nodes` row-by-row through SQLite pays per-row
//! decoding, repeated case-folding of 50-byte prefixes, and per-method module-id
//! synthesis on every query. Storing the already-deduplicated union of stored
//! nodes and synthesized `module/<scope>` ids as ~64 KiB prefix-grouped binary
//! blobs lets `GraphDb::resolve` read small batches (keeping peak RSS flat) and
//! scan them in parallel via `rayon` + [`ide::ResolveRanker::push_prefix_group`].

use anyhow::{bail, Context};
use rayon::prelude::*;
use rusqlite::{params, Connection};
use rustc_hash::FxHashSet;

pub(crate) const RESOLVE_CHUNKS_DDL: &str = "
CREATE TABLE IF NOT EXISTS resolve_chunks (
    chunk_id INTEGER PRIMARY KEY,
    data     BLOB NOT NULL
);
";

/// Target uncompressed payload per chunk (~64 KiB). Small enough to keep
/// bounded parallel batches within a few MiB of RAM while giving plenty of
/// chunks for `rayon` work-stealing.
const TARGET_CHUNK_BYTES: usize = 64 * 1024;

/// Maximum number of chunks loaded into RAM per parallel batch (~2 MiB).
const CHUNK_BATCH_SIZE: usize = 32;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KindTag {
    Method = 0,
    Module = 1,
    Mdo = 2,
    Attribute = 3,
    TabularSection = 4,
    Form = 5,
    FormItem = 6,
    FormAttribute = 7,
}

impl KindTag {
    fn from_stored(kind: &str) -> Self {
        match kind {
            "module" => Self::Module,
            "mdo" => Self::Mdo,
            "attribute" => Self::Attribute,
            "tabular_section" => Self::TabularSection,
            "form" => Self::Form,
            "form_item" => Self::FormItem,
            "form_attribute" => Self::FormAttribute,
            _ => Self::Method,
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Method),
            1 => Some(Self::Module),
            2 => Some(Self::Mdo),
            3 => Some(Self::Attribute),
            4 => Some(Self::TabularSection),
            5 => Some(Self::Form),
            6 => Some(Self::FormItem),
            7 => Some(Self::FormAttribute),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Method => "method",
            Self::Module => "module",
            Self::Mdo => "mdo",
            Self::Attribute => "attribute",
            Self::TabularSection => "tabular_section",
            Self::Form => "form",
            Self::FormItem => "form_item",
            Self::FormAttribute => "form_attribute",
        }
    }
}

#[inline]
fn write_varint(buf: &mut Vec<u8>, mut value: usize) {
    while value >= 0x80 {
        buf.push(((value & 0x7F) as u8) | 0x80);
        value >>= 7;
    }
    buf.push(value as u8);
}

#[inline]
fn read_varint(bytes: &[u8], pos: &mut usize) -> anyhow::Result<usize> {
    let mut result = 0usize;
    let mut shift = 0u32;
    loop {
        let &byte = bytes.get(*pos).ok_or_else(|| anyhow::anyhow!("truncated resolve chunk"))?;
        *pos += 1;
        let low = (byte & 0x7F) as usize;
        if shift >= usize::BITS || (low << shift) >> shift != low {
            bail!("varint overflow in resolve chunk");
        }
        result |= low << shift;
        if byte & 0x80 == 0 {
            return Ok(result);
        }
        shift += 7;
    }
}

struct ChunkBuilder<'a> {
    insert_stmt: rusqlite::Statement<'a>,
    next_chunk_id: i64,
    chunk_buf: Vec<u8>,
    group_kind: Option<KindTag>,
    group_prefix: String,
    group_suffixes: Vec<u8>,
    group_count: usize,
}

impl<'a> ChunkBuilder<'a> {
    fn new(conn: &'a Connection) -> anyhow::Result<Self> {
        let insert_stmt = conn.prepare(
            "INSERT INTO resolve_chunks (chunk_id, data) VALUES (?1, ?2)
             ON CONFLICT(chunk_id) DO UPDATE SET data = excluded.data
             WHERE resolve_chunks.data IS NOT excluded.data",
        )?;
        Ok(Self {
            insert_stmt,
            next_chunk_id: 0,
            chunk_buf: Vec::with_capacity(TARGET_CHUNK_BYTES + 4096),
            group_kind: None,
            group_prefix: String::new(),
            group_suffixes: Vec::with_capacity(4096),
            group_count: 0,
        })
    }

    fn push(&mut self, kind: KindTag, id: &str) -> anyhow::Result<()> {
        let (prefix, suffix) = ide::split_resolve_prefix(id);
        let same_group = self.group_kind == Some(kind) && self.group_prefix == prefix;
        if !same_group {
            self.flush_group()?;
            self.group_kind = Some(kind);
            self.group_prefix.clear();
            self.group_prefix.push_str(prefix);
        }
        write_varint(&mut self.group_suffixes, suffix.len());
        self.group_suffixes.extend_from_slice(suffix.as_bytes());
        self.group_count += 1;

        // Split oversized single-prefix groups (e.g., thousands of items under one
        // prefix) so no chunk grows unboundedly.
        if self.chunk_buf.len() + self.group_suffixes.len() >= TARGET_CHUNK_BYTES {
            self.flush_group()?;
            self.flush_chunk()?;
        }
        Ok(())
    }

    fn flush_group(&mut self) -> anyhow::Result<()> {
        let Some(kind) = self.group_kind.take() else {
            return Ok(());
        };
        if self.group_count == 0 {
            return Ok(());
        }
        self.chunk_buf.push(kind as u8);
        write_varint(&mut self.chunk_buf, self.group_prefix.len());
        self.chunk_buf.extend_from_slice(self.group_prefix.as_bytes());
        write_varint(&mut self.chunk_buf, self.group_count);
        self.chunk_buf.extend_from_slice(&self.group_suffixes);

        self.group_suffixes.clear();
        self.group_count = 0;

        if self.chunk_buf.len() >= TARGET_CHUNK_BYTES {
            self.flush_chunk()?;
        }
        Ok(())
    }

    fn flush_chunk(&mut self) -> anyhow::Result<()> {
        if self.chunk_buf.is_empty() {
            return Ok(());
        }
        self.insert_stmt
            .execute(params![self.next_chunk_id, self.chunk_buf.as_slice()])
            .context("writing resolve chunk")?;
        self.next_chunk_id += 1;
        self.chunk_buf.clear();
        Ok(())
    }

    fn finish(mut self) -> anyhow::Result<i64> {
        self.flush_group()?;
        self.flush_chunk()?;
        Ok(self.next_chunk_id)
    }
}

/// Rebuild `resolve_chunks` in one streaming pass over `nodes` (covered by
/// `nodes_kind`), deduplicating synthesized `module/<scope>` ids against any
/// already-stored `module/...` rows so every chunk entry is globally unique.
pub(crate) fn rebuild_resolve_chunks(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(RESOLVE_CHUNKS_DDL).context("ensuring resolve_chunks table")?;

    // Collect any already-stored `module/...` ids via a PK range scan so
    // synthesized module ids derived from `method` rows never duplicate them.
    let mut stored_module_ids: FxHashSet<String> = FxHashSet::default();
    {
        let mut stmt =
            conn.prepare("SELECT id FROM nodes WHERE id >= 'module/' AND id < 'module0'")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id = row.get_ref(0)?.as_str()?;
            stored_module_ids.insert(id.to_owned());
        }
    }

    let mut builder = ChunkBuilder::new(conn)?;
    let mut synth_modules: Vec<String> = Vec::new();
    let mut module_buf = String::new();
    let mut last_module_buf = String::new();

    {
        // Ordered by `(kind, id)` so `nodes_kind` covers the scan with zero
        // sorting and every `(kind, prefix)` group is contiguous.
        let mut stmt = conn.prepare("SELECT id, kind FROM nodes ORDER BY kind, id")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id = row.get_ref(0)?.as_str()?;
            let kind_raw = row.get_ref(1)?.as_str()?;
            builder.push(KindTag::from_stored(kind_raw), id)?;

            if kind_raw == "method"
                && ide::write_module_id_of_method(id, &mut module_buf)
                && module_buf != last_module_buf
            {
                last_module_buf.clear();
                last_module_buf.push_str(&module_buf);
                if !stored_module_ids.contains(module_buf.as_str()) {
                    synth_modules.push(module_buf.clone());
                }
            }
        }
    }

    if !synth_modules.is_empty() {
        // Method ids from different scopes (e.g. `file/` vs `common/`) are already
        // mostly grouped, but sorting ensures strict deduplication and contiguous
        // prefixes even if two method forms ever mapped to one module id.
        synth_modules.sort_unstable();
        synth_modules.dedup();
        for module_id in &synth_modules {
            builder.push(KindTag::Module, module_id)?;
        }
    }

    // Regenerate every chunk, but avoid journaling identical payloads. The caller's
    // transaction covers replacement and removal, including an empty index.
    let end = builder.finish()?;
    conn.execute("DELETE FROM resolve_chunks WHERE chunk_id < 0 OR chunk_id >= ?1", [end])
        .context("removing obsolete resolve chunks")?;
    Ok(())
}

fn scan_chunk_into<'a>(
    bytes: &'a [u8],
    ranker: &mut ide::ResolveRanker,
    suffixes_buf: &mut Vec<&'a str>,
) -> anyhow::Result<()> {
    let mut pos = 0usize;
    while pos < bytes.len() {
        let kind_byte = bytes[pos];
        pos += 1;
        let kind = KindTag::from_byte(kind_byte)
            .ok_or_else(|| anyhow::anyhow!("invalid kind tag {kind_byte} in resolve chunk"))?
            .as_str();

        let prefix_len = read_varint(bytes, &mut pos)?;
        let prefix_end = pos.checked_add(prefix_len).ok_or_else(|| anyhow::anyhow!("overflow"))?;
        let prefix_slice =
            bytes.get(pos..prefix_end).ok_or_else(|| anyhow::anyhow!("truncated prefix"))?;
        let prefix =
            std::str::from_utf8(prefix_slice).context("invalid UTF-8 in resolve prefix")?;
        pos = prefix_end;

        let count = read_varint(bytes, &mut pos)?;
        let remaining = bytes.len().saturating_sub(pos);
        if count > remaining {
            bail!("resolve chunk suffix count {count} exceeds remaining {remaining} bytes");
        }
        suffixes_buf.clear();
        suffixes_buf.reserve(count);
        for _ in 0..count {
            let suffix_len = read_varint(bytes, &mut pos)?;
            let suffix_end =
                pos.checked_add(suffix_len).ok_or_else(|| anyhow::anyhow!("overflow"))?;
            let suffix_slice =
                bytes.get(pos..suffix_end).ok_or_else(|| anyhow::anyhow!("truncated suffix"))?;
            let suffix =
                std::str::from_utf8(suffix_slice).context("invalid UTF-8 in resolve suffix")?;
            pos = suffix_end;
            suffixes_buf.push(suffix);
        }

        ranker.push_prefix_group(prefix, kind, suffixes_buf.iter().copied());
    }
    Ok(())
}

/// Fast path for [`crate::graph_query::GraphDb::resolve`].
///
/// Returns `Ok(None)` when `resolve_chunks` is absent or empty (e.g. minimal
/// test databases without the auxiliary table, or an empty graph), letting the
/// caller fall back to scanning `nodes` directly.
pub(crate) fn resolve_from_chunks(
    conn: &Connection,
    query: &str,
    limit: usize,
) -> anyhow::Result<Option<ide::ResolveResult>> {
    let has_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'resolve_chunks')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(None);
    }
    let has_rows: bool =
        conn.query_row("SELECT EXISTS(SELECT 1 FROM resolve_chunks)", [], |row| row.get(0))?;
    if !has_rows {
        return Ok(None);
    }

    let mut final_ranker = ide::ResolveRanker::new(query, limit);
    let mut batch: Vec<Vec<u8>> = Vec::with_capacity(CHUNK_BATCH_SIZE);

    let mut stmt = conn.prepare_cached("SELECT data FROM resolve_chunks ORDER BY chunk_id")?;
    let mut rows = stmt.query([])?;

    let flush_batch =
        |batch: &mut Vec<Vec<u8>>, final_ranker: &mut ide::ResolveRanker| -> anyhow::Result<()> {
            if batch.is_empty() {
                return Ok(());
            }
            if batch.len() == 1 {
                let mut suffixes_buf = Vec::new();
                scan_chunk_into(&batch[0], final_ranker, &mut suffixes_buf)?;
            } else {
                let partials: Vec<anyhow::Result<ide::ResolveRanker>> = batch
                    .par_iter()
                    .map(|blob| {
                        let mut local = ide::ResolveRanker::new(query, limit);
                        let mut suffixes_buf = Vec::new();
                        scan_chunk_into(blob, &mut local, &mut suffixes_buf)?;
                        Ok(local)
                    })
                    .collect();
                for partial in partials {
                    final_ranker.merge_from(partial?);
                }
            }
            batch.clear();
            Ok(())
        };

    while let Some(row) = rows.next().context("scanning resolve_chunks")? {
        let blob: Vec<u8> = row.get(0).context("reading resolve_chunks blob")?;
        batch.push(blob);
        if batch.len() >= CHUNK_BATCH_SIZE {
            flush_batch(&mut batch, &mut final_ranker)?;
        }
    }
    flush_batch(&mut batch, &mut final_ranker)?;

    let (candidates, total) = final_ranker.finish();
    Ok(Some(ide::ResolveResult::new(query, candidates, total)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph_query::GraphDb;

    fn seed_nodes(conn: &Connection, entries: &[(&str, &str)]) {
        conn.execute_batch(
            "CREATE TABLE nodes (id TEXT PRIMARY KEY, kind TEXT NOT NULL) WITHOUT ROWID;
             CREATE INDEX nodes_kind ON nodes(kind);",
        )
        .unwrap();
        let mut stmt = conn.prepare("INSERT INTO nodes (id, kind) VALUES (?1, ?2)").unwrap();
        for &(id, kind) in entries {
            stmt.execute(params![id, kind]).unwrap();
        }
    }

    #[test]
    fn resolve_chunks_preserve_equal_blobs_and_repair_the_exact_range() {
        let mut conn = Connection::open_in_memory().unwrap();
        seed_nodes(&conn, &[]);
        conn.execute_batch(
            "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<12000)
            INSERT INTO nodes SELECT printf('method/common/M%d/Name%010d',i,i), 'method' FROM seq",
        )
        .unwrap();
        let snapshot = |db: &Connection| {
            db.prepare("SELECT chunk_id, data FROM resolve_chunks ORDER BY chunk_id")
                .unwrap()
                .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        rebuild_resolve_chunks(&conn).unwrap();
        let expected = snapshot(&conn);
        assert!(expected.len() > 3);
        let before = conn.total_changes();
        rebuild_resolve_chunks(&conn).unwrap();
        assert_eq!(conn.total_changes(), before);
        conn.execute_batch(
            "UPDATE resolve_chunks SET data=X'00' WHERE chunk_id=1;
            DELETE FROM resolve_chunks WHERE chunk_id=2;
            INSERT INTO resolve_chunks VALUES(-1,X'00'),(99999,X'00');",
        )
        .unwrap();
        let before = conn.total_changes();
        rebuild_resolve_chunks(&conn).unwrap();
        assert_eq!(conn.total_changes() - before, 4);
        assert_eq!(snapshot(&conn), expected);
        let tx = conn.transaction().unwrap();
        tx.execute("DELETE FROM nodes WHERE id <> 'method/common/M1/Name0000000001'", []).unwrap();
        rebuild_resolve_chunks(&tx).unwrap();
        assert_eq!(snapshot(&tx).len(), 1);
        tx.execute("DELETE FROM nodes", []).unwrap();
        rebuild_resolve_chunks(&tx).unwrap();
        assert!(snapshot(&tx).is_empty());
        tx.rollback().unwrap();
        assert_eq!(snapshot(&conn), expected);
    }

    #[test]
    fn resolve_chunks_matches_direct_nodes_scan_across_all_query_shapes() {
        let mut rows: Vec<(String, &'static str)> = vec![
            ("mdo/Catalog/Номенклатура".into(), "mdo"),
            ("mdo/CommonModule/Цены".into(), "mdo"),
            ("attribute/Catalog/Номенклатура/Артикул".into(), "attribute"),
            ("tabular_section/Catalog/Номенклатура/Штрихкоды".into(), "tabular_section"),
            ("form/Catalog/Номенклатура/ФормаЭлемента".into(), "form"),
            ("form_item/Catalog/Номенклатура/ФормаЭлемента/Наименование".into(), "form_item"),
            ("form_attribute/Catalog/Номенклатура/ФормаЭлемента/Объект".into(), "form_attribute"),
            ("method/common/Цены/ПолучитьЦену".into(), "method"),
            ("method/common/Цены/УстановитьЦену".into(), "method"),
            // Stored module node colliding with synthesized one from method/common/Цены/...
            ("module/common/Цены".into(), "module"),
            // Methods whose owning module is NOT stored (must be synthesized once)
            ("method/common/Настройки/Прочитать".into(), "method"),
            ("method/common/Настройки/Записать".into(), "method"),
            // File-module methods using `::` separator
            ("method/file/CommonModules/Прочее.bsl::Выполнить".into(), "method"),
            ("method/file/CommonModules/Прочее.bsl::Проверить".into(), "method"),
            // Bare id with no separator
            ("BareNode".into(), "mdo"),
        ];
        // Add enough rows to span multiple 64 KiB chunks and trigger rayon parallel path.
        for i in 0..3500 {
            rows.push((
                format!("form_item/Document/РеализацияТоваровУслуг/ФормаДокумента/ПолеНоменклатура_{i:04}"),
                "form_item",
            ));
        }

        let refs: Vec<(&str, &str)> = rows.iter().map(|(id, k)| (id.as_str(), *k)).collect();

        let direct_conn = Connection::open_in_memory().unwrap();
        seed_nodes(&direct_conn, &refs);
        let direct_db = GraphDb::from_connection(direct_conn);

        let chunked_conn = Connection::open_in_memory().unwrap();
        seed_nodes(&chunked_conn, &refs);
        rebuild_resolve_chunks(&chunked_conn).unwrap();
        let chunk_count: i64 = chunked_conn
            .query_row("SELECT COUNT(*) FROM resolve_chunks", [], |r| r.get(0))
            .unwrap();
        assert!(
            chunk_count >= 2,
            "expected multiple chunks to exercise parallel path, got {chunk_count}"
        );
        let chunked_db = GraphDb::from_connection(chunked_conn);

        for (query, limit) in [
            ("Номенклатура", 20),
            ("номенклатура", 5),
            ("ПолучитьЦену", 10),
            ("получитьцену", 10),
            ("Настройки", 10),
            ("module/common/настройки", 10),
            ("module/common/Цены", 10),
            ("Цены.ПолучитьЦену", 10),
            ("цены.получитьцену", 10),
            ("Справочник.Номенклатура", 10),
            ("Catalog.Номенклатура", 10),
            ("ОбщийМодуль.Цены", 10),
            ("method/file/CommonModules/Прочее.bsl::Выполнить", 10),
            ("Прочее.bsl", 10),
            ("ПолеНоменклатура", 15),
            ("ПолеНоменклатура", 0),
            ("BareNode", 10),
            ("barenode", 10),
            ("НесуществующийСимвол", 10),
        ] {
            let expected = direct_db.resolve(query, limit).unwrap();
            let actual = chunked_db.resolve(query, limit).unwrap();
            assert_eq!(actual, expected, "mismatch for query={query:?} limit={limit}");
        }
    }

    #[test]
    fn corrupt_resolve_chunk_returns_error() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(RESOLVE_CHUNKS_DDL).unwrap();
        conn.execute("INSERT INTO resolve_chunks (chunk_id, data) VALUES (0, X'FF')", []).unwrap();
        let err = resolve_from_chunks(&conn, "test", 10).unwrap_err();
        assert!(err.to_string().contains("invalid kind tag"), "unexpected error: {err}");

        // Huge suffix count on a truncated blob must return Err, never panic in Vec::reserve.
        let mut oversized = vec![0u8, 0u8];
        write_varint(&mut oversized, usize::MAX);
        let mut ranker = ide::ResolveRanker::new("x", 1);
        let err = scan_chunk_into(&oversized, &mut ranker, &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("exceeds remaining"), "unexpected error: {err}");
    }

    #[test]
    fn rebuild_resolve_chunks_reflects_incremental_node_mutations() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("graph.db");
        let mut writer = crate::graph_db::GraphDbWriter::create(&db_path).unwrap();
        writer.build_indexes_and_in_degree().unwrap();
        drop(writer);

        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO nodes (id, kind, name, qualified, addressable) VALUES ('method/common/Цены/СтарыйМетод', 'method', 'СтарыйМетод', 'Цены.СтарыйМетод', 1)",
            [],
        )
        .unwrap();
        rebuild_resolve_chunks(&conn).unwrap();

        let db = GraphDb::from_connection(conn);
        let before = db.resolve("СтарыйМетод", 10).unwrap();
        assert_eq!(before.candidates.len(), 1);
        assert_eq!(before.candidates[0].id, "method/common/Цены/СтарыйМетод");

        // Simulate incremental node replacement and rebuild `resolve_chunks`.
        let conn = db.sqlite_conn().unwrap();
        conn.execute("DELETE FROM nodes WHERE id = 'method/common/Цены/СтарыйМетод'", []).unwrap();
        conn.execute(
            "INSERT INTO nodes (id, kind, name, qualified, addressable) VALUES ('method/common/Цены/НовыйМетод', 'method', 'НовыйМетод', 'Цены.НовыйМетод', 1)",
            [],
        )
        .unwrap();
        rebuild_resolve_chunks(conn).unwrap();

        assert!(db.resolve("СтарыйМетод", 10).unwrap().candidates.is_empty());
        let after = db.resolve("НовыйМетод", 10).unwrap();
        assert_eq!(after.candidates.len(), 1);
        assert_eq!(after.candidates[0].id, "method/common/Цены/НовыйМетод");
    }
}
