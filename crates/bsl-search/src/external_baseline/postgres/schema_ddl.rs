use super::*;

impl PostgresBaselineAdapter {
    /// Gives a carrier the root column on schemas published before roots existed.
    ///
    /// `CONFIGURATION_ROOT_ID` is the empty string precisely so this backfill is free: every
    /// pre-root row belongs to the configuration, so the default is already its true value and
    /// not one row is rewritten.
    pub(super) fn add_root_id_column(&self, table: &str) -> String {
        format!(
            "ALTER TABLE {} ADD COLUMN IF NOT EXISTS root_id TEXT NOT NULL DEFAULT ''",
            self.table(table)
        )
    }

    /// The same backfill for a carrier that may not be there at all.
    ///
    /// `IF NOT EXISTS` in the plain form speaks about the COLUMN; the statement still fails on a
    /// missing table, and it runs inside the mandatory migration's transaction — so on a database
    /// without the `vector` extension the unguarded form would roll the whole migration back and
    /// leave a perfectly usable schema permanently unready. Deliberately not folded into
    /// `add_root_id_column`: a mandatory carrier that has gone missing must not be skipped in
    /// silence.
    pub(super) fn add_root_id_column_if_the_carrier_exists(&self, table: &str) -> String {
        let qualified = self.table(table);
        format!(
            "DO $$
             BEGIN
                 IF to_regclass('{qualified}') IS NULL THEN
                     RETURN;
                 END IF;
                 ALTER TABLE {qualified} ADD COLUMN IF NOT EXISTS root_id TEXT NOT NULL DEFAULT '';
             END $$"
        )
    }

    /// Brings every carrier of file identity to its rooted key, columns before keys.
    ///
    /// Driven from `ROOTED_CARRIER_KEYS` rather than written out, so a carrier added to the list
    /// is migrated by the same act that declares it. Order matters across the whole set, not
    /// within one carrier: the column has to exist before anything keys by it.
    pub(super) fn give_every_carrier_the_root_key(&self) -> Vec<String> {
        let mut statements = Vec::with_capacity(ROOTED_CARRIER_KEYS.len() * 2);
        for (table, _, obligation) in ROOTED_CARRIER_KEYS {
            statements.push(match obligation {
                CarrierObligation::Required => self.add_root_id_column(table),
                CarrierObligation::Optional => self.add_root_id_column_if_the_carrier_exists(table),
            });
        }
        for (table, columns, _) in ROOTED_CARRIER_KEYS {
            statements.push(self.enforce_primary_key(table, columns));
        }
        statements
    }

    /// Brings a carrier's primary key to `columns`, deciding by the catalog rather than by name.
    ///
    /// The name of a constraint guarantees nothing about its columns — a schema created before
    /// roots carries `..._pkey` over a two-part key — so the composition is read from
    /// `pg_constraint` and the rebuild happens only when it actually differs. That is what makes
    /// re-running the migration a no-op instead of a fresh lock on the largest tables.
    pub(super) fn enforce_primary_key(&self, table: &str, columns: &[&str]) -> String {
        let qualified = self.table(table);
        format!(
            "DO $$
             DECLARE
                 target_columns TEXT[] := {};
                 actual_columns TEXT[];
                 key_name TEXT;
                 relation OID := to_regclass('{qualified}');
             BEGIN
                 IF relation IS NULL THEN
                     RETURN;
                 END IF;
                 SELECT c.conname, array_agg(a.attname ORDER BY k.ord)
                   INTO key_name, actual_columns
                   FROM pg_constraint c
                   CROSS JOIN LATERAL unnest(c.conkey) WITH ORDINALITY AS k(attnum, ord)
                   JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum
                  WHERE c.conrelid = relation AND c.contype = 'p'
                  GROUP BY c.conname;
                 IF actual_columns IS DISTINCT FROM target_columns THEN
                     IF key_name IS NOT NULL THEN
                         EXECUTE format('ALTER TABLE {qualified} DROP CONSTRAINT %I', key_name);
                     END IF;
                     EXECUTE 'ALTER TABLE {qualified} ADD PRIMARY KEY {}';
                 END IF;
             END $$",
            sql_text_array(columns),
            sql_column_list(columns),
        )
    }

    /// Same decision for a secondary index, and for the same reason made explicit here.
    ///
    /// These indexes are declared with `CREATE INDEX IF NOT EXISTS` under a fixed name, so on a
    /// live database a re-declaration with new columns is skipped BY NAME and the index silently
    /// keeps its old composition. Nothing about the answers changes when that happens — only the
    /// cost of the query — which is why it would otherwise never be noticed.
    pub(super) fn enforce_index(&self, index: &str, table: &str, columns: &[&str]) -> String {
        let qualified = self.table(table);
        let index_name = format!("idx_{}_{index}", self.schema);
        let qualified_index = format!("{}.{index_name}", self.schema);
        format!(
            "DO $$
             DECLARE
                 target_columns TEXT[] := {};
                 actual_columns TEXT[];
                 relation OID := to_regclass('{qualified_index}');
             BEGIN
                 IF relation IS NOT NULL THEN
                     SELECT array_agg(a.attname ORDER BY k.ord)
                       INTO actual_columns
                       FROM pg_index i
                       CROSS JOIN LATERAL unnest(i.indkey) WITH ORDINALITY AS k(attnum, ord)
                       JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum
                      WHERE i.indexrelid = relation
                        AND i.indrelid = to_regclass('{qualified}');
                 END IF;
                 IF actual_columns IS DISTINCT FROM target_columns THEN
                     EXECUTE 'DROP INDEX IF EXISTS {qualified_index}';
                     EXECUTE 'CREATE INDEX {index_name} ON {qualified} {}';
                 END IF;
             END $$",
            sql_text_array(columns),
            sql_column_list(columns),
        )
    }

    /// Forbids deleting a snapshot that another snapshot still names as its parent.
    ///
    /// `NOT VALID` because a schema may already hold a row whose parent is gone: a validating
    /// add fails on it and would roll the whole migration back, while the unvalidated key still
    /// refuses every new dangling link and every delete of a live parent. Added by name only when
    /// absent, so re-running the migration takes no new lock on `snapshots`.
    pub(super) fn enforce_parent_link(&self) -> String {
        let qualified = self.table("snapshots");
        format!(
            "DO $$
             BEGIN
                 IF NOT EXISTS (
                     SELECT 1 FROM pg_constraint
                      WHERE conname = 'snapshots_parent_fk'
                        AND conrelid = to_regclass('{qualified}')
                 ) THEN
                     ALTER TABLE {qualified} ADD CONSTRAINT snapshots_parent_fk
                         FOREIGN KEY (parent_snapshot_id) REFERENCES {qualified}(id)
                         ON DELETE RESTRICT NOT VALID;
                 END IF;
             END $$"
        )
    }

    /// Whether this schema refuses to delete a snapshot that is still somebody's parent.
    ///
    /// Asked by the catalog rather than by the constraint's name: what compaction relies on is
    /// the behaviour — a self-referencing `RESTRICT` key on `parent_snapshot_id` — whoever
    /// created it.
    pub fn parent_link_enforced(&self) -> Result<bool, SearchError> {
        self.check_storage_readiness()?;
        let mut client = self.connect()?;
        Ok(client
            .query_one(
                "SELECT EXISTS (
                     SELECT 1 FROM pg_constraint c
                     JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = c.conkey[1]
                     WHERE c.conrelid = to_regclass($1)
                       AND c.contype = 'f'
                       AND c.confrelid = c.conrelid
                       AND c.confdeltype = 'r'
                       AND cardinality(c.conkey) = 1
                       AND a.attname = 'parent_snapshot_id'
                 )",
                &[&self.table("snapshots")],
            )?
            .get(0))
    }

    pub(super) fn ensure_schema_statements(&self) -> Vec<String> {
        // One statement per carrier operation, never one script holding them all: the gate that
        // answers for a carrier picks its statements out by the carrier's own name, and a single
        // string naming all four satisfies every carrier's check with some other carrier's text.
        let mut statements = vec![
            format!("CREATE SCHEMA IF NOT EXISTS {}", self.schema),
            format!(
                "CREATE TABLE IF NOT EXISTS {} (
                    setting TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                )",
                self.table(SCHEMA_METADATA_TABLE)
            ),
            format!(
                "CREATE TABLE IF NOT EXISTS {} (
                    id TEXT PRIMARY KEY,
                    corpus TEXT NOT NULL,
                    fingerprint TEXT NULL,
                    parent_snapshot_id TEXT NULL,
                    branch TEXT NULL,
                    commit_sha TEXT NULL,
                    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
                )",
                self.table("snapshots")
            ),
            format!(
                "ALTER TABLE {} ADD COLUMN IF NOT EXISTS fingerprint TEXT NULL",
                self.table("snapshots")
            ),
            format!(
                "ALTER TABLE {} ADD COLUMN IF NOT EXISTS parent_snapshot_id TEXT NULL",
                self.table("snapshots")
            ),
            self.enforce_parent_link(),
            format!(
                "CREATE TABLE IF NOT EXISTS {} (
                    content_hash TEXT PRIMARY KEY,
                    text TEXT NOT NULL
                )",
                self.table("content_objects")
            ),
            format!(
                "CREATE TABLE IF NOT EXISTS {} (
                    embedding_key TEXT NOT NULL,
                    model_id TEXT NOT NULL,
                    dimension INTEGER NOT NULL,
                    embedding BYTEA NOT NULL,
                    PRIMARY KEY (embedding_key, model_id, dimension)
                )",
                self.table("semantic_embeddings")
            ),
            format!(
                "CREATE TABLE IF NOT EXISTS {} (
                    id TEXT PRIMARY KEY,
                    collection TEXT NOT NULL,
                    file_fingerprint TEXT NOT NULL,
                    document_count INTEGER NOT NULL
                )",
                self.table("file_objects")
            ),
            format!(
                "CREATE TABLE IF NOT EXISTS {} (
                    file_object_id TEXT NOT NULL REFERENCES {}(id) ON DELETE CASCADE,
                    ordinal INTEGER NOT NULL,
                    symbol_name TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    line_start INTEGER NOT NULL,
                    line_end INTEGER NOT NULL,
                    content_hash TEXT NOT NULL REFERENCES {}(content_hash) ON DELETE RESTRICT,
                    graph_context TEXT,
                    PRIMARY KEY (file_object_id, ordinal)
                )",
                self.table("file_object_items"),
                self.table("file_objects"),
                self.table("content_objects")
            ),
            // Idempotent column add for central databases created before
            // graph-enriched embeddings; pre-existing rows keep NULL (no context,
            // matching their pre-enrichment embeddings).
            format!(
                "ALTER TABLE {} ADD COLUMN IF NOT EXISTS graph_context TEXT",
                self.table("file_object_items")
            ),
            format!(
                "CREATE TABLE IF NOT EXISTS {} (
                    snapshot_id TEXT NOT NULL REFERENCES {}(id) ON DELETE CASCADE,
                    collection TEXT NOT NULL,
                    root_id TEXT NOT NULL DEFAULT '',
                    path TEXT NOT NULL,
                    file_fingerprint TEXT NOT NULL,
                    document_count INTEGER NOT NULL,
                    file_object_id TEXT NOT NULL REFERENCES {}(id) ON DELETE RESTRICT,
                    PRIMARY KEY (snapshot_id, collection, root_id, path)
                )",
                self.table("snapshot_files"),
                self.table("snapshots"),
                self.table("file_objects")
            ),
            format!(
                "CREATE TABLE IF NOT EXISTS {} (
                    snapshot_id TEXT NOT NULL REFERENCES {}(id) ON DELETE CASCADE,
                    collection TEXT NOT NULL,
                    root_id TEXT NOT NULL DEFAULT '',
                    path TEXT NOT NULL,
                    PRIMARY KEY (snapshot_id, collection, root_id, path)
                )",
                self.table("snapshot_deletions"),
                self.table("snapshots"),
            ),
            format!(
                "CREATE TABLE IF NOT EXISTS {} (
                    snapshot_id TEXT NOT NULL REFERENCES {}(id) ON DELETE CASCADE,
                    collection TEXT NOT NULL,
                    root_id TEXT NOT NULL DEFAULT '',
                    path TEXT NOT NULL,
                    ordinal INTEGER NOT NULL,
                    symbol_name TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    line_start INTEGER NOT NULL,
                    line_end INTEGER NOT NULL,
                    text TEXT NOT NULL,
                    tsv TSVECTOR NOT NULL,
                    PRIMARY KEY (snapshot_id, collection, root_id, path, ordinal)
                )",
                self.table("serving_lexical"),
                self.table("snapshots"),
            ),
            format!(
                "CREATE TABLE IF NOT EXISTS {} (
                    corpus TEXT NOT NULL,
                    branch TEXT NOT NULL,
                    snapshot_id TEXT NOT NULL REFERENCES {}(id) ON DELETE CASCADE,
                    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                    PRIMARY KEY (corpus, branch)
                )",
                self.table("snapshot_heads"),
                self.table("snapshots"),
            ),
        ];
        // Между таблицами и индексами: индексы тоже ключуются корнем, поэтому колонка обязана
        // существовать раньше них, а не только раньше первичных ключей.
        statements.extend(self.give_every_carrier_the_root_key());
        statements.extend([
            format!(
                "CREATE INDEX IF NOT EXISTS idx_{}_snapshots_corpus_created_at
                 ON {} (corpus, created_at DESC)",
                self.schema,
                self.table("snapshots")
            ),
            format!(
                "CREATE INDEX IF NOT EXISTS idx_{}_snapshots_branch_commit
                 ON {} (corpus, branch, commit_sha, created_at DESC)",
                self.schema,
                self.table("snapshots")
            ),
            self.enforce_index(
                "snapshot_files_snapshot_path",
                "snapshot_files",
                &["snapshot_id", "collection", "root_id", "path"],
            ),
            format!(
                "CREATE INDEX IF NOT EXISTS idx_{}_snapshot_files_object
                 ON {} (file_object_id)",
                self.schema,
                self.table("snapshot_files")
            ),
            self.enforce_index(
                "snapshot_deletions_snapshot_path",
                "snapshot_deletions",
                &["snapshot_id", "collection", "root_id", "path"],
            ),
            format!(
                "CREATE INDEX IF NOT EXISTS idx_{}_serving_lexical_tsv
                 ON {} USING GIN (tsv)",
                self.schema,
                self.table("serving_lexical")
            ),
            format!(
                "CREATE INDEX IF NOT EXISTS idx_{}_serving_lexical_snapshot_id
                 ON {} (snapshot_id)",
                self.schema,
                self.table("serving_lexical")
            ),
            format!(
                "CREATE INDEX IF NOT EXISTS idx_{}_file_objects_fingerprint
                 ON {} (collection, file_fingerprint)",
                self.schema,
                self.table("file_objects")
            ),
            format!(
                "CREATE INDEX IF NOT EXISTS idx_{}_file_object_items_object
                 ON {} (file_object_id, ordinal)",
                self.schema,
                self.table("file_object_items")
            ),
            format!(
                "CREATE INDEX IF NOT EXISTS idx_{}_semantic_embeddings_model_dim
                 ON {} (model_id, dimension)",
                self.schema,
                self.table("semantic_embeddings")
            ),
        ]);
        statements
    }

    pub(super) fn pgvector_schema_statements(&self) -> Vec<String> {
        vec![
            "CREATE EXTENSION IF NOT EXISTS vector".to_owned(),
            format!(
                "CREATE TABLE IF NOT EXISTS {} (
                    snapshot_id TEXT NOT NULL REFERENCES {}(id) ON DELETE CASCADE,
                    collection TEXT NOT NULL,
                    root_id TEXT NOT NULL DEFAULT '',
                    path TEXT NOT NULL,
                    ordinal INTEGER NOT NULL,
                    symbol_name TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    line_start INTEGER NOT NULL,
                    line_end INTEGER NOT NULL,
                    model_id TEXT NOT NULL,
                    dimension INTEGER NOT NULL,
                    embedding vector NOT NULL,
                    PRIMARY KEY (snapshot_id, model_id, collection, root_id, path, ordinal)
                )",
                self.table("serving_semantic"),
                self.table("snapshots"),
            ),
            format!(
                "CREATE INDEX IF NOT EXISTS idx_{}_serving_semantic_snapshot_model
                 ON {} (snapshot_id, model_id)",
                self.schema,
                self.table("serving_semantic")
            ),
        ]
    }
}
