use std::{error::Error, path::PathBuf};

use clap::{Args, Subcommand, ValueEnum};

use super::source_set::SourceSetArgs;

mod admin;
mod documents;
mod inspect;
mod postgres;
mod prune;
mod publish;
mod publish_policy;
mod retention;
mod snapshot_id;

#[derive(Subcommand)]
pub enum SearchCommand {
    Baseline(SearchBaselineArgs),
}

#[derive(Args)]
pub struct SearchBaselineArgs {
    /// External infrastructure TOML whose `[search.baseline]` overrides backend,
    /// PostgreSQL and embedding leaves. CLI wins over `BSL_SEARCH_BASELINE_CONFIG`;
    /// the path is relative to the current directory.
    #[arg(long = "baseline-config", global = true, value_name = "PATH")]
    baseline_config: Option<PathBuf>,

    #[command(subcommand)]
    command: SearchBaselineCommand,
}

#[derive(Subcommand)]
pub enum SearchBaselineCommand {
    Publish(SearchBaselinePublishArgs),

    Inspect {
        #[command(subcommand)]
        command: SearchBaselineInspectCommand,
    },

    Admin {
        #[command(subcommand)]
        command: SearchBaselineAdminCommand,
    },
}

#[derive(Subcommand)]
pub enum SearchBaselineInspectCommand {
    ListSnapshots(SearchBaselineListSnapshotsArgs),

    ShowSnapshot(SearchBaselineShowSnapshotArgs),

    ListFileObjects(SearchBaselineListFileObjectsArgs),

    ShowFileObject(SearchBaselineShowFileObjectArgs),

    ListEmbeddings(SearchBaselineListEmbeddingsArgs),

    ShowEmbeddingCoverage(SearchBaselineShowEmbeddingCoverageArgs),

    Retention(SearchBaselineRetentionArgs),
}

#[derive(Subcommand)]
pub enum SearchBaselineAdminCommand {
    Migrate(SearchBaselineAdminMigrateArgs),

    Gc(SearchBaselineAdminGcArgs),

    Prune(SearchBaselineAdminPruneArgs),
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum SearchBaselineCorpusCli {
    WorkspaceCode,
    Reference,
}

#[derive(Args, Clone)]
pub struct SearchBaselinePublishArgs {
    #[arg(long, value_enum, default_value_t = SearchBaselineCorpusCli::WorkspaceCode)]
    pub(super) corpus: SearchBaselineCorpusCli,

    #[arg(short = 's', long = "source-dir", default_value = ".")]
    pub(super) source_dir: PathBuf,

    #[arg(long = "snapshot-id")]
    pub(super) snapshot_id: Option<String>,

    #[arg(long)]
    pub(super) branch: Option<String>,

    #[arg(long)]
    pub(super) commit: Option<String>,

    #[arg(long = "parent-snapshot-id")]
    pub(super) parent_snapshot_id: Option<String>,

    #[arg(long = "allow-non-policy-branch")]
    pub(super) allow_non_policy_branch: bool,

    #[command(flatten)]
    pub(super) source_set: SourceSetArgs,
    /// Keep the branch's previous head serving rows (`serving_lexical`/`serving_semantic`)
    /// instead of clearing them after the new head is populated.
    #[arg(long = "keep-superseded-serving")]
    pub(super) keep_superseded_serving: bool,
}

#[derive(Args, Clone)]
pub struct SearchBaselineListSnapshotsArgs {
    #[arg(short = 's', long = "source-dir", default_value = ".")]
    pub(super) source_dir: PathBuf,

    #[arg(long, value_enum)]
    pub(super) corpus: Option<SearchBaselineCorpusCli>,

    #[arg(long)]
    pub(super) branch: Option<String>,

    #[arg(long)]
    pub(super) commit: Option<String>,

    #[arg(long, default_value_t = 20)]
    pub(super) limit: usize,
}

#[derive(Args, Clone)]
pub struct SearchBaselineShowSnapshotArgs {
    #[arg(short = 's', long = "source-dir", default_value = ".")]
    pub(super) source_dir: PathBuf,

    #[arg(long = "snapshot-id")]
    pub(super) snapshot_id: String,
}

#[derive(Args, Clone)]
pub struct SearchBaselineListFileObjectsArgs {
    #[arg(short = 's', long = "source-dir", default_value = ".")]
    pub(super) source_dir: PathBuf,

    #[arg(long)]
    pub(super) collection: Option<String>,

    #[arg(long, default_value_t = 20)]
    pub(super) limit: usize,
}

#[derive(Args, Clone)]
pub struct SearchBaselineShowFileObjectArgs {
    #[arg(short = 's', long = "source-dir", default_value = ".")]
    pub(super) source_dir: PathBuf,

    #[arg(long = "file-object-id")]
    pub(super) file_object_id: String,
}

#[derive(Args, Clone)]
pub struct SearchBaselineListEmbeddingsArgs {
    #[arg(short = 's', long = "source-dir", default_value = ".")]
    pub(super) source_dir: PathBuf,

    #[arg(long = "model")]
    pub(super) model_id: Option<String>,

    #[arg(long)]
    pub(super) dimension: Option<usize>,
}

#[derive(Args, Clone)]
pub struct SearchBaselineShowEmbeddingCoverageArgs {
    #[arg(short = 's', long = "source-dir", default_value = ".")]
    pub(super) source_dir: PathBuf,

    #[arg(long = "model")]
    pub(super) model_id: Option<String>,

    #[arg(long)]
    pub(super) dimension: Option<usize>,
}

#[derive(Args, Clone)]
pub struct SearchBaselineAdminGcArgs {
    #[arg(short = 's', long = "source-dir", default_value = ".")]
    pub(super) source_dir: PathBuf,

    #[arg(long)]
    pub(super) execute: bool,
}

#[derive(Args, Clone, Default)]
pub struct RetentionOverrideArgs {
    /// Keep only active branch heads (disables age-based and minimum-count retention
    /// overrides), overriding repository and external retention config.
    #[arg(
        long = "keep-heads-only",
        conflicts_with_all = [
            "develop_retention_days",
            "vendor_keep_heads",
            "min_snapshots_per_branch",
        ]
    )]
    pub(super) keep_heads_only: bool,

    /// Retention window in days for non-vendor branches (`0` disables age-based retention).
    #[arg(long = "develop-retention-days")]
    pub(super) develop_retention_days: Option<u32>,

    /// Number of latest vendor branch heads to protect.
    #[arg(long = "vendor-keep-heads")]
    pub(super) vendor_keep_heads: Option<usize>,

    /// Minimum snapshots preserved per branch.
    #[arg(long = "min-snapshots-per-branch")]
    pub(super) min_snapshots_per_branch: Option<usize>,
}

#[derive(Args, Clone)]
pub struct SearchBaselineAdminPruneArgs {
    #[arg(short = 's', long = "source-dir", default_value = ".")]
    pub(super) source_dir: PathBuf,

    #[arg(long)]
    pub(super) execute: bool,

    #[command(flatten)]
    pub(super) retention: RetentionOverrideArgs,
}

#[derive(Args, Clone)]
pub struct SearchBaselineRetentionArgs {
    #[arg(short = 's', long = "source-dir", default_value = ".")]
    pub(super) source_dir: PathBuf,

    #[arg(long)]
    pub(super) branch: Option<String>,

    #[arg(long, default_value_t = 200)]
    pub(super) limit: usize,

    #[command(flatten)]
    pub(super) retention: RetentionOverrideArgs,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum SearchBaselineSemanticHnswCli {
    On,
    Off,
}

#[derive(Args, Clone)]
pub struct SearchBaselineAdminMigrateArgs {
    #[arg(short = 's', long = "source-dir", default_value = ".")]
    pub(super) source_dir: PathBuf,

    /// Build the semantic HNSW index (`on`) or drop it (`off`). Both modes perform the
    /// mandatory structural migration; `off` is the accelerator rollback, not a downgrade.
    #[arg(long = "semantic-hnsw", value_enum, default_value = "on")]
    pub(super) semantic_hnsw: SearchBaselineSemanticHnswCli,
}

pub fn run(command: SearchCommand) -> Result<(), Box<dyn Error + Send + Sync>> {
    match command {
        SearchCommand::Baseline(args) => {
            // Before every operation, including SQLite-only ones on a configured
            // target: a bad limit is a launch error, not a surprise at first connect.
            super::baseline_config::pool_max()?;
            let external =
                super::baseline_config::select_baseline_config(args.baseline_config.as_deref())?;
            let external = external.as_ref();
            match args.command {
                SearchBaselineCommand::Publish(args) => {
                    bsl_analyzer::help_bootstrap::bootstrap_for_root(&args.source_dir, None);
                    publish::run(args, external)
                }
                SearchBaselineCommand::Inspect { command } => match command {
                    SearchBaselineInspectCommand::ListSnapshots(args) => {
                        inspect::list_snapshots(args, external)
                    }
                    SearchBaselineInspectCommand::ShowSnapshot(args) => {
                        inspect::show_snapshot(args, external)
                    }
                    SearchBaselineInspectCommand::ListFileObjects(args) => {
                        inspect::list_file_objects(args, external)
                    }
                    SearchBaselineInspectCommand::ShowFileObject(args) => {
                        inspect::show_file_object(args, external)
                    }
                    SearchBaselineInspectCommand::ListEmbeddings(args) => {
                        inspect::list_embeddings(args, external)
                    }
                    SearchBaselineInspectCommand::ShowEmbeddingCoverage(args) => {
                        inspect::show_embedding_coverage(args, external)
                    }
                    SearchBaselineInspectCommand::Retention(args) => retention::run(args, external),
                },
                SearchBaselineCommand::Admin { command } => match command {
                    SearchBaselineAdminCommand::Migrate(args) => admin::migrate(args, external),
                    SearchBaselineAdminCommand::Gc(args) => admin::gc(args, external),
                    SearchBaselineAdminCommand::Prune(args) => prune::run(args, external),
                },
            }
        }
    }
}

pub(super) fn corpus_cli_to_domain(corpus: SearchBaselineCorpusCli) -> bsl_search::CorpusId {
    match corpus {
        SearchBaselineCorpusCli::WorkspaceCode => bsl_search::CorpusId::WorkspaceCode,
        SearchBaselineCorpusCli::Reference => bsl_search::CorpusId::Reference,
    }
}

pub(super) fn semantic_hnsw_mode_cli_to_domain(
    mode: SearchBaselineSemanticHnswCli,
) -> bsl_search::SemanticHnswMode {
    match mode {
        SearchBaselineSemanticHnswCli::On => bsl_search::SemanticHnswMode::On,
        SearchBaselineSemanticHnswCli::Off => bsl_search::SemanticHnswMode::Off,
    }
}

pub(super) fn shorten_fingerprint(fingerprint: &str) -> &str {
    fingerprint.get(..12).unwrap_or(fingerprint)
}

pub(super) fn format_ratio(numerator: usize, denominator: usize) -> String {
    if denominator == 0 {
        return "0/0 (n/a)".to_owned();
    }

    let percent = (numerator as f64 / denominator as f64) * 100.0;
    format!("{numerator}/{denominator} ({percent:.1}%)")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(subcommand)]
        cmd: SearchCommand,
    }

    #[test]
    fn search_baseline_cli_parses_retention_overrides_and_keep_superseded_serving() {
        let publish =
            Wrapper::try_parse_from(["bsl", "baseline", "publish", "--keep-superseded-serving"])
                .expect("publish --keep-superseded-serving parses");
        let SearchCommand::Baseline(args) = publish.cmd;
        let SearchBaselineCommand::Publish(p) = args.command else {
            panic!("expected publish");
        };
        assert!(p.keep_superseded_serving);

        let prune =
            Wrapper::try_parse_from(["bsl", "baseline", "admin", "prune", "--keep-heads-only"])
                .expect("prune --keep-heads-only parses");
        let SearchCommand::Baseline(args) = prune.cmd;
        let SearchBaselineCommand::Admin { command: SearchBaselineAdminCommand::Prune(pr) } =
            args.command
        else {
            panic!("expected prune");
        };
        assert!(pr.retention.keep_heads_only);

        let conflict = Wrapper::try_parse_from([
            "bsl",
            "baseline",
            "admin",
            "prune",
            "--keep-heads-only",
            "--develop-retention-days",
            "7",
        ]);
        assert!(conflict.is_err(), "--keep-heads-only must conflict with explicit days override");
    }
}
