//! Identity fingerprinting, cold-cache priming, and output-path discovery for
//! the selected platform help source.
//!
//! Keeps all knowledge of cache slot layout (`current`, `manifest.json`,
//! `platform_data.json`, `source.json`) inside `platform-help` so entrypoint crates
//! never inspect internal cache files directly.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use bsl_platform::PlatformHelpRequest;
use project_model::ProjectConfig;

use crate::package::{DEFAULT_CORPUS_FILE_NAME, MANIFEST_FILE_NAME};
use crate::{external, installed, requested_source, LoadContext};

/// Prime the selected remote help publication only on a cold cache, before
/// deriving a rendezvous identity. Revalidation paths compute the identity
/// directly and therefore never perform network or corpus I/O.
pub fn prime_external_cache(config: Option<&ProjectConfig>, project_root: &Path) {
    let Ok(request) = requested_source(config, project_root) else {
        return;
    };
    if let PlatformHelpRequest::ExternalUrl(url) = request {
        let context = LoadContext::from_environment();
        if external::snapshot_fingerprint(&url, &context).is_none() {
            if let Err(error) = external::load_url(&url, &context) {
                tracing::debug!(%error, "external platform help cache prime failed");
            }
        }
    }
}

/// Output paths owned by the configured platform help source (used by worktree
/// validation to reject output collisions with workspace roots).
pub fn output_paths_for_config(
    config: Option<&ProjectConfig>,
    project_root: &Path,
) -> io::Result<Vec<PathBuf>> {
    let Ok(request) = requested_source(config, project_root) else {
        return Ok(Vec::new());
    };
    LoadContext::from_environment().output_paths(&request)
}

/// Stable 32-byte digest of the effective platform help source configured for
/// `project_root`.
///
/// An invalid selection is served as missing help rather than failing the
/// server (see [`crate::bootstrap`]), so it gets a distinct identity named by
/// the refusal reason.
pub fn source_identity_fingerprint(
    config: Option<&ProjectConfig>,
    project_root: &Path,
    include_bundled_version: bool,
) -> [u8; 32] {
    fingerprint_requested_platform_source(
        requested_source(config, project_root),
        include_bundled_version,
    )
}

fn fingerprint_requested_platform_source(
    request: Result<PlatformHelpRequest, String>,
    include_bundled_version: bool,
) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    match request {
        Ok(request) => fingerprint_platform_source(&mut hasher, &request, include_bundled_version),
        Err(reason) => {
            hasher.update(b"invalid\0");
            hasher.update(reason.as_bytes());
        }
    }
    *hasher.finalize().as_bytes()
}

fn fingerprint_platform_source(
    hasher: &mut blake3::Hasher,
    request: &PlatformHelpRequest,
    include_bundled_version: bool,
) {
    match request {
        PlatformHelpRequest::ExternalPath(path) => {
            hasher.update(b"external-path\0");
            stamp_path(hasher, path);
            let manifest = if path.is_dir() {
                path.join(MANIFEST_FILE_NAME)
            } else if path.file_name().is_some_and(|name| name == MANIFEST_FILE_NAME) {
                path.to_path_buf()
            } else {
                path.parent().unwrap_or(Path::new(".")).join(MANIFEST_FILE_NAME)
            };
            stamp_manifest(hasher, &manifest);
        }
        PlatformHelpRequest::Installed { path } => {
            hasher.update(b"installed\0");
            stamp_installed(hasher, path.as_deref(), &LoadContext::from_environment());
        }
        PlatformHelpRequest::Auto => {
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
        PlatformHelpRequest::ExternalUrl(url) => {
            hasher.update(b"external-url\0");
            hasher.update(bsl_platform::redact_url(url).as_bytes());
            let context = LoadContext::from_environment();
            match external::snapshot_fingerprint(url, &context) {
                Some(snapshot) => {
                    hasher.update(&snapshot);
                }
                None => {
                    hasher.update(b"external-snapshot-not-cached");
                }
            }
        }
        PlatformHelpRequest::Bundled => {
            hasher.update(b"bundled\0");
            if include_bundled_version {
                hasher.update(bsl_platform::BUNDLED_PLATFORM_VERSION.as_bytes());
            }
        }
        PlatformHelpRequest::None => {
            hasher.update(b"none\0");
        }
        PlatformHelpRequest::Unselected => {
            hasher.update(b"unselected\0");
        }
    }
}

fn stamp_installed(hasher: &mut blake3::Hasher, path: Option<&Path>, context: &LoadContext) {
    if let Ok(pair) = installed::locate(path, context) {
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
    let manifest_path = package.join(MANIFEST_FILE_NAME);
    stamp_file_metadata(hasher, &manifest_path);
    stamp_file_contents(hasher, &manifest_path);
    let corpus_file = fs::read(&manifest_path)
        .ok()
        .and_then(|bytes| crate::package::CorpusManifest::parse(&bytes).ok())
        .map(|manifest| manifest.corpus_file)
        .unwrap_or_else(|| DEFAULT_CORPUS_FILE_NAME.to_owned());
    stamp_file_metadata(hasher, &package.join(corpus_file));
    stamp_file_metadata(hasher, &package.join("source.json"));
    stamp_file_contents(hasher, &package.join("source.json"));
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
            .and_then(|time| time.duration_since(UNIX_EPOCH).map_err(io::Error::other))
        {
            hasher.update(&modified.as_nanos().to_le_bytes());
        }
    } else {
        hasher.update(b"missing");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_config(dir: &Path, name: &str, body: &str) -> ProjectConfig {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        ProjectConfig::load_from_file(&path).unwrap()
    }

    #[test]
    fn fingerprint_distinguishes_none_bundled_and_external_manifest_changes() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let none_cfg = load_config(dir.path(), "none.toml", "[platform_help]\nsource = \"none\"\n");
        let bundled_cfg =
            load_config(dir.path(), "bundled.toml", "[platform_help]\nsource = \"bundled\"\n");
        let fp_none = source_identity_fingerprint(Some(&none_cfg), dir.path(), false);
        let fp_bundled_plain = source_identity_fingerprint(Some(&bundled_cfg), dir.path(), false);
        let fp_bundled_versioned =
            source_identity_fingerprint(Some(&bundled_cfg), dir.path(), true);
        assert_ne!(fp_none, fp_bundled_plain);
        assert_ne!(fp_bundled_plain, fp_bundled_versioned);

        let pkg_dir = dir.path().join("pkg");
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::write(pkg_dir.join("manifest.json"), "{\"sha256\":\"one\"}").unwrap();
        let ext_cfg = load_config(
            dir.path(),
            "ext.toml",
            "[platform_help]\nsource = \"external\"\npath = \"pkg\"\n",
        );
        let fp_ext_1 = source_identity_fingerprint(Some(&ext_cfg), dir.path(), false);
        fs::write(pkg_dir.join("manifest.json"), "{\"sha256\":\"two\"}").unwrap();
        let fp_ext_2 = source_identity_fingerprint(Some(&ext_cfg), dir.path(), false);
        assert_ne!(fp_ext_1, fp_ext_2);
    }

    #[test]
    fn output_paths_for_none_source_is_empty() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let none_cfg = load_config(dir.path(), "none.toml", "[platform_help]\nsource = \"none\"\n");
        assert!(output_paths_for_config(Some(&none_cfg), dir.path()).unwrap().is_empty());
    }

    #[test]
    fn an_invalid_help_selection_is_an_identity_not_a_failure() {
        let invalid = fingerprint_requested_platform_source(
            Err("the value looks like a URL but was not parsed".to_owned()),
            true,
        );

        assert_ne!(
            invalid,
            fingerprint_requested_platform_source(Ok(PlatformHelpRequest::None), true)
        );
        assert_ne!(
            invalid,
            fingerprint_requested_platform_source(Err("another reason".to_owned()), true)
        );
    }
}
