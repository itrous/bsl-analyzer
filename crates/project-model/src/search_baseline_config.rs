//! External infrastructure patch for `[search.baseline]`.
//!
//! A deployment keeps the shared PostgreSQL endpoint in one file outside the
//! repository. The file may only replace infrastructure leaves — backend,
//! `postgres`, `embedding` and `retention` — while source selection and branch
//! publish policies stay in the project configuration. Parsing is strict on
//! purpose: an unknown key is a typo in a file the operator cannot debug from a
//! repository, so it is an error naming the full key instead of a silently
//! ignored value.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::{ConfigLoadError, ProjectConfig, SearchBaselineBackend};

/// A parsed external baseline patch, together with the file it came from.
///
/// The path is kept for two reasons: relative `tokenizerFile` values resolve
/// against its directory, and diagnostics name the file the operator edited.
#[derive(Debug, Clone)]
pub struct ExternalSearchBaseline {
    path: PathBuf,
    patch: SearchBaselinePatch,
}

impl ExternalSearchBaseline {
    /// Reads and strictly validates the patch at `path`.
    ///
    /// `path` is resolved to an absolute one first, because the merge may run in
    /// a child process whose working directory differs from the caller's.
    pub fn load(path: &Path) -> Result<Self, ConfigLoadError> {
        let path = std::path::absolute(path).map_err(|error| ConfigLoadError {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
        let content = stdx::read_gate::read_to_string(&path)
            .map_err(|error| ConfigLoadError { path: path.clone(), message: error.to_string() })?;
        let document: toml::Table = toml::from_str(&content).map_err(|error| ConfigLoadError {
            path: path.clone(),
            message: format!("invalid TOML: {error}"),
        })?;
        let baseline = baseline_table(&document)
            .map_err(|message| ConfigLoadError { path: path.clone(), message })?;
        let patch = SearchBaselinePatch::from_table(baseline)
            .map_err(|message| ConfigLoadError { path: path.clone(), message })?;
        Ok(Self { path, patch })
    }

    /// The absolute path of the file this patch was read from.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Applies the explicitly present leaves to an already loaded project config.
    ///
    /// A missing leaf inherits the project value; an explicit empty string, empty
    /// array or zero is a present leaf and replaces it. When the merged backend is
    /// `postgres`, the required PostgreSQL fields are checked here — before a
    /// credential helper, a pool or a daemon exists.
    pub fn apply_to(&self, config: &mut ProjectConfig) -> Result<(), ConfigLoadError> {
        let baseline = &mut config.search.baseline;
        if let Some(backend) = self.patch.backend.clone() {
            baseline.backend = backend;
        }

        let postgres = &self.patch.postgres;
        assign(&mut baseline.postgres.host, &postgres.host);
        if let Some(port) = postgres.port {
            baseline.postgres.port = Some(port);
        }
        assign(&mut baseline.postgres.dbname, &postgres.dbname);
        assign(&mut baseline.postgres.schema, &postgres.schema);
        assign(&mut baseline.postgres.vault_role_base, &postgres.vault_role_base);
        if let Some(helper) = &postgres.credential_helper {
            assign(&mut baseline.postgres.credential_helper.program, &helper.program);
            if let Some(args) = &helper.args {
                baseline.postgres.credential_helper.args = args.clone();
            }
        }

        let embedding = &self.patch.embedding;
        assign(&mut baseline.embedding.model, &embedding.model);
        if let Some(dimension) = embedding.dimension {
            baseline.embedding.dimension = Some(dimension);
        }
        assign(&mut baseline.embedding.provider, &embedding.provider);
        assign(&mut baseline.embedding.url, &embedding.url);
        assign(&mut baseline.embedding.query_prefix, &embedding.query_prefix);
        assign(&mut baseline.embedding.document_prefix, &embedding.document_prefix);
        if let Some(limit) = &embedding.max_input_tokens {
            baseline.embedding.max_input_tokens = Some(limit.clone());
        }
        if let Some(tokenizer) = &embedding.tokenizer_file {
            baseline.embedding.tokenizer_file = Some(self.rebase_tokenizer(tokenizer));
        }
        assign(&mut baseline.embedding.tokenizer_sha256, &embedding.tokenizer_sha256);

        if let Some(retention) = &self.patch.retention {
            let mut has_leaf = false;
            if let Some(days) = retention.develop_retention_days {
                baseline.workspace_code.policy.retention.develop_retention_days = days;
                has_leaf = true;
            }
            if let Some(heads) = retention.vendor_keep_heads {
                baseline.workspace_code.policy.retention.vendor_keep_heads = heads;
                has_leaf = true;
            }
            if let Some(min) = retention.min_snapshots_per_branch {
                baseline.workspace_code.policy.retention.min_snapshots_per_branch = min;
                has_leaf = true;
            }
            if has_leaf {
                baseline.workspace_code.policy.retention_configured = true;
            }
        }

        if matches!(baseline.backend, SearchBaselineBackend::Postgres) {
            baseline.postgres.required_target_and_role().map_err(|error| ConfigLoadError {
                path: self.path.clone(),
                message: error.to_string(),
            })?;
        }
        Ok(())
    }

    /// A relative tokenizer path belongs to the file that declared it. An empty
    /// value is preserved as empty: it is an explicit (and invalid) request, not
    /// a request for the external directory.
    fn rebase_tokenizer(&self, tokenizer: &str) -> String {
        if tokenizer.is_empty() || Path::new(tokenizer).is_absolute() {
            return tokenizer.to_owned();
        }
        let parent = self.path.parent().unwrap_or_else(|| Path::new(""));
        parent.join(tokenizer).to_string_lossy().into_owned()
    }
}

fn assign<T: Clone>(target: &mut Option<T>, source: &Option<T>) {
    if let Some(value) = source {
        *target = Some(value.clone());
    }
}

#[derive(Debug, Clone, Default)]
struct SearchBaselinePatch {
    backend: Option<SearchBaselineBackend>,
    postgres: PostgresPatch,
    embedding: EmbeddingPatch,
    retention: Option<RetentionPatch>,
}

#[derive(Debug, Clone, Default)]
struct RetentionPatch {
    develop_retention_days: Option<u32>,
    vendor_keep_heads: Option<usize>,
    min_snapshots_per_branch: Option<usize>,
}

#[derive(Debug, Clone, Default)]
struct PostgresPatch {
    host: Option<String>,
    port: Option<u16>,
    dbname: Option<String>,
    schema: Option<String>,
    vault_role_base: Option<String>,
    credential_helper: Option<CredentialHelperPatch>,
}

#[derive(Debug, Clone, Default)]
struct CredentialHelperPatch {
    program: Option<String>,
    args: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default)]
struct EmbeddingPatch {
    model: Option<String>,
    dimension: Option<usize>,
    provider: Option<String>,
    url: Option<String>,
    query_prefix: Option<String>,
    document_prefix: Option<String>,
    max_input_tokens: Option<toml::Value>,
    tokenizer_file: Option<String>,
    tokenizer_sha256: Option<String>,
}

const BASELINE_PATH: &str = "search.baseline";
const POSTGRES_PATH: &str = "search.baseline.postgres";
const HELPER_PATH: &str = "search.baseline.postgres.credential_helper";
const EMBEDDING_PATH: &str = "search.baseline.embedding";
const RETENTION_PATH: &str = "search.baseline.retention";
const WORKSPACE_CODE_PATH: &str = "search.baseline.workspace_code";
const WORKSPACE_CODE_POLICY_PATH: &str = "search.baseline.workspace_code.policy";
const WORKSPACE_CODE_RETENTION_PATH: &str = "search.baseline.workspace_code.policy.retention";

fn baseline_table(document: &toml::Table) -> Result<&toml::Table, String> {
    reject_unknown(document, "", &["search"])?;
    let search = match document.get("search") {
        Some(toml::Value::Table(table)) => table,
        Some(_) => return Err("external baseline config key search must be a table".to_owned()),
        None => return Err(missing_baseline_table()),
    };
    reject_unknown(search, "search", &["baseline"])?;
    match search.get("baseline") {
        Some(toml::Value::Table(table)) => Ok(table),
        Some(_) => Err("external baseline config key search.baseline must be a table".to_owned()),
        None => Err(missing_baseline_table()),
    }
}

fn missing_baseline_table() -> String {
    "missing required external baseline config table: search.baseline".to_owned()
}

fn reject_unknown(table: &toml::Table, prefix: &str, allowed: &[&str]) -> Result<(), String> {
    for key in table.keys() {
        if !allowed.contains(&key.as_str()) {
            let full = if prefix.is_empty() { key.clone() } else { format!("{prefix}.{key}") };
            return Err(format!("unsupported external baseline config key: {full}"));
        }
    }
    Ok(())
}

impl SearchBaselinePatch {
    fn from_table(table: &toml::Table) -> Result<Self, String> {
        reject_unknown(
            table,
            BASELINE_PATH,
            &["backend", "postgres", "embedding", "retention", "workspace_code", "workspaceCode"],
        )?;
        let backend = match table.get("backend") {
            None => None,
            Some(toml::Value::String(value)) if value == "sqlite" => {
                Some(SearchBaselineBackend::Sqlite)
            }
            Some(toml::Value::String(value)) if value == "postgres" => {
                Some(SearchBaselineBackend::Postgres)
            }
            Some(_) => {
                return Err(format!(
                    "external baseline config key {BASELINE_PATH}.backend must be \"sqlite\" or \"postgres\""
                ));
            }
        };
        let postgres = match table.get("postgres") {
            None => PostgresPatch::default(),
            Some(toml::Value::Table(postgres)) => PostgresPatch::from_table(postgres)?,
            Some(_) => {
                return Err(format!(
                    "external baseline config key {BASELINE_PATH}.postgres must be a table"
                ));
            }
        };
        let embedding = match table.get("embedding") {
            None => EmbeddingPatch::default(),
            Some(toml::Value::Table(embedding)) => EmbeddingPatch::from_table(embedding)?,
            Some(_) => {
                return Err(format!(
                    "external baseline config key {BASELINE_PATH}.embedding must be a table"
                ));
            }
        };
        let top_retention = match table.get("retention") {
            None => None,
            Some(toml::Value::Table(retention)) => {
                Some(RetentionPatch::from_table(retention, RETENTION_PATH)?)
            }
            Some(_) => {
                return Err(format!(
                    "external baseline config key {RETENTION_PATH} must be a table"
                ));
            }
        };
        let ws_table = match (table.get("workspace_code"), table.get("workspaceCode")) {
            (Some(_), Some(_)) => {
                return Err(format!(
                    "external baseline config cannot specify both {BASELINE_PATH}.workspace_code and {BASELINE_PATH}.workspaceCode"
                ));
            }
            (Some(toml::Value::Table(ws)), None) | (None, Some(toml::Value::Table(ws))) => Some(ws),
            (Some(_), None) | (None, Some(_)) => {
                return Err(format!(
                    "external baseline config key {WORKSPACE_CODE_PATH} must be a table"
                ));
            }
            (None, None) => None,
        };
        let nested_retention = match ws_table {
            None => None,
            Some(ws) => {
                reject_unknown(ws, WORKSPACE_CODE_PATH, &["policy"])?;
                match ws.get("policy") {
                    None => None,
                    Some(toml::Value::Table(policy)) => {
                        reject_unknown(policy, WORKSPACE_CODE_POLICY_PATH, &["retention"])?;
                        match policy.get("retention") {
                            None => None,
                            Some(toml::Value::Table(retention)) => {
                                Some(RetentionPatch::from_table(
                                    retention,
                                    WORKSPACE_CODE_RETENTION_PATH,
                                )?)
                            }
                            Some(_) => {
                                return Err(format!(
                                    "external baseline config key {WORKSPACE_CODE_RETENTION_PATH} must be a table"
                                ));
                            }
                        }
                    }
                    Some(_) => {
                        return Err(format!(
                            "external baseline config key {WORKSPACE_CODE_POLICY_PATH} must be a table"
                        ));
                    }
                }
            }
        };
        let retention = match (top_retention, nested_retention) {
            (Some(_), Some(_)) => {
                return Err(format!(
                    "external baseline config cannot specify both {RETENTION_PATH} and {WORKSPACE_CODE_RETENTION_PATH}"
                ));
            }
            (Some(patch), None) | (None, Some(patch)) => Some(patch),
            (None, None) => None,
        };
        Ok(Self { backend, postgres, embedding, retention })
    }
}

impl RetentionPatch {
    fn from_table(table: &toml::Table, prefix: &str) -> Result<Self, String> {
        reject_unknown(
            table,
            prefix,
            &[
                "develop_retention_days",
                "developRetentionDays",
                "vendor_keep_heads",
                "vendorKeepHeads",
                "min_snapshots_per_branch",
                "minSnapshotsPerBranch",
            ],
        )?;
        Ok(Self {
            develop_retention_days: non_neg_u32(
                table,
                "develop_retention_days",
                "developRetentionDays",
                prefix,
            )?,
            vendor_keep_heads: non_neg_usize(
                table,
                "vendor_keep_heads",
                "vendorKeepHeads",
                prefix,
            )?,
            min_snapshots_per_branch: non_neg_usize(
                table,
                "min_snapshots_per_branch",
                "minSnapshotsPerBranch",
                prefix,
            )?,
        })
    }
}

fn non_neg_u32(
    table: &toml::Table,
    snake: &str,
    camel: &str,
    prefix: &str,
) -> Result<Option<u32>, String> {
    match (table.get(snake), table.get(camel)) {
        (Some(_), Some(_)) => Err(format!(
            "external baseline config cannot specify both {prefix}.{snake} and {prefix}.{camel}"
        )),
        (Some(toml::Value::Integer(value)), None) | (None, Some(toml::Value::Integer(value))) => {
            u32::try_from(*value).map(Some).map_err(|_| {
                format!("external baseline config key {prefix}.{snake} must be in 0..={}", u32::MAX)
            })
        }
        (Some(_), None) | (None, Some(_)) => {
            Err(format!("external baseline config key {prefix}.{snake} must be an integer"))
        }
        (None, None) => Ok(None),
    }
}

fn non_neg_usize(
    table: &toml::Table,
    snake: &str,
    camel: &str,
    prefix: &str,
) -> Result<Option<usize>, String> {
    match (table.get(snake), table.get(camel)) {
        (Some(_), Some(_)) => Err(format!(
            "external baseline config cannot specify both {prefix}.{snake} and {prefix}.{camel}"
        )),
        (Some(toml::Value::Integer(value)), None) | (None, Some(toml::Value::Integer(value))) => {
            usize::try_from(*value).map(Some).map_err(|_| {
                format!("external baseline config key {prefix}.{snake} must be non-negative")
            })
        }
        (Some(_), None) | (None, Some(_)) => {
            Err(format!("external baseline config key {prefix}.{snake} must be an integer"))
        }
        (None, None) => Ok(None),
    }
}

impl PostgresPatch {
    fn from_table(table: &toml::Table) -> Result<Self, String> {
        reject_unknown(
            table,
            POSTGRES_PATH,
            &["host", "port", "dbname", "schema", "vault_role_base", "credential_helper"],
        )?;
        let credential_helper = match table.get("credential_helper") {
            None => None,
            Some(toml::Value::Table(helper)) => Some(CredentialHelperPatch::from_table(helper)?),
            Some(_) => {
                return Err(format!(
                    "external baseline config key {POSTGRES_PATH}.credential_helper must be a table"
                ));
            }
        };
        Ok(Self {
            host: string(table, "host", POSTGRES_PATH)?,
            port: port(table)?,
            dbname: string(table, "dbname", POSTGRES_PATH)?,
            schema: string(table, "schema", POSTGRES_PATH)?,
            vault_role_base: string(table, "vault_role_base", POSTGRES_PATH)?,
            credential_helper,
        })
    }
}

impl CredentialHelperPatch {
    fn from_table(table: &toml::Table) -> Result<Self, String> {
        reject_unknown(table, HELPER_PATH, &["program", "args"])?;
        Ok(Self { program: string(table, "program", HELPER_PATH)?, args: string_array(table)? })
    }
}

impl EmbeddingPatch {
    fn from_table(table: &toml::Table) -> Result<Self, String> {
        reject_unknown(
            table,
            EMBEDDING_PATH,
            &[
                "model",
                "dimension",
                "provider",
                "url",
                "queryPrefix",
                "documentPrefix",
                "maxInputTokens",
                "tokenizerFile",
                "tokenizerSha256",
            ],
        )?;
        Ok(Self {
            model: string(table, "model", EMBEDDING_PATH)?,
            dimension: dimension(table)?,
            provider: string(table, "provider", EMBEDDING_PATH)?,
            url: string(table, "url", EMBEDDING_PATH)?,
            query_prefix: string(table, "queryPrefix", EMBEDDING_PATH)?,
            document_prefix: string(table, "documentPrefix", EMBEDDING_PATH)?,
            max_input_tokens: table.get("maxInputTokens").cloned(),
            tokenizer_file: string(table, "tokenizerFile", EMBEDDING_PATH)?,
            tokenizer_sha256: string(table, "tokenizerSha256", EMBEDDING_PATH)?,
        })
    }
}

fn string(table: &toml::Table, key: &str, prefix: &str) -> Result<Option<String>, String> {
    match table.get(key) {
        None => Ok(None),
        Some(toml::Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("external baseline config key {prefix}.{key} must be a string")),
    }
}

fn port(table: &toml::Table) -> Result<Option<u16>, String> {
    match table.get("port") {
        None => Ok(None),
        Some(toml::Value::Integer(value)) => u16::try_from(*value).map(Some).map_err(|_| {
            format!("external baseline config key {POSTGRES_PATH}.port must be in 0..=65535")
        }),
        Some(_) => {
            Err(format!("external baseline config key {POSTGRES_PATH}.port must be an integer"))
        }
    }
}

fn dimension(table: &toml::Table) -> Result<Option<usize>, String> {
    match table.get("dimension") {
        None => Ok(None),
        Some(toml::Value::Integer(value)) => usize::try_from(*value).map(Some).map_err(|_| {
            format!("external baseline config key {EMBEDDING_PATH}.dimension must be non-negative")
        }),
        Some(_) => Err(format!(
            "external baseline config key {EMBEDDING_PATH}.dimension must be an integer"
        )),
    }
}

fn string_array(table: &toml::Table) -> Result<Option<Vec<String>>, String> {
    match table.get("args") {
        None => Ok(None),
        Some(toml::Value::Array(values)) => values
            .iter()
            .map(|value| match value {
                toml::Value::String(value) => Ok(value.clone()),
                _ => Err(format!(
                    "external baseline config key {HELPER_PATH}.args must be an array of strings"
                )),
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(format!(
            "external baseline config key {HELPER_PATH}.args must be an array of strings"
        )),
    }
}

impl fmt::Display for ExternalSearchBaseline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.path.display())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PostgresAccessMode, ProjectConfig};

    fn write(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        path
    }

    fn load(dir: &Path, body: &str) -> Result<ExternalSearchBaseline, ConfigLoadError> {
        let path = write(dir, "external.toml", body);
        ExternalSearchBaseline::load(&path)
    }

    fn merged(dir: &Path, project: &str, external: &str) -> ProjectConfig {
        let config_path = write(dir, "bsl-analyzer.toml", project);
        let mut config = ProjectConfig::load_from_file(&config_path).unwrap();
        load(dir, external).unwrap().apply_to(&mut config).unwrap();
        config
    }

    #[test]
    fn external_baseline_leaf_merge_replaces_only_present_leaves() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let config = merged(
            dir.path(),
            r#"
[search.baseline]
backend = "sqlite"

[search.baseline.postgres]
host = "repo-host"
dbname = "repo-db"
schema = "repo-schema"
vault_role_base = "repo-role"

[search.baseline.postgres.credential_helper]
program = "repo-helper"
args = ["old"]

[search.baseline.embedding]
model = "repo-model"
queryPrefix = "repo-query"
"#,
            r#"
[search.baseline]
backend = "postgres"

[search.baseline.postgres]
host = "external-host"
port = 6543
dbname = "external-db"

[search.baseline.postgres.credential_helper]
args = []

[search.baseline.embedding]
queryPrefix = ""
"#,
        );
        assert_eq!(config.search.baseline.backend, SearchBaselineBackend::Postgres);
        assert_eq!(config.search.baseline.postgres.host.as_deref(), Some("external-host"));
        assert_eq!(config.search.baseline.postgres.port, Some(6543));
        assert_eq!(config.search.baseline.postgres.dbname.as_deref(), Some("external-db"));
        assert_eq!(config.search.baseline.postgres.schema.as_deref(), Some("repo-schema"));
        assert_eq!(config.search.baseline.postgres.vault_role_base.as_deref(), Some("repo-role"));
        assert_eq!(
            config.search.baseline.postgres.credential_helper.program.as_deref(),
            Some("repo-helper")
        );
        assert!(config.search.baseline.postgres.credential_helper.args.is_empty());
        assert_eq!(config.search.baseline.embedding.model.as_deref(), Some("repo-model"));
        assert_eq!(config.search.baseline.embedding.query_prefix.as_deref(), Some(""));
    }

    #[test]
    fn external_baseline_allowed_keys_reject_source_and_unknown_keys() {
        let dir = stdx::test_temp::tempdir().unwrap();
        for body in [
            "[search.baseline]\nsource = 1\n",
            "[search]\nbaseline = { backend = \"postgres\" }\nsource = { root = \"x\" }\n",
            "[search.baseline.workspace_code.policy]\npublish_branches = [\"develop\"]\n",
            "[search.baseline.postgres]\nurl_env = \"BSL_SEARCH_BASELINE_PG_URL\"\n",
            "[search.baseline]\nextends = \"../base.toml\"\n",
            "[other]\nvalue = 1\n",
            "[search.baseline.embedding]\ntokenizer = \"x\"\n",
        ] {
            let error = load(dir.path(), body).unwrap_err();
            assert!(
                error.message.contains("unsupported external baseline config key"),
                "{body}: {error}"
            );
        }
    }

    #[test]
    fn external_baseline_file_errors_name_the_missing_table() {
        let dir = stdx::test_temp::tempdir().unwrap();
        for body in ["", "# only a comment\n", "[search]\n"] {
            let error = load(dir.path(), body).unwrap_err();
            assert_eq!(error.message, missing_baseline_table(), "{body}: {error}");
        }
        let empty = merged(dir.path(), "", "[search.baseline]\n");
        assert_eq!(empty.search.baseline.backend, SearchBaselineBackend::Sqlite);
    }

    #[test]
    fn external_baseline_complete_target_checks_required_fields() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let external =
            "[search.baseline]\nbackend = \"postgres\"\n[search.baseline.postgres]\nhost = \"h\"\n";
        let config_path = write(dir.path(), "bsl-analyzer.toml", "");
        let mut config = ProjectConfig::load_from_file(&config_path).unwrap();
        let error = load(dir.path(), external).unwrap().apply_to(&mut config).unwrap_err();
        assert!(error.message.contains("missing required PostgreSQL config field"), "{error}");
        assert!(error.to_string().contains("external.toml"), "{error}");

        let config = merged(
            dir.path(),
            "",
            r#"
[search.baseline]
backend = "postgres"

[search.baseline.postgres]
host = "h"
dbname = "d"
schema = "s"
vault_role_base = "r"

[search.baseline.postgres.credential_helper]
program = "helper"
"#,
        );
        assert!(config.search.baseline.postgres.port.is_none());
        let target = config.search.baseline.postgres.required_target_and_role().unwrap().0;
        assert_eq!(target.port, 5432);
    }

    #[test]
    fn external_baseline_embedding_origins_rebase_the_external_tokenizer_only() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let external_dir = dir.path().join("deploy");
        std::fs::create_dir_all(&external_dir).unwrap();
        let config_path = write(
            dir.path(),
            "bsl-analyzer.toml",
            "[search.baseline.embedding]\ntokenizerFile = \"local.json\"\n",
        );
        let mut config = ProjectConfig::load_from_file(&config_path).unwrap();
        let external_path = external_dir.join("external.toml");
        std::fs::write(
            &external_path,
            "[search.baseline.embedding]\ntokenizerFile = \"tokenizer.json\"\n",
        )
        .unwrap();
        ExternalSearchBaseline::load(&external_path).unwrap().apply_to(&mut config).unwrap();
        assert_eq!(
            config.search.baseline.embedding.tokenizer_file.as_deref(),
            Some(external_dir.join("tokenizer.json").to_string_lossy().as_ref())
        );

        std::fs::write(&external_path, "[search.baseline.embedding]\ntokenizerFile = \"\"\n")
            .unwrap();
        let mut config = ProjectConfig::load_from_file(&config_path).unwrap();
        ExternalSearchBaseline::load(&external_path).unwrap().apply_to(&mut config).unwrap();
        assert_eq!(config.search.baseline.embedding.tokenizer_file.as_deref(), Some(""));

        std::fs::write(&external_path, "[search.baseline.postgres]\nhost = \"h\"\n").unwrap();
        let mut config = ProjectConfig::load_from_file(&config_path).unwrap();
        ExternalSearchBaseline::load(&external_path).unwrap().apply_to(&mut config).unwrap();
        assert_eq!(config.search.baseline.embedding.tokenizer_file.as_deref(), Some("local.json"));
    }

    #[test]
    fn external_baseline_compatibility_keeps_project_source_when_patch_sets_none() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let config = merged(
            dir.path(),
            "[source]\nroot = \"src/cf\"\n",
            "[search.baseline.postgres]\nhost = \"external\"\n",
        );
        assert_eq!(config.configuration_root.as_deref(), Some("src/cf"));
        assert_eq!(config.search.baseline.backend, SearchBaselineBackend::Sqlite);
        // CLI baseline resolves the target on its own even when the backend is sqlite.
        assert!(matches!(
            config.search.baseline.postgres.resolved_target(),
            Err(crate::ResolvePostgresUrlError::MissingField(_))
        ));
        let _ = PostgresAccessMode::Reader;
    }

    #[test]
    fn external_baseline_schema_precedence_takes_the_external_leaf() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let config = merged(
            dir.path(),
            "[search.baseline.postgres]\nschema = \"repo-schema\"\n",
            "[search.baseline.postgres]\nschema = \"external-schema\"\n",
        );
        assert_eq!(config.search.baseline.postgres.schema.as_deref(), Some("external-schema"));
    }

    #[test]
    fn external_baseline_retention_patch_configures_prune_without_repo_policy() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let top = merged(
            dir.path(),
            "",
            r#"
[search.baseline.retention]
develop_retention_days = 0
vendor_keep_heads = 1
min_snapshots_per_branch = 1
"#,
        );
        let policy = &top.search.baseline.workspace_code.policy;
        assert!(!policy.is_configured());
        assert!(policy.is_retention_configured());
        assert_eq!(policy.retention.develop_retention_days, 0);
        assert_eq!(policy.retention.vendor_keep_heads, 1);
        assert_eq!(policy.retention.min_snapshots_per_branch, 1);

        let nested = merged(
            dir.path(),
            "",
            r#"
[search.baseline.workspace_code.policy.retention]
developRetentionDays = 7
vendorKeepHeads = 2
"#,
        );
        let policy = &nested.search.baseline.workspace_code.policy;
        assert!(policy.is_retention_configured());
        assert_eq!(policy.retention.develop_retention_days, 7);
        assert_eq!(policy.retention.vendor_keep_heads, 2);

        let duplicate = load(
            dir.path(),
            r#"
[search.baseline.retention]
develop_retention_days = 0
[search.baseline.workspace_code.policy.retention]
develop_retention_days = 7
"#,
        )
        .unwrap_err();
        assert!(duplicate.message.contains("cannot specify both"), "{duplicate}");

        let empty_top = merged(dir.path(), "", "[search.baseline.retention]\n");
        assert!(!empty_top.search.baseline.workspace_code.policy.is_retention_configured());
        let empty_nested =
            merged(dir.path(), "", "[search.baseline.workspace_code.policy.retention]\n");
        assert!(!empty_nested.search.baseline.workspace_code.policy.is_retention_configured());
    }
}
