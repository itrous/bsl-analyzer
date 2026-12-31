use std::{error::Error, io, path::PathBuf};

use clap::{Args, Subcommand};

#[derive(Subcommand)]
pub enum GraphCommand {
    Baseline(GraphBaselineArgs),
}

#[derive(Args)]
pub struct GraphBaselineArgs {
    /// External infrastructure TOML whose `[search.baseline]` overrides backend,
    /// PostgreSQL and embedding leaves. CLI wins over `BSL_SEARCH_BASELINE_CONFIG`;
    /// the path is relative to the current directory.
    #[arg(long = "baseline-config", global = true, value_name = "PATH")]
    baseline_config: Option<PathBuf>,

    #[command(subcommand)]
    command: GraphBaselineCommand,
}

#[derive(Subcommand)]
pub enum GraphBaselineCommand {
    /// Build (or load from --sqlite) a portable call graph and publish it to PostgreSQL
    /// using bulk COPY FROM STDIN (DML-only, `writer` role).
    Publish(GraphBaselinePublishArgs),

    /// Inspect published graph baseline snapshots and branch heads (`reader` role).
    Inspect(GraphBaselineInspectArgs),

    /// Administrative schema migration and snapshot retention commands.
    Admin {
        #[command(subcommand)]
        command: GraphBaselineAdminCommand,
    },
}

#[derive(Subcommand)]
pub enum GraphBaselineAdminCommand {
    /// Apply PostgreSQL Graph Baseline DDL migrations (`migrator` role).
    Migrate(GraphBaselineAdminMigrateArgs),

    /// Prune old non-head graph snapshots so total retained snapshots (counting active branch heads)
    /// does not exceed `--keep-last`; active heads are never deleted (`writer` role).
    Prune(GraphBaselineAdminPruneArgs),
}

#[derive(Args, Clone)]
pub struct GraphBaselinePublishArgs {
    #[arg(short = 's', long = "source-dir", default_value = ".")]
    pub source_dir: PathBuf,

    /// Optional pre-built SQLite `bsl-graph.db` to publish directly instead of building.
    #[arg(long = "sqlite")]
    pub sqlite: Option<PathBuf>,

    #[arg(long = "snapshot-id")]
    pub snapshot_id: Option<String>,

    #[arg(long)]
    pub branch: Option<String>,

    #[arg(long)]
    pub commit: Option<String>,

    #[arg(long = "parent-snapshot-id")]
    pub parent_snapshot_id: Option<String>,

    /// Keep the branch's previous head snapshot instead of deleting it when switching the head.
    #[arg(long = "keep-superseded")]
    pub keep_superseded: bool,
}

#[derive(Args, Clone)]
pub struct GraphBaselineInspectArgs {
    #[arg(short = 's', long = "source-dir", default_value = ".")]
    pub source_dir: PathBuf,

    #[arg(long, default_value_t = 20)]
    pub limit: usize,
}

#[derive(Args, Clone)]
pub struct GraphBaselineAdminMigrateArgs {
    #[arg(short = 's', long = "source-dir", default_value = ".")]
    pub source_dir: PathBuf,
}

#[derive(Args, Clone)]
pub struct GraphBaselineAdminPruneArgs {
    #[arg(short = 's', long = "source-dir", default_value = ".")]
    pub source_dir: PathBuf,

    #[arg(long = "keep-last", default_value_t = 5)]
    pub keep_last: usize,

    /// Actually delete snapshots instead of running in dry-run mode.
    #[arg(long)]
    pub execute: bool,
}

pub fn run(command: GraphCommand) -> Result<(), Box<dyn Error + Send + Sync>> {
    match command {
        GraphCommand::Baseline(args) => {
            let external =
                super::baseline_config::select_baseline_config(args.baseline_config.as_deref())?;
            let pool_max = super::baseline_config::pool_max()?;
            match args.command {
                GraphBaselineCommand::Publish(cmd) => run_publish(cmd, external.as_ref(), pool_max),
                GraphBaselineCommand::Inspect(cmd) => run_inspect(cmd, external.as_ref(), pool_max),
                GraphBaselineCommand::Admin { command } => match command {
                    GraphBaselineAdminCommand::Migrate(cmd) => {
                        run_migrate(cmd, external.as_ref(), pool_max)
                    }
                    GraphBaselineAdminCommand::Prune(cmd) => {
                        run_prune(cmd, external.as_ref(), pool_max)
                    }
                },
            }
        }
    }
}

fn load_project_with_baseline(
    source_dir: &std::path::Path,
    external: Option<&project_model::ExternalSearchBaseline>,
) -> Result<project_model::Project, Box<dyn Error + Send + Sync>> {
    let mut project = project_model::Project::new(source_dir)?;
    project.warn_about_external_discovery_rejections();
    if let Some(over) = external {
        over.apply_to(&mut project.config)?;
    }
    Ok(project)
}

fn connect_adapter(
    source_dir: &std::path::Path,
    external: Option<&project_model::ExternalSearchBaseline>,
    pool_max: u32,
    mode: project_model::PostgresAccessMode,
) -> Result<
    (project_model::Project, bsl_search::PostgresGraphBaselineAdapter),
    Box<dyn Error + Send + Sync>,
> {
    let project = load_project_with_baseline(source_dir, external)?;
    let resolved =
        project_model::resolve_postgres_url(&project.config.search.baseline.postgres, mode)
            .map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("failed to resolve PostgreSQL {} credentials: {error}", mode.as_str()),
                )
            })?;
    let adapter = bsl_search::PostgresGraphBaselineAdapter::new(
        &resolved.url,
        project.config.search.baseline.postgres.schema.as_deref().unwrap_or("public"),
        Some(pool_max),
    )?;
    Ok((project, adapter))
}

struct TempSqliteCleanup(Option<PathBuf>);

impl Drop for TempSqliteCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn run_publish(
    args: GraphBaselinePublishArgs,
    external: Option<&project_model::ExternalSearchBaseline>,
    pool_max: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let (project, adapter) = connect_adapter(
        &args.source_dir,
        external,
        pool_max,
        project_model::PostgresAccessMode::Writer,
    )?;

    let branch = args.branch.or_else(|| project_model::current_git_branch(&project.root));
    let commit = args.commit.or_else(|| project_model::current_git_commit(&project.root));
    let snapshot_id = args.snapshot_id.unwrap_or_else(|| {
        let branch_part = branch.as_deref().unwrap_or("detached");
        let commit_part = commit.as_deref().map(|c| &c[..c.len().min(12)]).unwrap_or("working");
        format!("graph:{branch_part}:{commit_part}")
    });

    let mut _cleanup = TempSqliteCleanup(None);
    let sqlite_path = match args.sqlite {
        Some(path) => path,
        None => {
            #[allow(
                clippy::disallowed_methods,
                reason = "CLI graph baseline publish stages a temporary SQLite graph cleaned up on drop"
            )]
            let tmp = std::env::temp_dir().join(format!(
                "bsl-graph-publish-{}-{}.db",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            ));
            _cleanup.0 = Some(tmp.clone());
            // Fix the platform-help snapshot identically to `mcp serve` so
            // `platform_help_fp` in PG matches container/workspace readers.
            bsl_analyzer::help_bootstrap::bootstrap_for_root(&project.root, None);
            let modules = mcp_server::graph_pg_overlay::build_sqlite_graph_for_cli(
                &project.root,
                &tmp,
                bsl_analyzer::help_bootstrap::active_platform_data(),
            )?;
            eprintln!("Built portable call graph ({modules} modules) at {}", tmp.display());
            tmp
        }
    };

    let report = mcp_server::graph_pg_overlay::publish_sqlite_graph_to_postgres(
        &sqlite_path,
        &adapter,
        &snapshot_id,
        branch.as_deref(),
        commit.as_deref(),
        args.parent_snapshot_id.as_deref(),
        !args.keep_superseded,
    )?;

    if let Some(ref pruned) = report.pruned_superseded_snapshot_id {
        eprintln!("Pruned superseded graph head snapshot: {pruned}");
    }
    const NON_HEAD_GRAPH_WARN_THRESHOLD: usize = 2;
    if report.non_head_snapshots > NON_HEAD_GRAPH_WARN_THRESHOLD {
        eprintln!(
            "Warning: {} non-head graph snapshot(s) remain in schema '{}'. Run \
             `bsl-analyzer graph baseline admin prune --keep-last 0 --execute` and VACUUM to reclaim disk space.",
            report.non_head_snapshots,
            adapter.schema(),
        );
    }

    let output = serde_json::json!({
        "snapshotId": report.snapshot_id,
        "schema": adapter.schema(),
        "branch": branch,
        "commit": commit,
        "nodes": report.nodes,
        "edges": report.edges,
        "inDegrees": report.in_degrees,
        "files": report.files,
        "unresolvedCalls": report.unresolved_calls,
        "prunedSupersededSnapshotId": report.pruned_superseded_snapshot_id,
        "nonHeadSnapshots": report.non_head_snapshots,
    });
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

fn run_inspect(
    args: GraphBaselineInspectArgs,
    external: Option<&project_model::ExternalSearchBaseline>,
    pool_max: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let (_project, adapter) = connect_adapter(
        &args.source_dir,
        external,
        pool_max,
        project_model::PostgresAccessMode::Reader,
    )?;
    let mut snapshots = adapter.list_snapshots()?;
    snapshots.truncate(args.limit);
    let heads = adapter.list_heads()?;
    let output = serde_json::json!({
        "schema": adapter.schema(),
        "heads": heads.into_iter().map(|h| serde_json::json!({
            "branch": h.branch,
            "snapshotId": h.snapshot_id,
            "updatedAt": h.updated_at,
        })).collect::<Vec<_>>(),
        "snapshots": snapshots.into_iter().map(|s| serde_json::json!({
            "snapshotId": s.snapshot_id,
            "schemaVersion": s.schema_version,
            "branch": s.branch,
            "commitSha": s.commit_sha,
            "parentSnapshotId": s.parent_snapshot_id,
            "files": s.file_count,
            "nodes": s.node_count,
            "edges": s.edge_count,
            "createdAt": s.created_at,
        })).collect::<Vec<_>>(),
    });
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

fn run_migrate(
    args: GraphBaselineAdminMigrateArgs,
    external: Option<&project_model::ExternalSearchBaseline>,
    pool_max: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let (_project, adapter) = connect_adapter(
        &args.source_dir,
        external,
        pool_max,
        project_model::PostgresAccessMode::Migrator,
    )?;
    adapter.migrate()?;
    let output = serde_json::json!({
        "status": "migrated",
        "schema": adapter.schema(),
        "graphSchemaVersion": bsl_search::GRAPH_PG_SCHEMA_VERSION,
    });
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

fn run_prune(
    args: GraphBaselineAdminPruneArgs,
    external: Option<&project_model::ExternalSearchBaseline>,
    pool_max: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let (_project, adapter) = connect_adapter(
        &args.source_dir,
        external,
        pool_max,
        project_model::PostgresAccessMode::Writer,
    )?;
    let report = adapter.prune_snapshots(args.keep_last, args.execute)?;
    let output = serde_json::json!({
        "status": if report.executed { "pruned" } else { "dry_run" },
        "schema": adapter.schema(),
        "keepLast": args.keep_last,
        "keptSnapshots": report.kept_snapshots,
        "keptHeads": report.kept_heads,
        "keptNonHeads": report.kept_non_heads,
        "prunedSnapshotIds": report.pruned_snapshot_ids,
    });
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_baseline_applies_external_override_over_project_toml() {
        let dir = stdx::test_temp::tempdir().unwrap();
        std::fs::write(
            dir.path().join("bsl-analyzer.toml"),
            r#"
[search.baseline]
backend = "postgres"

[search.baseline.postgres]
host = "old-host"
port = 5432
dbname = "bsl_search"
schema = "old_schema"
vault_role_base = "old-role"

[search.baseline.postgres.credential_helper]
program = "./old-helper"
args = ["--legacy"]
"#,
        )
        .unwrap();
        let patch_path = dir.path().join("override.toml");
        std::fs::write(
            &patch_path,
            r#"
[search.baseline]
backend = "postgres"

[search.baseline.postgres]
host = "192.168.3.9"
port = 5433
dbname = "bsl_search"
schema = "bsl_niagara_ut"
vault_role_base = "bsl-search"

[search.baseline.postgres.credential_helper]
program = "/usr/local/bin/bsl-pg-helper"
args = []
"#,
        )
        .unwrap();
        let external = project_model::ExternalSearchBaseline::load(&patch_path).unwrap();
        let project = load_project_with_baseline(dir.path(), Some(&external)).unwrap();
        let pg = &project.config.search.baseline.postgres;
        assert_eq!(pg.host.as_deref(), Some("192.168.3.9"));
        assert_eq!(pg.port, Some(5433));
        assert_eq!(pg.schema.as_deref(), Some("bsl_niagara_ut"));
        assert_eq!(pg.credential_helper.program.as_deref(), Some("/usr/local/bin/bsl-pg-helper"));
        assert!(pg.credential_helper.args.is_empty());
    }

    #[test]
    fn graph_baseline_cli_accepts_keep_superseded_and_keep_last_zero() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrapper {
            #[command(subcommand)]
            cmd: GraphCommand,
        }

        let publish = Wrapper::try_parse_from(["bsl", "baseline", "publish", "--keep-superseded"])
            .expect("publish --keep-superseded parses");
        let GraphCommand::Baseline(args) = publish.cmd;
        let GraphBaselineCommand::Publish(p) = args.command else {
            panic!("expected publish");
        };
        assert!(p.keep_superseded);

        let prune =
            Wrapper::try_parse_from(["bsl", "baseline", "admin", "prune", "--keep-last", "0"])
                .expect("prune --keep-last 0 parses");
        let GraphCommand::Baseline(args) = prune.cmd;
        let GraphBaselineCommand::Admin { command: GraphBaselineAdminCommand::Prune(pr) } =
            args.command
        else {
            panic!("expected prune");
        };
        assert_eq!(pr.keep_last, 0);
    }
}
