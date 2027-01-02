use super::*;

/// The two identity rows exactly as the metadata table currently holds them.
///
/// `None` on a field means the row is absent. Distinguishing "absent" from "present but
/// unparsable" is the whole point: the general-purpose reader collapses both into `None`, and
/// admin must refuse an incomplete pair instead of treating it as an unset identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct MetadataIdentity {
    pub(super) model: Option<String>,
    pub(super) dimension: Option<String>,
}

/// The embedding identity `admin migrate` may build an index for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AdminIdentity {
    /// Metadata holds a complete, consistent pair (config, if given, matched it).
    Known { dimension: i32 },
    /// No identity anywhere; documented config alone decides whether a claim is made.
    Absent,
}

/// What the catalog says about the object carrying the managed index name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HnswIndexState {
    /// No object with the managed name.
    Absent,
    /// An index of this table with exactly the managed definition, valid and ready.
    Matching,
    /// An index of this table whose definition is not the managed one.
    WrongDefinition,
    /// An index of this table left invalid or not ready by an interrupted build.
    InvalidResidue,
    /// The name belongs to another table, another object kind, or another schema's object.
    NameTakenByForeignObject,
}

/// Strictly reads the identity out of metadata + explicitly documented config.
///
/// Metadata is the source of truth and the config only has to agree with it. Nothing is
/// guessed: an incomplete pair, an empty model or a dimension that is not a positive integer is
/// a refusal, not an invitation to infer the missing half.
pub(super) fn resolve_admin_identity(
    metadata: MetadataIdentity,
    configured_model: Option<&str>,
    configured_dimension: Option<usize>,
) -> Result<AdminIdentity, SearchError> {
    if let Some(model) = configured_model {
        if model.trim().is_empty() {
            return Err(SearchError::ExternalBaseline(
                "embedding_identity_invalid: configured embedding model is empty".to_owned(),
            ));
        }
    }
    if let Some(dimension) = configured_dimension {
        if dimension < 1 || dimension > i32::MAX as usize {
            return Err(SearchError::ExternalBaseline(format!(
                "embedding_identity_invalid: configured embedding dimension {dimension} is not in \
                 1..={}",
                i32::MAX
            )));
        }
    }

    let (model, dimension) = match (metadata.model, metadata.dimension) {
        (None, None) => return Ok(AdminIdentity::Absent),
        (Some(_), None) | (None, Some(_)) => {
            return Err(SearchError::ExternalBaseline(
                "embedding_identity_incomplete: metadata holds only one half of the embedding \
                 identity"
                    .to_owned(),
            ))
        }
        (Some(model), Some(dimension)) => (model, dimension),
    };
    let model = model.trim().to_owned();
    if model.is_empty() {
        return Err(SearchError::ExternalBaseline(
            "embedding_identity_invalid: recorded embedding model is empty".to_owned(),
        ));
    }
    let dimension_text = dimension.trim();
    let dimension = dimension_text.parse::<i64>().map_err(|_| {
        SearchError::ExternalBaseline(format!(
            "embedding_identity_invalid: recorded embedding dimension '{dimension_text}' is not an \
             integer"
        ))
    })?;
    if dimension < 1 || dimension > i32::MAX as i64 {
        return Err(SearchError::ExternalBaseline(format!(
            "embedding_identity_invalid: recorded embedding dimension {dimension} is not in \
             1..={}",
            i32::MAX
        )));
    }
    if let Some(configured) = configured_model {
        if configured.trim() != model {
            return Err(SearchError::ExternalBaseline(format!(
                "semantic_hnsw_identity_mismatch: schema records model '{model}' but the config \
                 asks for '{}'",
                configured.trim()
            )));
        }
    }
    if let Some(configured) = configured_dimension {
        if configured as i64 != dimension {
            return Err(SearchError::ExternalBaseline(format!(
                "semantic_hnsw_identity_mismatch: schema records dimension {dimension} but the \
                 config asks for {configured}"
            )));
        }
    }
    Ok(AdminIdentity::Known { dimension: dimension as i32 })
}

/// A SQL expression normalised for comparison with another spelling of the same thing.
///
/// The catalog's pretty-printer is free to add or drop parentheses and whitespace between the
/// text we sent and the text it shows back. Comparing either literally would report a correct
/// index as wrong; comparing the meaning is what the definition check actually asks.
pub(super) fn normalize_sql_expression(expression: &str) -> String {
    expression
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '(' && *ch != ')')
        .collect::<String>()
        .to_ascii_lowercase()
}

/// An ANN-DDL failure with the phase and the SQLSTATE the server reported.
///
/// Not handed to the tolerant optional-DDL loop: a requested index that could not be built is an
/// admin failure, and the phase is what tells the operator which statement to look at.
pub(super) fn semantic_hnsw_build_error(phase: &str, error: postgres::Error) -> SearchError {
    let state = error.as_db_error().map(|db| db.code().code()).unwrap_or("unknown");
    SearchError::ExternalBaseline(format!("semantic_hnsw_build_failed: {phase}: {state}: {error}"))
}

impl PostgresBaselineAdapter {
    /// Structure only, ANN according to the default mode.
    ///
    /// Kept for the many existing callers that just need a ready schema. Before the first
    /// semantic publish there is no embedding identity, so this stays the cheap idempotent
    /// migration: no index is built until an identity exists.
    pub fn migrate_storage(&self) -> Result<(), SearchError> {
        self.migrate_storage_with(SemanticHnswOptions::default()).map(|_| ())
    }

    /// Brings the schema to the current version and applies the requested ANN mode.
    pub fn migrate_storage_with(
        &self,
        options: SemanticHnswOptions<'_>,
    ) -> Result<SemanticHnswReport, SearchError> {
        self.ensure_index_names_survive_the_identifier_limit()?;

        // One dedicated, unpinned session for every admin phase. `CREATE INDEX CONCURRENTLY`
        // cannot run inside a transaction block, and the session lock must not be handed back to
        // the pool together with any GUC the phases set.
        let mut client = self.admin_client()?;
        // Bounded wait, not a cancellation: the DDL gives up and the operator retries; a foreign
        // transaction holding the table is never terminated on our behalf.
        client.batch_execute("SET lock_timeout = '2s'")?;
        // The same key the structural transaction takes. Held for the whole admin phase.
        client.execute("SELECT pg_advisory_lock(hashtext($1))", &[&self.schema])?;

        let identity = self.resolve_admin_identity_before_migrating(&mut client, options)?;
        // The mandatory transaction runs on this very session: the advisory key it takes again
        // belongs to this session, so it does not wait on itself.
        self.migrate_structure(&mut client, &self.ensure_schema_statements())?;

        match options.mode {
            SemanticHnswMode::Off => self.drop_semantic_hnsw(&mut client),
            SemanticHnswMode::On => self.apply_semantic_hnsw(&mut client, options, identity),
        }
    }

    /// The admin connection configuration, bounded like the pool's.
    ///
    /// Without this timeout a blackholed host would leave `admin migrate` waiting on the
    /// kernel's TCP budget, while every pooled caller already had a bound.
    pub(super) fn admin_pg_config(&self) -> Result<postgres::Config, SearchError> {
        let mut pg_config: postgres::Config =
            self.config.connection.parse().map_err(|err: postgres::Error| {
                SearchError::ExternalBaseline(format!("invalid connection string: {err}"))
            })?;
        pg_config.connect_timeout(connection_timeout(&pg_config));
        Ok(pg_config)
    }

    /// An admin connection that never goes back to the pool.
    pub(super) fn admin_client(&self) -> Result<postgres::Client, SearchError> {
        self.admin_pg_config()?.connect(NoTls).map_err(|err| {
            SearchError::named(
                pool_connection_reason_code(&err.to_string()),
                format!("failed to open an admin connection: {err}"),
            )
        })
    }

    /// Identity is only needed by `on`: `off` must work even with a config that conflicts with
    /// metadata, or the rollback could be locked out by the very state it is meant to undo.
    pub(super) fn resolve_admin_identity_before_migrating(
        &self,
        client: &mut postgres::Client,
        options: SemanticHnswOptions<'_>,
    ) -> Result<Option<AdminIdentity>, SearchError> {
        if options.mode == SemanticHnswMode::Off {
            return Ok(None);
        }
        let metadata = if self.storage_table_exists(client, SCHEMA_METADATA_TABLE)? {
            // Preliminary refusal only: the authoritative forward-only decision is the guard
            // inside the migration transaction. Reading the identity first keeps "a newer
            // schema" from being reported as an identity conflict.
            self.refuse_a_newer_schema_before_migrating(client)?;
            self.read_metadata_identity(client)?
        } else {
            MetadataIdentity::default()
        };
        Ok(Some(resolve_admin_identity(
            metadata,
            options.configured_model,
            options.configured_dimension,
        )?))
    }

    pub(super) fn refuse_a_newer_schema_before_migrating(
        &self,
        client: &mut postgres::Client,
    ) -> Result<(), SearchError> {
        let row = client.query_opt(
            &format!(
                "SELECT value::INTEGER FROM {} WHERE setting = 'schema_version'",
                self.table(SCHEMA_METADATA_TABLE)
            ),
            &[],
        )?;
        let Some(version) = row.map(|row| row.get::<_, i32>(0)) else {
            return Ok(());
        };
        if version <= crate::error::SCHEMA_VERSION_CURRENT {
            return Ok(());
        }
        Err(SearchError::SchemaVersionMismatch {
            expected: crate::error::SCHEMA_VERSION_CURRENT,
            actual: Some(version),
            schema: self.schema.clone(),
        })
    }

    pub(super) fn read_metadata_identity(
        &self,
        client: &mut postgres::Client,
    ) -> Result<MetadataIdentity, SearchError> {
        let rows = client.query(
            &format!(
                "SELECT setting, value FROM {} WHERE setting = ANY($1)",
                self.table(SCHEMA_METADATA_TABLE)
            ),
            &[&&[EMBEDDING_MODEL_SETTING, EMBEDDING_DIMENSION_SETTING][..]],
        )?;
        let mut identity = MetadataIdentity::default();
        for row in rows {
            let setting: String = row.get(0);
            let value: String = row.get(1);
            match setting.as_str() {
                EMBEDDING_MODEL_SETTING => identity.model = Some(value),
                EMBEDDING_DIMENSION_SETTING => identity.dimension = Some(value),
                _ => {}
            }
        }
        Ok(identity)
    }

    /// The `on` half: claim identity if needed, then build or keep the managed index.
    pub(super) fn apply_semantic_hnsw(
        &self,
        client: &mut postgres::Client,
        options: SemanticHnswOptions<'_>,
        identity: Option<AdminIdentity>,
    ) -> Result<SemanticHnswReport, SearchError> {
        let mut identity = identity.unwrap_or(AdminIdentity::Absent);
        if identity == AdminIdentity::Absent {
            // A complete documented pair is a claim, made only after the metadata table exists
            // and before any index work. An incomplete pair is not extended by guessing.
            if let (Some(model), Some(dimension)) =
                (options.configured_model, options.configured_dimension)
            {
                // The same trim the resolver compared with: writing the raw config would record
                // a name the publisher's exact comparison then refuses.
                self.ensure_embedding_identity_in(client, model.trim(), dimension)?;
                identity = AdminIdentity::Known { dimension: dimension as i32 };
            }
        }

        if !self.apply_pgvector_schema(client)?
            || !self.storage_table_exists(client, "serving_semantic")?
        {
            return self.semantic_hnsw_report(client, SemanticHnswOutcome::SkippedNoVector);
        }

        let AdminIdentity::Known { dimension } = identity else {
            return self.semantic_hnsw_report(client, SemanticHnswOutcome::ExactOnlyNoIdentity);
        };

        if dimension > SEMANTIC_HNSW_MAX_DIMENSION {
            self.drop_a_managed_semantic_index(client)?;
            return self.semantic_hnsw_report(
                client,
                SemanticHnswOutcome::ExactOnlyDimension { dimension },
            );
        }

        // One refusal before the build, rather than an invalid index afterwards: a row whose
        // stored width disagrees with its own `dimension` column cannot be indexed under that
        // partial predicate, and repairing data is not this command's job.
        let mismatched: i64 = client
            .query_one(
                &format!(
                    "SELECT count(*) FROM {} WHERE dimension = $1 AND vector_dims(embedding) <> $1",
                    self.table("serving_semantic")
                ),
                &[&dimension],
            )?
            .get(0);
        if mismatched > 0 {
            return Err(SearchError::ExternalBaseline(format!(
                "semantic_hnsw_data_mismatch: {mismatched} rows claim dimension {dimension} but \
                 hold a different vector width; fix the rows before building the index"
            )));
        }

        let state = self.semantic_hnsw_index_state(client, Some(dimension))?;
        let mut build_elapsed = Duration::ZERO;
        match state {
            HnswIndexState::Matching => {}
            HnswIndexState::NameTakenByForeignObject => {
                return Err(self.semantic_hnsw_index_conflict("build requested"))
            }
            HnswIndexState::Absent
            | HnswIndexState::WrongDefinition
            | HnswIndexState::InvalidResidue => {
                if state != HnswIndexState::Absent {
                    self.drop_semantic_hnsw_index(client, "drop stale index")?;
                }
                build_elapsed = self.create_semantic_hnsw_index(client, dimension)?;
            }
        }

        // `IF NOT EXISTS` alone would call an invalid or foreign index a success; the catalog
        // check after the build is what actually proves the index serves this table.
        let verified = self.semantic_hnsw_index_state(client, Some(dimension))?;
        if verified != HnswIndexState::Matching {
            return Err(SearchError::ExternalBaseline(format!(
                "semantic_hnsw_build_failed: catalog after create reports {verified:?} instead of a \
                 valid managed index"
            )));
        }
        client
            .batch_execute(&format!("ANALYZE {}", self.table("serving_semantic")))
            .map_err(|error| semantic_hnsw_build_error("analyze", error))?;
        self.semantic_hnsw_report(
            client,
            SemanticHnswOutcome::IndexReady {
                index: self.semantic_hnsw_index_name(),
                dimension,
                build_elapsed,
            },
        )
    }

    /// Removes the managed index when the identity names a dimension HNSW cannot serve.
    pub(super) fn drop_a_managed_semantic_index(
        &self,
        client: &mut postgres::Client,
    ) -> Result<(), SearchError> {
        match self.semantic_hnsw_index_state(client, None)? {
            HnswIndexState::Absent => Ok(()),
            HnswIndexState::NameTakenByForeignObject => {
                Err(self.semantic_hnsw_index_conflict("dimension above the HNSW limit"))
            }
            _ => self.drop_semantic_hnsw_index(client, "drop managed index"),
        }
    }

    /// The `off` half: identity-independent, drops only the index this build manages.
    pub(super) fn drop_semantic_hnsw(
        &self,
        client: &mut postgres::Client,
    ) -> Result<SemanticHnswReport, SearchError> {
        let dropped = match self.semantic_hnsw_index_state(client, None)? {
            HnswIndexState::Absent => false,
            HnswIndexState::NameTakenByForeignObject => {
                return Err(self.semantic_hnsw_index_conflict("off requested"))
            }
            _ => {
                self.drop_semantic_hnsw_index(client, "drop index")?;
                true
            }
        };
        Ok(SemanticHnswReport {
            outcome: SemanticHnswOutcome::Off { dropped, index: self.semantic_hnsw_index_name() },
            maintenance_work_mem: None,
            max_parallel_maintenance_workers: None,
        })
    }

    /// The optional half stays outside and stays tolerant: a database without the `vector`
    /// extension is fully usable for everything but semantic serving, which refuses by name.
    ///
    /// Returns whether semantic serving is available at all — the caller turns `false` into an
    /// explicit `SkippedNoVector` instead of pretending an index was applied.
    pub(super) fn apply_pgvector_schema(
        &self,
        client: &mut postgres::Client,
    ) -> Result<bool, SearchError> {
        for statement in self.pgvector_schema_statements() {
            if let Err(e) = client.batch_execute(&statement) {
                let concurrent_extension_install = statement
                    == "CREATE EXTENSION IF NOT EXISTS vector"
                    && e.as_db_error().is_some_and(|error| {
                        error.code().code() == "23505"
                            && error.constraint() == Some("pg_extension_name_index")
                    });
                if concurrent_extension_install {
                    // Two independent workspace schemas can migrate concurrently in one
                    // database. `IF NOT EXISTS` can still lose the unique-index race while
                    // both sessions install this database-wide extension. The winner has
                    // installed it; continue with this schema's serving table and index.
                    continue;
                }
                tracing::warn!("pgvector DDL skipped (semantic serving will be unavailable): {e}");
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn semantic_hnsw_report(
        &self,
        client: &mut postgres::Client,
        outcome: SemanticHnswOutcome,
    ) -> Result<SemanticHnswReport, SearchError> {
        let show = |client: &mut postgres::Client, setting: &str| -> Option<String> {
            client
                .query_opt(&format!("SHOW {setting}"), &[])
                .ok()
                .flatten()
                .map(|row| row.get::<_, String>(0))
        };
        Ok(SemanticHnswReport {
            outcome,
            maintenance_work_mem: show(client, "maintenance_work_mem"),
            max_parallel_maintenance_workers: show(client, "max_parallel_maintenance_workers"),
        })
    }

    pub(super) fn semantic_hnsw_index_name(&self) -> String {
        // `CREATE INDEX` writes the name unquoted, so the server stores it folded to lower case
        // and cut at 63 bytes. A catalog lookup has to ask for exactly that stored name: a
        // longer or differently-cased literal matches nothing, and then `on` builds the same
        // index twice (42P07) while `off` reports a missing index and leaves it in place.
        truncate_identifier(
            &format!("idx_{}_serving_semantic_hnsw", self.schema).to_ascii_lowercase(),
            POSTGRES_IDENTIFIER_LIMIT,
        )
    }

    /// The one managed index, with the dimension as a literal.
    ///
    /// A bind parameter would be unknown at plan time, so the partial predicate could not match
    /// this index for a generic plan; `vector(<D>)` has to name the same width on both sides.
    pub(super) fn semantic_hnsw_ddl(&self, dimension: i32) -> String {
        format!(
            "CREATE INDEX CONCURRENTLY {} ON {} USING hnsw \
             ((embedding::vector({dimension})) vector_cosine_ops) WHERE dimension = {dimension}",
            self.semantic_hnsw_index_name(),
            self.table("serving_semantic"),
        )
    }

    /// Answers from the catalog what the object with the managed name is.
    ///
    /// `expected_dimension = None` answers only affiliation — used by `off`, which must drop the
    /// index of this table whatever its definition. `Some(D)` additionally compares the
    /// definition with the one this build writes.
    pub(super) fn semantic_hnsw_index_state(
        &self,
        client: &mut postgres::Client,
        expected_dimension: Option<i32>,
    ) -> Result<HnswIndexState, SearchError> {
        let row = client.query_opt(
            "SELECT c.relkind::TEXT,
                    i.indrelid = to_regclass($3) AS on_target,
                    am.amname::TEXT,
                    opc.opcname::TEXT,
                    i.indisvalid,
                    i.indisready,
                    i.indnkeyatts,
                    pg_get_expr(i.indexprs, i.indrelid),
                    pg_get_expr(i.indpred, i.indrelid)
               FROM pg_class c
               JOIN pg_namespace n ON n.oid = c.relnamespace
               LEFT JOIN pg_index i ON i.indexrelid = c.oid
               LEFT JOIN pg_am am ON am.oid = c.relam
               LEFT JOIN pg_opclass opc ON opc.oid = i.indclass[0]
              WHERE n.nspname = $1 AND c.relname = $2",
            &[&self.schema, &self.semantic_hnsw_index_name(), &self.table("serving_semantic")],
        )?;
        let Some(row) = row else {
            return Ok(HnswIndexState::Absent);
        };
        let relkind: String = row.get(0);
        if relkind != "i" || row.get::<_, Option<bool>>(1) != Some(true) {
            return Ok(HnswIndexState::NameTakenByForeignObject);
        }

        let Some(dimension) = expected_dimension else {
            return Ok(HnswIndexState::Matching);
        };

        let am: Option<String> = row.get(2);
        let opclass: Option<String> = row.get(3);
        let key_count: Option<i16> = row.get(6);
        let expression: Option<String> = row.get(7);
        let predicate: Option<String> = row.get(8);
        if am.as_deref() != Some("hnsw")
            || opclass.as_deref() != Some("vector_cosine_ops")
            || key_count != Some(1)
        {
            return Ok(HnswIndexState::WrongDefinition);
        }
        let expected_expression =
            normalize_sql_expression(&format!("embedding::vector({dimension})"));
        let expected_predicate = normalize_sql_expression(&format!("dimension = {dimension}"));
        if expression.as_deref().map(normalize_sql_expression).as_deref()
            != Some(expected_expression.as_str())
            || predicate.as_deref().map(normalize_sql_expression).as_deref()
                != Some(expected_predicate.as_str())
        {
            return Ok(HnswIndexState::WrongDefinition);
        }
        if !row.get::<_, bool>(4) || !row.get::<_, bool>(5) {
            return Ok(HnswIndexState::InvalidResidue);
        }
        Ok(HnswIndexState::Matching)
    }

    pub(super) fn create_semantic_hnsw_index(
        &self,
        client: &mut postgres::Client,
        dimension: i32,
    ) -> Result<Duration, SearchError> {
        let started = Instant::now();
        client
            .batch_execute(&self.semantic_hnsw_ddl(dimension))
            .map_err(|error| semantic_hnsw_build_error("create index", error))?;
        Ok(started.elapsed())
    }

    pub(super) fn drop_semantic_hnsw_index(
        &self,
        client: &mut postgres::Client,
        phase: &str,
    ) -> Result<(), SearchError> {
        client
            .batch_execute(&format!(
                "DROP INDEX CONCURRENTLY IF EXISTS {}.{}",
                self.schema,
                self.semantic_hnsw_index_name()
            ))
            .map_err(|error| semantic_hnsw_build_error(phase, error))
    }

    pub(super) fn semantic_hnsw_index_conflict(&self, phase: &str) -> SearchError {
        SearchError::ExternalBaseline(format!(
            "semantic_hnsw_index_conflict: '{}.{}' is taken by an object that is not the managed \
             index of {}.serving_semantic ({phase}); refusing to drop it",
            self.schema,
            self.semantic_hnsw_index_name(),
            self.schema
        ))
    }

    /// Forward-only, enforced inside the migration's own transaction and under the row lock.
    ///
    /// An older build's migrator would otherwise stamp its own version over a newer schema AND
    /// rebuild the keys to its own shape, undoing the barrier that keeps consumers off a schema
    /// they cannot read.
    ///
    /// Read inside the transaction, after the advisory lock that serializes migrators: outside
    /// it this is check-then-act — two migrators of different versions both read the old number,
    /// and the older one commits last and wins.
    ///
    /// Asked only where there is somewhere to ask: on an empty schema this very migration is
    /// what creates the metadata table.
    pub(super) fn refuse_to_move_a_newer_schema_backwards(
        &self,
        tx: &mut Transaction<'_>,
    ) -> Result<(), SearchError> {
        if !self.storage_table_exists(tx, SCHEMA_METADATA_TABLE)? {
            return Ok(());
        }
        let row = tx.query_opt(
            &format!(
                "SELECT value::INTEGER FROM {} WHERE setting = 'schema_version'",
                self.table(SCHEMA_METADATA_TABLE)
            ),
            &[],
        )?;
        let Some(version) = row.map(|row| row.get::<_, i32>(0)) else {
            return Ok(());
        };
        if version <= crate::error::SCHEMA_VERSION_CURRENT {
            return Ok(());
        }
        Err(SearchError::SchemaVersionMismatch {
            expected: crate::error::SCHEMA_VERSION_CURRENT,
            actual: Some(version),
            schema: self.schema.clone(),
        })
    }

    /// Refuses a schema name only when two generated index names actually COLLIDE after
    /// truncation.
    ///
    /// Truncation by itself is harmless: PostgreSQL cuts identifiers at 63 bytes symmetrically,
    /// in the declaration and in the lookup alike, which is why long names work. What breaks is
    /// a collision — when the cut eats the part that tells two names apart, one index is dropped
    /// in place of another and the migration still records success.
    ///
    /// Judged by comparing the truncated names, not by their length: the earlier version of this
    /// guard refused as soon as the longest name stopped fitting, which is 15 bytes of schema
    /// name before any collision is possible, and it told the operator that names "would
    /// collide" when none did. That refusal stood first in `migrate_storage`, so a deployment
    /// with a merely long schema name could neither migrate nor pass the version check.
    pub(super) fn ensure_index_names_survive_the_identifier_limit(
        &self,
    ) -> Result<(), SearchError> {
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        for name in self.generated_index_names() {
            let truncated = truncate_identifier(&name, POSTGRES_IDENTIFIER_LIMIT);
            if let Some(other) = seen.insert(truncated.clone(), name.clone()) {
                if other != name {
                    return Err(SearchError::ExternalBaseline(format!(
                        "schema_name_too_long: index names '{other}' and '{name}' both truncate \
                         to '{truncated}' at PostgreSQL's {POSTGRES_IDENTIFIER_LIMIT}-byte identifier \
                         limit, so one of the two indexes would silently replace the other. Use \
                         a shorter schema name."
                    )));
                }
            }
        }
        Ok(())
    }

    /// Every index name this schema's DDL declares, gathered from the DDL itself.
    ///
    /// Read out of the generated statements rather than listed by hand, so an index added later
    /// is covered without anyone remembering to add it here — the failure this guards against is
    /// precisely one that nobody notices.
    pub(super) fn generated_index_names(&self) -> Vec<String> {
        let prefix = format!("idx_{}_", self.schema);
        let mut names = Vec::new();
        // The managed ANN index is rendered with a placeholder dimension: only its NAME is
        // collected here, nothing is created from this text.
        let managed_hnsw = self.semantic_hnsw_ddl(1);
        for statement in self
            .ensure_schema_statements()
            .iter()
            .chain(self.pgvector_schema_statements().iter())
            .chain(std::iter::once(&managed_hnsw))
        {
            let mut rest = statement.as_str();
            while let Some(at) = rest.find(&prefix) {
                let tail = &rest[at..];
                let end =
                    tail.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(tail.len());
                let name = tail[..end].to_owned();
                if !names.contains(&name) {
                    names.push(name);
                }
                rest = &tail[end..];
            }
        }
        names
    }

    /// Applies the mandatory half of the migration as one transaction, version included.
    ///
    /// Changing a primary key is not idempotent in the middle: between `DROP CONSTRAINT` and
    /// `ADD PRIMARY KEY` the table has no key at all, and an interrupted run would leave a state
    /// a retry cannot repair. PostgreSQL keeps DDL transactional, so one transaction removes
    /// that state entirely.
    ///
    /// The version is stamped inside the same transaction rather than after it. Stamped after,
    /// a rolled-back structural change would still be followed by version 2 on an unmigrated
    /// schema, `Ok` from this function, and "storage is ready" printed at the operator — a false
    /// ready, and a baseline switched off for every consumer.
    pub(super) fn migrate_structure(
        &self,
        client: &mut postgres::Client,
        statements: &[String],
    ) -> Result<(), SearchError> {
        let mut tx = client.transaction()?;
        // Serializes migrators of this schema against each other for the life of the
        // transaction. The version row cannot do it: on a fresh or repaired schema there is no
        // row to lock, so two migrators of different versions would both read "no version",
        // both proceed, and the older one would commit last and win.
        //
        // Binds only builds that take this lock, which means builds that know this version and
        // later ones. A build old enough to predate the lock stamps its own, lower version over
        // this one and thereby unblocks its own readiness check — nothing here can reach it.
        // Two builds of different versions must not share a schema; the barrier orders upgrades,
        // it does not survive a downgrade.
        tx.execute("SELECT pg_advisory_xact_lock(hashtext($1))", &[&self.schema])?;
        self.refuse_to_move_a_newer_schema_backwards(&mut tx)?;
        for statement in statements {
            tx.batch_execute(statement)?;
        }
        self.write_schema_version(&mut tx)?;
        tx.commit()?;
        Ok(())
    }
}
