//! Analysis feature toggles and configuration constants shared between
//! `project-model`, `ide-db`, and host crates.

use serde::Deserialize;

/// Diagnostics configuration setting key controlling ordinary application support.
pub const ORDINARY_APP_SUPPORT_KEY: &str = "ordinaryAppSupport";

/// Scope of the LSP pull `workspace/diagnostic` feature.
///
/// `Off` (the default) keeps the server on push-only diagnostics for open buffers:
/// no pull diagnostic provider is advertised, so there is zero behavior change.
/// `Extensions` reports diagnostics only for files under configuration-extension
/// roots — the base configuration stays loaded so cross-references resolve, but is
/// not itself reported. `All` reports the whole configuration, which is expensive on
/// large configs and therefore strictly opt-in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceDiagnosticsScope {
    #[default]
    Off,
    Extensions,
    All,
}

impl WorkspaceDiagnosticsScope {
    /// Whether any pull diagnostic provider should be advertised at all.
    pub fn is_enabled(self) -> bool {
        !matches!(self, WorkspaceDiagnosticsScope::Off)
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FeaturesConfig {
    /// Unique BSL/XML files checked by one LSP metadata references request.
    #[serde(
        default = "default_metadata_references_max_files",
        alias = "metadata_references_max_files"
    )]
    pub metadata_references_max_files: std::num::NonZeroUsize,
    #[serde(default = "default_true", alias = "type_narrowing")]
    pub type_narrowing: bool,

    #[serde(default, alias = "workspace_diagnostics")]
    pub workspace_diagnostics: WorkspaceDiagnosticsScope,

    /// Infer the value type of `Соответствие.Получить("key")` from a local
    /// constructor with literal `Вставить` writes and from quoted BSLDoc key items.
    #[serde(default = "default_true", alias = "map_key_types")]
    pub map_key_types: bool,

    /// Execution environments the availability diagnostics
    /// (`UnavailableInEnvironment`, `ModuleAccessibility`) report violations
    /// for, named like preprocessor symbols (`ВебКлиент`/`WebClient`,
    /// `ТонкийКлиент`, `Сервер`, …). A configuration that never runs in the
    /// web client lists everything except `ВебКлиент`. `None` keeps the
    /// default set (thin client, web client, managed thick client, server).
    #[serde(default, alias = "checked_environments")]
    pub checked_environments: Option<Vec<String>>,
}

impl Default for FeaturesConfig {
    fn default() -> Self {
        Self {
            metadata_references_max_files: default_metadata_references_max_files(),
            type_narrowing: true,
            workspace_diagnostics: WorkspaceDiagnosticsScope::default(),
            map_key_types: true,
            checked_environments: None,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_metadata_references_max_files() -> std::num::NonZeroUsize {
    std::num::NonZeroUsize::new(10_000).unwrap()
}
