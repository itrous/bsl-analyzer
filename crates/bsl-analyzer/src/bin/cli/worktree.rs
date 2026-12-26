//! Session-only arguments and the proof carried by the private broker channel.

use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
};

use mcp_server::{broker::SharedBackendKey, WorkspaceCacheLayout};
use project_model::{Project, WorktreeProject, WorktreeReplacement};
use serde::{Deserialize, Serialize};

pub(super) const EXTENSIONS_ENV: &str = "BSL_WORKTREE_EXTENSIONS";

#[derive(Clone, Debug, Default, clap::Args)]
pub(super) struct Extensions {
    /// Replace a declared extension for this broker session only. Repeat for multiple roots.
    #[arg(long = "worktree-extension", value_name = "NAME=PATH", value_parser = binding)]
    pub(super) bindings: Vec<(String, PathBuf)>,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn binding(raw: &str) -> io::Result<(String, PathBuf)> {
    let (name, path) = raw
        .split_once('=')
        .filter(|(name, path)| !name.trim().is_empty() && !path.trim().is_empty())
        .ok_or_else(|| invalid("expected --worktree-extension NAME=PATH"))?;
    Ok((name.to_owned(), PathBuf::from(path)))
}

pub(super) fn vector_budget(raw: &str) -> io::Result<(u64, u64)> {
    let number = |value: &str| {
        if value.bytes().all(|b| b.is_ascii_digit()) {
            value.parse::<u64>().ok().filter(|n| *n > 0)
        } else {
            None
        }
    };
    raw.split_once(':').and_then(|(r, b)| Some((number(r)?, number(b)?))).ok_or_else(|| {
        invalid("--worktree-vector-budget expects two positive integers REQUESTS:BYTES")
    })
}

impl Extensions {
    pub(super) fn for_editor(mut self, env: Option<OsString>, auto: bool) -> io::Result<Self> {
        if let Some(raw) = env {
            if !self.bindings.is_empty() {
                return Err(invalid(
                    "choose --worktree-extension or BSL_WORKTREE_EXTENSIONS, not both",
                ));
            }
            let values: Vec<String> = raw.to_str().and_then(|s| serde_json::from_str(s).ok())
                .filter(|v: &Vec<String>| !v.is_empty())
                .ok_or_else(|| invalid("BSL_WORKTREE_EXTENSIONS expects a nonempty JSON array of NAME=PATH strings"))?;
            self.bindings = values.iter().map(|value| binding(value)).collect::<io::Result<_>>()?;
        }
        if !auto && !self.bindings.is_empty() {
            return Err(invalid("worktree extensions require lsp --mode auto"));
        }
        Ok(self)
    }

    pub(super) fn resolve(
        &self,
        source: &Path,
        cache: &WorkspaceCacheLayout,
        budget: Option<(u64, u64)>,
    ) -> anyhow::Result<Option<Request>> {
        if self.bindings.is_empty() {
            anyhow::ensure!(budget.is_none(), "worktree vector budget requires an extension");
            return Ok(None);
        }
        let base = mcp_server::project::at(source)?;
        let (request, _) = self.resolve_in(&base, cache, budget)?;
        Ok(Some(request))
    }

    /// The relay classifies tabs against the same composition used for the handshake.
    pub(super) fn resolve_in(
        &self,
        base: &Project,
        cache: &WorkspaceCacheLayout,
        budget: Option<(u64, u64)>,
    ) -> anyhow::Result<(Request, WorktreeProject)> {
        let view = resolve(base, &self.bindings, cache)?;
        let request = Request {
            bindings: view.bindings.clone(),
            requested: self.bindings.clone(),
            topology: view.project.extension_topology().fingerprint().to_hex(),
            budget,
        };
        Ok((request, view))
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    requested: Vec<(String, PathBuf)>,
    // Include aliases of base paths. They have no entry in the effective delta.
    bindings: Vec<WorktreeReplacement>,
    topology: String,
    pub(crate) budget: Option<(u64, u64)>,
}

impl Request {
    pub(super) fn check_rebind<'a>(
        &self,
        previous: &Self,
        view: &WorktreeProject,
        uris: impl IntoIterator<Item = &'a lsp_types::Url>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.requested == previous.requested
                && self.bindings.len() == previous.bindings.len()
                && self.bindings.iter().zip(&previous.bindings).all(|(a, b)| a.same_target(b)),
            "worktree target changed; reopen the workspace"
        );
        for uri in uris {
            let path =
                uri.to_file_path().map_err(|_| invalid("cannot rebind a non-file worktree URI"))?;
            anyhow::ensure!(
                mcp_server::worktree::permits_buffer_replay(view, &path)?,
                "cannot replay an open document outside the new worktree scope"
            );
        }
        Ok(())
    }

    /// Recompute even canonically identical replacements. A no-op alias may have moved.
    pub(crate) fn validate(
        &self,
        source: &Path,
        cache: &WorkspaceCacheLayout,
        mcp: bool,
    ) -> anyhow::Result<WorktreeProject> {
        if let Some((requests, bytes)) = self.budget {
            anyhow::ensure!(mcp && requests > 0 && bytes > 0, "invalid worktree vector budget");
        }
        let base = mcp_server::project::at(source)?;
        let view = resolve(&base, &self.requested, cache)?;
        anyhow::ensure!(
            view.bindings == self.bindings
                && view.project.extension_topology().fingerprint().to_hex() == self.topology,
            "worktree binding changed; reconnect"
        );
        Ok(view)
    }
}

fn resolve(
    base: &Project,
    bindings: &[(String, PathBuf)],
    cache: &WorkspaceCacheLayout,
) -> io::Result<WorktreeProject> {
    cache.verify_project(base)?;
    let view = base.with_worktree_extensions(bindings)?;
    let mut outputs = vec![SharedBackendKey::runtime_directory()?];
    if let Ok(request) = platform_help::requested_source(Some(&base.config), &base.root) {
        outputs.extend(platform_help::LoadContext::from_environment().output_paths(&request)?);
    }
    outputs.extend(mcp_server::SharedState::reference_search_db_path());
    outputs.extend(super::logging::vector_journal_target(&base.root));
    if let Some(value) = super::logging::non_empty_env("BSL_LOG_FILE") {
        let path = PathBuf::from(&value);
        // The PID is unknown before launch. A dynamic directory can also
        // pass through a link, so validate its stable parent conservatively.
        if let Some(parent) = path
            .parent()
            .filter(|dir| dir.to_string_lossy().contains(super::logging::PID_PLACEHOLDER))
        {
            let stable = parent
                .ancestors()
                .find(|dir| !dir.to_string_lossy().contains(super::logging::PID_PLACEHOLDER))
                .ok_or_else(|| invalid("cannot determine worktree log directory"))?;
            outputs.push(stable.to_owned());
        }
        outputs.push(super::logging::expand_log_file_path(path, std::process::id()));
    }
    if let Ok(value) = std::env::var("BSL_MCP_DAEMON_LOG") {
        match value.trim() {
            "" | "true" | "1" | "on" | "yes" | "0" | "false" | "no" | "off" => (),
            raw => {
                let path = PathBuf::from(raw);
                if let Some(parent) = path
                    .parent()
                    .filter(|dir| dir.to_string_lossy().contains(super::logging::PID_PLACEHOLDER))
                {
                    let stable = parent
                        .ancestors()
                        .find(|dir| {
                            !dir.to_string_lossy().contains(super::logging::PID_PLACEHOLDER)
                        })
                        .ok_or_else(|| invalid("cannot determine worktree daemon log directory"))?;
                    outputs.push(stable.to_owned());
                }
                outputs.push(super::logging::expand_log_file_path(path, std::process::id()));
            }
        }
    }
    cache.validate_worktree_outputs(&view, outputs)?;
    Ok(view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Options {
        #[command(flatten)]
        extensions: Extensions,
    }

    #[test]
    fn worktree_options_preserve_path_and_enforce_one_editor_source() {
        let options = Options::try_parse_from([
            "lsp",
            "--worktree-extension",
            "Aa=/foo=a",
            "--worktree-extension",
            "Б=xyz",
        ])
        .unwrap();
        let json = OsString::from(r#"["Aa=/foo=a", "Б=xyz"]"#);
        let bindings = Extensions::default().for_editor(Some(json.clone()), true).unwrap().bindings;
        assert_eq!(bindings, options.extensions.bindings);
        assert_eq!(bindings[0].1, Path::new("/foo=a"));
        assert!(options.extensions.clone().for_editor(Some(json), true).is_err());
        assert!(options.extensions.for_editor(None, false).is_err());
        for malformed in ["", "[]", "false", "{}", "[1]", r#"["a="]"#, r#"["=b"]"#] {
            assert!(Extensions::default().for_editor(Some(malformed.into()), true).is_err());
        }
    }

    #[test]
    fn worktree_daemon_rechecks_scope_binding_and_resume_uris() {
        use std::fs;

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let cache_dir = stdx::test_temp::tempdir().unwrap();
        let config = root.join("bsl-analyzer.toml");
        fs::write(&config, "[source]\nroot='main'\nexclude=['original/private']\nextensions=[{name='Test',path='original'}]\n")
            .unwrap();
        for path in ["main", "original", "other", "next"] {
            fs::create_dir(root.join(path)).unwrap();
            fs::write(root.join(path).join("Configuration.xml"), "<Configuration/>").unwrap();
        }
        let base = mcp_server::project::at(&root).unwrap();
        let cache =
            WorkspaceCacheLayout::for_project(&base, Some(cache_dir.path()), &root, None).unwrap();
        let request = Extensions { bindings: vec![("TEST".into(), "other".into())] };
        let original = request.resolve(&root, &cache, None).unwrap().unwrap();
        let resumed: Request =
            serde_json::from_slice(&serde_json::to_vec(&original).unwrap()).unwrap();
        let uri =
            |name| lsp_types::Url::from_file_path(root.join(name).join("module.bsl")).unwrap();
        let view = resumed.validate(&root, &cache, false).unwrap();
        resumed.check_rebind(&original, &view, &[uri("main"), uri("other")]).unwrap();
        let private = uri("other/private");
        assert!(view.project.is_source_excluded(&private.to_file_path().unwrap()));
        resumed.check_rebind(&original, &view, std::slice::from_ref(&private)).unwrap();
        for path in ["original", "next"] {
            assert!(resumed.check_rebind(&original, &view, &[uri(path)]).is_err());
        }
        let next = Extensions { bindings: vec![("Test".into(), "next".into())] };
        let with_budget = next.resolve(&root, &cache, Some((4, 100))).unwrap().unwrap();
        assert!(with_budget.validate(&root, &cache, false).is_err());
        assert!(with_budget.validate(&root, &cache, true).is_ok());
        let mut forged = original.clone();
        forged.topology.push('x');
        assert!(forged.validate(&root, &cache, true).is_err());
        assert!(cache
            .validate_worktree_outputs(
                &resumed.validate(&root, &cache, false).unwrap(),
                [root.join("other/logs/broker.log")]
            )
            .is_err());
        assert!(!root.join("other/logs").exists());
        #[cfg(unix)]
        {
            // A slot opens its lock even before the first publication. A dangling
            // link would create the missing file in the extension on that first write.
            let slot = cache_dir.path().join("auto");
            fs::create_dir(&slot).unwrap();
            let missing = root.join("other/help.lock");
            std::os::unix::fs::symlink(&missing, slot.join("lock")).unwrap();
            let help = platform_help::LoadContext {
                cache_dir: cache_dir.path().to_owned(),
                discovery_roots: Vec::new(),
                platform_path_env: None,
            };
            let outputs = help.output_paths(&bsl_platform::PlatformHelpRequest::Auto).unwrap();
            let view = resumed.validate(&root, &cache, true).unwrap();
            assert!(cache.validate_worktree_outputs(&view, outputs).is_err());
            assert!(!missing.exists());

            let installed = help.cache_dir.join("installed");
            fs::create_dir(&installed).unwrap();
            std::os::unix::fs::symlink(root.join("other"), installed.join("a".repeat(32))).unwrap();
            let request = bsl_platform::PlatformHelpRequest::Installed { path: None };
            assert!(cache
                .validate_worktree_outputs(&view, help.output_paths(&request).unwrap())
                .is_err());
        }

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("next"), root.join("other/private")).unwrap();
            assert!(resumed.check_rebind(&original, &view, &[private]).is_err());
        }
        fs::rename(root.join("other"), root.join("prior")).unwrap();
        fs::rename(root.join("next"), root.join("other")).unwrap();
        assert!(original.validate(&root, &cache, true).is_err());
        let (rebound, new_view) = request.resolve_in(&base, &cache, None).unwrap();
        assert!(rebound.check_rebind(&original, &new_view, &[]).is_err());
        fs::write(config, "[source]\nroot='main'\nextensions=[{name='Test',path='prior'}]\n")
            .unwrap();
        assert!(rebound.validate(&root, &cache, true).is_err());
    }

    #[test]
    fn worktree_rejects_platform_help_outputs_on_resolve_and_revalidation() {
        use std::{fs, process::Command};

        const CHILD_ROOT: &str = "BSL_TEST_WORKTREE_HELP_ROOT";
        let Some(root) = std::env::var_os(CHILD_ROOT).map(PathBuf::from) else {
            let dir = stdx::test_temp::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            for name in ["main", "original", "other"] {
                fs::create_dir(root.join(name)).unwrap();
                fs::write(root.join(name).join("Configuration.xml"), "<Configuration/>").unwrap();
            }
            let run = |cache: &Path, binding: &str| {
                let output = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "cli::worktree::tests::worktree_rejects_platform_help_outputs_on_resolve_and_revalidation", "--nocapture"])
                    .env(CHILD_ROOT, &root)
                    .env("BSL_TEST_WORKTREE_HELP_BINDING", binding)
                    .env(platform_help::installed::CACHE_DIR_ENV, cache)
                    .output().unwrap();
                assert!(output.status.success(), "{output:?}");
            };
            run(&root.join("other/help"), "other");
            run(&root.join("original/help"), "original");
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(root.join("other"), root.join("alias")).unwrap();
                run(&root.join("alias/help"), "other");
            }
            assert!(!root.join("other/help").exists());
            assert!(!root.join("original/help").exists());
            return;
        };
        let config = root.join("bsl-analyzer.toml");
        let write_source = |source| {
            let sources = "[source]\nroot='main'\nextensions=[{name='Test',path='original'}]";
            fs::write(&config, format!("{sources}\n[platform_help]\n{source}\n")).unwrap()
        };
        write_source("source='none'");
        let base = mcp_server::project::at(&root).unwrap();
        let directory = stdx::test_temp::tempdir().unwrap();
        let cache =
            WorkspaceCacheLayout::for_project(&base, Some(directory.path()), &root, None).unwrap();
        let binding = std::env::var_os("BSL_TEST_WORKTREE_HELP_BINDING").unwrap();
        let extensions = Extensions { bindings: vec![("Test".into(), binding.into())] };
        let session = extensions.resolve(&root, &cache, None).unwrap().unwrap();
        for source in [
            "source='installed'",
            "source='auto'",
            "source='external'\nurl='http://127.0.0.1:1/manifest.json'",
        ] {
            write_source(source);
            let rejected = |result: anyhow::Result<()>| {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("overlaps"), "{source}: {error}");
            };
            rejected(extensions.resolve(&root, &cache, None).map(drop));
            rejected(session.validate(&root, &cache, true).map(drop));
            rejected(session.validate(&root, &cache, false).map(drop));
        }
        write_source("source='external'\npath='read-only-package.json'");
        assert!(session.validate(&root, &cache, true).is_ok());
    }

    #[test]
    fn worktree_budget_is_explicit_positive_and_checked() {
        for input in
            ["", "1", "1:", "0:1", "1:0", "+1:1", "-1:2", "3:3:3", "1:18446744073709551616"]
        {
            assert!(vector_budget(input).is_err(), "{input}");
        }
        assert_eq!(vector_budget("2:4096").unwrap(), (2, 4096));
    }
}
