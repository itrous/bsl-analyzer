//! Startup selection of the platform help corpus.
//!
//! The application calls [`bootstrap`] once, after reading the project
//! configuration and before anything consults `bsl_platform` — metadata parsing,
//! analysis, MCP indexing. The chosen source is loaded here, at the application
//! boundary, and published as the process-wide snapshot; lookups never do I/O.
//! A server that must answer its client first calls [`bootstrap_in_background`]
//! instead: a lookup made before the load ends waits for it.
//! A different source configured later is reported by [`source_change_warning`]
//! and takes effect after a restart.

pub mod external;
pub mod identity;
pub mod installed;
pub mod package;

use std::path::{Path, PathBuf};

use bsl_platform::{
    install_platform_help_with, InstallOutcome, PlatformData, PlatformHelp, PlatformHelpOrigin,
    PlatformHelpRequest, PlatformHelpSourceKind, PlatformSnapshot,
};
pub use identity::{output_paths_for_config, prime_external_cache, source_identity_fingerprint};
pub use installed::LoadContext;
use project_model::{PlatformHelpSelection, ProjectConfig};

/// The variable that named the corpus mirror of the removed download step.
/// Ignoring it would silently leave a user who set it without the corpus.
pub const RETIRED_PINNED_URL_ENV: &str = "BSL_PLATFORM_HELP_PINNED_URL";

/// What named the help source a process runs with.
enum SourceOrigin {
    /// The `[platform_help]` section, or the build default when it is absent.
    Configuration,
    /// [`bsl_platform::CORPUS_ENV`] stood in for the missing section.
    Environment,
    /// The section decided; [`bsl_platform::CORPUS_ENV`] is set and unused.
    EnvironmentIgnored,
}

/// The variable's value: `None` when unset, empty or blank; a URL for `http`
/// and `https`, otherwise a path.
fn corpus_from_environment() -> Result<Option<PlatformHelpRequest>, String> {
    match std::env::var_os(bsl_platform::CORPUS_ENV) {
        Some(value) => parse_corpus_value(value),
        None => Ok(None),
    }
}

fn parse_corpus_value(value: std::ffi::OsString) -> Result<Option<PlatformHelpRequest>, String> {
    // A value that is not UTF-8 is still classified, by its lossy reading: a
    // URL with a stray byte must not be printed as a path.
    let lossy = value.to_string_lossy();
    let text = lossy.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let has_scheme = |scheme: &str| {
        text.get(..scheme.len()).is_some_and(|head| head.eq_ignore_ascii_case(scheme))
    };
    if has_scheme("https://") || has_scheme("http://") {
        Ok(Some(PlatformHelpRequest::ExternalUrl(text.to_owned())))
    } else if bsl_platform::is_url_like(text) {
        // Printed as a path it would reach the log with whatever secrets it holds.
        Err(format!(
            "{}: the value looks like a URL but was not parsed (it is not shown); use an \
             `http://` or `https://` URL, or a path, or `[platform_help]` with `path`",
            bsl_platform::CORPUS_ENV
        ))
    } else {
        Ok(Some(PlatformHelpRequest::ExternalPath(value.into())))
    }
}

/// The help source a configuration asks for; the build default when it names none.
pub fn requested_source(
    config: Option<&ProjectConfig>,
    project_root: &Path,
) -> Result<PlatformHelpRequest, String> {
    resolve_source(config, project_root).map(|(request, _)| request)
}

fn resolve_source(
    config: Option<&ProjectConfig>,
    project_root: &Path,
) -> Result<(PlatformHelpRequest, SourceOrigin), String> {
    let selection = match config {
        Some(config) => config.platform_help_selection(project_root).map_err(|e| e.to_string())?,
        None => None,
    };
    let mut origin = SourceOrigin::Configuration;
    let request = match selection {
        // A corpus named for the process stands in for an unset configuration,
        // which is how the corpus-contract suite runs the application.
        None => match corpus_from_environment()? {
            Some(request) => {
                origin = SourceOrigin::Environment;
                request
            }
            None => PlatformHelpRequest::default_for_build(),
        },
        Some(selection) => {
            if matches!(corpus_from_environment(), Ok(Some(_)) | Err(_)) {
                origin = SourceOrigin::EnvironmentIgnored;
            }
            match selection {
                PlatformHelpSelection::Bundled => PlatformHelpRequest::Bundled,
                PlatformHelpSelection::Installed { path } => {
                    PlatformHelpRequest::Installed { path }
                }
                PlatformHelpSelection::ExternalPath(path) => {
                    PlatformHelpRequest::ExternalPath(path)
                }
                PlatformHelpSelection::ExternalUrl(url) => PlatformHelpRequest::ExternalUrl(url),
                PlatformHelpSelection::Auto => PlatformHelpRequest::Auto,
                PlatformHelpSelection::None => PlatformHelpRequest::None,
            }
        }
    };
    if request == PlatformHelpRequest::Auto
        && std::env::var_os(RETIRED_PINNED_URL_ENV).is_some_and(|value| !value.is_empty())
    {
        return Err(format!(
            "{RETIRED_PINNED_URL_ENV} is no longer supported: `auto` does not download a corpus; \
             unset it, or use `source = \"external\"` with the `url` of a help package"
        ));
    }
    Ok((request, origin))
}

/// Loads `request`. Never fails: a source that cannot deliver yields an empty
/// selection carrying the reason, and an explicit source is never replaced by
/// another one.
pub fn load(request: &PlatformHelpRequest) -> PlatformHelp {
    load_with(request, &LoadContext::from_environment())
}

/// [`load`] with explicit cache and discovery locations.
pub fn load_with(request: &PlatformHelpRequest, context: &LoadContext) -> PlatformHelp {
    if let Some(help) = PlatformHelp::without_io(request) {
        return help;
    }
    match request {
        PlatformHelpRequest::ExternalPath(path) => load_external_path(request, path),
        PlatformHelpRequest::Installed { path } => {
            load_installed(request, path.as_deref(), context)
        }
        PlatformHelpRequest::Auto => load_auto(request, context),
        PlatformHelpRequest::ExternalUrl(url) => load_external_url(request, url, context),
        PlatformHelpRequest::Bundled
        | PlatformHelpRequest::None
        | PlatformHelpRequest::Unselected => {
            unreachable!("resolved without I/O")
        }
    }
}

/// A verified corpus decoded into a selection, or the reason it is unusable.
fn decode(
    request: &PlatformHelpRequest,
    corpus: package::VerifiedCorpus,
    source: PlatformHelpSourceKind,
    location: &Path,
) -> Result<PlatformHelp, String> {
    let snapshot = PlatformSnapshot::from_corpus_json(&corpus.bytes)
        .map_err(|error| format!("{}: invalid help corpus: {error}", location.display()))?;
    Ok(PlatformHelp::loaded(
        request.clone(),
        snapshot,
        PlatformHelpOrigin {
            source,
            location: Some(location.display().to_string()),
            platform_version: corpus.manifest.and_then(|m| m.platform_version),
            digest: Some(corpus.sha256),
        },
    ))
}

fn load_external_url(
    request: &PlatformHelpRequest,
    url: &str,
    context: &LoadContext,
) -> PlatformHelp {
    let shown = bsl_platform::redact_url(url);
    let result = external::load_url(url, context).and_then(|(corpus, cache, stale_reason)| {
        if let Some(reason) = &stale_reason {
            tracing::warn!(url = %shown, %reason, "serving the last valid package downloaded from this URL");
        }
        let mut help = decode(request, corpus, PlatformHelpSourceKind::External, &cache)
            .map_err(|reason| match &stale_reason {
                Some(fetch) => {
                    format!("{shown}: {fetch}; the last downloaded package is unusable: {reason}")
                }
                None => reason,
            })?;
        if let Some(origin) = help.origin.as_mut() {
            origin.location = Some(shown.clone());
        }
        Ok(help)
    });
    result.unwrap_or_else(|reason| PlatformHelp::missing(request.clone(), reason))
}

fn load_installed(
    request: &PlatformHelpRequest,
    path: Option<&Path>,
    context: &LoadContext,
) -> PlatformHelp {
    let result = installed::locate(path, context).and_then(|pair| {
        let corpus = installed::installed_corpus(&pair, context)?;
        decode(request, corpus, PlatformHelpSourceKind::Installed, &pair.dir)
    });
    result.unwrap_or_else(|reason| PlatformHelp::missing(request.clone(), reason))
}

/// The installation when there is one — reusing the `auto` snapshot while its
/// archives are unchanged — else the saved `auto` snapshot, else the built-in
/// interface facts with the reason nothing richer serves. `auto` never
/// touches the network.
fn load_auto(request: &PlatformHelpRequest, context: &LoadContext) -> PlatformHelp {
    match load_local_auto(request, context) {
        Ok(help) => help,
        Err(local) => PlatformHelp::bundled(request.clone(), Some(local)),
    }
}

/// The saved snapshot or the installation: the reason when neither serves.
fn load_local_auto(
    request: &PlatformHelpRequest,
    context: &LoadContext,
) -> Result<PlatformHelp, String> {
    let saved = installed::AutoSnapshot::new(context);
    let saved_help = || {
        saved.read().and_then(|corpus| {
            decode(request, corpus, PlatformHelpSourceKind::Auto, saved.location())
        })
    };
    let pair = match installed::locate(None, context) {
        Ok(pair) => pair,
        Err(no_installation) => {
            return saved_help()
                .map_err(|_| format!("no saved auto snapshot and {no_installation}"));
        }
    };
    let fresh = installed::ArchiveIdentity::of(&pair).and_then(|identity| {
        if let Some((corpus, Some(saved_identity))) = saved.read_with_identity() {
            if saved_identity == identity {
                return decode(request, corpus, PlatformHelpSourceKind::Installed, &pair.dir);
            }
        }
        let corpus = saved.save(&identity, &pair, context)?;
        decode(request, corpus, PlatformHelpSourceKind::Installed, &pair.dir)
    });
    match fresh {
        Ok(help) => Ok(help),
        Err(reason) => match saved_help() {
            Ok(help) => {
                tracing::warn!(%reason, "installed platform help unusable; serving the saved auto snapshot");
                Ok(help)
            }
            Err(_) => Err(reason),
        },
    }
}

fn load_external_path(request: &PlatformHelpRequest, path: &Path) -> PlatformHelp {
    package::read_local(path)
        .and_then(|corpus| decode(request, corpus, PlatformHelpSourceKind::External, path))
        .unwrap_or_else(|reason| PlatformHelp::missing(request.clone(), reason))
}

/// Where a published package's corpus comes from.
pub enum PackageInput<'a> {
    /// A platform directory holding `shcntx_ru.hbk` and `shlang_ru.hbk`,
    /// extracted in-process.
    Archives(&'a Path),
    /// An existing corpus JSON, taken as it is.
    CorpusJson(&'a Path),
}

/// The notice shipped inside every package: the corpus is 1C's text, outside
/// this project's code licenses. Worded after `NOTICE` and the provenance of
/// the formerly bundled corpus.
pub const PACKAGE_NOTICE: &str = include_str!("package_notice.md");

/// Prepares a corpus package for publication at `output` (which must not
/// exist), with its manifest, digest and notice. The corpus must decode, so a
/// package that the analyzer would refuse is never produced.
pub fn prepare_package(
    input: PackageInput<'_>,
    output: &Path,
    corpus_id: &str,
    platform_version: Option<&str>,
) -> Result<package::CorpusManifest, String> {
    let (corpus, version, extractor) = match input {
        PackageInput::Archives(dir) => {
            let pair = installed::pair_in(dir, "--hbk-dir")?;
            let scratch =
                output.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            let data = html_parser::extract_corpus_from_hbk(&pair.shcntx, &pair.shlang, scratch)
                .map_err(|error| format!("{error:#}"))?;
            let json = data.to_json().map_err(|error| format!("{error:#}"))?;
            let version = platform_version.map(str::to_owned).or_else(|| pair.platform_version());
            (json, version, html_parser::EXTRACTOR_VERSION.to_owned())
        }
        PackageInput::CorpusJson(path) => {
            let bytes =
                std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
            (bytes, platform_version.map(str::to_owned), "imported".to_owned())
        }
    };
    PlatformSnapshot::from_corpus_json(&corpus)
        .map_err(|error| format!("the corpus would be refused: {error}"))?;
    package::write_package_with(
        output,
        &corpus,
        corpus_id,
        version.as_deref(),
        &extractor,
        &[("NOTICE.md", PACKAGE_NOTICE.as_bytes())],
    )
}

/// What [`bootstrap`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootstrapOutcome {
    /// The configured source now serves the process.
    Installed,
    /// The same source already served the process.
    AlreadyActive,
    /// Another source already serves the process; it keeps serving.
    RestartRequired(String),
}

/// Selects, loads and publishes the help corpus for this process, and reports
/// the result in the log. `config` is `None` when the project has no config file.
pub fn bootstrap(config: Option<&ProjectConfig>, project_root: &Path) -> BootstrapOutcome {
    bootstrap_announcing(config, project_root, || {})
}

/// [`bootstrap`] on a thread of its own, which then calls `finished`, also when the load
/// panicked. Returns once the load is entered or found unnecessary, so no lookup made
/// after the return can fix the default source.
pub fn bootstrap_in_background(
    config: Option<ProjectConfig>,
    project_root: PathBuf,
    finished: impl FnOnce() + Send + 'static,
) {
    struct Finished<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Drop for Finished<F> {
        fn drop(&mut self) {
            if let Some(finished) = self.0.take() {
                finished();
            }
        }
    }

    let finished = Finished(Some(finished));
    let (entering, entered) = std::sync::mpsc::channel::<()>();
    std::thread::Builder::new()
        .name("bsl-platform-help".to_owned())
        .spawn(move || {
            let _finished = finished;
            bootstrap_announcing(config.as_ref(), &project_root, move || drop(entering));
        })
        .expect("failed to start the platform help loader");
    // Nothing is ever sent: the wait ends when the sender is dropped, by the load as it
    // starts or by a bootstrap that ends without one.
    let _ = entered.recv();
}

/// [`bootstrap`] that calls `entering` once lookups wait for the load.
fn bootstrap_announcing(
    config: Option<&ProjectConfig>,
    project_root: &Path,
    entering: impl FnOnce(),
) -> BootstrapOutcome {
    let _span = tracing::info_span!("platform_help_bootstrap").entered();
    let (request, origin) = match resolve_source(config, project_root) {
        Ok(resolved) => resolved,
        Err(reason) => {
            tracing::warn!(%reason, "invalid platform_help configuration; platform help is unavailable");
            let request = PlatformHelpRequest::None;
            return publish(request.clone(), || PlatformHelp::missing(request, reason), config);
        }
    };
    match origin {
        SourceOrigin::Environment => tracing::info!(
            variable = bsl_platform::CORPUS_ENV,
            source = %request,
            "platform help source chosen by the environment variable"
        ),
        SourceOrigin::EnvironmentIgnored => tracing::warn!(
            "{} is ignored: the configuration has a [platform_help] section, which decides the source",
            bsl_platform::CORPUS_ENV
        ),
        SourceOrigin::Configuration => {}
    }
    if let Some(warning) = active_source_conflict(&request) {
        tracing::warn!("{warning}");
        return BootstrapOutcome::RestartRequired(warning);
    }
    if bsl_platform::active_platform_help_request() == Some(&request) {
        return BootstrapOutcome::AlreadyActive;
    }
    let load = || {
        entering();
        run_loader_catching_panic(&request, || load(&request))
    };
    publish(request.clone(), load, config)
}

fn run_loader_catching_panic(
    request: &PlatformHelpRequest,
    loader: impl FnOnce() -> PlatformHelp,
) -> PlatformHelp {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(loader)) {
        Ok(help) => help,
        Err(payload) => {
            let detail = panic_detail(payload.as_ref());
            tracing::error!(source = %request, detail = %detail, "platform help loader panicked");
            PlatformHelp::missing(
                request.clone(),
                format!("platform help loader panicked: {detail}"),
            )
        }
    }
}

fn panic_detail(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}

fn publish(
    request: PlatformHelpRequest,
    load: impl FnOnce() -> PlatformHelp,
    config: Option<&ProjectConfig>,
) -> BootstrapOutcome {
    match install_platform_help_with(request, load) {
        Ok(InstallOutcome::Installed) => {
            report_active(config.and_then(|c| c.target_platform_version.as_deref()));
            BootstrapOutcome::Installed
        }
        Ok(InstallOutcome::AlreadyActive) => BootstrapOutcome::AlreadyActive,
        Err(conflict) => {
            let warning = restart_warning(&conflict.active, &conflict.requested);
            tracing::warn!("{warning}");
            BootstrapOutcome::RestartRequired(warning)
        }
    }
}

/// Logs the served source, its provenance and its status for `target`.
pub fn report_active(target: Option<&str>) {
    let data = PlatformData::instance();
    let status = data.help_status_for_target(target);
    match (data.help_origin(), data.help_missing_reason()) {
        (Some(origin), None) => tracing::info!(
            source = %data.help_request(),
            origin = origin.source.as_str(),
            location = origin.location.as_deref().unwrap_or("-"),
            platform_version = origin.platform_version.as_deref().unwrap_or("unknown"),
            digest = origin.digest.as_deref().unwrap_or("-"),
            status = status.as_str(),
            types = data.all_types().len(),
            methods = data.all_methods().len(),
            "platform help loaded"
        ),
        (Some(origin), Some(reason)) => tracing::warn!(
            source = %data.help_request(),
            origin = origin.source.as_str(),
            platform_version = origin.platform_version.as_deref().unwrap_or("unknown"),
            status = status.as_str(),
            reason,
            "platform help degraded to the built-in interface facts; descriptions are empty"
        ),
        (None, reason) => tracing::warn!(
            source = %data.help_request(),
            status = status.as_str(),
            reason = reason.unwrap_or("unknown"),
            "platform help unavailable; platform lookups and docs are empty"
        ),
    }
}

/// When the configuration now asks for a source other than the one serving the
/// process: the message to show. The served snapshot does not change.
pub fn source_change_warning(
    config: Option<&ProjectConfig>,
    project_root: &Path,
) -> Option<String> {
    // A process that never selected a source has no running source to change:
    // that is library use, and a late selection warns on its own in bootstrap.
    if bsl_platform::active_platform_help_request() == Some(&PlatformHelpRequest::Unselected) {
        return None;
    }
    let request = match requested_source(config, project_root) {
        Ok(request) => request,
        Err(reason) => return Some(format!("invalid platform_help configuration: {reason}")),
    };
    active_source_conflict(&request)
}

fn active_source_conflict(request: &PlatformHelpRequest) -> Option<String> {
    let active = bsl_platform::active_platform_help_request()?;
    (active != request).then(|| restart_warning(active, request))
}

fn restart_warning(active: &PlatformHelpRequest, requested: &PlatformHelpRequest) -> String {
    format!(
        "platform help source changed from `{active}` to `{requested}`; restart the server to switch the platform help source (the current help stays in use)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str =
        concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-platform/tests/fixtures/help/corpus.json");

    #[test]
    fn panicking_loader_returns_missing_help_for_the_requested_source() {
        let request = PlatformHelpRequest::ExternalPath(PathBuf::from("/tmp/panicking.json"));
        let help = run_loader_catching_panic(&request, || panic!("simulated loader crash"));
        assert_eq!(help.request, request);
        assert!(help.origin.is_none());
        let reason = help.missing_reason.as_deref().expect("missing reason explains panic");
        assert!(reason.contains("simulated loader crash"), "{reason}");
    }

    #[test]
    fn external_path_loads_package_and_legacy_json() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let corpus = std::fs::read(FIXTURE).unwrap();
        let package = dir.path().join("package");
        package::write_package(&package, &corpus, "fixture", Some("8.3.27.2214"), "test").unwrap();

        let request = PlatformHelpRequest::ExternalPath(package.clone());
        let help = load(&request);
        let origin = help.origin.as_ref().expect("package loads");
        assert_eq!(origin.platform_version.as_deref(), Some("8.3.27.2214"));
        assert_eq!(origin.digest.as_deref(), Some(package::sha256_hex(&corpus).as_str()));
        assert!(!help.snapshot.is_empty());

        let legacy = load(&PlatformHelpRequest::ExternalPath(FIXTURE.into()));
        assert_eq!(legacy.origin.as_ref().unwrap().platform_version, None);
    }

    #[test]
    fn failing_sources_are_missing_with_a_reason() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let absent = load(&PlatformHelpRequest::ExternalPath(dir.path().join("nope.json")));
        assert!(absent.origin.is_none() && absent.snapshot.is_empty());
        assert!(absent.missing_reason.unwrap().contains("nope.json"));

        let broken = dir.path().join("broken.json");
        std::fs::write(&broken, b"{\"methods\": 3}").unwrap();
        let broken = load(&PlatformHelpRequest::ExternalPath(broken));
        assert!(broken.missing_reason.unwrap().contains("invalid help corpus"));

        let none = load(&PlatformHelpRequest::None);
        assert!(none.origin.is_none() && none.missing_reason.unwrap().contains("disabled"));
    }

    #[test]
    fn unset_configuration_asks_for_the_build_default() {
        // The corpus-contract run names its corpus for the process; that is the
        // documented stand-in for an unset configuration.
        let expected = match std::env::var_os(bsl_platform::CORPUS_ENV).filter(|v| !v.is_empty()) {
            Some(corpus) => PlatformHelpRequest::ExternalPath(corpus.into()),
            None => PlatformHelpRequest::default_for_build(),
        };
        assert_eq!(requested_source(None, Path::new("/")).unwrap(), expected);
        let config: ProjectConfig =
            serde_json::from_str(r#"{"platformHelp":{"source":"none"}}"#).unwrap();
        assert_eq!(
            requested_source(Some(&config), Path::new("/")).unwrap(),
            PlatformHelpRequest::None
        );
    }

    #[test]
    fn corpus_variable_value_selects_url_path_or_nothing() {
        let parse = |value: &str| parse_corpus_value(value.into());
        assert_eq!(parse("").unwrap(), None);
        assert_eq!(parse("   ").unwrap(), None);
        assert_eq!(
            parse("https://example.invalid/m.json").unwrap(),
            Some(PlatformHelpRequest::ExternalUrl("https://example.invalid/m.json".to_owned()))
        );
        assert_eq!(
            parse("HTTPS://example.invalid/m.json").unwrap(),
            Some(PlatformHelpRequest::ExternalUrl("HTTPS://example.invalid/m.json".to_owned()))
        );
        assert_eq!(
            parse("/srv/help/corpus.json").unwrap(),
            Some(PlatformHelpRequest::ExternalPath("/srv/help/corpus.json".into()))
        );
        // A URL that lost a slash is refused without being shown, but a drive
        // path is a path.
        let malformed = parse("https:/user:secret@host.invalid/m.json?token=abc").unwrap_err();
        assert!(!malformed.contains("secret") && !malformed.contains("token"), "{malformed}");
        // The same holds for a value with a leading blank or a byte that is not
        // UTF-8.
        assert_eq!(
            parse("\nhttps://user:secret@host.invalid/m.json?token=abc").unwrap(),
            Some(PlatformHelpRequest::ExternalUrl(
                "https://user:secret@host.invalid/m.json?token=abc".to_owned()
            ))
        );
        let refused = parse("  https:/user:secret@host.invalid/m.json?token=abc").unwrap_err();
        assert!(!refused.contains("secret") && !refused.contains("token"), "{refused}");
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let bytes = b"https:/user:secret@host.invalid/m.json?token=abc\xff".to_vec();
            let refused = parse_corpus_value(std::ffi::OsString::from_vec(bytes)).unwrap_err();
            assert!(!refused.contains("secret") && !refused.contains("token"), "{refused}");
        }
        // A broken scheme, a query-only value, and an empty scheme are URLs that
        // did not parse; a path with a blank is still a path.
        for unparsed in [
            "ht tps://user:secret@host.invalid/m.json?token=abc",
            "m.json?token=abc",
            "://host.invalid/m.json#secret",
        ] {
            let refused = parse(unparsed).unwrap_err();
            assert!(!refused.contains("secret") && !refused.contains("token"), "{refused}");
            assert!(refused.contains("looks like a URL but was not parsed"), "{refused}");
        }
        assert_eq!(
            parse("C:/Program Files/help/corpus.json").unwrap(),
            Some(PlatformHelpRequest::ExternalPath("C:/Program Files/help/corpus.json".into()))
        );
        // Every near miss of a URL is refused without being shown.
        for near_miss in [
            "https:user:secret@host.invalid/m.json?token=abc",
            "https//user:secret@host.invalid/m.json?token=abc",
            "//user:secret@host.invalid/m.json?token=abc",
            "user:secret@host.invalid/m.json?token=abc",
            "1https://user:secret@host.invalid/m.json?token=abc",
            "ftp://user:secret@host.invalid/m.json?token=abc",
            "x:/m.json?token=abc",
        ] {
            let refused = parse(near_miss).unwrap_err();
            assert!(!refused.contains("secret") && !refused.contains("token"), "{refused}");
        }
        assert_eq!(
            parse("C:/help/corpus.json").unwrap(),
            Some(PlatformHelpRequest::ExternalPath("C:/help/corpus.json".into()))
        );
        // Only a leading scheme is a URL: a path that merely mentions one is a path.
        assert_eq!(
            parse("./https://x").unwrap(),
            Some(PlatformHelpRequest::ExternalPath("./https://x".into()))
        );

        // `http` is a URL like `https`, and the scheme's case does not matter.
        for url in ["http://example.invalid/m.json", "HTTP://example.invalid/m.json"] {
            assert_eq!(
                parse(url).unwrap(),
                Some(PlatformHelpRequest::ExternalUrl(url.to_owned())),
                "{url}"
            );
        }
        let request =
            parse("http://user:secret@example.invalid/m.json?token=abc").unwrap().unwrap();
        assert_eq!(request.to_string(), "external (http://example.invalid/m.json)");
    }

    #[test]
    fn urls_shown_to_users_lose_userinfo_query_and_fragment() {
        let request = PlatformHelpRequest::ExternalUrl(
            "https://user:secret@host.invalid:8443/help/m.json?token=abc#frag".to_owned(),
        );
        assert_eq!(request.to_string(), "external (https://host.invalid:8443/help/m.json)");
        // Any `/`, `?`, `#` or `@` a secret can hold must leave no part of it.
        let shown = bsl_platform::redact_url;
        assert_eq!(shown("https://user:pw@host.invalid/m.json"), "https://host.invalid/m.json");
        assert_eq!(
            shown("https://host.invalid/@scope/m.json"),
            "https://host.invalid/@scope/m.json"
        );
        assert_eq!(shown("http://user:pw@host.invalid/m.json?a=1#f"), "http://host.invalid/m.json");
        assert_eq!(shown("https://[::1]:8443/m.json?a=1"), "https://[::1]:8443/m.json");
        // Without a literal `://` nothing is shown, whatever it holds.
        let single_slash = shown("https:/user:secret@host.invalid/m.json?token=abc");
        assert!(!single_slash.contains("secret") && !single_slash.contains("token"));
        // A prefix that is not a scheme is not shown, and a line feed in the path
        // cannot reach the log.
        let prefixed = shown("user:secret?token=abc://example.invalid/manifest.json");
        assert!(!prefixed.contains("secret") && !prefixed.contains("token"), "{prefixed}");
        assert!(!shown("https://127.0.0.1:1/\nforged").contains('\n'));
        // A parsed authority keeps its host as it is.
        assert_eq!(shown("https://пример.рф/m.json"), "https://пример.рф/m.json");
        assert_eq!(
            shown("https://[fe80::1%eth0]:8443/m.json"),
            "https://[fe80::1%eth0]:8443/m.json"
        );
        for secret_url in [
            "https://user:p#ss@host.invalid/m.json",
            "https://user:p?ss@host.invalid/m.json",
            "https://user:p/ss@host.invalid/m.json",
        ] {
            assert_eq!(shown(secret_url), "https://<invalid>", "{secret_url}");
        }
        for query_url in [
            "https://host.invalid/m.json?token=@secret",
            "https://user:pw@host.invalid/m.json?x=a@b&token=abc",
            "https://host.invalid/m.json?token=abc@secret",
        ] {
            assert_eq!(shown(query_url), "https://host.invalid/m.json", "{query_url}");
        }
    }
}
