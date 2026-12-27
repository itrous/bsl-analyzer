//! The one place this crate turns a workspace path into a [`Project`].
//!
//! A source set given on the command line is not on disk, so a call that only
//! receives a root path cannot see it. That matters here more than elsewhere:
//! the crate re-derives the project from a bare path in a dozen places — graph
//! scans, freshness checks, drift identity, the resident diagnostics host, the
//! broker key — and none of them can reach `SharedState`. Threading a spec
//! through every one of them would mean widening a dozen signatures whose
//! callers do not know about source sets either.
//!
//! Instead the override is process state, set once from argv before anything
//! builds a project, and consulted here. A server process serves exactly one
//! workspace with exactly one source set for its whole life, so there is nothing
//! for a second value to belong to. The scope stays inside this crate:
//! `project-model` gains no global, and `Project::new` keeps meaning what it
//! says everywhere else.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, OnceLock, PoisonError, RwLock};

use project_model::{Project, ProjectConfig, ProjectError, SourceSetOverride};

static OVERRIDE: OnceLock<SourceSetOverride> = OnceLock::new();

/// The external `[search.baseline]` infrastructure patch this process was launched with.
///
/// Like the source set it is process state: a server process serves one workspace
/// for its whole life, and every path that re-derives a project from a bare path —
/// including the reference bootstrap without a root — has to see the same patch.
static BASELINE_OVERRIDE: OnceLock<project_model::ExternalSearchBaseline> = OnceLock::new();

/// The root table each workspace's search engine serves, by the workspace's canonical spelling.
static SERVED_ROOTS: LazyLock<RwLock<HashMap<PathBuf, bsl_search::WorkspaceRoots>>> =
    LazyLock::new(RwLock::default);

/// Installs the source set this process was launched with.
///
/// Must run before anything builds a project — in particular before the broker
/// computes its backend key, which happens before a server exists at all.
/// Returns `false` if a source set was already installed, which only happens if
/// a caller violates that ordering; the first value wins, because a project
/// already built under it cannot be un-built.
pub fn set_source_set_override(source_set: SourceSetOverride) -> bool {
    OVERRIDE.set(source_set).is_ok()
}

/// The source set installed for this process, if any.
pub fn source_set_override() -> Option<&'static SourceSetOverride> {
    OVERRIDE.get()
}

/// Installs the external baseline patch for this process.
///
/// Must run before anything builds a project: the broker keys its daemon on the
/// merged configuration, and a key computed before the patch would name a different
/// backend than the one the daemon serves.
pub fn set_baseline_override(over: project_model::ExternalSearchBaseline) -> bool {
    BASELINE_OVERRIDE.set(over).is_ok()
}

/// The external baseline patch installed for this process, if any.
pub fn baseline_override() -> Option<&'static project_model::ExternalSearchBaseline> {
    BASELINE_OVERRIDE.get()
}

fn apply_baseline_override(config: &mut ProjectConfig) -> Result<(), ProjectError> {
    match BASELINE_OVERRIDE.get() {
        Some(over) => over.apply_to(config).map_err(ProjectError::ConfigLoad),
        None => Ok(()),
    }
}

/// The merged project configuration for an optional root.
///
/// `None` stays `None` only when neither a project file nor a patch contributes
/// anything; a patch against an absent project is a real configuration of defaults
/// plus the patch. The reference bootstrap takes this path because it has no root
/// when the reference profile serves without a workspace.
pub fn config(project_root: Option<&Path>) -> Result<Option<ProjectConfig>, ProjectError> {
    let loaded = match project_root {
        Some(root) => ProjectConfig::load(root)?,
        None => None,
    };
    match (loaded, BASELINE_OVERRIDE.get()) {
        (Some(mut config), Some(over)) => {
            over.apply_to(&mut config).map_err(ProjectError::ConfigLoad)?;
            Ok(Some(config))
        }
        (Some(config), None) => Ok(Some(config)),
        (None, Some(over)) => {
            let mut config = ProjectConfig::default();
            over.apply_to(&mut config).map_err(ProjectError::ConfigLoad)?;
            Ok(Some(config))
        }
        (None, None) => Ok(None),
    }
}

#[cfg(test)]
thread_local! {
    /// Derivations performed by [`at`] on this thread. Thread-local, because tests share one
    /// process: a process-wide count would absorb whatever the other tests load meanwhile.
    static AT_DERIVATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The number of [`at`] derivations this thread has performed so far.
#[cfg(test)]
pub(crate) fn at_derivations() -> usize {
    AT_DERIVATIONS.with(std::cell::Cell::get)
}

/// Builds the project at `root` under this process's source set.
pub fn at(root: &Path) -> Result<Project, ProjectError> {
    #[cfg(test)]
    AT_DERIVATIONS.with(|derivations| derivations.set(derivations.get() + 1));
    let mut config = ProjectConfig::load(root)?.unwrap_or_default();
    apply_baseline_override(&mut config)?;
    if let Some(source_set) = OVERRIDE.get() {
        source_set.apply_to(&mut config);
    }
    Project::with_config(root, config)
}

/// The root table for one project: the configuration root plus every declared extension,
/// identified relative to the PROJECT directory — the identity [`bsl_search::WorkspaceRoots`]
/// documents and the one stored rows carry across restarts.
///
/// It lives beside [`at`] for the same reason [`at`] does: more than one subsystem needs the
/// table, and two of them — the search engine and the diagnostics resident — must agree on it
/// exactly. Agreement that follows from calling one constructor cannot drift; agreement between
/// two constructors is a claim someone has to keep true.
///
/// The ids are the ones the workspace's search engine serves ([`record_served_roots`]): a root
/// declared through a link keeps its id when the link is retargeted
/// ([`bsl_search::WorkspaceRoots::inheriting_root_ids`]), while a fresh build would mint one from
/// the new target. Search hands its ids out in every hit, and a caller passes them on to any other
/// tool, so a table that took the fresh ids would call the id search just returned unknown. Before
/// the engine serves anything there is nothing to inherit from, and the fresh build is the table.
///
/// Rejected roots come back rather than being logged here. Whether a dropped root is worth a
/// line depends on how often the caller runs: the boot builds this once, while the resident
/// rebuilds on every config drift, and a warning repeated per rebuild buries the one that is
/// actually new. Callers that run once say it with [`warn_about_rejected_roots`].
///
/// **No structural test forbids a second hand-built root set anywhere in this crate, and
/// that is a decision.** Such a test can only scan source text, and telling a call from a
/// mention — or from a longer identifier ending in the same name — is Rust's lexical
/// grammar, which a text scan approximates and never matches. The accessor used as a
/// function value, a comment standing between the name and its parenthesis, a parenthetical
/// aside in prose: each falls on a different side of whatever line the scan draws, and
/// moving the line to admit one form expels another. What guards each root set instead is
/// behavioural, and each set has its own: this table has a boot test, so has the graph's scan
/// universe, and the hub's declared targets are read back on a second boot over a matching
/// graph cache — the one boot path that leaves them alone (see `state::bootstrap`).
pub fn workspace_roots(
    project: &Project,
    excluded: &[std::path::PathBuf],
) -> (bsl_search::WorkspaceRoots, Vec<bsl_search::RejectedRoot>) {
    // External objects register like extensions: their own root id keeps their
    // files apart from a same-named object inside the configuration.
    let extensions: Vec<std::path::PathBuf> = project
        .extension_paths()
        .iter()
        .chain(project.external_paths())
        .map(|(_, path)| path.clone())
        .collect();
    let (roots, rejected) = bsl_search::WorkspaceRoots::build_optional(
        &project.root,
        project.semantic_base_path(),
        &extensions,
    );
    let fresh = roots
        .with_extension_names(project.extension_paths())
        .with_excluded(excluded.to_vec())
        .with_user_excluded(project.source_exclusions());
    let served = SERVED_ROOTS.read().unwrap_or_else(PoisonError::into_inner);
    let roots = match served.get(fresh.workspace_canonical()) {
        Some(served) => served.inheriting_root_ids(&fresh),
        None => fresh,
    };
    (roots, rejected)
}

/// Records the root table the workspace's search engine serves from now on, so that every later
/// [`workspace_roots`] of that workspace is stated under its ids.
///
/// Called wherever the engine's table changes — its boot and every applied root transition —
/// and nowhere else: the recorded table is a statement about the engine, not a cache of builds.
pub fn record_served_roots(roots: &bsl_search::WorkspaceRoots) {
    SERVED_ROOTS
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(roots.workspace_canonical().to_path_buf(), roots.clone());
}

/// Name every root that did not make it into the table, with its reason: a silently dropped
/// root looks exactly like a tree nobody edited.
pub fn warn_about_rejected_roots(rejected: &[bsl_search::RejectedRoot]) {
    for rejection in rejected {
        tracing::warn!(
            path = ?rejection.path,
            reason = ?rejection.reason,
            "extension root is not registered in the search index",
        );
    }
}

/// Grace window before declaring a workspace scope mismatch terminal: `git switch` /
/// `git checkout` briefly remove and recreate `Configuration.xml`, so a single unlucky
/// read re-checks before tearing down a live MCP session.
const SCOPE_MISMATCH_GRACE_TOTAL: std::time::Duration = std::time::Duration::from_millis(350);
const SCOPE_MISMATCH_GRACE_STEP: std::time::Duration = std::time::Duration::from_millis(50);

/// Outcome of re-checking the workspace project scope against the active cache layout.
pub(crate) enum ScopeVerification {
    Valid(Box<Project>),
    /// A workspace disk transaction owns the gate; defer verification to the next cycle.
    Deferred,
    /// Interrupted by an ordinary owner stop/supersession (not a scope change).
    Stopped,
    Mismatch {
        reason: String,
        project: Option<Box<Project>>,
    },
}

fn may_be_transient_missing_config(project: Option<&Project>) -> bool {
    match project {
        // Unreadable/half-written bsl-analyzer.toml or missing configured root.
        None => true,
        // Configuration descriptor transiently vanished (e.g. git switch / checkout).
        Some(project) => match project.configuration_path() {
            None => true,
            Some(cfg_dir) => {
                let has_xml = bsl_conventions::find_child_ci_in(
                    &bsl_conventions::RealFs,
                    cfg_dir,
                    bsl_conventions::ConventionalName::ConfigurationXml.canonical(),
                )
                .is_some();
                let has_edt = bsl_conventions::find_child_ci_in(
                    &bsl_conventions::RealFs,
                    cfg_dir,
                    bsl_conventions::ConventionalName::Configuration.canonical(),
                )
                .is_some_and(|dir| {
                    bsl_conventions::find_child_ci_in(
                        &bsl_conventions::RealFs,
                        &dir,
                        bsl_conventions::ConventionalName::ConfigurationMdo.canonical(),
                    )
                    .is_some()
                });
                !(has_xml || has_edt)
            }
        },
    }
}

/// Re-validate `root` against `cache`, retrying through [`SCOPE_MISMATCH_GRACE_TOTAL`] when
/// `Configuration.xml` or `bsl-analyzer.toml` is transiently missing/unreadable so atomic VCS
/// checkouts do not kill a live session. Valid scope edits (e.g. changing `[source].exclude`)
/// report mismatch immediately without stalling rebind. Releases `disk_gate` between probes so
/// a concurrent disk transaction never waits on the grace pause.
pub(crate) fn verify_project_with_grace(
    root: &Path,
    cache: Option<&crate::cache::WorkspaceCacheLayout>,
    stop: Option<&crate::state::OwnerStop>,
    disk_gate: Option<&ide_host_core::WorkspaceDiskGate>,
) -> ScopeVerification {
    let probe = || {
        let _disk_read = match disk_gate {
            Some(gate) => match gate.try_read() {
                Ok(guard) => Some(guard),
                Err(_) => return ScopeVerification::Deferred,
            },
            None => None,
        };
        let project = match at(root) {
            Ok(project) => project,
            Err(error) => {
                return ScopeVerification::Mismatch { reason: error.to_string(), project: None };
            }
        };
        if let Some(cache) = cache {
            if let Err(error) = cache.verify_project(&project) {
                return ScopeVerification::Mismatch {
                    reason: error.to_string(),
                    project: Some(Box::new(project)),
                };
            }
        }
        ScopeVerification::Valid(Box::new(project))
    };
    if stop.is_some_and(crate::state::OwnerStop::is_stopped) {
        return ScopeVerification::Stopped;
    }
    let (mut last_error, mut last_project) = match probe() {
        ScopeVerification::Mismatch { reason, project } => (reason, project),
        other => return other,
    };
    if !may_be_transient_missing_config(last_project.as_deref()) {
        return ScopeVerification::Mismatch { reason: last_error, project: last_project };
    }
    let deadline = std::time::Instant::now() + SCOPE_MISMATCH_GRACE_TOTAL;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return ScopeVerification::Mismatch { reason: last_error, project: last_project };
        }
        let pause = remaining.min(SCOPE_MISMATCH_GRACE_STEP);
        if let Some(stop) = stop {
            if stop.sleep(pause) {
                return ScopeVerification::Stopped;
            }
        } else {
            std::thread::sleep(pause);
        }
        match probe() {
            ScopeVerification::Mismatch { reason, project } => {
                last_error = reason;
                last_project = project;
                if !may_be_transient_missing_config(last_project.as_deref()) {
                    return ScopeVerification::Mismatch {
                        reason: last_error,
                        project: last_project,
                    };
                }
            }
            other => return other,
        }
    }
}

/// Outcome of one scope-guard step in `state::bootstrap`'s watcher loop.
pub(crate) enum GuardStep {
    Continue,
    Deferred,
    Break,
}

/// Evaluate one pending scope check for the background workspace-cache-scope guard.
pub(crate) fn run_scope_guard_step(
    root: &Path,
    cache: &crate::cache::WorkspaceCacheLayout,
    lease: &crate::workspace_lease::WorkspaceLease,
    owners: &crate::state::OwnerStop,
    gate: &ide_host_core::WorkspaceDiskGate,
) -> GuardStep {
    match verify_project_with_grace(root, Some(cache), Some(owners), Some(gate)) {
        ScopeVerification::Deferred => GuardStep::Deferred,
        ScopeVerification::Stopped => GuardStep::Break,
        ScopeVerification::Mismatch { project, .. } => {
            if let Some(project) = project {
                lease.report_external_discovery(&project);
            }
            tracing::warn!("workspace project inputs could not be accepted");
            owners.stop_for_scope_change();
            if owners.is_stopped() {
                GuardStep::Break
            } else {
                GuardStep::Continue
            }
        }
        ScopeVerification::Valid(project) => {
            lease.report_external_discovery(&project);
            if owners.holds_invalid_configuration() || !owners.backend_identity_matches() {
                tracing::warn!("workspace backend identity changed; stopping this backend");
                owners.stop_for_scope_change();
                if owners.is_stopped() {
                    return GuardStep::Break;
                }
            }
            GuardStep::Continue
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reference corpus is built without a workspace root, so the patch must
    /// reach `config(None)` there too — and it must stay the snapshot the process
    /// installed even after the file is rewritten.
    ///
    /// Runs in a child process: the override is process state and must not leak
    /// into the other tests of this binary.
    #[test]
    fn external_baseline_mcp_corpora_and_process_snapshot() {
        const CHILD: &str = "BSL_BASELINE_CONFIG_CHILD";
        const DIR: &str = "BSL_BASELINE_CONFIG_CHILD_DIR";
        let Some(dir) = std::env::var_os(DIR).map(std::path::PathBuf::from) else {
            let dir = stdx::test_temp::tempdir().unwrap();
            std::fs::write(
                dir.path().join("external.toml"),
                "[search.baseline]\nbackend = \"postgres\"\n[search.baseline.postgres]\nhost = \"first-host\"\ndbname = \"db\"\nschema = \"schema\"\nvault_role_base = \"role\"\n[search.baseline.postgres.credential_helper]\nprogram = \"helper\"\n",
            )
            .unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "project::tests::external_baseline_mcp_corpora_and_process_snapshot",
                ])
                .env(CHILD, "1")
                .env(DIR, dir.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };

        assert_eq!(std::env::var_os(CHILD).as_deref(), Some(std::ffi::OsStr::new("1")));
        let path = dir.join("external.toml");
        let over = project_model::ExternalSearchBaseline::load(&path).unwrap();
        assert!(set_baseline_override(over));

        let merged = config(None).unwrap().expect("a patch against defaults is still a config");
        assert_eq!(merged.search.baseline.postgres.host.as_deref(), Some("first-host"));
        // The workspace path goes through `at`, which builds a `Project`: assert that the
        // patch reaches it too, not only the root-less accessor the reference uses.
        let workspace = at(&dir).unwrap();
        assert_eq!(workspace.config.search.baseline.postgres.host.as_deref(), Some("first-host"));

        std::fs::write(
            &path,
            "[search.baseline]\nbackend = \"postgres\"\n[search.baseline.postgres]\nhost = \"second-host\"\ndbname = \"db\"\nschema = \"schema\"\nvault_role_base = \"role\"\n[search.baseline.postgres.credential_helper]\nprogram = \"helper\"\n",
        )
        .unwrap();
        let again = config(None).unwrap().unwrap();
        assert_eq!(
            again.search.baseline.postgres.host.as_deref(),
            Some("first-host"),
            "a running process keeps its snapshot"
        );

        let fresh = project_model::ExternalSearchBaseline::load(&path).unwrap();
        let mut defaults = ProjectConfig::default();
        fresh.apply_to(&mut defaults).unwrap();
        assert_eq!(defaults.search.baseline.postgres.host.as_deref(), Some("second-host"));
    }

    #[test]
    fn scope_grace_survives_transient_config_vanish_and_rejects_permanent_removal() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let cfg_dir = root.join("src/cf");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_xml = cfg_dir.join("Configuration.xml");
        let xml = "<Configuration/>";
        std::fs::write(&cfg_xml, xml).unwrap();
        std::fs::write(root.join("bsl-analyzer.toml"), "[source]\nroot = \"src/cf\"\n").unwrap();

        let project = at(root).expect("initial project");
        let cache = crate::cache::WorkspaceCacheLayout::for_project(
            &project,
            Some(&root.join(".cache")),
            root,
            None,
        )
        .expect("cache layout");

        std::fs::remove_file(&cfg_xml).unwrap();
        let restore_path = cfg_xml.clone();
        let restorer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            std::fs::write(restore_path, xml).unwrap();
        });
        assert!(
            matches!(
                verify_project_with_grace(root, Some(&cache), None, None),
                ScopeVerification::Valid(_)
            ),
            "transient Configuration.xml vanish must recover inside grace window"
        );
        restorer.join().unwrap();

        std::fs::remove_file(&cfg_xml).unwrap();
        assert!(
            matches!(
                verify_project_with_grace(root, Some(&cache), None, None),
                ScopeVerification::Mismatch { .. }
            ),
            "permanent scope change must still fail after grace window"
        );
    }
}
