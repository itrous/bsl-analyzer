use std::env;
use std::fmt;
use std::path::{Path, PathBuf};

use bsl_config::FeaturesConfig;
use serde::{Deserialize, Serialize};

use crate::{
    dotenv_value, load_toml_config, search_configuration, validate_configuration_component,
    ConfigLoadError, SearchConfig, SearchOutcome, CONFIG_FILE_NAMES, EXTENDS_KEY,
    SHARED_CONFIGURATIONS_ROOT_ENV,
};

/// One entry of the `extensions` list: either a bare path string (legacy,
/// independent extension) or a structured entry with a stable name and
/// declared dependencies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionDecl {
    Path(String),
    Structured(StructuredExtensionDecl),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuredExtensionDecl {
    pub name: String,
    pub path: String,
    pub depends_on: Vec<String>,
    pub scope: Option<bsl_metadata::ExtensionScope>,
}

/// One entry of `[source] externals`: an external data processor or report
/// export, declared by name. Only the named form exists, and nothing about a
/// declared entry is lenient: a missing path or a directory that is not one
/// export fails project construction.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalDecl {
    pub name: String,
    pub path: String,
    /// Main configuration used by this external object, relative to the project.
    #[serde(default, alias = "configurationRoot")]
    pub configuration_root: Option<String>,
    /// The extensions the object sees, by name, transitively. Without the key
    /// it sees every extension of the project; with it, exactly the closure of
    /// the listed ones — an empty list is the base alone.
    #[serde(default, alias = "dependsOn")]
    pub depends_on: Option<Vec<String>>,
}

/// Source-set fields supplied outside the config file — today, by CLI flags.
///
/// Applied as a mutation of [`ProjectConfig`] rather than passed to a `Project`
/// constructor, because the config is read by more than the constructors: the
/// analyze path resolves `configuration_path` and loads metadata from the raw
/// config before building the project, and that path feeds the interned
/// configuration input used by diagnostics. An override living inside the
/// constructor would leave those reads on the file-declared source set.
///
/// Fields override independently: a field that is set replaces the config's
/// field outright, a field left unset keeps whatever the config declared. Paths
/// are strings for the same reason the config stores them as strings — the
/// whole model is string-based, so anything else would convert at every
/// boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceSetOverride {
    /// Replaces [`ProjectConfig::configuration_root`].
    pub configuration_root: Option<String>,
    /// Replaces [`ProjectConfig::extensions`], including the tri-state:
    /// `Some(vec![])` is an explicit "no extensions", distinct from leaving the
    /// field unset and inheriting discovery.
    pub extensions: Option<Vec<ExtensionDecl>>,
    /// Replaces [`ProjectConfig::externals`].
    pub externals: Option<Vec<ExternalDecl>>,
}

impl SourceSetOverride {
    /// True when nothing is overridden, i.e. applying this is a no-op.
    pub fn is_empty(&self) -> bool {
        self.configuration_root.is_none() && self.extensions.is_none() && self.externals.is_none()
    }

    /// Overwrites the config's source-set fields with the ones set here.
    pub fn apply_to(&self, config: &mut ProjectConfig) {
        if let Some(ref root) = self.configuration_root {
            config.configuration_root = Some(root.clone());
            config.configuration_dependency = None;
        }
        if let Some(ref extensions) = self.extensions {
            config.extensions = Some(extensions.clone());
        }
        if let Some(ref externals) = self.externals {
            config.externals = Some(externals.clone());
        }
    }
}

impl From<&str> for ExtensionDecl {
    fn from(path: &str) -> Self {
        ExtensionDecl::Path(path.to_string())
    }
}

impl From<String> for ExtensionDecl {
    fn from(path: String) -> Self {
        ExtensionDecl::Path(path)
    }
}

// Hand-written instead of `#[serde(untagged)]`: the derived untagged impl
// discards each variant's real error and reports only "data did not match any
// variant", which turns a typo inside a table into an unusable message. The
// two shapes are disjoint (string vs table), so dispatching in a visitor keeps
// serde's precise unknown-field / missing-field / wrong-type errors.
impl<'de> Deserialize<'de> for ExtensionDecl {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct DeclVisitor;

        const FIELDS: &[&str] = &["name", "path", "dependsOn", "depends_on", "scope"];

        impl<'de> serde::de::Visitor<'de> for DeclVisitor {
            type Value = ExtensionDecl;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(
                    "an extension path string or a table { name, path, scope, dependsOn = [...] }",
                )
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(ExtensionDecl::Path(value.to_string()))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(ExtensionDecl::Path(value))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                use serde::de::Error as _;
                let mut name: Option<String> = None;
                let mut path: Option<String> = None;
                let mut depends_on: Option<Vec<String>> = None;
                let mut scope: Option<bsl_metadata::ExtensionScope> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "name" => {
                            if name.is_some() {
                                return Err(A::Error::duplicate_field("name"));
                            }
                            name = Some(map.next_value()?);
                        }
                        "path" => {
                            if path.is_some() {
                                return Err(A::Error::duplicate_field("path"));
                            }
                            path = Some(map.next_value()?);
                        }
                        "dependsOn" | "depends_on" => {
                            if depends_on.is_some() {
                                return Err(A::Error::duplicate_field("dependsOn"));
                            }
                            depends_on = Some(map.next_value()?);
                        }
                        "scope" => {
                            if scope.is_some() {
                                return Err(A::Error::duplicate_field("scope"));
                            }
                            scope = Some(map.next_value()?);
                        }
                        other => return Err(A::Error::unknown_field(other, FIELDS)),
                    }
                }
                Ok(ExtensionDecl::Structured(StructuredExtensionDecl {
                    name: name.ok_or_else(|| A::Error::missing_field("name"))?,
                    path: path.ok_or_else(|| A::Error::missing_field("path"))?,
                    depends_on: depends_on.unwrap_or_default(),
                    scope,
                }))
            }
        }

        deserializer.deserialize_any(DeclVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ConfigurationDependency {
    pub id: String,
    #[serde(default)]
    pub version: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectConfig {
    #[serde(default)]
    pub diagnostics: ProjectDiagnosticsConfig,

    #[serde(skip)]
    #[doc(hidden)]
    pub config_file_path: Option<PathBuf>,

    /// Directory the caller already chose as the source subject. Set by the CLI
    /// when a discovered config would otherwise search from its own directory
    /// and replace `-s`. Not a config-file field: a declared `[source].root`
    /// that lacks `Configuration.xml` still warns and searches.
    #[serde(skip)]
    #[doc(hidden)]
    pub source_anchor: Option<PathBuf>,

    /// Extension the search under [`Self::source_anchor`] found. Kept so the
    /// standalone-extension advisory still names it: the anchor itself has no
    /// `Configuration.xml`, and treating that as the configuration subject
    /// would hide the extension.
    #[serde(skip)]
    #[doc(hidden)]
    pub anchored_extension: Option<PathBuf>,

    /// External object root attached by CLI (`analyze -s <epf_dir>`) alongside the
    /// project's existing `[source].externals` declaration or auto-discovery, without
    /// replacing auto-discovery or altering exclusion semantics of discovered roots.
    #[serde(skip)]
    #[doc(hidden)]
    pub extra_external: Option<PathBuf>,

    /// Parent files merged in through `extends` (TOML only), nearest first. Set by
    /// the loader; read it through [`Self::extends_chain`].
    #[serde(skip)]
    #[doc(hidden)]
    pub extends_chain: Vec<PathBuf>,

    #[serde(default)]
    pub code_lens: CodeLensConfig,

    #[serde(default)]
    pub formatting: FormattingConfig,

    #[serde(default)]
    pub configuration_root: Option<String>,

    #[serde(default, rename = "configuration")]
    pub configuration_dependency: Option<ConfigurationDependency>,

    /// `[source].exclude`: directories taken out of the project, as literal paths
    /// relative to the directory of the config file. Only the TOML config carries it.
    #[serde(skip)]
    pub source_exclude: Vec<String>,

    /// `[source].exclude_globs`: glob patterns of files and directories taken out of
    /// the project, matched against paths relative to the directory of the config file.
    /// Only the TOML config carries it.
    #[serde(skip)]
    pub source_exclude_globs: Vec<String>,

    #[serde(default, alias = "target_platform_version")]
    pub target_platform_version: Option<String>,

    /// `[platform_help]`: where the platform help corpus comes from. `None`
    /// (unset) leaves the choice to the build's default source.
    #[serde(default, alias = "platform_help")]
    pub platform_help: Option<PlatformHelpConfig>,

    /// Oldest 1C platform release the code must still compile on (production may
    /// run an older platform than the one development happens on). Unset keeps
    /// `PlatformMemberNewerThanMinVersion` silent; it never changes what
    /// `target_platform_version` selects.
    #[serde(default, alias = "min_platform_version")]
    pub min_platform_version: Option<String>,

    /// The compatibility mode the code runs under (`8.2.13`, `Version8_2_13`,
    /// `DontUse`). Overrides the `<CompatibilityMode>` of the main configuration's
    /// `Configuration.xml` — for sources exported from a copy whose mode differs
    /// from the customer's. See [`crate::Project::compatibility_mode`].
    #[serde(default, alias = "compatibility_mode")]
    pub compatibility_mode: Option<String>,

    #[serde(default)]
    pub language: Option<String>,

    /// Configuration extensions. `None` (unset) auto-discovers the conventional
    /// `src/cfe/*` layout; `Some([])` is an explicit opt-out (no extensions);
    /// a non-empty list is taken verbatim (string entries may use a
    /// final-segment `*` glob; structured entries add a name and dependencies).
    #[serde(default)]
    pub extensions: Option<Vec<ExtensionDecl>>,

    /// External data processors and reports (EPF/ERF exports) analyzed against
    /// this project's main configuration. `None` (unset) auto-discovers the
    /// conventional `src/epf/*` and `src/erf/*` layouts; `Some([])` is an
    /// explicit opt-out; a non-empty list is taken verbatim.
    #[serde(default)]
    pub externals: Option<Vec<ExternalDecl>>,

    #[serde(default)]
    pub search: SearchConfig,

    #[serde(default)]
    pub features: FeaturesConfig,

    #[serde(default)]
    pub output: OutputConfig,

    #[serde(default)]
    pub analysis: AnalysisConfig,
}

/// `[platform_help]` — the source of the platform help corpus. The process loads
/// it once at startup; a changed value takes effect after a restart. Field-less
/// sources are empty struct variants so that a stray field is refused rather
/// than ignored.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "source", rename_all = "lowercase", deny_unknown_fields)]
pub enum PlatformHelpConfig {
    /// The interface facts compiled into this build, without 1C's texts.
    Bundled {},
    /// HBK archives of an installed platform. Without `path`, the
    /// `BSL_PLATFORM_PATH` directory, then the conventional install locations.
    Installed {
        #[serde(default)]
        path: Option<String>,
    },
    /// A prepared corpus: exactly one of a package/JSON `path` or a manifest `url`.
    External {
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        url: Option<String>,
    },
    /// The snapshot saved for `auto`, else an installed platform, else the
    /// built-in interface facts.
    Auto {},
    /// No platform help; nothing is searched, extracted or downloaded.
    None {},
}

/// [`PlatformHelpConfig`] with its paths resolved against the config directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformHelpSelection {
    Bundled,
    Installed { path: Option<PathBuf> },
    ExternalPath(PathBuf),
    ExternalUrl(String),
    Auto,
    None,
}

/// `[analysis]` — restricting the set of files/lines diagnostics are reported
/// for. Affects diagnostics only; indexing and type inference still cover the
/// whole configuration.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalysisConfig {
    /// Git ref (typically the vendor branch) to diff against: only files/lines
    /// that differ from `merge-base(diff_base, HEAD)` get diagnostics.
    /// `None` = no restriction.
    #[serde(default)]
    pub diff_base: Option<String>,

    /// Suppress diagnostics on lines whose git-blame author (name or email,
    /// exact match) is listed here — "show findings only on our own code".
    /// Empty = no restriction. Applied by CLI `analyze` and MCP; the LSP does
    /// not apply it yet and warns when it is configured.
    #[serde(default)]
    pub ignored_authors: Vec<String>,

    /// Default Rayon worker count for CLI `analyze` when `--workers` is not passed.
    /// `None` (or `Some(0)`) falls back to the platform default (performance cores on
    /// Apple Silicon, all logical CPUs elsewhere).
    #[serde(default)]
    pub workers: Option<usize>,
}

impl ProjectConfig {
    /// Loads the project config from the conventional file names under `root`.
    /// `Ok(None)` means no config file exists (callers default); a file that
    /// exists but cannot be read or parsed is an error — falling back to a
    /// default config would silently analyze a differently-shaped project.
    pub fn load(root: &Path) -> Result<Option<Self>, ConfigLoadError> {
        let toml_path = root.join(CONFIG_FILE_NAMES[0]);
        if toml_path.exists() {
            return Self::load_from_file(&toml_path).map(Some);
        }
        for filename in [CONFIG_FILE_NAMES[1], CONFIG_FILE_NAMES[2]] {
            let config_path = root.join(filename);
            if config_path.exists() {
                let config = Self::load_from_file(&config_path)?;
                tracing::info!(
                    path = %config_path.display(),
                    diagnostics_has_content = !config.diagnostics.is_empty(),
                    "loaded project config"
                );
                return Ok(Some(config));
            }
        }
        Ok(None)
    }

    /// Finds the project config starting from any directory inside the project:
    /// the nearest directory on the way up to the filesystem root that holds one of [`CONFIG_FILE_NAMES`] wins, and within
    /// it the usual file-name precedence applies. Returns the config together
    /// with the file it came from, so a caller can say which one a run used.
    ///
    /// [`ProjectConfig::load`] deliberately looks in one directory only; a batch
    /// run is pointed at the configuration root (`<project>/src/cf`) while the
    /// config sits at the project root, and `load` there silently yields defaults.
    pub fn discover(start_dir: &Path) -> Result<Option<(Self, PathBuf)>, ConfigLoadError> {
        for candidate in start_dir.ancestors() {
            for filename in CONFIG_FILE_NAMES {
                let path = candidate.join(filename);
                // `exists`, as in `load`: a config path that is not a readable file is an
                // error, not a reason to adopt an unrelated config further up.
                if path.exists() {
                    return Self::load_from_file(&path).map(|config| Some((config, path)));
                }
            }
        }
        Ok(None)
    }

    /// The main configuration a search from `start` adopts: `start` itself or at
    /// most two levels below it. An extension is not a result. This is the search
    /// [`crate::Project::with_config`] runs when no root is declared, so a caller that
    /// builds the project at a different directory can keep the configuration
    /// that search would have found under `start`.
    pub fn main_configuration_from(
        &self,
        start: &Path,
        project_root: &Path,
    ) -> Result<Option<PathBuf>, ConfigLoadError> {
        let exclusions = self.source_exclusions(project_root)?;
        let mut excluded = false;
        Ok(match search_configuration(start, 2, &exclusions, &mut excluded) {
            SearchOutcome::Configuration(path) => Some(path),
            SearchOutcome::Extension(_) | SearchOutcome::None => None,
        })
    }

    /// An extension the same search found when it found no main configuration.
    /// `None` when a main configuration won, or when the search found neither.
    pub fn extension_from(
        &self,
        start: &Path,
        project_root: &Path,
    ) -> Result<Option<PathBuf>, ConfigLoadError> {
        let exclusions = self.source_exclusions(project_root)?;
        let mut excluded = false;
        Ok(match search_configuration(start, 2, &exclusions, &mut excluded) {
            SearchOutcome::Extension(path) => Some(path),
            SearchOutcome::Configuration(_) | SearchOutcome::None => None,
        })
    }

    pub fn load_from_file(path: &Path) -> Result<Self, ConfigLoadError> {
        let err = |message: String| ConfigLoadError { path: path.to_path_buf(), message };
        if !path.exists() {
            return Err(err("file not found".to_string()));
        }
        let path = std::path::absolute(path).map_err(|error| err(error.to_string()))?;
        let content = stdx::read_gate::read_to_string(&path).map_err(|e| err(e.to_string()))?;
        if path.extension().is_some_and(|ext| ext == "toml") {
            let (toml_config, extends_chain) = load_toml_config(&path, &content)?;
            let mut config = ProjectConfig::from(toml_config);
            config.config_file_path = Some(path.to_path_buf());
            config.extends_chain = extends_chain;
            config.validate_configuration_source()?;
            tracing::info!(
                path = %path.display(),
                diagnostics_has_content = !config.diagnostics.is_empty(),
                "loaded TOML project config"
            );
            Ok(config)
        } else {
            // `toml` skips a byte order mark by itself, `serde_json` refuses it.
            let content = content.strip_prefix('\u{feff}').unwrap_or(&content);
            // A JSON config is read as `ProjectConfig` itself, which ignores unknown
            // keys: `extends` there would be dropped without a trace.
            if serde_json::from_str::<serde_json::Value>(content)
                .is_ok_and(|value| value.get(EXTENDS_KEY).is_some())
            {
                return Err(err(format!(
                    "`{EXTENDS_KEY}` is supported only in {}",
                    CONFIG_FILE_NAMES[0]
                )));
            }
            let mut config: ProjectConfig =
                serde_json::from_str(content).map_err(|e| err(e.to_string()))?;
            config.config_file_path = Some(path.to_path_buf());
            config.validate_configuration_source()?;
            Ok(config)
        }
    }

    pub fn config_file_path(&self) -> Option<&Path> {
        self.config_file_path.as_deref()
    }

    /// The files `extends` pulled into this config, nearest parent first. Empty for
    /// a config without `extends`.
    pub fn extends_chain(&self) -> &[PathBuf] {
        &self.extends_chain
    }

    /// Resolve the local tokenizer artifact from its declaring config directory.
    pub fn search_tokenizer_file(&self, project_root: &Path) -> Option<PathBuf> {
        self.search.baseline.embedding.tokenizer_file.as_deref().map(|path| {
            self.config_file_path
                .as_deref()
                .and_then(Path::parent)
                .unwrap_or(project_root)
                .join(path)
        })
    }

    pub(super) fn config_error(&self, message: String) -> ConfigLoadError {
        ConfigLoadError {
            path: self
                .config_file_path
                .clone()
                .unwrap_or_else(|| PathBuf::from(CONFIG_FILE_NAMES[0])),
            message,
        }
    }

    fn validate_configuration_source(&self) -> Result<(), ConfigLoadError> {
        self.validate_source_exclude()?;
        self.validate_platform_help()?;
        if self.configuration_root.is_some() && self.configuration_dependency.is_some() {
            return Err(
                self.config_error("[source] cannot define both root and configuration".to_owned())
            );
        }
        if let Some(configuration) = self.configuration_dependency.as_ref() {
            validate_configuration_component(&configuration.id).map_err(|message| {
                self.config_error(format!("source.configuration.id {message}"))
            })?;
            if let Some(version) = configuration.version.as_deref() {
                validate_configuration_component(version).map_err(|message| {
                    self.config_error(format!("source.configuration.version {message}"))
                })?;
            }
        }
        Ok(())
    }

    fn validate_platform_help(&self) -> Result<(), ConfigLoadError> {
        let empty = |value: &Option<String>| value.as_deref().is_some_and(|v| v.trim().is_empty());
        match &self.platform_help {
            Some(PlatformHelpConfig::Installed { path }) if empty(path) => {
                Err(self.config_error("platform_help.path must not be empty".to_owned()))
            }
            Some(PlatformHelpConfig::External { path, url }) => {
                if empty(path) || empty(url) {
                    return Err(self.config_error(
                        "platform_help.path and platform_help.url must not be empty".to_owned(),
                    ));
                }
                match (path, url) {
                    (Some(_), None) | (None, Some(_)) => Ok(()),
                    _ => Err(self.config_error(
                        "platform_help source \"external\" needs exactly one of path or url"
                            .to_owned(),
                    )),
                }
            }
            _ => Ok(()),
        }
    }

    /// The configured help source with paths resolved against the directory of the
    /// config file (or `project_root` for a config not read from a file); `None`
    /// when the configuration leaves the choice to the build default.
    pub fn platform_help_selection(
        &self,
        project_root: &Path,
    ) -> Result<Option<PlatformHelpSelection>, ConfigLoadError> {
        self.validate_platform_help()?;
        let Some(config) = &self.platform_help else {
            return Ok(None);
        };
        let resolve = |value: &str| {
            let path = self.resolve_config_path(project_root, value);
            std::path::absolute(&path).unwrap_or(path)
        };
        Ok(Some(match config {
            PlatformHelpConfig::Bundled {} => PlatformHelpSelection::Bundled,
            PlatformHelpConfig::Installed { path } => {
                PlatformHelpSelection::Installed { path: path.as_deref().map(resolve) }
            }
            PlatformHelpConfig::External { path: Some(path), .. } => {
                PlatformHelpSelection::ExternalPath(resolve(path))
            }
            PlatformHelpConfig::External { url: Some(url), .. } => {
                PlatformHelpSelection::ExternalUrl(url.clone())
            }
            PlatformHelpConfig::External { path: None, url: None } => {
                unreachable!("validated: external has a path or a url")
            }
            PlatformHelpConfig::Auto {} => PlatformHelpSelection::Auto,
            PlatformHelpConfig::None {} => PlatformHelpSelection::None,
        }))
    }

    /// Each `[source].exclude` value must name a directory relative to the config file.
    /// An absolute path or an empty value is refused rather than ignored: a silently
    /// dropped exclusion would put the very tree the user meant to hide back into
    /// the project.
    fn validate_source_exclude(&self) -> Result<(), ConfigLoadError> {
        for value in &self.source_exclude {
            if value.trim().is_empty() {
                return Err(
                    self.config_error("source.exclude entries must not be empty".to_owned())
                );
            }
            let path = Path::new(value);
            // A drive-relative Windows value (`C:tmp`) is neither absolute nor rooted,
            // yet `join` would let it replace the config directory it must be read from.
            let prefixed = path.components().any(|c| matches!(c, std::path::Component::Prefix(_)));
            if path.is_absolute() || path.has_root() || prefixed {
                return Err(self.config_error(format!(
                    "source.exclude entry {value:?} must be a path relative to the config file"
                )));
            }
        }
        self.source_exclude_patterns(Path::new("."))?;
        Ok(())
    }

    /// `[source].exclude_globs` compiled against `base`; an unusable pattern is a
    /// configuration error, for the same reason an unusable `exclude` entry is.
    fn source_exclude_patterns(
        &self,
        base: &Path,
    ) -> Result<stdx::path_exclusion::ExcludedPaths, ConfigLoadError> {
        stdx::path_exclusion::ExcludedPaths::default()
            .with_patterns(base, &self.source_exclude_globs)
            .map_err(|error| self.config_error(format!("source.exclude_globs {error}")))
    }

    /// `[source].exclude` resolved against the directory of the config file — not the
    /// source root and not the working directory — or against `project_root` for a
    /// config that did not come from a file.
    pub fn source_exclusions(
        &self,
        project_root: &Path,
    ) -> Result<stdx::path_exclusion::ExcludedPaths, ConfigLoadError> {
        self.validate_source_exclude()?;
        let base = self.config_file_path.as_deref().and_then(Path::parent).unwrap_or(project_root);
        stdx::path_exclusion::ExcludedPaths::new(
            self.source_exclude.iter().map(|value| self.resolve_config_path(project_root, value)),
        )
        .with_patterns(base, &self.source_exclude_globs)
        .map_err(|error| self.config_error(format!("source.exclude_globs {error}")))
    }

    pub(super) fn resolve_configuration_path_with_raw(
        &self,
        project_root: &Path,
    ) -> Result<Option<(PathBuf, PathBuf)>, ConfigLoadError> {
        self.validate_configuration_source()?;
        let raw = if let Some(root) = self.configuration_root.as_deref() {
            project_root.join(root)
        } else if let Some(configuration) = self.configuration_dependency.as_ref() {
            let env_file = self
                .config_file_path
                .as_deref()
                .and_then(Path::parent)
                .unwrap_or(project_root)
                .join(".env");
            let shared_root = match env::var_os(SHARED_CONFIGURATIONS_ROOT_ENV) {
                Some(value) if !value.is_empty() => PathBuf::from(value),
                _ => dotenv_value(&env_file, SHARED_CONFIGURATIONS_ROOT_ENV)
                    .map_err(|message| self.config_error(message))?
                    .filter(|value| !value.trim().is_empty())
                    .map(PathBuf::from)
                    .ok_or_else(|| {
                        self.config_error(format!(
                            "source.configuration.id={:?} requires {SHARED_CONFIGURATIONS_ROOT_ENV}; set it in the process environment or {}",
                            configuration.id,
                            env_file.display()
                        ))
                    })?,
            };
            // Anchored to the project exactly like `[source].root` is: an absolute
            // value passes through `join` untouched, while a relative one — the natural
            // way to point at a store next to the checkout — stops depending on the
            // process working directory. Every consumer of a source root demands an
            // absolute path, and the LSP aborts on anything else.
            let shared_root = project_root.join(shared_root);
            let mut resolved = shared_root.join(&configuration.id);
            if let Some(version) = configuration.version.as_deref() {
                resolved.push(version);
            }
            resolved
        } else {
            return Ok(None);
        };
        let normalized = bsl_metadata::source_layout::resolve_explicit_configuration_root(
            &raw,
            &bsl_conventions::RealFs,
        )
        .map_or_else(|| raw.clone(), |(resolved, _)| resolved);
        Ok(Some((normalized, raw)))
    }

    pub fn resolve_configuration_path(
        &self,
        project_root: &Path,
    ) -> Result<Option<PathBuf>, ConfigLoadError> {
        Ok(self
            .resolve_configuration_path_with_raw(project_root)?
            .map(|(normalized, _)| normalized))
    }

    pub fn diagnostics_baseline_path(&self, project_root: &Path) -> Option<PathBuf> {
        let path = self.diagnostics.baseline.as_ref()?.path.as_ref()?;
        Some(self.resolve_config_path(project_root, path))
    }

    pub fn diagnostics_baseline_directory(&self, project_root: &Path) -> Option<PathBuf> {
        let path = self.diagnostics.baseline.as_ref()?.directory.as_ref()?;
        Some(self.resolve_config_path(project_root, path))
    }

    pub(super) fn resolve_config_path(&self, project_root: &Path, path: &str) -> PathBuf {
        let base = self.config_file_path.as_deref().and_then(Path::parent).unwrap_or(project_root);
        base.join(path)
    }

    pub fn configuration_path(&self, project_root: &Path) -> Option<PathBuf> {
        self.configuration_root.as_ref().map(|root| project_root.join(root))
    }

    pub fn load_metadata(
        &self,
        workspace_root: &Path,
    ) -> Result<Option<bsl_metadata::Configuration>, ConfigLoadError> {
        let Some(cfg_path) = self.resolve_configuration_path(workspace_root)? else {
            return Ok(None);
        };

        if !cfg_path.exists() {
            tracing::warn!(path = ?cfg_path, "Configuration root not found");
            return Ok(None);
        }

        tracing::info!(path = ?cfg_path, "Loading 1C metadata");
        let start = std::time::Instant::now();

        // The same exclusions every other reader of this project honours: nothing inside
        // them is listed or read, and an excluded root loads as an empty configuration.
        let excluded = self.source_exclusions(workspace_root)?;
        match bsl_metadata::load_from_directory_scoped(&cfg_path, &excluded) {
            Ok(config) => {
                let elapsed = start.elapsed();
                tracing::info!(
                    elapsed_ms = elapsed.as_millis(),
                    common_modules = config.common_modules().len(),
                    "1C metadata loaded"
                );
                Ok(Some(config))
            }
            Err(e) => {
                tracing::warn!(error = %e, "Failed to load 1C metadata");
                Ok(None)
            }
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProjectDiagnosticsConfig {
    #[serde(default)]
    pub baseline: Option<DiagnosticsBaselineConfig>,
    #[serde(flatten)]
    pub(super) rules: serde_json::Map<String, serde_json::Value>,
}

impl ProjectDiagnosticsConfig {
    pub fn rules_json(&self) -> serde_json::Value {
        serde_json::Value::Object(self.rules.clone())
    }

    /// The raw value of one top-level `[diagnostics]` key, as configured.
    pub fn setting(&self, key: &str) -> Option<&serde_json::Value> {
        self.rules.get(key)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.baseline.is_none() && self.rules.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticsBaselineConfig {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub directory: Option<String>,
    #[serde(default)]
    pub include: Option<Vec<String>>,
    #[serde(default)]
    pub groups: Vec<DiagnosticsBaselineGroupConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticsBaselineGroupConfig {
    pub name: String,
    pub extensions: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeLensConfig {
    #[serde(default, alias = "show_cognitive_complexity")]
    pub show_cognitive_complexity: bool,

    #[serde(default, alias = "show_cyclomatic_complexity")]
    pub show_cyclomatic_complexity: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct FormattingConfig {
    #[serde(default = "default_indent_size")]
    pub indent_size: u32,

    #[serde(default)]
    pub use_tabs: bool,
}

fn default_indent_size() -> u32 {
    4
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputConfig {
    #[serde(default, alias = "display_language")]
    pub display_language: Option<String>,
}

impl OutputConfig {
    pub fn resolve_locale(&self) -> Option<base_db::Locale> {
        let raw = self.display_language.as_deref()?;
        match base_db::Locale::from_config_str(raw) {
            Ok(locale) => Some(locale),
            Err(e) => {
                tracing::warn!(
                    value = %e.0,
                    "[output] display_language has unknown value; ignoring (will use other locale signals)"
                );
                None
            }
        }
    }
}
