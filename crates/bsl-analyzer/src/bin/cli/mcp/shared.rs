//! Upper adapter dispatch for the existing local broker.

mod startup;

use std::{collections::BTreeMap, fs, path::Path, sync::Arc, time::UNIX_EPOCH};

use anyhow::{Context, Result};
use mcp_server::broker::{
    daemon::{self, SharedSession},
    transport::{self, AdapterKind, AdmissionFailure, Handshake, LspChannel, LspControl},
    SharedBackendIdentity, SharedBackendKey,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use super::{
    broker_idle_ttl, broker_orphan_grace, broker_superseded_quiet, resolve_embedding_prefixes,
    ServerInputs,
};

pub(crate) const AUTO_DAEMON_ENV: &str = "BSL_SHARED_AUTO_DAEMON";

/// Prime the selected remote help publication only on a cold cache, before
/// deriving a rendezvous identity. Revalidation paths call identity directly
/// and therefore never perform network or corpus I/O.
pub(crate) fn prepare_platform_identity(source: &Path) -> Result<()> {
    let project = mcp_server::project::at(source)?;
    // An invalid selection serves no help (see `platform_help::bootstrap`): nothing to prime.
    let Ok(request) = platform_help::requested_source(Some(&project.config), source) else {
        return Ok(());
    };
    if let bsl_platform::PlatformHelpRequest::ExternalUrl(url) = request {
        let context = platform_help::LoadContext::from_environment();
        if platform_help::external::snapshot_fingerprint(&url, &context).is_none() {
            if let Err(error) = platform_help::external::load_url(&url, &context) {
                // Match platform-help's normal cold-cache behavior: an unavailable
                // source degrades to a missing help snapshot, not a failed server.
                tracing::debug!(%error, "external platform help cache prime failed");
            }
        }
    }
    Ok(())
}

pub(crate) fn identity(
    source: &Path,
    cache: &mcp_server::WorkspaceCacheLayout,
) -> Result<SharedBackendIdentity> {
    identity_with_platform(source, cache, false)
}

pub(crate) fn identity_variants(
    source: &Path,
    cache: &mcp_server::WorkspaceCacheLayout,
) -> Result<Vec<SharedBackendIdentity>> {
    let newer = identity_with_platform(source, cache, false)?;
    let legacy = identity_with_platform(source, cache, true)?;
    let mut out = vec![newer];
    if out[0] != legacy {
        out.push(legacy);
    }
    Ok(out)
}

fn identity_with_platform(
    source: &Path,
    cache: &mcp_server::WorkspaceCacheLayout,
    include_bundled_version: bool,
) -> Result<SharedBackendIdentity> {
    let project = mcp_server::project::at(source)?;
    cache.verify_project(&project)?;
    let config = &project.config;
    // Explicit allow-list: credential helper arguments and URL userinfo can carry
    // secrets, so never put them into a shared backend identity.
    let settings = safe_config_fingerprint(config);
    let embedding = resolve_embedding_prefixes(Some(source)).map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut config_hash = blake3::Hasher::new();
    config_hash.update(&settings);
    // The merged config records the file's schema, but an environment schema wins
    // over it at connect time. Key on where the corpora actually land, or a client
    // with a different schema variable would attach to a daemon serving another one.
    let (workspace_schema, reference_schema) =
        mcp_server::effective_baseline_schemas(&config.search.baseline);
    config_hash.update(format!("{workspace_schema:?}\0{reference_schema:?}").as_bytes());
    config_hash.update(b"\0pool-max\0");
    config_hash.update(
        &bsl_search::postgres_pool_max().map_err(|error| anyhow::anyhow!("{error}"))?.to_le_bytes(),
    );
    config_hash.update(&mcp_server::broker::workspace_topology_fingerprint(source).to_le_bytes());
    config_hash.update(
        &mcp_server::broker::embedding_config_fingerprint_with_prefixes(&embedding).to_le_bytes(),
    );
    let mut platform_hash = blake3::Hasher::new();
    fingerprint_requested_platform_source(
        &mut platform_hash,
        platform_help::requested_source(Some(config), source),
        include_bundled_version,
    );
    let platform = platform_hash.finalize();
    let stamp = cache.scope_stamp();
    let scope =
        blake3::hash(stamp.split_once(':').context("cache scope stamp missing")?.1.as_bytes());
    Ok(SharedBackendIdentity::new(
        source,
        cache.root(),
        *scope.as_bytes(),
        *config_hash.finalize().as_bytes(),
        *platform.as_bytes(),
        SharedBackendIdentity::current_exe_build_fingerprint()?,
    ))
}

fn safe_config_fingerprint(config: &project_model::ProjectConfig) -> Vec<u8> {
    use serde_json::json;

    let embedding = &config.search.baseline.embedding;
    let postgres = &config.search.baseline.postgres;
    let embedding_url =
        embedding.url.as_deref().map(mcp_server::broker::embedding_endpoint_identity);
    let safe = json!({
        "diagnostics": config.diagnostics.rules_json(),
        "diagnostics_baseline": format!("{:?}", config.diagnostics.baseline),
        "code_lens": [config.code_lens.show_cognitive_complexity, config.code_lens.show_cyclomatic_complexity],
        "formatting": [config.formatting.indent_size, config.formatting.use_tabs],
        "configuration_root": config.configuration_root,
        "configuration_dependency": config.configuration_dependency,
        "source_exclude": config.source_exclude,
        "target_platform_version": config.target_platform_version,
        "min_platform_version": config.min_platform_version,
        "compatibility_mode": config.compatibility_mode,
        "language": config.language,
        "extensions": format!("{:?}", config.extensions),
        "externals": format!("{:?}", config.externals),
        "search": {
            "backend": format!("{:?}", config.search.baseline.backend),
            "postgres": [postgres.host, postgres.port, postgres.dbname, postgres.schema, postgres.vault_role_base],
            "embedding": [embedding.model, embedding.dimension, embedding.provider, embedding_url,
                embedding.query_prefix, embedding.document_prefix, embedding.max_input_tokens,
                embedding.tokenizer_file, embedding.tokenizer_sha256],
            "workspace_code": format!("{:?}", config.search.baseline.workspace_code),
            "reference": format!("{:?}", config.search.baseline.reference),
        },
        "features": [config.features.type_narrowing, config.features.map_key_types, format!("{:?}", config.features.workspace_diagnostics), format!("{:?}", config.features.checked_environments)],
        "output_language": config.output.display_language,
        "analysis": format!("{:?}", config.analysis),
    });
    serde_json::to_vec(&safe).expect("safe config fingerprint serializes")
}

/// A selection the process cannot read is served as missing help rather than failing the
/// server (see `platform_help::bootstrap`), so it is an identity of its own, named by why
/// it was refused.
fn fingerprint_requested_platform_source(
    hasher: &mut blake3::Hasher,
    request: Result<bsl_platform::PlatformHelpRequest, String>,
    include_bundled_version: bool,
) {
    match request {
        Ok(request) => fingerprint_platform_source(hasher, &request, include_bundled_version),
        Err(reason) => {
            hasher.update(b"invalid\0");
            hasher.update(reason.as_bytes());
        }
    }
}

fn fingerprint_platform_source(
    hasher: &mut blake3::Hasher,
    request: &bsl_platform::PlatformHelpRequest,
    include_bundled_version: bool,
) {
    use bsl_platform::PlatformHelpRequest as Request;
    use platform_help::installed::{self, LoadContext};

    match request {
        Request::ExternalPath(path) => {
            hasher.update(b"external-path\0");
            stamp_path(hasher, path);
            let manifest = if path.is_dir() {
                path.join("manifest.json")
            } else if path.file_name().is_some_and(|name| name == "manifest.json") {
                path.to_path_buf()
            } else {
                path.parent().unwrap_or(Path::new(".")).join("manifest.json")
            };
            stamp_manifest(hasher, &manifest);
        }
        Request::Installed { path } => {
            hasher.update(b"installed\0");
            stamp_installed(hasher, path.as_deref(), &LoadContext::from_environment());
        }
        Request::Auto => {
            hasher.update(b"auto\0");
            let context = LoadContext::from_environment();
            if let Ok(pair) = installed::locate(None, &context) {
                stamp_installed_pair(hasher, &pair.dir, &pair.shcntx, &pair.shlang);
            } else {
                let snapshot = installed::AutoSnapshot::new(&context);
                stamp_slot_snapshot(hasher, snapshot.location());
                if include_bundled_version && !snapshot.location().exists() {
                    hasher.update(bsl_platform::BUNDLED_PLATFORM_VERSION.as_bytes());
                }
            }
        }
        Request::ExternalUrl(url) => {
            hasher.update(b"external-url\0");
            hasher.update(bsl_platform::redact_url(url).as_bytes());
            let context = LoadContext::from_environment();
            match platform_help::external::snapshot_fingerprint(url, &context) {
                Some(snapshot) => {
                    hasher.update(&snapshot);
                }
                None => {
                    hasher.update(b"external-snapshot-not-cached");
                }
            }
        }
        Request::Bundled => {
            hasher.update(b"bundled\0");
            if include_bundled_version {
                hasher.update(bsl_platform::BUNDLED_PLATFORM_VERSION.as_bytes());
            }
        }
        Request::None => {
            hasher.update(b"none\0");
        }
        Request::Unselected => {
            hasher.update(b"unselected\0");
        }
    }
}

fn stamp_installed(
    hasher: &mut blake3::Hasher,
    path: Option<&Path>,
    context: &platform_help::LoadContext,
) {
    if let Ok(pair) = platform_help::installed::locate(path, context) {
        stamp_installed_pair(hasher, &pair.dir, &pair.shcntx, &pair.shlang);
    } else {
        if let Some(path) = path {
            hasher.update(path.as_os_str().as_encoded_bytes());
        }
        for root in &context.discovery_roots {
            stamp_path(hasher, root);
        }
        if let Some(path) = &context.platform_path_env {
            hasher.update(path.as_encoded_bytes());
        }
    }
}

fn stamp_installed_pair(hasher: &mut blake3::Hasher, dir: &Path, shcntx: &Path, shlang: &Path) {
    hasher.update(dir.as_os_str().as_encoded_bytes());
    if let Some(version) = dir.file_name().and_then(|value| value.to_str()) {
        hasher.update(version.as_bytes());
    }
    stamp_path(hasher, shcntx);
    stamp_path(hasher, shlang);
}

fn stamp_slot_snapshot(hasher: &mut blake3::Hasher, slot: &Path) {
    let Ok(package_name) = fs::read_to_string(slot.join("current")) else {
        stamp_file_metadata(hasher, &slot.join("current"));
        return;
    };
    hasher.update(package_name.trim().as_bytes());
    let package = slot.join(package_name.trim());
    stamp_file_metadata(hasher, &package.join("manifest.json"));
    stamp_file_contents(hasher, &package.join("manifest.json"));
    stamp_file_metadata(hasher, &package.join("corpus.json"));
    stamp_file_metadata(hasher, &slot.join("source.json"));
    stamp_file_contents(hasher, &slot.join("source.json"));
}

fn stamp_manifest(hasher: &mut blake3::Hasher, path: &Path) {
    stamp_path(hasher, path);
    stamp_file_contents(hasher, path);
}

fn stamp_file_contents(hasher: &mut blake3::Hasher, path: &Path) {
    if fs::metadata(path).is_ok_and(|metadata| metadata.len() <= 1024 * 1024) {
        if let Ok(bytes) = fs::read(path) {
            hasher.update(blake3::hash(&bytes).as_bytes());
        }
    }
}

fn stamp_path(hasher: &mut blake3::Hasher, path: &Path) {
    hasher.update(path.as_os_str().as_encoded_bytes());
    stamp_file_metadata(hasher, path);
}

fn stamp_file_metadata(hasher: &mut blake3::Hasher, path: &Path) {
    if let Ok(metadata) = fs::metadata(path) {
        hasher.update(&metadata.len().to_le_bytes());
        if let Ok(modified) = metadata
            .modified()
            .and_then(|time| time.duration_since(UNIX_EPOCH).map_err(std::io::Error::other))
        {
            hasher.update(&modified.as_nanos().to_le_bytes());
        }
    } else {
        hasher.update(b"missing");
    }
}

/// Worker admission semaphores shared by every session of one daemon, so that
/// `max_concurrent` bounds a connection rather than each session attached to it.
#[derive(Default)]
struct ExecutorSlots(std::sync::Mutex<BTreeMap<String, Arc<tokio::sync::Semaphore>>>);

impl ExecutorSlots {
    fn profile(
        &self,
        connection: &str,
        executor: super::CheckExecutorConfig,
    ) -> Result<mcp_server::CheckExecutorProfile> {
        // The permit count is fixed when a semaphore is created, so a session that asks for a
        // different `max_concurrent` gets its own semaphore instead of resizing a running one.
        // Every other limit varies per session without splitting the connection's admission.
        let key = format!("{connection}\0{}", executor.max_concurrent);
        let mut profile = executor.into_profile()?;
        let mut slots = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        profile.semaphore = slots.entry(key).or_insert(profile.semaphore).clone();
        Ok(profile)
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct NativeContext {
    pub url: Option<String>,
    pub user: String,
    pub password: String,
    named: BTreeMap<String, NamedConnection>,
}

#[derive(Clone, Serialize, Deserialize)]
struct NamedConnection {
    url: Option<String>,
    user: String,
    password: String,
    allow_execute: bool,
    #[serde(default = "super::default_execute_timeout_ms")]
    execute_timeout_ms: u64,
    check_executor: Option<super::CheckExecutorConfig>,
    #[serde(default)]
    epf_module_check: bool,
}

impl NativeContext {
    pub(crate) fn from_caller(url: Option<String>, user: String, password: String) -> Result<Self> {
        let mut context = Self { url, user, password, named: BTreeMap::new() };
        if let Some(path) = std::env::var_os("BSL_ONEC_CONNECTIONS_FILE") {
            let contents = std::fs::read_to_string(path)?;
            let config: super::OnecConnectionsFile = serde_json::from_str(&contents)?;
            context.add_named(config)?;
        }
        Ok(context)
    }

    fn add_named(&mut self, config: super::OnecConnectionsFile) -> Result<()> {
        for (name, entry) in config.connections {
            onec_client::validate_execute_timeout_ms(entry.execute_timeout_ms)?;
            super::validate_epf_http(entry.epf_module_check, entry.url.as_deref())?;
            anyhow::ensure!(
                !name.trim().is_empty()
                    && entry.url.as_deref().is_none_or(|url| !url.trim().is_empty())
                    && (entry.url.is_some() || entry.check_executor.is_some()),
                "1C connection name must not be empty and needs url or check_executor"
            );
            if let Some(executor) = entry.check_executor.clone() {
                executor.into_profile()?;
            }
            let resolve = |key: &str| -> Result<String> {
                if key.is_empty() {
                    Ok(String::new())
                } else {
                    std::env::var(key)
                        .with_context(|| format!("missing environment variable {key}"))
                }
            };
            let (user, password) = if entry.url.is_some() {
                (resolve(&entry.user_env)?, resolve(&entry.password_env)?)
            } else {
                (String::new(), String::new())
            };
            self.named.insert(
                name,
                NamedConnection {
                    url: entry.url,
                    user,
                    password,
                    allow_execute: entry.allow_execute,
                    execute_timeout_ms: entry.execute_timeout_ms,
                    check_executor: entry.check_executor,
                    epf_module_check: entry.epf_module_check,
                },
            );
        }
        Ok(())
    }

    fn install(&self, config: &mut mcp_server::SessionConfig, slots: &ExecutorSlots) -> Result<()> {
        if let Some(url) = &self.url {
            config.set_onec_client(onec_client::Client::new(url, &self.user, &self.password));
        }
        for (name, native) in &self.named {
            onec_client::validate_execute_timeout_ms(native.execute_timeout_ms)?;
            super::validate_epf_http(native.epf_module_check, native.url.as_deref())?;
            let client = native
                .url
                .as_ref()
                .map(|url| {
                    onec_client::Client::new(url, &native.user, &native.password)
                        .with_execute_timeout_ms(native.execute_timeout_ms)
                })
                .transpose()?;
            let executor = native
                .check_executor
                .clone()
                .map(|executor| slots.profile(name, executor))
                .transpose()?;
            config.add_onec_connection(
                name.clone(),
                mcp_server::OnecConnection::with_optional_http(
                    client,
                    native.allow_execute,
                    executor,
                )
                .with_epf_module_check(native.epf_module_check),
            );
        }
        Ok(())
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct McpContext {
    #[serde(default)]
    pub worktree: Option<super::super::worktree::Request>,
    pub enable_tools: Vec<String>,
    pub native: NativeContext,
    pub supervisor_preset: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct LspContext {
    #[serde(default)]
    pub worktree: Option<super::super::worktree::Request>,
    pub initialize_params: Option<serde_json::Value>,
    pub announced_capabilities: Option<serde_json::Value>,
    pub next_server_request_id: i32,
    pub progress_generation: u64,
}

pub(crate) fn encode_context(context: &impl Serialize) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(context)?;
    anyhow::ensure!(
        bytes.len() <= transport::MAX_SESSION_CONTEXT_BYTES,
        "session context exceeds 1 MiB"
    );
    Ok(bytes)
}

pub(crate) async fn attach<S>(
    stream: &mut S,
    identity: SharedBackendIdentity,
    adapter: AdapterKind,
    context: &[u8],
) -> Result<()>
where
    S: tokio::io::AsyncRead + AsyncWrite + Unpin,
{
    transport::client_handshake(stream, &Handshake { identity, adapter }).await?;
    transport::exchange_session_context(stream, context).await
}

enum Admitted {
    Mcp(Box<mcp_server::SessionConfig>),
    Lsp(LspContext, Option<Box<mcp_server::worktree::Ticket>>),
}

/// Only the resolved project, native context and initial reservation belong in
/// admission. Enumeration, analysis and the optional index start after the reply.
struct Admission {
    source: std::path::PathBuf,
    cache: mcp_server::WorkspaceCacheLayout,
    expected: SharedBackendIdentity,
    preset: Option<NativeContext>,
    slots: ExecutorSlots,
    pool: mcp_server::worktree::Pool,
}

impl Admission {
    fn check(&self, adapter: AdapterKind, bytes: Vec<u8>) -> Result<Admitted, AdmissionFailure> {
        let reserve = |request: &Option<super::super::worktree::Request>| {
            let Some(request) = request else { return Ok(None) };
            if !identity(&self.source, &self.cache).is_ok_and(|id| id == self.expected) {
                return Err(AdmissionFailure::Binding);
            }
            let view = request
                .validate(&self.source, &self.cache, adapter == AdapterKind::Mcp)
                .map_err(|_| AdmissionFailure::Binding)?;
            self.pool.admit(view, self.cache.clone(), request.budget)
        };
        match adapter {
            AdapterKind::Lsp => {
                let context: LspContext =
                    serde_json::from_slice(&bytes).map_err(|_| AdmissionFailure::InvalidContext)?;
                let ticket = reserve(&context.worktree)?.map(Box::new);
                Ok(Admitted::Lsp(context, ticket))
            }
            AdapterKind::Mcp => {
                let context: McpContext =
                    serde_json::from_slice(&bytes).map_err(|_| AdmissionFailure::InvalidContext)?;
                mcp_server::contract::validate_enabled_tools(
                    mcp_server::McpProfile::Workspace,
                    &context.enable_tools,
                )
                .map_err(|_| AdmissionFailure::Credentials)?;
                let native = if context.supervisor_preset {
                    self.preset.as_ref().ok_or(AdmissionFailure::Credentials)?
                } else {
                    &context.native
                };
                let mut settings = mcp_server::SessionConfig::default();
                settings.set_worktree(reserve(&context.worktree)?);
                native
                    .install(&mut settings, &self.slots)
                    .map_err(|_| AdmissionFailure::Credentials)?;
                for tool in context.enable_tools {
                    settings.enable_tool(tool);
                }
                Ok(Admitted::Mcp(Box::new(settings)))
            }
        }
    }
}

pub(super) async fn run_daemon(inputs: ServerInputs) -> Result<()> {
    // Registered before the endpoint and the owner exist, so a stop signal never takes the
    // default action that would leave the writer lease looking live.
    let signal = super::shutdown_signal()?;
    SharedBackendIdentity::prefetch_build_fingerprint();
    let source = inputs.source_dir.clone().context("workspace daemon requires source")?;
    let source_for_policy = source.clone();
    let cache = inputs.workspace_cache.clone().context("workspace daemon requires cache")?;
    prepare_platform_identity(&source)?;
    // The launching client waits for its `initialize` answer through the whole daemon
    // start, and loading the help is the longest part of it: it runs while the daemon
    // derives its identity, binds the endpoint and takes the first session.
    let help_preload = Arc::new(std::sync::Mutex::new(Some(std::thread::spawn({
        let source = source.clone();
        move || bsl_analyzer::help_bootstrap::bootstrap_for_root(&source, None)
    }))));
    let expected = identity(&source, &cache)?;
    let key = SharedBackendKey::new(expected.clone());
    let preset = if std::env::var_os(AUTO_DAEMON_ENV).is_none() {
        Some(NativeContext::from_caller(inputs.onec_url, inputs.onec_user, inputs.onec_password)?)
    } else {
        None
    };
    let epoch = mcp_server::broker::process_epoch();
    let admission = Arc::new(Admission {
        source: source.clone(),
        cache: cache.clone(),
        expected: expected.clone(),
        preset,
        slots: ExecutorSlots::default(),
        pool: mcp_server::worktree::Pool::for_idle_ttl(broker_idle_ttl()),
    });
    let owner: Arc<tokio::sync::OnceCell<mcp_server::McpServer>> =
        Arc::new(tokio::sync::OnceCell::new());
    let mcp_readiness = Arc::new(startup::OwnerStartup::default());
    let markers_enabled = std::env::var_os("BSL_SHARED_BACKEND_MARKERS").is_some();
    let retiring = CancellationToken::new();
    let retired = retiring.clone();
    let shutdown_owner = owner.clone();
    let lease_owner = owner.clone();
    let on_session = move |hello: Handshake,
                           admitted: Admitted,
                           session,
                           stop: CancellationToken,
                           _retired: CancellationToken| {
        let owner = owner.clone();
        let mcp_readiness = mcp_readiness.clone();
        let source = source.clone();
        let cache = cache.clone();
        let expected = expected.clone();
        let retiring = retiring.clone();
        let help_preload = help_preload.clone();
        let epoch = epoch;
        if markers_enabled {
            tracing::info!(
                target: "bsl_analyzer::shared_backend",
                event = "session_attached",
                owner_epoch = epoch,
                adapter = match hello.adapter {
                    AdapterKind::Mcp => "mcp",
                    AdapterKind::Lsp => "lsp",
                },
                "shared backend session attached"
            );
        }
        async move {
            let initialized = async move {
                owner
                    .get_or_try_init(|| async {
                        if markers_enabled {
                            tracing::info!(
                                target: "bsl_analyzer::shared_backend",
                                event = "owner_init_start",
                                owner_epoch = epoch,
                                owner_init_id = epoch,
                                daemon_pid = std::process::id(),
                                "shared backend state initialization started"
                            );
                        }
                        let owner = tokio::task::spawn_blocking(move || {
                            anyhow::ensure!(
                                identity(&source, &cache)? == expected,
                                "workspace settings changed before daemon attach"
                            );
                            let preload =
                                help_preload.lock().unwrap_or_else(|p| p.into_inner()).take();
                            if let Some(preload) = preload {
                                let _ = preload.join();
                            }
                            bsl_analyzer::help_bootstrap::bootstrap_for_root(&source, None);
                            anyhow::ensure!(
                                identity(&source, &cache)? == expected,
                                "platform or workspace identity changed during daemon bootstrap"
                            );
                            let prefixes = resolve_embedding_prefixes(Some(&source))
                                .map_err(|e| anyhow::anyhow!("{e}"))?;
                            let identity_root = source.clone();
                            let identity_cache = cache.clone();
                            let state =
                                mcp_server::SharedState::shared_workspace_with_cache_and_prefixes(
                                    source,
                                    cache,
                                    Some(prefixes),
                                )?;
                            anyhow::ensure!(
                                state.set_backend_identity_check(move || {
                                    identity(&identity_root, &identity_cache)
                                        .is_ok_and(|current| current == expected)
                                }),
                                "workspace identity changed before adapter attach"
                            );
                            anyhow::Ok(mcp_server::McpServer::new(
                                mcp_server::McpProfile::Workspace,
                                state,
                            ))
                        })
                        .await??;
                        if markers_enabled {
                            tracing::info!(
                                target: "bsl_analyzer::shared_backend",
                                event = "owner_init_complete",
                                owner_epoch = epoch,
                                owner_init_id = epoch,
                                "shared backend state initialized"
                            );
                        }
                        let scope_stop = owner.shared_state().backend_retired();
                        tokio::spawn(async move {
                            scope_stop.cancelled().await;
                            retiring.cancel();
                        });
                        anyhow::Ok(owner)
                    })
                    .await
                    .cloned()
            };
            match (session, admitted) {
                (SharedSession::Mcp(stream), Admitted::Mcp(settings)) => {
                    let ready = {
                        let wait =
                            startup::wait_for_mcp_owner(&mcp_readiness, initialized, stop.clone());
                        tokio::pin!(wait);
                        let mut tick = tokio::time::interval(std::time::Duration::from_millis(100));
                        loop {
                            tokio::select! {
                                result = &mut wait => break result,
                                _ = tick.tick() => stream.touch(),
                            }
                        }
                    };
                    let server = match ready {
                        Ok(Some(server)) => server,
                        Ok(None) => return Ok(()),
                        Err(failure) => {
                            return mcp_server::refuse_initialization(stream, stop, failure).await;
                        }
                    };
                    server.shared_state().ensure_workspace_services();
                    mcp_server::serve_stream_with_shutdown(
                        server.for_session(*settings),
                        stream,
                        stop,
                    )
                    .await
                }
                (SharedSession::Lsp(channel), Admitted::Lsp(context, ticket)) => {
                    // The editor's `initialize` is answered from the project settings alone,
                    // so the session takes it before the owner exists: loading the platform
                    // help and the owner state is the longest part of a daemon start, and
                    // every later request waits for the owner anyway.
                    let runtime = tokio::runtime::Handle::current();
                    let workspace = move || -> anyhow::Result<mcp_server::WorkspaceHandle> {
                        let owner = runtime.block_on(initialized)?;
                        let state = owner.shared_state();
                        Ok(match ticket {
                            Some(ticket) => state.worktree_handle(*ticket),
                            None => state.workspace_handle(),
                        })
                    };
                    serve_lsp(channel, workspace, context, stop, _retired, epoch).await
                }
                _ => anyhow::bail!("adapter changed after admission"),
            }
        }
    };
    let stop = CancellationToken::new();
    let signalled = stop.clone();
    tokio::spawn(async move {
        match signal.await {
            Ok(()) => signalled.cancel(),
            Err(error) => tracing::warn!(%error, "waiting for a stop signal failed"),
        }
    });
    // Without a readable executable there is nothing to compare: the backend keeps today's
    // lifetime rather than guess.
    let supersede = match mcp_server::broker::supersede::ExeWatch::for_current_exe() {
        Ok(watch) => Some(mcp_server::broker::supersede::SupersedePolicy {
            quiet: broker_superseded_quiet(),
            superseded: Box::new(move || {
                if stdx::read_gate::is_paused_tree(&source_for_policy) {
                    return false;
                }
                mcp_server::project::at(&source_for_policy).is_ok() && watch.superseded()
            }),
        }),
        Err(error) => {
            tracing::warn!(%error, "executable not readable; a newer build will not retire this backend");
            None
        }
    };
    daemon::run_shared_with_supersede(
        key,
        move |adapter, bytes| {
            let check = Arc::clone(&admission);
            async move {
                tokio::task::spawn_blocking(move || check.check(adapter, bytes))
                    .await
                    .unwrap_or(Err(AdmissionFailure::InvalidContext))
            }
        },
        on_session,
        retired,
        stop,
        broker_orphan_grace(),
        broker_idle_ttl(),
        move || {
            let Some(server) = lease_owner.get() else { return (false, false) };
            let superseded = server.superseded();
            (superseded, superseded && server.graph_released())
        },
        move || {
            if let Some(server) = shutdown_owner.get() {
                server.shutdown();
            }
        },
        supersede,
    )
    .await
}

async fn serve_lsp(
    channel: LspChannel,
    workspace: impl FnOnce() -> anyhow::Result<mcp_server::WorkspaceHandle> + Send + 'static,
    context: LspContext,
    stop: CancellationToken,
    retired: CancellationToken,
    epoch: u64,
) -> Result<()> {
    let (io, mut controls, controls_out) = channel.into_parts();
    let context = if context.initialize_params.is_some() {
        match tokio::time::timeout(std::time::Duration::from_secs(5), controls.recv()).await? {
            Some(LspControl::ResumeLsp(bytes)) => {
                let resumed: LspContext = serde_json::from_slice(&bytes)?;
                anyhow::ensure!(
                    resumed.worktree == context.worktree
                        && resumed.initialize_params == context.initialize_params
                        && resumed.announced_capabilities == context.announced_capabilities
                        && resumed.next_server_request_id == context.next_server_request_id
                        && resumed.progress_generation == context.progress_generation,
                    "LSP resume context differs from attach context"
                );
                resumed
            }
            _ => anyhow::bail!("expected private ResumeLsp before resumed documents"),
        }
    } else {
        context
    };
    let (read, mut write) = tokio::io::split(io);
    let (input_tx, input_rx) = crossbeam_channel::bounded(32);
    let (output_tx, output_rx) = crossbeam_channel::bounded(32);
    let worker = tokio::task::spawn_blocking(move || {
        let connection = lsp_server::Connection { sender: output_tx, receiver: input_rx };
        match context.initialize_params {
            Some(params) => bsl_analyzer::main_loop_resumed(
                connection,
                workspace,
                params,
                context.announced_capabilities,
                context.next_server_request_id,
                context.progress_generation,
            ),
            None => bsl_analyzer::main_loop_shared(connection, workspace),
        }
    });
    let reader = tokio::spawn(async move {
        let mut read = tokio::io::BufReader::new(read);
        loop {
            match read_lsp_message(&mut read).await {
                Ok(Some(message)) => {
                    let mut pending = message;
                    loop {
                        match input_tx.try_send(pending) {
                            Ok(()) => break,
                            Err(crossbeam_channel::TrySendError::Full(message)) => {
                                pending = message;
                                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                            }
                            Err(crossbeam_channel::TrySendError::Disconnected(_)) => return,
                        }
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    tracing::debug!(%error, "LSP adapter input closed");
                    break;
                }
            }
        }
    });
    let (async_tx, mut async_rx) = tokio::sync::mpsc::channel(16);
    let output = tokio::task::spawn_blocking(move || {
        while let Ok(message) = output_rx.recv() {
            if async_tx.blocking_send(message).is_err() {
                break;
            }
        }
    });
    let writer = tokio::spawn(async move {
        while let Some(message) = async_rx.recv().await {
            write_lsp_message(&mut write, &message).await?;
        }
        write.shutdown().await?;
        anyhow::Ok(())
    });
    let mut worker = worker;
    let result = tokio::select! {
        result = &mut worker => result?,
        () = retired.cancelled() => {
            let _ = controls_out.send(LspControl::ScopeRetired { epoch, reason: "workspace configuration changed".into() }).await;
            reader.abort();
            worker.await?
        },
        () = stop.cancelled() => { reader.abort(); worker.await? },
    };
    reader.abort();
    output.await?;
    writer.await??;
    result
}

const LSP_HEADER_LIMIT: usize = 8192;

pub(crate) async fn read_lsp_message<R: AsyncBufRead + Unpin>(
    read: &mut R,
) -> Result<Option<lsp_server::Message>> {
    match read_lsp_body(read).await? {
        Some(body) => decode_lsp_message(&body).map(Some),
        None => Ok(None),
    }
}

/// The JSON body of the next LSP message, as its writer framed it.
pub(crate) async fn read_lsp_body<R: AsyncBufRead + Unpin>(
    read: &mut R,
) -> Result<Option<Vec<u8>>> {
    let mut length = None;
    let mut header_size = 0usize;
    loop {
        let mut line = String::new();
        // One byte past the limit is enough to tell an oversized header; reading the
        // rest of the line would buffer whatever a peer sends before the check.
        let remaining = (LSP_HEADER_LIMIT - header_size + 1) as u64;
        let count = (&mut *read).take(remaining).read_line(&mut line).await?;
        if count == 0 {
            anyhow::ensure!(header_size == 0, "truncated LSP header");
            return Ok(None);
        }
        header_size = header_size.checked_add(count).context("LSP header size overflow")?;
        anyhow::ensure!(header_size <= LSP_HEADER_LIMIT, "LSP header exceeds 8 KiB");
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').context("invalid LSP header")?;
        if name.eq_ignore_ascii_case("Content-Length") {
            anyhow::ensure!(length.is_none(), "duplicate LSP Content-Length");
            length = Some(value.trim().parse::<usize>()?);
        }
    }
    let length = length.context("LSP Content-Length missing")?;
    // The declared length is the peer's claim: buffer the body as it arrives, never
    // ahead of it.
    let mut bytes = Vec::new();
    let received = (&mut *read).take(u64::try_from(length)?).read_to_end(&mut bytes).await?;
    anyhow::ensure!(received == length, "truncated LSP body");
    Ok(Some(bytes))
}

pub(crate) fn decode_lsp_message(body: &[u8]) -> Result<lsp_server::Message> {
    let raw: serde_json::Value = serde_json::from_slice(body)?;
    // lsp-server represents both a missing result and JSON-RPC's valid `result: null`
    // as `None`. Restore the wire distinction, so a message written out again keeps it.
    let null_result = raw
        .as_object()
        .is_some_and(|object| object.get("result").is_some_and(serde_json::Value::is_null));
    // Moved, not cloned: a response carries a whole document's hints or diagnostics.
    let mut message: lsp_server::Message = serde_json::from_value(raw)?;
    if null_result {
        if let lsp_server::Message::Response(response) = &mut message {
            response.result = Some(serde_json::Value::Null);
        }
    }
    Ok(message)
}

pub(crate) async fn write_lsp_message<W: AsyncWrite + Unpin>(
    write: &mut W,
    message: &lsp_server::Message,
) -> Result<()> {
    let bytes = encode_lsp_message(message)?;
    write.write_all(format!("Content-Length: {}\r\n\r\n", bytes.len()).as_bytes()).await?;
    write.write_all(&bytes).await?;
    write.flush().await?;
    Ok(())
}

/// The body of `message` as the editor receives it: a complete JSON-RPC message, so the
/// LSP relay passes the backend's bodies on without parsing and writing them again.
pub(crate) fn encode_lsp_message(message: &lsp_server::Message) -> Result<Vec<u8>> {
    #[derive(Serialize)]
    struct JsonRpc<'a> {
        jsonrpc: &'static str,
        #[serde(flatten)]
        message: &'a lsp_server::Message,
    }
    let wire = JsonRpc { jsonrpc: "2.0", message };
    // A successful JSON-RPC response must carry `result`, even when its value is null.
    // lsp-server's typed Response cannot distinguish that from an absent result. Every
    // other message is written straight from its own tree, without a copy of it.
    if matches!(message, lsp_server::Message::Response(response) if response.error.is_none() && response.result.is_none())
    {
        let mut value = serde_json::to_value(&wire)?;
        if let Some(object) = value.as_object_mut() {
            object.insert("result".to_owned(), serde_json::Value::Null);
        }
        Ok(serde_json::to_vec(&value)?)
    } else {
        Ok(serde_json::to_vec(&wire)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epf_module_check_defaults_off_and_survives_session_round_trip() {
        for (extra, enabled) in [("", false), (",\"epf_module_check\":true", true)] {
            let config = serde_json::from_str(&format!(
                r#"{{"connections":{{"test":{{"url":"http://localhost/test"{extra}}}}}}}"#
            ))
            .unwrap();
            let mut native = NativeContext::default();
            native.add_named(config).unwrap();
            let native: NativeContext =
                serde_json::from_slice(&serde_json::to_vec(&native).unwrap()).unwrap();
            assert_eq!(native.named["test"].epf_module_check, enabled);
            let mut settings = mcp_server::SessionConfig::default();
            native.install(&mut settings, &ExecutorSlots::default()).unwrap();
        }
        let legacy: NativeContext = serde_json::from_str(r#"{"url":null,"user":"","password":"","named":{"test":{"url":"http://localhost/test","user":"","password":"","allow_execute":false,"check_executor":null}}}"#).unwrap();
        assert!(!legacy.named["test"].epf_module_check);
        let invalid = serde_json::from_str(r#"{"connections":{"test":{"epf_module_check":true,"check_executor":{"program":"/test/executor","handles_snippet":false}}}}"#).unwrap();
        assert!(NativeContext::default().add_named(invalid).is_err());
    }

    #[test]
    fn execute_timeout_survives_shared_context_and_validates_legacy_defaults() {
        for (field, expected) in [("", 30_000), (",\"execute_timeout_ms\":90000", 90_000)] {
            let config = serde_json::from_str(&format!(
                r#"{{"connections":{{"test":{{"url":"http://localhost/test"{field}}}}}}}"#
            ))
            .unwrap();
            let mut native = NativeContext::default();
            native.add_named(config).unwrap();
            let native: NativeContext =
                serde_json::from_slice(&serde_json::to_vec(&native).unwrap()).unwrap();
            assert_eq!(native.named["test"].execute_timeout_ms, expected);
            let mut settings = mcp_server::SessionConfig::default();
            native.install(&mut settings, &ExecutorSlots::default()).unwrap();
        }
        let invalid = serde_json::from_str(
            r#"{"connections":{"test":{"url":"http://localhost/test","execute_timeout_ms":0}}}"#,
        )
        .unwrap();
        assert!(NativeContext::default().add_named(invalid).is_err());
        let old: NativeContext = serde_json::from_str(r#"{"url":null,"user":"","password":"","named":{"test":{"url":"http://localhost/test","user":"","password":"","allow_execute":false,"check_executor":null}}}"#).unwrap();
        assert_eq!(old.named["test"].execute_timeout_ms, 30_000);
    }

    #[test]
    fn executor_only_connection_survives_the_session_context_round_trip() {
        let config: super::super::OnecConnectionsFile = serde_json::from_str(
            r#"{"connections":{"exec":{"check_executor":{"program":"/test/executor","args":["--a","b c"],"handles_snippet":true}}}}"#,
        )
        .unwrap();
        let mut native = NativeContext::default();
        native.add_named(config).unwrap();

        let bytes = serde_json::to_vec(&McpContext { native, ..McpContext::default() }).unwrap();
        let context: McpContext = serde_json::from_slice(&bytes).unwrap();
        let mut settings = mcp_server::SessionConfig::default();
        context.native.install(&mut settings, &ExecutorSlots::default()).unwrap();

        let named = &context.native.named["exec"];
        assert!(named.url.is_none(), "executor-only connection keeps no HTTP URL");
        let executor = named.check_executor.clone().expect("executor profile crosses the wire");
        let profile = executor.into_profile().unwrap();
        assert_eq!(profile.program, std::path::PathBuf::from("/test/executor"));
        assert_eq!(profile.args, ["--a", "b c"].map(std::ffi::OsString::from));
        assert!(profile.handles_snippet);
    }

    #[test]
    fn executor_semaphore_is_shared_by_sessions_of_one_connection() {
        let config = || -> super::super::OnecConnectionsFile {
            serde_json::from_str(
                r#"{"connections":{"exec":{"check_executor":{"program":"/x","max_concurrent":1,"handles_snippet":true}}}}"#,
            )
            .unwrap()
        };
        let mut native = NativeContext::default();
        native.add_named(config()).unwrap();
        let slots = ExecutorSlots::default();
        let executor = || native.named["exec"].check_executor.clone().unwrap();

        let first = slots.profile("exec", executor()).unwrap();
        let second = slots.profile("exec", executor()).unwrap();
        let other_connection = slots.profile("other", executor()).unwrap();

        assert!(Arc::ptr_eq(&first.semaphore, &second.semaphore));
        assert!(!Arc::ptr_eq(&first.semaphore, &other_connection.semaphore));
        let _held = first.semaphore.clone().try_acquire_owned().unwrap();
        assert_eq!(second.semaphore.available_permits(), 0, "the limit holds across sessions");
    }

    #[test]
    fn executor_semaphore_ignores_limits_other_than_max_concurrent() {
        let executor = |max_concurrent: usize,
                        timeout_ms: u64|
         -> super::super::CheckExecutorConfig {
            serde_json::from_str(&format!(
                r#"{{"program":"/x","max_concurrent":{max_concurrent},"timeout_ms":{timeout_ms},"handles_snippet":true}}"#
            ))
            .unwrap()
        };
        let slots = ExecutorSlots::default();
        let first = slots.profile("exec", executor(1, 120_000)).unwrap();
        let slower = slots.profile("exec", executor(1, 600_000)).unwrap();
        let wider = slots.profile("exec", executor(2, 120_000)).unwrap();

        assert!(Arc::ptr_eq(&first.semaphore, &slower.semaphore));
        assert!(!Arc::ptr_eq(&first.semaphore, &wider.semaphore));
    }

    #[test]
    fn named_connection_without_url_or_executor_is_rejected() {
        let config: super::super::OnecConnectionsFile =
            serde_json::from_str(r#"{"connections":{"empty":{}}}"#).unwrap();
        assert!(NativeContext::default().add_named(config).is_err());
    }

    #[test]
    fn shared_identity_changes_for_resolved_config_fields_outside_cache_scope() {
        let workspace = stdx::test_temp::tempdir().unwrap();
        std::fs::write(workspace.path().join("Configuration.xml"), "<Configuration/>").unwrap();
        let config_path = workspace.path().join("bsl-analyzer.toml");
        std::fs::write(&config_path, "[diagnostics.baseline]\npath = \"one.json\"\n").unwrap();
        let project = mcp_server::project::at(workspace.path()).unwrap();
        let cache = mcp_server::WorkspaceCacheLayout::for_project(
            &project,
            None,
            &std::env::current_dir().unwrap(),
            None,
        )
        .unwrap();
        let first = identity(workspace.path(), &cache).unwrap();

        std::fs::write(&config_path, "[diagnostics.baseline]\npath = \"two.json\"\n").unwrap();
        let second = identity(workspace.path(), &cache).unwrap();

        assert_ne!(
            SharedBackendKey::new(first).digest(),
            SharedBackendKey::new(second).digest(),
            "effective project config must fork the daemon rendezvous key",
        );
    }

    /// A server started without the broker serves an invalid help selection as missing
    /// help; the broker path must not refuse to start over the same selection.
    #[test]
    fn an_invalid_help_selection_is_an_identity_not_a_failure() {
        let fingerprint = |request| {
            let mut hasher = blake3::Hasher::new();
            fingerprint_requested_platform_source(&mut hasher, request, true);
            hasher.finalize()
        };
        let invalid = fingerprint(Err("the value looks like a URL but was not parsed".to_owned()));

        assert_ne!(invalid, fingerprint(Ok(bsl_platform::PlatformHelpRequest::None)));
        assert_ne!(invalid, fingerprint(Err("another reason".to_owned())));
    }

    #[test]
    fn safe_config_identity_excludes_credentials_and_embedding_url_userinfo() {
        let first_dir = stdx::test_temp::tempdir().unwrap();
        let second_dir = stdx::test_temp::tempdir().unwrap();
        let first = first_dir.path().join("bsl-analyzer.toml");
        let second = second_dir.path().join("bsl-analyzer.toml");
        std::fs::write(
            &first,
            "[search.baseline.embedding]\nurl = \"https://user:one@example.test/v1?api-version=1\"\n\
             [search.baseline.postgres.credential_helper]\nprogram = \"vault\"\nargs = [\"--token\", \"one\"]\n",
        )
        .unwrap();
        std::fs::write(
            &second,
            "[search.baseline.embedding]\nurl = \"https://other:two@example.test/v1?api-version=1#part\"\n\
             [search.baseline.postgres.credential_helper]\nprogram = \"vault\"\nargs = [\"--token\", \"two\"]\n",
        )
        .unwrap();
        let first = project_model::ProjectConfig::load_from_file(&first).unwrap();
        let second = project_model::ProjectConfig::load_from_file(&second).unwrap();

        assert_eq!(safe_config_fingerprint(&first), safe_config_fingerprint(&second));
    }

    #[test]
    fn the_map_key_types_flag_alone_forks_the_identity() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let load = |body: &str| {
            let path = dir.path().join("bsl-analyzer.toml");
            std::fs::write(&path, body).unwrap();
            project_model::ProjectConfig::load_from_file(&path).unwrap()
        };
        let on = load("[features]\nmap_key_types = true\n");
        let on_again = load("[features]\nmapKeyTypes = true\n");
        let off = load("[features]\nmap_key_types = false\n");

        assert_ne!(safe_config_fingerprint(&on), safe_config_fingerprint(&off));
        assert_eq!(
            safe_config_fingerprint(&on),
            safe_config_fingerprint(&on_again),
            "equal flags give equal identities, whatever the spelling"
        );
        assert_eq!(
            safe_config_fingerprint(&on),
            safe_config_fingerprint(&project_model::ProjectConfig::default()),
            "the default is the profile on"
        );
    }

    #[test]
    fn embedding_url_query_forks_the_identity() {
        let first_dir = stdx::test_temp::tempdir().unwrap();
        let second_dir = stdx::test_temp::tempdir().unwrap();
        let first = first_dir.path().join("bsl-analyzer.toml");
        let second = second_dir.path().join("bsl-analyzer.toml");
        std::fs::write(
            &first,
            "[search.baseline.embedding]\nurl = \"https://emb.example.test/v1/embed?api-version=2024-02-01\"\n",
        )
        .unwrap();
        std::fs::write(
            &second,
            "[search.baseline.embedding]\nurl = \"https://emb.example.test/v1/embed?api-version=2025-01-01\"\n",
        )
        .unwrap();
        let first = project_model::ProjectConfig::load_from_file(&first).unwrap();
        let second = project_model::ProjectConfig::load_from_file(&second).unwrap();

        assert_ne!(safe_config_fingerprint(&first), safe_config_fingerprint(&second));
    }

    #[test]
    fn platform_identity_tracks_external_manifest_changes_at_the_same_path() {
        let package = stdx::test_temp::tempdir().unwrap();
        let manifest = package.path().join("manifest.json");
        std::fs::write(&manifest, "{\"platform_version\":\"8.3.1\",\"sha256\":\"one\"}").unwrap();
        let request = bsl_platform::PlatformHelpRequest::ExternalPath(package.path().to_path_buf());
        let mut first = blake3::Hasher::new();
        fingerprint_platform_source(&mut first, &request, true);
        std::fs::write(&manifest, "{\"platform_version\":\"8.3.2\",\"sha256\":\"two\"}").unwrap();
        let mut second = blake3::Hasher::new();
        fingerprint_platform_source(&mut second, &request, true);

        assert_ne!(first.finalize(), second.finalize());
    }

    #[tokio::test]
    async fn framing_preserves_large_document_and_rejects_duplicate_lengths() {
        let expected = lsp_server::Message::Notification(lsp_server::Notification::new(
            "test".into(),
            "я".repeat(600_000),
        ));
        let (mut write, read) = tokio::io::duplex(4096);
        let send = tokio::spawn(async move {
            write_lsp_message(&mut write, &expected).await.unwrap();
        });
        let message =
            read_lsp_message(&mut tokio::io::BufReader::new(read)).await.unwrap().unwrap();
        assert!(
            matches!(message, lsp_server::Message::Notification(notification) if notification.params.as_str().unwrap().len() == 1_200_000)
        );
        send.await.unwrap();
        let bytes = b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}";
        assert!(read_lsp_message(&mut &bytes[..]).await.is_err());
    }

    #[tokio::test]
    async fn framing_stops_reading_a_header_line_at_the_header_limit() {
        let mut bytes = vec![b'A'; 1 << 20];
        bytes.extend_from_slice(b"\r\nContent-Length: 2\r\n\r\n{}");
        let mut unread = &bytes[..];
        assert!(read_lsp_message(&mut unread).await.is_err());
        let consumed = bytes.len() - unread.len();
        assert!(consumed <= 8193, "an oversized header line was read whole: {consumed} bytes");
    }

    /// The declared length is a peer's claim, not data: the body is buffered as it
    /// arrives. A length no allocation could satisfy, followed by a short body, is a
    /// truncated message rather than a failed reservation.
    #[tokio::test]
    async fn framing_buffers_a_body_only_as_it_arrives() {
        let bytes = format!("Content-Length: {}\r\n\r\n{{}}", usize::MAX);
        let error = read_lsp_message(&mut bytes.as_bytes()).await.unwrap_err();
        assert!(error.to_string().contains("truncated LSP body"), "{error:#}");
    }

    #[tokio::test]
    async fn framing_preserves_successful_null_results_in_both_directions() {
        fn framed_json(wire: &[u8]) -> serde_json::Value {
            let body_start = wire.windows(4).position(|window| window == b"\r\n\r\n").unwrap() + 4;
            serde_json::from_slice(&wire[body_start..]).unwrap()
        }

        let incoming = b"Content-Length: 39\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":10,\"result\":null}";
        let Some(lsp_server::Message::Response(response)) =
            read_lsp_message(&mut &incoming[..]).await.unwrap()
        else {
            panic!("a null result must remain a response");
        };
        assert_eq!(response.result, Some(serde_json::Value::Null));

        // The public writer is lsp-server's standard implementation; forwarding the typed
        // response through it must retain the explicit result property and JSON-RPC envelope.
        let mut public_wire = Vec::new();
        lsp_server::Message::Response(response).write(&mut public_wire).unwrap();
        let public_json = framed_json(&public_wire);
        assert!(public_json.get("result").is_some_and(serde_json::Value::is_null));
        assert_eq!(public_json["jsonrpc"], "2.0");

        let outgoing = lsp_server::Message::Response(lsp_server::Response {
            id: 11.into(),
            result: None,
            error: None,
        });
        let (mut writer, mut reader) = tokio::io::duplex(256);
        write_lsp_message(&mut writer, &outgoing).await.unwrap();
        drop(writer);
        let mut wire = Vec::new();
        reader.read_to_end(&mut wire).await.unwrap();
        let json = framed_json(&wire);
        assert!(json.get("result").is_some_and(serde_json::Value::is_null));
        assert_eq!(json["jsonrpc"], "2.0");
    }

    /// The LSP relay hands the backend's bodies to the editor as they are, so each one
    /// must already be the complete JSON-RPC message the editor expects.
    #[test]
    fn encoded_messages_carry_the_json_rpc_version() {
        let messages = [
            lsp_server::Message::Response(lsp_server::Response::new_ok(
                lsp_server::RequestId::from(3),
                serde_json::json!([{"label": "Имя:"}]),
            )),
            lsp_server::Message::Notification(lsp_server::Notification::new(
                "$/progress".into(),
                serde_json::json!({"token": 1}),
            )),
            lsp_server::Message::Request(lsp_server::Request::new(
                lsp_server::RequestId::from(4),
                "workspace/semanticTokens/refresh".into(),
                serde_json::Value::Null,
            )),
        ];
        for message in messages {
            let body = encode_lsp_message(&message).unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["jsonrpc"], "2.0", "{json}");
            assert_eq!(
                serde_json::to_value(decode_lsp_message(&body).unwrap()).unwrap(),
                serde_json::to_value(&message).unwrap()
            );
        }
    }

    /// The broker identity must move when the merged infrastructure moves, or a
    /// client with another endpoint attaches to a daemon serving the old one.
    #[test]
    fn safe_config_fingerprint_covers_the_infrastructure_settings() {
        let base = project_model::ProjectConfig::default();
        let fingerprint = |config: &project_model::ProjectConfig| safe_config_fingerprint(config);

        let mut host = base.clone();
        host.search.baseline.postgres.host = Some("other-host".to_owned());
        let mut schema = base.clone();
        schema.search.baseline.postgres.schema = Some("other-schema".to_owned());
        let mut role = base.clone();
        role.search.baseline.postgres.vault_role_base = Some("other-role".to_owned());
        let mut backend = base.clone();
        backend.search.baseline.backend = project_model::SearchBaselineBackend::Postgres;
        let mut embedding = base.clone();
        embedding.search.baseline.embedding.model = Some("other-model".to_owned());

        let reference = fingerprint(&base);
        for (name, config) in [
            ("host", host),
            ("schema", schema),
            ("role", role),
            ("backend", backend),
            ("embedding", embedding),
        ] {
            assert_ne!(reference, fingerprint(&config), "{name} must change the identity");
        }

        // Helper arguments and URL userinfo stay out: they can carry secrets.
        let mut secret = base.clone();
        secret.search.baseline.postgres.credential_helper.program = Some("same".to_owned());
        secret.search.baseline.postgres.credential_helper.args = vec!["first".to_owned()];
        let mut other_secret = secret.clone();
        other_secret.search.baseline.postgres.credential_helper.args = vec!["second".to_owned()];
        assert_eq!(fingerprint(&secret), fingerprint(&other_secret));
    }

    /// The broker key must follow every setting that decides where a corpus lands:
    /// the merged config, the environment schema and the pool limit. Helper arguments
    /// stay out, because a client changing them must still attach to the same daemon.
    ///
    /// Each derivation runs in a child process: the pool limit is cached for a
    /// process lifetime, and an environment schema is process state too.
    #[test]
    fn external_baseline_broker_identity() {
        const CHILD: &str = "BSL_BASELINE_IDENTITY_CHILD";
        const DIR: &str = "BSL_BASELINE_IDENTITY_DIR";
        let Some(dir) = std::env::var_os(DIR).map(std::path::PathBuf::from) else {
            let dir = stdx::test_temp::tempdir().unwrap();
            let config = dir.path().join("bsl-analyzer.toml");
            let write_helper = |args: &str| {
                std::fs::write(
                    &config,
                    format!(
                        "[search.baseline.postgres.credential_helper]\nprogram = \"helper\"\nargs = [{args}]\n"
                    ),
                )
                .unwrap();
            };
            write_helper("\"first\"");
            let digest = |envs: &[(&str, &str)]| -> String {
                let mut command = std::process::Command::new(std::env::current_exe().unwrap());
                command
                    .args([
                        "--exact",
                        "cli::mcp::shared::tests::external_baseline_broker_identity",
                        "--nocapture",
                    ])
                    .env(CHILD, "1")
                    .env(DIR, dir.path());
                for key in [
                    "BSL_SEARCH_BASELINE_CONFIG",
                    "BSL_SEARCH_BASELINE_PG_SCHEMA",
                    "BSL_SEARCH_REFERENCE_PG_SCHEMA",
                    "BSL_SEARCH_PG_POOL_MAX",
                ] {
                    command.env_remove(key);
                }
                for (key, value) in envs {
                    command.env(key, value);
                }
                let output = command.output().unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                assert!(
                    output.status.success(),
                    "{}{}",
                    stdout,
                    String::from_utf8_lossy(&output.stderr)
                );
                stdout
                    .lines()
                    .find_map(|line| line.strip_prefix("DIGEST="))
                    .unwrap_or_else(|| panic!("child printed no digest: {stdout}"))
                    .to_owned()
            };

            let base = digest(&[]);
            assert_eq!(base, digest(&[]), "the same input must give the same key");
            assert_ne!(
                base,
                digest(&[("BSL_SEARCH_BASELINE_PG_SCHEMA", "other-schema")]),
                "an environment schema must move the key"
            );
            assert_ne!(
                base,
                digest(&[("BSL_SEARCH_PG_POOL_MAX", "2")]),
                "the pool limit must move the key"
            );
            write_helper("\"second\"");
            assert_eq!(base, digest(&[]), "helper arguments must not move the key");
            return;
        };

        let source = dir;
        let project = mcp_server::project::at(&source).unwrap();
        let cache =
            mcp_server::WorkspaceCacheLayout::for_project_in_current_dir(&project, None, None)
                .unwrap();
        let identity = identity(&source, &cache).unwrap();
        println!("DIGEST={}", mcp_server::broker::SharedBackendKey::new(identity).digest());
    }
}
