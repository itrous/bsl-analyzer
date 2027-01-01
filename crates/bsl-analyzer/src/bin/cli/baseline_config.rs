//! Selection of the external `[search.baseline]` patch shared by `mcp serve` and
//! the `search baseline` group.
//!
//! The two commands offer the same two ways in, in the same order: the CLI flag
//! wins over the environment. The chosen path is made absolute once, against the
//! caller's working directory, because a broker re-executes its daemon with a
//! different current directory.

use std::{env, error::Error, io, path::Path, path::PathBuf};

pub(crate) const BASELINE_CONFIG_ENV: &str = "BSL_SEARCH_BASELINE_CONFIG";

pub(crate) type CliResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

/// The path to the external patch chosen by the flag or the environment, validated and
/// resolved without reading the file.
pub(crate) fn resolve_baseline_config_path(flag: Option<&Path>) -> CliResult<Option<PathBuf>> {
    let (path, source) = match flag {
        Some(path) => (path.to_path_buf(), "--baseline-config"),
        None => match env::var_os(BASELINE_CONFIG_ENV) {
            Some(value) => (PathBuf::from(value), BASELINE_CONFIG_ENV),
            None => return Ok(None),
        },
    };
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{source} must not be empty"),
        )
        .into());
    }
    let path = std::path::absolute(&path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("failed to resolve {source} {}: {error}", path.display()),
        )
    })?;
    Ok(Some(path))
}

/// Loads a resolved external baseline config path.
pub(crate) fn load_baseline_config(
    path: &Path,
) -> CliResult<project_model::ExternalSearchBaseline> {
    Ok(project_model::ExternalSearchBaseline::load(path)?)
}

/// The external patch chosen by the flag or the environment, if either selected one.
pub(crate) fn select_baseline_config(
    flag: Option<&Path>,
) -> CliResult<Option<project_model::ExternalSearchBaseline>> {
    let Some(path) = resolve_baseline_config_path(flag)? else {
        return Ok(None);
    };
    Ok(Some(load_baseline_config(&path)?))
}

/// The process-wide PostgreSQL pool limit, rejected early when invalid.
pub(crate) fn pool_max() -> CliResult<u32> {
    bsl_search::postgres_pool_max()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()).into())
}
