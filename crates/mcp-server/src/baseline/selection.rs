use super::RefreshableExternalBaselineSource;
use bsl_search::{baseline_ref_from_config, BaselineRef, CorpusId};
use project_model::{
    current_git_branch, evaluate_workspace_baseline_support_now, parse_timestamp_utc,
    resolve_workspace_branch_policy, ResolvedWorkspaceBaselineSupport, SearchBaselinePolicyConfig,
    SearchBaselineSupportState, SearchBaselineTargetConfig, SearchPostgresConfig,
};
use std::env;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BaselineSemanticDetails {
    pub snapshot_id: String,
    pub fingerprint: Option<String>,
    pub publication: Option<bsl_search::BaselineSemanticPublication>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BaselineIndexingPublication {
    Ready,
    UnverifiedIdentity,
    UnverifiedCoverage,
    Stale,
    Unavailable,
    SnapshotUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExternalBaselineState {
    Ready { snapshot_id: String, fingerprint: Option<String>, documents: usize, files: usize },
    Missing,
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfiguredBaselineStatus {
    pub backend: &'static str,
    pub selection: String,
    pub issue: Option<String>,
    pub support: Option<ResolvedWorkspaceBaselineSupport>,
}

impl ConfiguredBaselineStatus {
    pub fn search_is_expired(&self) -> bool {
        self.support
            .as_ref()
            .is_some_and(|support| matches!(support.state, SearchBaselineSupportState::Expired))
    }
}

pub(crate) fn baseline_description(baseline: &BaselineRef) -> String {
    if let Some(snapshot_id) = &baseline.snapshot_id {
        return format!("snapshot {}", snapshot_id.0);
    }
    if let (Some(branch), Some(commit)) = (&baseline.branch, &baseline.commit) {
        return format!("branch {branch} @ {commit}");
    }
    if let Some(branch) = &baseline.branch {
        return format!("branch {branch}");
    }
    if let Some(commit) = &baseline.commit {
        return format!("commit {commit}");
    }
    format!("latest {}", baseline.corpus.as_str())
}

pub(super) fn local_baseline_description(corpus: &CorpusId) -> String {
    match corpus {
        CorpusId::WorkspaceCode => "local workspace index".to_owned(),
        CorpusId::Reference => "local reference index".to_owned(),
        CorpusId::Custom(id) => format!("local {id} index"),
    }
}

pub(super) fn resolve_baseline_selection(
    corpus: &CorpusId,
    project_root: Option<&Path>,
    selection_prefix: &str,
    target: &SearchBaselineTargetConfig,
    explicit_baseline: &BaselineRef,
) -> (Vec<BaselineRef>, String) {
    if baseline_has_explicit_selection(explicit_baseline) {
        return (vec![explicit_baseline.clone()], baseline_description(explicit_baseline));
    }

    if matches!(corpus, CorpusId::WorkspaceCode) && target.policy.is_configured() {
        if let Some(policy_selection) =
            resolve_workspace_policy_selection(project_root, &target.policy)
        {
            let baselines = policy_selection
                .candidate_branches()
                .into_iter()
                .map(|branch| BaselineRef {
                    corpus: corpus.clone(),
                    snapshot_id: None,
                    branch: Some(branch),
                    commit: None,
                })
                .collect::<Vec<_>>();
            return (baselines, policy_selection.selection_description());
        }
    }

    let baseline = baseline_ref_from_config(corpus.clone(), selection_prefix, target);
    (vec![baseline.clone()], baseline_description(&baseline))
}

fn baseline_has_explicit_selection(baseline: &BaselineRef) -> bool {
    baseline.snapshot_id.is_some() || baseline.branch.is_some() || baseline.commit.is_some()
}

fn resolve_workspace_policy_selection(
    project_root: Option<&Path>,
    policy: &SearchBaselinePolicyConfig,
) -> Option<project_model::ResolvedWorkspaceBranchPolicy> {
    let workspace_branch = resolve_workspace_branch(project_root);
    resolve_workspace_branch_policy(policy, workspace_branch.as_deref())
}

fn resolve_workspace_branch(project_root: Option<&Path>) -> Option<String> {
    project_root
        .and_then(current_git_branch)
        .or_else(|| resolve_env_value(&["CI_COMMIT_BRANCH", "CI_COMMIT_REF_NAME"]))
}

pub(super) fn resolve_workspace_support_status(
    project_root: Option<&Path>,
    policy: &SearchBaselinePolicyConfig,
    source: &RefreshableExternalBaselineSource,
) -> Option<ResolvedWorkspaceBaselineSupport> {
    if !policy.is_configured() {
        return None;
    }

    let workspace_branch = resolve_workspace_branch(project_root);
    let (resolved_baseline, snapshot) = source.resolve_snapshot().ok().flatten()?;
    let details = source.snapshot_details(&snapshot.id.0).ok().flatten()?;
    let snapshot_created_at = parse_timestamp_utc(&details.snapshot.created_at);
    let selected_branch =
        resolved_baseline.branch.as_deref().or(details.snapshot.branch.as_deref());

    evaluate_workspace_baseline_support_now(
        policy,
        workspace_branch.as_deref(),
        selected_branch,
        snapshot_created_at,
    )
}

/// The schemas both corpora actually connect to: the environment override first,
/// then the merged configuration.
///
/// Shared with the broker identity, which must change whenever a corpus would land
/// in a different schema. The fallback chain is the one the bootstrap uses; a second
/// copy for identity would drift from it.
pub fn effective_baseline_schemas(
    config: &project_model::SearchBaselineConfig,
) -> (Option<String>, Option<String>) {
    let workspace = resolve_schema(&["BSL_SEARCH_BASELINE_PG_SCHEMA"], &config.postgres);
    let reference = resolve_schema(
        &["BSL_SEARCH_REFERENCE_PG_SCHEMA", "BSL_SEARCH_BASELINE_PG_SCHEMA"],
        &config.postgres,
    );
    (workspace, reference)
}

pub(super) fn resolve_schema(
    schema_keys: &[&str],
    postgres: &SearchPostgresConfig,
) -> Option<String> {
    resolve_env_value(schema_keys)
        .filter(|v| !v.trim().is_empty())
        .or_else(|| postgres.schema.clone())
}

pub(super) fn resolve_schema_vec(
    schema_keys: &[String],
    postgres: &SearchPostgresConfig,
) -> Option<String> {
    resolve_env_value_from_vec(schema_keys)
        .filter(|v| !v.trim().is_empty())
        .or_else(|| postgres.schema.clone())
}

pub(super) fn resolve_env_value_from_vec(keys: &[String]) -> Option<String> {
    keys.iter().find_map(|key| env::var(key.as_str()).ok().filter(|value| !value.trim().is_empty()))
}

pub(super) fn resolve_env_value(keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| env::var(key).ok().filter(|value| !value.trim().is_empty()))
}
