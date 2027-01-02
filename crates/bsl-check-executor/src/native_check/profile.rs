use serde::Deserialize;
use std::fmt;
#[cfg(test)]
use std::fs::{self, OpenOptions};
#[cfg(all(test, unix))]
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicBool;
#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::time::Instant;

const DEFAULT_MAX_INPUT_BYTES: usize = 2 * 1024 * 1024;
const MAX_INPUT_BYTES: usize = 8 * 1024 * 1024;
pub(super) const DEFAULT_DEADLINE_MS: u64 = 120_000;
const MAX_DEADLINE_MS: u64 = 15 * 60 * 1000;
const DEFAULT_MAX_LOG_BYTES: usize = 256 * 1024;
const MIN_MAX_LOG_BYTES: usize = 4096;
const MAX_LOG_BYTES: usize = 1024 * 1024;

mod execution;
mod extensions;
#[path = "file_source.rs"]
mod file_source;
#[cfg(test)]
#[path = "file_source_tests.rs"]
mod file_source_tests;
mod process_recovery;
mod staging;
mod workspace;

use execution::{finish_with_cleanup, run_native_check};
#[cfg(test)]
use extensions::{
    classify_file_extension_list, ibcmd_path, inspect_file_extension_output,
    parse_ibcmd_extension_list, reconcile_file_extension_names, FileExtensionProbe,
    FileExtensionProperties,
};
#[cfg(all(test, unix))]
use extensions::{
    file_extension_properties_hash, update_extension_properties, verify_copy_extensions,
    EffectiveExtension,
};
#[cfg(all(test, unix))]
use process_recovery::current_process_start;
#[cfg(all(test, windows))]
use process_recovery::{cleanup_owned_processes, job_creator_may_be_live};
#[cfg(all(test, target_os = "linux"))]
use process_recovery::{
    leaderless_group_members, leaderless_member, leaderless_member_is_owned, parse_proc_identity,
    parse_proc_state_identity, proc_scan_identity, recover_process_group, LeaderlessMember,
    ProcEntry, RealProcEntry,
};
#[cfg(all(test, not(windows)))]
use staging::set_private_dir;
#[cfg(test)]
use staging::{
    add_synthetic_owner, applicable_modes, check_modules_action, create_private_file,
    map_input_position, module_script_variant, native_success_verdict, parse_input_diagnostics,
    prepare_native_module, secure_private_file, write_native_module,
};
use workspace::cleanup_owned_jobs;
pub(crate) use workspace::JobWorkspace;
#[cfg(test)]
use workspace::OWNER_MARKER;
#[cfg(all(test, unix))]
use workspace::OWNER_MARKER_PREFIX;

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    Server,
    File,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeProfile {
    pub designer_path: PathBuf,
    pub python_path: PathBuf,
    #[serde(default)]
    pub xvfb_run_path: Option<PathBuf>,
    pub expected_build: String,
    pub work_root: PathBuf,
    #[serde(default = "default_source_kind")]
    pub source_kind: SourceKind,
    pub source_connection_env: String,
    #[serde(default)]
    pub runtime_url_env: Option<String>,
    #[serde(default)]
    pub user_env: Option<String>,
    #[serde(default)]
    pub password_env: Option<String>,
    #[serde(default = "default_max_input_bytes")]
    pub max_input_bytes: usize,
    #[serde(default = "default_deadline_ms")]
    pub deadline_ms: u64,
    #[serde(default = "default_max_log_bytes")]
    pub max_log_bytes: usize,
}

impl fmt::Debug for NativeProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeProfile")
            .field("designer_path", &"<redacted>")
            .field("python_path", &"<redacted>")
            .field("xvfb_run_path", &self.xvfb_run_path.as_ref().map(|_| "<redacted>"))
            .field("expected_build", &"<redacted>")
            .field("work_root", &"<redacted>")
            .field("source_kind", &self.source_kind)
            .field("source_connection_env", &"<redacted>")
            .field("runtime_url_env", &self.runtime_url_env.as_ref().map(|_| "<redacted>"))
            .field("user_env", &self.user_env.as_ref().map(|_| "<redacted>"))
            .field("password_env", &self.password_env.as_ref().map(|_| "<redacted>"))
            .field("max_input_bytes", &self.max_input_bytes)
            .field("deadline_ms", &self.deadline_ms)
            .field("max_log_bytes", &self.max_log_bytes)
            .finish()
    }
}

impl NativeProfile {
    pub fn validate(&self) -> Result<(), NativeProfileError> {
        if self.xvfb_run_path.is_some() && !cfg!(target_os = "linux") {
            return Err(NativeProfileError::Invalid("xvfb is available only on Linux"));
        }
        if !self.designer_path.is_absolute() {
            return Err(NativeProfileError::Invalid("designer_path must be absolute"));
        }
        let designer = self
            .designer_path
            .canonicalize()
            .map_err(|_| NativeProfileError::Invalid("designer_path is unavailable"))?;
        #[cfg(windows)]
        let canonical_designer =
            super::windows_paths::validate_canonical(&self.designer_path, false).is_ok();
        #[cfg(not(windows))]
        let canonical_designer = designer.as_path() == self.designer_path.as_path();
        if !canonical_designer || !designer.is_file() {
            return Err(NativeProfileError::Invalid(
                "designer_path must name the canonical executable file",
            ));
        }
        validate_executable(&self.python_path)?;
        let python_name = self.python_path.file_name().and_then(|name| name.to_str());
        #[cfg(unix)]
        let is_python3 = python_name.is_some_and(|name| name.starts_with("python3"));
        #[cfg(windows)]
        let is_python3 = python_name.is_some_and(|name| {
            name.eq_ignore_ascii_case("python.exe") || name.eq_ignore_ascii_case("python3.exe")
        });
        #[cfg(not(any(unix, windows)))]
        let is_python3 = false;
        if !is_python3 {
            return Err(NativeProfileError::Invalid("python_path must name a Python 3 executable"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&designer)
                .map_err(|_| NativeProfileError::Invalid("designer_path is unavailable"))?
                .permissions()
                .mode();
            if mode & 0o111 == 0 {
                return Err(NativeProfileError::Invalid("designer_path is not executable"));
            }
        }
        if let Some(wrapper) = &self.xvfb_run_path {
            if !wrapper.is_absolute() {
                return Err(NativeProfileError::Invalid("xvfb_run_path must be absolute"));
            }
            let canonical = wrapper
                .canonicalize()
                .map_err(|_| NativeProfileError::Invalid("xvfb_run_path is unavailable"))?;
            #[cfg(windows)]
            let canonical_wrapper =
                super::windows_paths::validate_canonical(wrapper, false).is_ok();
            #[cfg(not(windows))]
            let canonical_wrapper = canonical.as_path() == wrapper.as_path();
            if !canonical_wrapper || !canonical.is_file() {
                return Err(NativeProfileError::Invalid(
                    "xvfb_run_path must name the canonical executable file",
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&canonical)
                    .map_err(|_| NativeProfileError::Invalid("xvfb_run_path is unavailable"))?
                    .permissions()
                    .mode();
                if mode & 0o111 == 0 {
                    return Err(NativeProfileError::Invalid("xvfb_run_path is not executable"));
                }
            }
        }
        if self.expected_build.trim().is_empty() || self.expected_build.len() > 64 {
            return Err(NativeProfileError::Invalid("expected_build must contain 1 to 64 bytes"));
        }
        validate_env_name(&self.source_connection_env)?;
        if let Some(name) = &self.runtime_url_env {
            validate_env_name(name)?;
        }
        if let Some(name) = &self.user_env {
            validate_env_name(name)?;
        }
        if let Some(name) = &self.password_env {
            validate_env_name(name)?;
        }
        match self.source_kind {
            SourceKind::Server => {
                if self.runtime_url_env.is_none() {
                    return Err(NativeProfileError::Invalid(
                        "runtime_url_env is required for server source profiles",
                    ));
                }
                if self.user_env.is_none() {
                    return Err(NativeProfileError::Invalid(
                        "user_env is required for server source profiles",
                    ));
                }
            }
            SourceKind::File => {}
        }
        if self.max_input_bytes == 0 || self.max_input_bytes > MAX_INPUT_BYTES {
            return Err(NativeProfileError::Invalid(
                "max_input_bytes is outside the allowed limit",
            ));
        }
        if self.deadline_ms == 0 || self.deadline_ms > MAX_DEADLINE_MS {
            return Err(NativeProfileError::Invalid("deadline_ms is outside the allowed limit"));
        }
        if self.max_log_bytes < MIN_MAX_LOG_BYTES || self.max_log_bytes > MAX_LOG_BYTES {
            return Err(NativeProfileError::Invalid("max_log_bytes is outside the allowed limit"));
        }
        validate_owned_work_root(&self.work_root)?;
        Ok(())
    }

    pub(super) fn validate_runtime_environment(&self) -> Result<(), NativeProfileError> {
        let source = runtime_env(&self.source_connection_env)?;
        match self.source_kind {
            SourceKind::Server => {
                let runtime_url_env =
                    self.runtime_url_env.as_deref().ok_or(NativeProfileError::Invalid(
                        "runtime_url_env is required for server source profiles",
                    ))?;
                let runtime_url = runtime_env(runtime_url_env)?;
                let runtime_url = runtime_url
                    .to_str()
                    .ok_or(NativeProfileError::Invalid("runtime URL must be valid UTF-8"))?;
                if !(runtime_url.starts_with("http://") || runtime_url.starts_with("https://"))
                    || runtime_url.bytes().any(|byte| byte.is_ascii_control())
                {
                    return Err(NativeProfileError::Invalid("runtime URL is invalid"));
                }
                if runtime_env(self.user_env.as_deref().ok_or(NativeProfileError::Invalid(
                    "user_env is required for server source profiles",
                ))?)?
                .is_empty()
                {
                    return Err(NativeProfileError::Invalid("configured source user is empty"));
                }
                if let Some(password) = &self.password_env {
                    let _ = runtime_env(password)?;
                }
                let value = source
                    .to_str()
                    .ok_or(NativeProfileError::Invalid("source connection must be valid UTF-8"))?;
                if super::source::parse_server_location(value).is_none() {
                    return Err(NativeProfileError::Invalid(
                        "source connection must name exactly one host and infobase",
                    ));
                }
            }
            SourceKind::File => {
                let path = std::path::Path::new(&source);
                if file_source::validate_locations(path, &self.work_root).is_err() {
                    return Err(NativeProfileError::Invalid(
                        "file source must name a canonical infobase separate from work_root",
                    ));
                }
            }
        }
        Ok(())
    }

    pub(super) fn prepare_job_root(&self) -> Result<(), NativeProfileError> {
        let jobs = self.work_root.join("owned-jobs");
        match std::fs::symlink_metadata(&jobs) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(NativeProfileError::Invalid(
                        "worker job root is not a private directory",
                    ));
                }
                #[cfg(not(windows))]
                let canonical = jobs
                    .canonicalize()
                    .map_err(|_| NativeProfileError::Invalid("worker job root is unavailable"))?;
                #[cfg(windows)]
                let canonical_jobs = super::windows_paths::validate_canonical(&jobs, true).is_ok();
                #[cfg(not(windows))]
                let canonical_jobs = canonical == jobs;
                if !canonical_jobs {
                    return Err(NativeProfileError::Invalid("worker job root must be canonical"));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                #[cfg(windows)]
                super::windows_acl::private_directory(&jobs).map_err(|_| {
                    NativeProfileError::Invalid("worker job root cannot be secured")
                })?;
                #[cfg(not(windows))]
                std::fs::create_dir(&jobs).map_err(|_| {
                    NativeProfileError::Invalid("worker job root cannot be created")
                })?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&jobs, std::fs::Permissions::from_mode(0o700))
                        .map_err(|_| {
                            NativeProfileError::Invalid("worker job root cannot be secured")
                        })?;
                }
            }
            Err(_) => {
                return Err(NativeProfileError::Invalid("worker job root is unavailable"));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let metadata = std::fs::metadata(&jobs)
                .map_err(|_| NativeProfileError::Invalid("worker job root is unavailable"))?;
            if metadata.uid() != unsafe { libc::geteuid() }
                || metadata.permissions().mode() & 0o777 != 0o700
            {
                return Err(NativeProfileError::Invalid(
                    "worker job root must be owned by this user and have mode 0700",
                ));
            }
        }
        #[cfg(windows)]
        super::root_lock::verify_directory_owner(&jobs)
            .map_err(|_| NativeProfileError::Invalid("worker job root is not privately owned"))?;
        Ok(())
    }

    pub(crate) async fn run(
        &self,
        client: &onec_client::Client,
        request: &super::types::CheckRequest,
        code: &str,
        stop_grace_ms: u64,
        cancel: tokio_util::sync::CancellationToken,
        deadline: std::time::Instant,
    ) -> super::types::CheckResult {
        super::compiler::with_stop_clock(
            cancel.clone(),
            deadline,
            stop_grace_ms,
            self.run_scoped(client, request, code, cancel, deadline),
        )
        .await
    }

    async fn run_scoped(
        &self,
        client: &onec_client::Client,
        request: &super::types::CheckRequest,
        code: &str,
        cancel: tokio_util::sync::CancellationToken,
        deadline: std::time::Instant,
    ) -> super::types::CheckResult {
        let mut result = super::echoed_result(request, super::types::CheckStatus::Error);
        if self.source_kind == SourceKind::File
            && runtime_env(&self.source_connection_env).is_ok_and(|source| {
                file_source::validate_locations(Path::new(&source), &self.work_root).is_err()
            })
        {
            apply_native_check_error(
                &mut result,
                check_error("source_unavailable", "The configured file source is unavailable"),
            );
            return result;
        }
        let _root_lock =
            match super::root_lock::RootLock::acquire(&self.work_root, deadline, &cancel).await {
                Ok(lock) => lock,
                Err(error) => {
                    let (code, message) = match error {
                    super::root_lock::LockWaitError::Cancelled => (
                        "cancelled",
                        "Native module check was cancelled while waiting for the work root",
                    ),
                    super::root_lock::LockWaitError::Deadline => (
                        "deadline_exceeded",
                        "Native module check exceeded its deadline while waiting for the work root",
                    ),
                    super::root_lock::LockWaitError::Unsafe => (
                        "workspace_unavailable",
                        "The private native-check work root is unavailable",
                    ),
                };
                    result.failure = Some(super::types::CheckFailure {
                        code: code.to_owned(),
                        message: message.to_owned(),
                    });
                    return result;
                }
            };
        let stop_clock = super::compiler::current_stop_clock();
        if _root_lock.verify_path().is_err()
            || cleanup_owned_jobs(&self.work_root.join("owned-jobs"), &stop_clock).await.is_err()
        {
            result.failure = Some(super::types::CheckFailure {
                code: "cleanup_failed".to_owned(),
                message: "Stale native-check resources could not be safely recovered".to_owned(),
            });
            result.cleanup_status = super::types::CleanupStatus::Pending;
            return result;
        }
        if cancel.is_cancelled() || std::time::Instant::now() >= deadline {
            result.failure = Some(super::types::CheckFailure {
                code: if cancel.is_cancelled() { "cancelled" } else { "deadline_exceeded" }
                    .to_owned(),
                message: "Native module check stopped during stale-resource recovery".to_owned(),
            });
            return result;
        }
        let workspace = match JobWorkspace::create(&self.work_root) {
            Ok(workspace) => workspace,
            Err(_) => {
                result.failure = Some(super::types::CheckFailure {
                    code: "workspace_unavailable".to_owned(),
                    message: "The private native-check workspace is unavailable".to_owned(),
                });
                return result;
            }
        };
        let source = match runtime_env(&self.source_connection_env) {
            Ok(source) => source,
            Err(_) => {
                result.failure = Some(super::types::CheckFailure {
                    code: "source_unavailable".to_owned(),
                    message: "The configured source connection is unavailable".to_owned(),
                });
                return finish_with_cleanup(result, workspace).await;
            }
        };
        let mut runtime_passport = None;
        let actual_build = match self.source_kind {
            SourceKind::Server => {
                let configured_source = match source.to_str() {
                    Some(value) => value,
                    None => {
                        result.failure = Some(super::types::CheckFailure {
                            code: "source_unavailable".to_owned(),
                            message: "The configured source connection is unavailable".to_owned(),
                        });
                        return finish_with_cleanup(result, workspace).await;
                    }
                };
                let passport = match super::runtime::server_runtime_passport(
                    client,
                    configured_source,
                    &self.expected_build,
                    deadline,
                    &cancel,
                )
                .await
                {
                    Ok(passport) => passport,
                    Err(error) => {
                        apply_native_check_error(
                            &mut result,
                            check_error(error.code(), error.message()),
                        );
                        return finish_with_cleanup(result, workspace).await;
                    }
                };
                runtime_passport = Some(passport.clone());
                passport.build
            }
            SourceKind::File => {
                let path = std::path::Path::new(&source);
                if super::source::canonical_file_source(path).is_none() {
                    result.failure = Some(super::types::CheckFailure {
                        code: "source_unavailable".to_owned(),
                        message: "The configured file source is unavailable".to_owned(),
                    });
                    return finish_with_cleanup(result, workspace).await;
                }
                self.expected_build.clone()
            }
        };
        if self.designer_path.parent().is_none() {
            result.failure = Some(super::types::CheckFailure {
                code: "source_proof_unavailable".to_owned(),
                message: "The configured Designer binary version cannot be verified".to_owned(),
            });
            return finish_with_cleanup(result, workspace).await;
        }
        let designer_build = match super::source::probe_platform_build(
            &self.designer_path,
            workspace.path(),
            deadline,
            &cancel,
            self.max_log_bytes,
        )
        .await
        {
            Ok(build) => build,
            Err(error) => {
                result.status = super::types::CheckStatus::Error;
                result.failure = Some(super::types::CheckFailure {
                    code: error.code().to_owned(),
                    message: error.message().to_owned(),
                });
                return finish_with_cleanup(result, workspace).await;
            }
        };
        if designer_build != self.expected_build || designer_build != actual_build {
            apply_native_check_error(
                &mut result,
                check_error(
                    "compiler_build_mismatch",
                    "The configured Designer does not match the source runtime build",
                ),
            );
            return finish_with_cleanup(result, workspace).await;
        }
        let actual_build = designer_build;
        result.compiler = Some(super::types::CompilerInfo {
            build: Some(actual_build.clone()),
            compatibility: None,
            fingerprint: None,
        });
        let mut checked = run_native_check(
            self,
            client,
            request,
            code,
            workspace.path(),
            0,
            deadline,
            &cancel,
            &actual_build,
            runtime_passport.as_ref(),
        )
        .await;
        if retry_source_snapshot(self.source_kind, &checked) {
            if self.source_kind == SourceKind::Server {
                let Some(configured_source) = source.to_str() else {
                    result.status = super::types::CheckStatus::Error;
                    result.failure = Some(super::types::CheckFailure {
                        code: "source_unavailable".to_owned(),
                        message: "The configured source connection is unavailable".to_owned(),
                    });
                    return finish_with_cleanup(result, workspace).await;
                };
                runtime_passport = match super::runtime::server_runtime_passport(
                    client,
                    configured_source,
                    &self.expected_build,
                    deadline,
                    &cancel,
                )
                .await
                {
                    Ok(passport) => Some(passport),
                    Err(error) => {
                        apply_native_check_error(
                            &mut result,
                            check_error(error.code(), error.message()),
                        );
                        return finish_with_cleanup(result, workspace).await;
                    }
                };
            }
            checked = run_native_check(
                self,
                client,
                request,
                code,
                workspace.path(),
                1,
                deadline,
                &cancel,
                &actual_build,
                runtime_passport.as_ref(),
            )
            .await;
        }
        match checked {
            Ok(mut checked) => {
                if checked.compiler.is_none() {
                    checked.compiler = Some(super::types::CompilerInfo {
                        build: Some(actual_build),
                        compatibility: None,
                        fingerprint: None,
                    });
                }
                finish_with_cleanup(checked, workspace).await
            }
            Err(error) => {
                apply_native_check_error(&mut result, error);
                finish_with_cleanup(result, workspace).await
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct NativeCheckError {
    status: super::types::CheckStatus,
    code: &'static str,
    message: &'static str,
    compilation_status: Option<super::types::CompilationStatus>,
}

fn apply_native_check_error(result: &mut super::types::CheckResult, error: NativeCheckError) {
    result.status = error.status;
    result.valid = None;
    result.compilation_status = error.compilation_status.or(result.compilation_status);
    result.failure = Some(super::types::CheckFailure {
        code: error.code.to_owned(),
        message: error.message.to_owned(),
    });
}

fn retry_source_snapshot(
    source_kind: SourceKind,
    checked: &Result<super::types::CheckResult, NativeCheckError>,
) -> bool {
    source_kind == SourceKind::Server
        && checked.as_ref().is_err_and(|error| error.code == "source_snapshot_stale")
}

fn process_error(
    error: super::compiler::ProcessFailure,
    code: &'static str,
    message: &'static str,
) -> NativeCheckError {
    if error == super::compiler::ProcessFailure::Cleanup {
        check_error("cleanup_failed", "Native process cleanup could not be verified")
    } else {
        check_error(code, message)
    }
}

fn check_error(code: &'static str, message: &'static str) -> NativeCheckError {
    let status = match code {
        "compiler_build_mismatch" | "runtime_build_mismatch" | "unsupported_extension_scope" => {
            super::types::CheckStatus::Unsupported
        }
        _ => super::types::CheckStatus::Error,
    };
    NativeCheckError { status, code, message, compilation_status: None }
}

fn unsupported_error(code: &'static str, message: &'static str) -> NativeCheckError {
    NativeCheckError {
        status: super::types::CheckStatus::Unsupported,
        code,
        message,
        compilation_status: None,
    }
}

fn validate_executable(path: &Path) -> Result<(), NativeProfileError> {
    if !path.is_absolute() {
        return Err(NativeProfileError::Invalid("executable path must be absolute"));
    }
    let canonical = path
        .canonicalize()
        .map_err(|_| NativeProfileError::Invalid("configured executable is unavailable"))?;
    #[cfg(windows)]
    let canonical_path = super::windows_paths::validate_canonical(path, false).is_ok();
    #[cfg(not(windows))]
    let canonical_path = canonical.as_os_str() == path.as_os_str();
    if !canonical_path || !canonical.is_file() {
        return Err(NativeProfileError::Invalid(
            "configured executable must name the canonical file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&canonical)
            .map_err(|_| NativeProfileError::Invalid("configured executable is unavailable"))?
            .permissions()
            .mode();
        if mode & 0o111 == 0 {
            return Err(NativeProfileError::Invalid("configured executable is not executable"));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeProfileError {
    Invalid(&'static str),
    CleanupFailed,
}

impl fmt::Display for NativeProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => f.write_str(message),
            Self::CleanupFailed => f.write_str("stale native-check jobs could not be cleaned"),
        }
    }
}

impl std::error::Error for NativeProfileError {}

fn validate_env_name(name: &str) -> Result<(), NativeProfileError> {
    let mut chars = name.chars();
    let first =
        chars.next().ok_or(NativeProfileError::Invalid("environment variable name is empty"))?;
    if !(first == '_' || first.is_ascii_alphabetic())
        || !chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
    {
        return Err(NativeProfileError::Invalid("environment variable name is invalid"));
    }
    Ok(())
}

fn runtime_env(name: &str) -> Result<std::ffi::OsString, NativeProfileError> {
    let value = std::env::var_os(name)
        .ok_or(NativeProfileError::Invalid("a configured environment variable is unavailable"))?;
    if value.is_empty() || value.len() > 8192 {
        return Err(NativeProfileError::Invalid(
            "a configured environment variable has an invalid size",
        ));
    }
    Ok(value)
}

fn validate_owned_work_root(path: &Path) -> Result<(), NativeProfileError> {
    if !path.is_absolute() {
        return Err(NativeProfileError::Invalid("work_root must be absolute"));
    }
    let canonical =
        path.canonicalize().map_err(|_| NativeProfileError::Invalid("work_root is unavailable"))?;
    #[cfg(windows)]
    let canonical_path = super::windows_paths::validate_canonical(path, true).is_ok();
    #[cfg(not(windows))]
    let canonical_path = canonical == path;
    if !canonical_path || !canonical.is_dir() {
        return Err(NativeProfileError::Invalid("work_root must be the canonical directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let metadata = std::fs::metadata(&canonical)
            .map_err(|_| NativeProfileError::Invalid("work_root is unavailable"))?;
        let mode = metadata.permissions().mode() & 0o777;
        if metadata.uid() != unsafe { libc::geteuid() } || mode != 0o700 {
            return Err(NativeProfileError::Invalid(
                "work_root must be owned by this user and have mode 0700",
            ));
        }
    }
    #[cfg(windows)]
    super::root_lock::verify_directory_owner(path)
        .map_err(|_| NativeProfileError::Invalid("work_root must be owned by this user"))?;
    Ok(())
}

fn default_max_input_bytes() -> usize {
    DEFAULT_MAX_INPUT_BYTES
}

fn default_source_kind() -> SourceKind {
    SourceKind::Server
}

fn default_deadline_ms() -> u64 {
    DEFAULT_DEADLINE_MS
}

fn default_max_log_bytes() -> usize {
    DEFAULT_MAX_LOG_BYTES
}

fn valid_job_id(id: &str) -> bool {
    let mut parts = id.split('-');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(pid), Some(time), Some(sequence), None)
            if pid.bytes().all(|byte| byte.is_ascii_digit())
                && time.bytes().all(|byte| byte.is_ascii_digit())
                && sequence.bytes().all(|byte| byte.is_ascii_digit())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    mod file_extension_traces {
        use super::*;
        use crate::native_check::compiler::{ProcessFailure, ProcessOutput, Termination};
        use serde_json::{json, Map, Value};
        use std::sync::Mutex;
        use tracing_subscriber::prelude::*;

        #[derive(Clone, Debug)]
        struct Captured {
            level: tracing::Level,
            target: String,
            fields: Map<String, Value>,
        }

        struct Capture(Arc<Mutex<Vec<Captured>>>);

        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                struct Visitor(Map<String, Value>);
                impl tracing::field::Visit for Visitor {
                    fn record_debug(
                        &mut self,
                        field: &tracing::field::Field,
                        value: &dyn fmt::Debug,
                    ) {
                        self.0.insert(field.name().to_owned(), Value::String(format!("{value:?}")));
                    }
                    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                        self.0.insert(field.name().to_owned(), Value::String(value.to_owned()));
                    }
                    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                        self.0.insert(field.name().to_owned(), value.into());
                    }
                    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
                        self.0.insert(field.name().to_owned(), value.into());
                    }
                    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
                        self.0.insert(field.name().to_owned(), value.into());
                    }
                }
                let mut fields = Visitor(Map::new());
                event.record(&mut fields);
                self.0.lock().unwrap().push(Captured {
                    level: *event.metadata().level(),
                    target: event.metadata().target().to_owned(),
                    fields: fields.0,
                });
            }
        }

        fn output(
            termination: Termination,
            stdout: &[u8],
            stderr: &[u8],
            truncated: bool,
        ) -> ProcessOutput {
            ProcessOutput {
                termination,
                stdout: stdout.to_vec(),
                stderr: stderr.to_vec(),
                truncated,
                #[cfg(target_os = "linux")]
                x11_conflict: false,
            }
        }

        fn capture<T>(f: impl FnOnce() -> T) -> (T, Vec<Captured>) {
            let events = Arc::new(Mutex::new(Vec::new()));
            let result = test_utils::with_subscriber(
                tracing_subscriber::registry().with(Capture(events.clone())),
                f,
            );
            let captured = events.lock().unwrap().clone();
            (result, captured)
        }

        #[test]
        fn failures_emit_one_warn_with_exact_safe_stage_exit_and_counts() {
            struct Case {
                process: Result<ProcessOutput, ProcessFailure>,
                log: Result<(Vec<u8>, bool), std::io::Error>,
                reads_log: bool,
                want: Value,
            }
            let cases = [
                Case {
                    process: Err(ProcessFailure::Spawn),
                    log: Ok((Vec::new(), false)),
                    reads_log: false,
                    want: json!({"failure":"process_error","termination":"unavailable","process_error":"spawn"}),
                },
                Case {
                    process: Ok(output(
                        Termination::Completed(Some(23)),
                        b"secret-stdout",
                        &[],
                        false,
                    )),
                    log: Ok((Vec::new(), false)),
                    reads_log: false,
                    want: json!({"failure":"unexpected_termination","termination":"completed","exit_code":23,"stdout_bytes":13,"stderr_bytes":0,"streams_truncated":false}),
                },
                Case {
                    process: Ok(output(Termination::Completed(None), &[], &[], false)),
                    log: Ok((Vec::new(), false)),
                    reads_log: false,
                    want: json!({"failure":"unexpected_termination","termination":"completed","stdout_bytes":0,"stderr_bytes":0,"streams_truncated":false}),
                },
                Case {
                    process: Ok(output(Termination::OutputLimit, &[], &[], true)),
                    log: Ok((Vec::new(), false)),
                    reads_log: false,
                    want: json!({"failure":"unexpected_termination","termination":"output_limit","stdout_bytes":0,"stderr_bytes":0,"streams_truncated":true}),
                },
                Case {
                    process: Ok(output(
                        Termination::Completed(Some(0)),
                        b"secret-stdout",
                        b"secret-stderr",
                        false,
                    )),
                    log: Ok((Vec::new(), false)),
                    reads_log: false,
                    want: json!({"failure":"streams","termination":"completed","exit_code":0,"stdout_bytes":13,"stderr_bytes":13,"streams_truncated":false}),
                },
                Case {
                    process: Ok(output(Termination::Completed(Some(0)), &[], &[], true)),
                    log: Ok((Vec::new(), false)),
                    reads_log: false,
                    want: json!({"failure":"streams","termination":"completed","exit_code":0,"stdout_bytes":0,"stderr_bytes":0,"streams_truncated":true}),
                },
                Case {
                    process: Ok(output(Termination::Completed(Some(0)), &[], &[], false)),
                    log: Err(std::io::Error::other("secret-error")),
                    reads_log: true,
                    want: json!({"failure":"log_read","termination":"completed","exit_code":0,"stdout_bytes":0,"stderr_bytes":0,"streams_truncated":false}),
                },
                Case {
                    process: Ok(output(Termination::Completed(Some(0)), &[], &[], false)),
                    log: Ok((b"secret-log".to_vec(), true)),
                    reads_log: true,
                    want: json!({"failure":"log_truncated","termination":"completed","exit_code":0,"stdout_bytes":0,"stderr_bytes":0,"streams_truncated":false,"log_bytes":10,"log_truncated":true}),
                },
                Case {
                    process: Ok(output(Termination::Completed(Some(1)), &[], &[], false)),
                    log: Ok((b"secret-log\n".to_vec(), false)),
                    reads_log: true,
                    want: json!({"failure":"classification","termination":"completed","exit_code":1,"stdout_bytes":0,"stderr_bytes":0,"streams_truncated":false,"log_bytes":11,"log_truncated":false}),
                },
            ];
            for case in cases {
                let read = std::cell::Cell::new(false);
                let (result, events) = capture(|| {
                    inspect_file_extension_output(case.process, || {
                        read.set(true);
                        case.log
                    })
                });
                let error = result.expect_err("the rejected probe remains an error");
                assert_eq!(error.code, "extension_snapshot_unavailable");
                assert_eq!(error.message, "The extension list cannot be verified");
                assert_eq!(read.get(), case.reads_log);
                assert_eq!(events.len(), 1);
                let event = &events[0];
                assert_eq!(event.level, tracing::Level::WARN);
                assert_eq!(event.target, "native_check::file_extensions");
                let mut fields = event.fields.clone();
                assert_eq!(fields.remove("stage"), Some(json!("inspect_file_extensions")));
                assert_eq!(fields.remove("message"), Some(json!("File extension probe failed")));
                assert_eq!(Value::Object(fields), case.want);
                let captured = format!("{events:?}");
                for secret in ["secret-stdout", "secret-stderr", "secret-log", "secret-error"] {
                    assert!(!captured.contains(secret));
                }
            }
        }

        #[test]
        fn success_cancellation_and_deadline_preserve_their_gates_without_warns() {
            for (termination, log, expected) in [
                (Termination::Completed(Some(0)), Vec::new(), None),
                (Termination::Completed(Some(1)), b"The database structure does not support extensions. Turn the compatibility mode off.\n".to_vec(), None),
                (Termination::Cancelled, Vec::new(), Some("cancelled")),
                (Termination::Deadline, Vec::new(), Some("deadline_exceeded")),
            ] {
                let (result, events) = capture(|| inspect_file_extension_output(
                    Ok(output(termination, &[], &[], false)), || {
                        assert!(matches!(termination, Termination::Completed(_)));
                        Ok::<_, std::io::Error>((log, false))
                    },
                ));
                assert!(events.is_empty());
                if let Some(code) = expected {
                    assert_eq!(result.expect_err("stop remains an error").code, code);
                } else {
                    assert!(result.is_ok());
                }
            }
        }

        #[test]
        fn process_cleanup_error_stays_cleanup_failed_without_formatting_errors() {
            struct PrivateError;
            let (result, events) = capture(|| {
                inspect_file_extension_output(Err(ProcessFailure::Cleanup), || {
                    Err::<(Vec<u8>, bool), _>(PrivateError)
                })
            });
            assert_eq!(result.expect_err("cleanup error").code, "cleanup_failed");
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].fields.get("process_error"), Some(&json!("cleanup")));
        }
    }

    #[cfg(windows)]
    mod windows_liveness {
        use super::*;
        use std::io::{Read, Write};
        use std::os::windows::io::AsRawHandle;
        use std::process::{Child, Command, Stdio};
        use std::time::Duration;
        use windows_sys::Win32::{
            Foundation::{FILETIME, WAIT_OBJECT_0},
            System::Threading::{GetProcessTimes, WaitForSingleObject},
        };

        const CHILD_ROLE: &str = "BSL_NATIVE_LIVENESS_TEST_CHILD";

        #[test]
        #[ignore = "subprocess entrypoint for owned process liveness tests"]
        fn child() {
            match std::env::var(CHILD_ROLE).unwrap().as_str() {
                "exit0" => std::process::exit(0),
                "exit259" => std::process::exit(259),
                "live" => {
                    let _ = std::io::stdin().read_exact(&mut [0]);
                }
                _ => panic!("unknown child role"),
            }
        }

        fn spawn(role: &str) -> Child {
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "native_check::profile::tests::windows_liveness::child",
                    "--ignored",
                    "--test-threads=1",
                ])
                .env(CHILD_ROLE, role)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        }

        fn creation_time(child: &Child) -> u64 {
            let mut times = [FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 }; 4];
            let [created, exited, kernel, user] = &mut times;
            // SAFETY: the directly owned child retains this handle and all four outputs are valid.
            assert_ne!(
                unsafe { GetProcessTimes(child.as_raw_handle(), created, exited, kernel, user) },
                0
            );
            ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64
        }

        fn wait_retaining_handle(child: &mut Child, expected: i32) {
            // SAFETY: the directly owned child remains borrowed throughout the bounded wait.
            assert_eq!(unsafe { WaitForSingleObject(child.as_raw_handle(), 5_000) }, WAIT_OBJECT_0);
            assert_eq!(child.wait().unwrap().code(), Some(expected));
        }

        fn exited_creator_is_not_live(role: &str, exit: i32) {
            let mut child = spawn(role);
            let created = creation_time(&child);
            wait_retaining_handle(&mut child, exit);
            let id = format!("{}-123-0", child.id());
            assert!(
                !job_creator_may_be_live(&id, created).unwrap(),
                "an exited creator is not live while its handle is retained"
            );
        }

        fn exited_designer_marker_is_recovered(role: &str, exit: i32) {
            let mut child = spawn(role);
            let created = creation_time(&child);
            wait_retaining_handle(&mut child, exit);
            let job = super::super::super::tests::canonical_tempdir();
            let marker = job.path().join(".native-check-active-pid");
            fs::write(&marker, format!("{}:{created}\n", child.id())).unwrap();
            cleanup_owned_processes(
                job.path(),
                Instant::now() + Duration::from_secs(5),
                &AtomicBool::new(false),
            )
            .unwrap();
            assert!(!marker.exists());
        }

        #[test]
        fn retained_exit_zero_creator_is_not_live() {
            exited_creator_is_not_live("exit0", 0);
        }

        #[test]
        fn retained_exit_259_creator_is_not_live() {
            exited_creator_is_not_live("exit259", 259);
        }

        #[test]
        fn retained_exit_zero_designer_marker_is_recovered() {
            exited_designer_marker_is_recovered("exit0", 0);
        }

        #[test]
        fn retained_exit_259_designer_marker_is_recovered() {
            exited_designer_marker_is_recovered("exit259", 259);
        }

        #[test]
        fn live_creator_and_mismatched_live_marker_stay_protected() {
            let mut child = spawn("live");
            let created = creation_time(&child);
            let id = format!("{}-123-0", child.id());
            assert!(job_creator_may_be_live(&id, created).unwrap());
            assert!(!job_creator_may_be_live(&id, created + 1).unwrap());
            for marker_start in [created, created + 1] {
                let job = super::super::super::tests::canonical_tempdir();
                let marker = job.path().join(".native-check-active-pid");
                fs::write(&marker, format!("{}:{marker_start}\n", child.id())).unwrap();
                assert!(cleanup_owned_processes(
                    job.path(),
                    Instant::now() + Duration::from_secs(5),
                    &AtomicBool::new(false)
                )
                .is_err());
                assert!(marker.exists());
                assert!(child.try_wait().unwrap().is_none());
            }
            child.stdin.take().unwrap().write_all(&[1]).unwrap();
            wait_retaining_handle(&mut child, 0);
        }
    }

    #[cfg(any(unix, windows))]
    fn profile_with_designer_path(designer_path: PathBuf) -> NativeProfile {
        NativeProfile {
            designer_path,
            python_path: PathBuf::new(),
            xvfb_run_path: None,
            expected_build: String::new(),
            work_root: PathBuf::new(),
            source_kind: SourceKind::File,
            source_connection_env: String::new(),
            runtime_url_env: None,
            user_env: None,
            password_env: None,
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            deadline_ms: DEFAULT_DEADLINE_MS,
            max_log_bytes: DEFAULT_MAX_LOG_BYTES,
        }
    }

    #[cfg(windows)]
    #[test]
    fn ibcmd_path_accepts_ordinary_windows_paths_and_uses_exe_name() {
        let directory = super::super::tests::canonical_tempdir();
        let designer = directory.path().join("1cv8.exe");
        let ibcmd = directory.path().join("ibcmd.exe");
        fs::write(&designer, b"designer stub").unwrap();
        fs::write(&ibcmd, b"ibcmd stub").unwrap();
        let profile = profile_with_designer_path(designer);

        assert_eq!(ibcmd_path(&profile).unwrap(), ibcmd);
    }

    #[cfg(windows)]
    #[test]
    fn ibcmd_path_rejects_missing_and_noncanonical_executables() {
        let directory = super::super::tests::canonical_tempdir();
        let designer = directory.path().join("1cv8.exe");
        fs::write(&designer, b"designer stub").unwrap();
        let profile = profile_with_designer_path(designer.clone());
        assert!(ibcmd_path(&profile).is_err());

        let subdirectory = directory.path().join("nested");
        fs::create_dir(&subdirectory).unwrap();
        let ibcmd = directory.path().join("ibcmd.exe");
        fs::write(&ibcmd, b"ibcmd stub").unwrap();
        let noncanonical_designer = subdirectory.join("..").join("1cv8.exe");
        let profile = profile_with_designer_path(noncanonical_designer);
        assert!(ibcmd_path(&profile).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn ibcmd_path_keeps_linux_name_and_executable_validation() {
        use std::os::unix::fs::PermissionsExt;

        let directory = stdx::test_temp::tempdir().unwrap();
        let designer = directory.path().join("1cv8");
        let ibcmd = directory.path().join("ibcmd");
        fs::write(&designer, b"designer stub").unwrap();
        fs::write(&ibcmd, b"ibcmd stub").unwrap();
        fs::set_permissions(&ibcmd, fs::Permissions::from_mode(0o700)).unwrap();
        let profile = profile_with_designer_path(designer);

        assert_eq!(ibcmd_path(&profile).unwrap(), ibcmd);
        fs::set_permissions(&ibcmd, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(ibcmd_path(&profile).unwrap_err().code, "extension_snapshot_unavailable");
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn xvfb_profile_is_rejected_on_non_linux_before_path_validation() {
        let profile = NativeProfile {
            designer_path: PathBuf::new(),
            python_path: PathBuf::new(),
            xvfb_run_path: Some(PathBuf::from("xvfb-run")),
            expected_build: String::new(),
            work_root: PathBuf::new(),
            source_kind: SourceKind::File,
            source_connection_env: String::new(),
            runtime_url_env: None,
            user_env: None,
            password_env: None,
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            deadline_ms: DEFAULT_DEADLINE_MS,
            max_log_bytes: DEFAULT_MAX_LOG_BYTES,
        };

        assert_eq!(
            profile.validate(),
            Err(NativeProfileError::Invalid("xvfb is available only on Linux"))
        );
    }

    #[cfg(unix)]
    fn test_owner_marker(id: &str) -> String {
        let pid = id.split('-').next().and_then(|part| part.parse::<u32>().ok()).unwrap();
        #[cfg(target_os = "linux")]
        let start = fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| parse_proc_identity(&stat).map(|(_, start)| start))
            .or_else(current_process_start)
            .unwrap();
        #[cfg(windows)]
        let start = windows_process_start(pid).unwrap().or_else(current_process_start).unwrap();
        #[cfg(not(any(target_os = "linux", windows)))]
        let start = current_process_start().unwrap();
        format!("{OWNER_MARKER_PREFIX}{id}:{start}\n")
    }

    #[test]
    fn unsupported_profile_conditions_are_separate_from_operational_errors() {
        for (code, message) in [
            ("compiler_build_mismatch", "The compiler build does not match"),
            ("runtime_build_mismatch", "The runtime build does not match"),
            ("unsupported_extension_scope", "The extension scope is unsupported"),
        ] {
            let error = check_error(code, message);
            let mut result = crate::native_check::types::CheckResult::new(error.status);
            apply_native_check_error(&mut result, error);
            assert_eq!(result.status, crate::native_check::types::CheckStatus::Unsupported);
            assert_eq!(result.valid, None);
            assert_eq!(result.compilation_status, None);
            assert_eq!(result.failure.as_ref().unwrap().code, code);
        }

        for code in ["cancelled", "deadline_exceeded"] {
            let error = check_error(code, "Native module check did not complete");
            let mut result = crate::native_check::types::CheckResult::new(error.status);
            apply_native_check_error(&mut result, error);
            assert_eq!(result.status, crate::native_check::types::CheckStatus::Error);
            assert_eq!(result.failure.as_ref().unwrap().code, code);
        }
    }

    #[tokio::test]
    async fn position_unavailable_keeps_native_result_when_cleanup_fails() {
        let mut error = check_error(
            "position_unavailable",
            "A native diagnostic position could not be mapped to the input",
        );
        error.compilation_status = Some(crate::native_check::types::CompilationStatus::Invalid);
        let mut result = crate::native_check::types::CheckResult::new(error.status);
        apply_native_check_error(&mut result, error);
        assert_eq!(result.status, crate::native_check::types::CheckStatus::Error);
        assert_eq!(result.valid, None);
        assert_eq!(
            result.compilation_status,
            Some(crate::native_check::types::CompilationStatus::Invalid)
        );
        assert_eq!(result.failure.as_ref().unwrap().code, "position_unavailable");

        let root = stdx::test_temp::tempdir().unwrap();
        let workspace = JobWorkspace { path: root.path().join("already-removed-owned-job") };
        let result = super::super::tests::guard_future(
            finish_with_cleanup(result, workspace),
            "failed-workspace cleanup result",
        )
        .await;
        assert_eq!(result.status, crate::native_check::types::CheckStatus::Error);
        assert_eq!(result.valid, None);
        assert_eq!(result.cleanup_status, crate::native_check::types::CleanupStatus::Pending);
        assert_eq!(result.failure.as_ref().unwrap().code, "cleanup_failed");
        assert_eq!(
            result.compilation_status,
            Some(crate::native_check::types::CompilationStatus::Invalid)
        );
    }

    #[test]
    fn malformed_input_diagnostic_on_native_invalid_has_no_fabricated_issue() {
        let log = b"{CommonModule.Test.Module(2)}: invalid position";
        let error = parse_input_diagnostics(log, 101).unwrap_err();
        assert_eq!(error.code, "position_unavailable");
        assert_eq!(error.status, crate::native_check::types::CheckStatus::Error);
        assert_eq!(
            error.compilation_status,
            Some(crate::native_check::types::CompilationStatus::Invalid)
        );

        let mut result = crate::native_check::types::CheckResult::new(error.status);
        apply_native_check_error(&mut result, error);
        assert!(result.issues.is_empty());
        assert_eq!(result.valid, None);
        assert_eq!(
            result.compilation_status,
            Some(crate::native_check::types::CompilationStatus::Invalid)
        );
        assert_eq!(parse_input_diagnostics(log, 0).unwrap_err().code, "diagnostics_unavailable");
        assert!(parse_input_diagnostics(b"", 101).unwrap().issues.is_empty());
    }

    #[test]
    fn leading_bom_is_removed_before_wrapping_modules_and_snippets() {
        let code = "\u{feff}А = 1;";
        assert_eq!(
            prepare_native_module(code, crate::native_check::types::InputKind::Module),
            "А = 1;"
        );
        assert_eq!(
            prepare_native_module(code, crate::native_check::types::InputKind::Snippet),
            "Процедура BA023Snippet()\nА = 1;\nКонецПроцедуры"
        );
    }

    #[test]
    fn snippet_suffix_positions_map_to_source_eof_with_or_without_trailing_newline() {
        use crate::native_check::types::InputKind;

        let code = "Если Истина Тогда\n    А = 1;";
        assert_eq!(map_input_position(code, 4, 1, InputKind::Snippet), (Some(2), Some(11)));
        assert_eq!(map_input_position("А = 1;\n", 4, 1, InputKind::Snippet), (Some(2), Some(1)));
        assert_eq!(map_input_position("А = 1;\n", 3, 1, InputKind::Module), (Some(2), Some(1)));
        assert_eq!(
            map_input_position("А = 1;\n\u{feff}Б = 2;", 4, 1, InputKind::Snippet),
            (Some(2), Some(8))
        );
        assert_eq!(map_input_position("А = 1;", 9, 1, InputKind::Module), (None, None));
    }

    #[test]
    fn native_module_writer_preserves_second_and_later_line_boms() {
        let directory = stdx::test_temp::tempdir().unwrap();
        let path = directory.path().join("module.bsl");
        create_private_file(&path).unwrap();
        let double_bom = prepare_native_module(
            "\u{feff}\u{feff}А = 1;",
            crate::native_check::types::InputKind::Module,
        );
        write_native_module(&path, &double_bom).unwrap();
        assert_eq!(fs::read(&path).unwrap(), "\u{feff}\u{feff}А = 1;".as_bytes());

        let later_line_bom = prepare_native_module(
            "А = 1;\n\u{feff}Б = 2;",
            crate::native_check::types::InputKind::Snippet,
        );
        write_native_module(&path, &later_line_bom).unwrap();
        assert!(fs::read(&path).unwrap().windows(4).any(|window| window == b"\n\xef\xbb\xbf"));
    }

    #[test]
    fn debug_does_not_expose_local_paths_or_environment_names() {
        let profile = NativeProfile {
            designer_path: "/private/platform/1cv8".into(),
            python_path: "/private/platform/python3".into(),
            xvfb_run_path: Some("/private/platform/xvfb-run".into()),
            expected_build: "private-build".into(),
            work_root: "/private/work".into(),
            source_kind: SourceKind::File,
            source_connection_env: "PRIVATE_CONNECTION_VAR".into(),
            runtime_url_env: None,
            user_env: Some("PRIVATE_USER_VAR".into()),
            password_env: Some("PRIVATE_PASSWORD_VAR".into()),
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            deadline_ms: DEFAULT_DEADLINE_MS,
            max_log_bytes: DEFAULT_MAX_LOG_BYTES,
        };
        let debug = format!("{profile:?}");
        for secret in [
            "/private/platform/1cv8",
            "/private/platform/xvfb-run",
            "private-build",
            "/private/work",
            "PRIVATE_CONNECTION_VAR",
            "PRIVATE_USER_VAR",
            "PRIVATE_PASSWORD_VAR",
        ] {
            assert!(!debug.contains(secret));
        }
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn environment_references_are_names_not_arbitrary_strings() {
        assert!(validate_env_name("BSL_NATIVE_USER_1").is_ok());
        assert!(validate_env_name("").is_err());
        assert!(validate_env_name("HOME=value").is_err());
        assert!(validate_env_name("1BSL_USER").is_err());
    }

    #[test]
    fn profile_limits_are_finite() {
        assert_eq!(MAX_INPUT_BYTES, 8 * 1024 * 1024);
        assert_eq!(MAX_DEADLINE_MS, 15 * 60 * 1000);
        assert_eq!(MAX_LOG_BYTES, 1024 * 1024);
    }

    #[test]
    fn file_extension_probe_normalizes_known_legacy_bom_crlf_only() {
        assert_eq!(
            classify_file_extension_list(0, b"").unwrap(),
            FileExtensionProbe::Names(vec![])
        );
        assert_eq!(
            classify_file_extension_list(0, b"\xef\xbb\xbfBA023Extension\n").unwrap(),
            FileExtensionProbe::Names(vec!["BA023Extension".to_owned()])
        );
        assert!(matches!(
            classify_file_extension_list(
                1,
                b"The database structure does not support extensions. Turn the compatibility mode off.\n"
            ),
            Ok(FileExtensionProbe::LegacyNoExtensionStorage)
        ));
        assert_eq!(
            classify_file_extension_list(
                1,
                b"\xef\xbb\xbfThe database structure does not support extensions. Turn the compatibility mode off.\r\n"
            )
            .unwrap(),
            FileExtensionProbe::LegacyNoExtensionStorage
        );
        assert_eq!(
            classify_file_extension_list(
                1,
                "Структура данных не поддерживает хранение расширений. Необходимо отключить режим совместимости.\n"
                    .as_bytes()
            )
            .unwrap(),
            FileExtensionProbe::LegacyNoExtensionStorage
        );
        assert_eq!(
            classify_file_extension_list(
                1,
                "\u{feff}Структура данных не поддерживает хранение расширений. Необходимо отключить режим совместимости.\r\n"
                    .as_bytes()
            )
            .unwrap(),
            FileExtensionProbe::LegacyNoExtensionStorage
        );
        assert!(classify_file_extension_list(1, b"different failure\n").is_err());
        assert!(classify_file_extension_list(
            1,
            "Структура данных не поддерживает хранение расширений. Необходимо отключить режим совместимости.\r\nextra\r\n"
                .as_bytes()
        )
        .is_err());
        assert!(classify_file_extension_list(
            2,
            "Структура данных не поддерживает хранение расширений. Необходимо отключить режим совместимости.\n"
                .as_bytes()
        )
        .is_err());
        assert!(classify_file_extension_list(
            1,
            b"\xffThe database structure does not support extensions. Turn the compatibility mode off.\n"
        )
        .is_err());
        assert!(classify_file_extension_list(
            1,
            b"\xef\xbb\xbfThe database structure does not support extensions. Turn the compatibility mode off.\r\nextra\r\n"
        )
        .is_err());
        assert!(classify_file_extension_list(255, b"").is_err());
    }

    #[test]
    fn ibcmd_extension_parser_preserves_empty_values_and_rejects_incomplete_records() {
        let output = concat!(
            "name : \"BA023Extension\"\n",
            "version : \n",
            "active : yes\n",
            "purpose : customization\n",
            "safe-mode : no\n",
            "security-profile-name : \n",
            "unsafe-action-protection : yes\n",
            "used-in-distributed-infobase : no\n",
            "scope : infobase\n",
            "hash-sum : \"z6QvL0nf9r3MB1FqrgT9XPjuurw=\"\n\n\n",
        );
        let parsed = parse_ibcmd_extension_list(output.as_bytes()).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "BA023Extension");
        assert_eq!(parsed[0].version, "");
        assert_eq!(parsed[0].security_profile, "");
        assert!(parsed[0].active);
        assert!(!parsed[0].safe_mode);
        assert!(parse_ibcmd_extension_list(b"name : \"Incomplete\"\nactive : yes\n").is_err());
        assert!(parse_ibcmd_extension_list(b"name : \"A\"\nname : \"B\"\n").is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ibcmd_update_info_stdout_is_followed_by_strict_copy_state_verification() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};
        use tokio_util::sync::CancellationToken;

        let root = stdx::test_temp::tempdir().unwrap();
        let designer = root.path().join("1cv8");
        let ibcmd = root.path().join("ibcmd");
        fs::write(&designer, b"stub").unwrap();
        test_utils::write_executable(
            &ibcmd,
            concat!(
                "#!/bin/sh\n",
                "case \"$1:$2\" in\n",
                "  extension:update) printf '%s\\n' \"[INFO] Set the 'BA023Extension' extension properties\" \"[INFO] The 'BA023Extension' extension properties are set\" ;;\n",
                "  extension:list) cat <<'EOF'\n",
                "name : \"BA023Extension\"\n",
                "version : \n",
                "active : yes\n",
                "purpose : customization\n",
                "safe-mode : yes\n",
                "security-profile-name : \n",
                "unsafe-action-protection : yes\n",
                "used-in-distributed-infobase : no\n",
                "scope : infobase\n",
                "hash-sum : \"z6QvL0nf9r3MB1FqrgT9XPjuurw=\"\n\n",
                "EOF\n",
                "  ;;\n",
                "  *) exit 2 ;;\n",
                "esac\n"
            ),
        );
        fs::set_permissions(&designer, fs::Permissions::from_mode(0o755)).unwrap();

        let profile = NativeProfile {
            designer_path: designer,
            python_path: root.path().join("python3"),
            xvfb_run_path: None,
            expected_build: "8.3.27.1989".to_owned(),
            work_root: root.path().to_owned(),
            source_kind: SourceKind::File,
            source_connection_env: "UNUSED_TEST_SOURCE".to_owned(),
            runtime_url_env: None,
            user_env: None,
            password_env: None,
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            deadline_ms: DEFAULT_DEADLINE_MS,
            max_log_bytes: DEFAULT_MAX_LOG_BYTES,
        };
        let workspace = root.path().join("job");
        let data_dir = workspace.join("ibcmd-data");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&data_dir).unwrap();
        set_private_dir(&workspace).unwrap();
        set_private_dir(&data_dir).unwrap();
        let source_properties = FileExtensionProperties {
            name: "BA023Extension".to_owned(),
            version: String::new(),
            active: true,
            purpose: "customization".to_owned(),
            safe_mode: true,
            security_profile: String::new(),
            unsafe_action_protection: true,
            used_in_distributed_infobase: false,
            scope: "infobase".to_owned(),
            hash_sum: "z6QvL0nf9r3MB1FqrgT9XPjuurw=".to_owned(),
        };
        let expected = [EffectiveExtension {
            name: source_properties.name.clone(),
            safe_mode: source_properties.safe_mode,
            scope: source_properties.scope.clone(),
            cfe_hash: None,
            source_properties_hash: file_extension_properties_hash(&source_properties),
            file_properties: Some(source_properties),
            cfe_path: None,
        }];
        let deadline = Instant::now() + Duration::from_millis(DEFAULT_DEADLINE_MS);
        let cancel = CancellationToken::new();

        super::super::tests::guard_future(
            update_extension_properties(
                &profile,
                &workspace.join("ib"),
                &data_dir,
                &workspace,
                &expected[0],
                deadline,
                &cancel,
            ),
            "extension property update process",
        )
        .await
        .unwrap();
        let mut mismatched_expected = expected.clone();
        mismatched_expected[0].file_properties.as_mut().unwrap().purpose =
            "different-purpose".to_owned();
        let mismatch = super::super::tests::guard_future(
            verify_copy_extensions(
                &profile,
                &workspace.join("ib"),
                &data_dir,
                &workspace,
                &mismatched_expected,
                deadline,
                &cancel,
            ),
            "extension mismatch verification process",
        )
        .await
        .unwrap_err();
        assert_eq!(mismatch.code, "extension_properties_unavailable");
        super::super::tests::guard_future(
            verify_copy_extensions(
                &profile,
                &workspace.join("ib"),
                &data_dir,
                &workspace,
                &expected,
                deadline,
                &cancel,
            ),
            "extension copy verification process",
        )
        .await
        .unwrap();
    }

    #[test]
    fn native_success_verdict_rejects_diagnostics_even_with_completion_marker() {
        use crate::native_check::commands::CheckModulesMode as Mode;

        let log = b"\xef\xbb\xbf{CommonModule.BA023_Extra.Module(2,9)}: variable is not defined\r\nNo syntax errors found!\r\n";
        let parsed = crate::native_check::compiler::parse_diagnostics(log).unwrap();
        assert_eq!(parsed.issues.len(), 1);
        assert!(!native_success_verdict(log, 0, &parsed, Mode::ThinClient));
        assert!(native_success_verdict(
            b"\xef\xbb\xbfNo syntax errors found!\r\n",
            0,
            &crate::native_check::compiler::ParsedDiagnostics { issues: vec![], truncated: false },
            Mode::ThinClient,
        ));
        let russian_check_modules = "\u{feff}Синтаксических ошибок не обнаружено!\r\n".as_bytes();
        let no_diagnostics =
            crate::native_check::compiler::ParsedDiagnostics { issues: vec![], truncated: false };
        assert!(native_success_verdict(
            russian_check_modules,
            0,
            &no_diagnostics,
            Mode::ThinClient
        ));
        assert!(!native_success_verdict(
            russian_check_modules,
            0,
            &no_diagnostics,
            Mode::ThickClientManagedApplication,
        ));
        assert!(!native_success_verdict(
            "\u{feff}Синтаксических ошибок не обнаружено!\r\ntrailing text\r\n".as_bytes(),
            0,
            &no_diagnostics,
            Mode::ThinClient,
        ));
        assert!(!native_success_verdict(
            russian_check_modules,
            1,
            &no_diagnostics,
            Mode::ThinClient
        ));
        assert!(!native_success_verdict(russian_check_modules, 0, &parsed, Mode::ThinClient,));
        assert!(native_success_verdict(
            b"\xef\xbb\xbfNo errors found\r\n",
            0,
            &crate::native_check::compiler::ParsedDiagnostics { issues: vec![], truncated: false },
            Mode::ThickClientManagedApplication,
        ));
        let russian_check_config = "\u{feff}Ошибок не обнаружено\r\n".as_bytes();
        assert!(native_success_verdict(
            russian_check_config,
            0,
            &no_diagnostics,
            Mode::ThickClientManagedApplication,
        ));
        assert!(!native_success_verdict(
            russian_check_config,
            0,
            &no_diagnostics,
            Mode::ThinClient,
        ));
        assert!(!native_success_verdict(
            b"\xef\xbb\xbfNo syntax errors found!\r\n",
            0,
            &crate::native_check::compiler::ParsedDiagnostics { issues: vec![], truncated: false },
            Mode::ThickClientManagedApplication,
        ));
        assert!(!native_success_verdict(
            b"\xef\xbb\xbfNo errors found\r\n",
            0,
            &crate::native_check::compiler::ParsedDiagnostics { issues: vec![], truncated: false },
            Mode::ThinClient,
        ));
        assert!(!native_success_verdict(
            "\u{feff}Ошибок не обнаружено!\r\n".as_bytes(),
            0,
            &no_diagnostics,
            Mode::ThickClientManagedApplication,
        ));
        assert!(!native_success_verdict(
            "\u{feff}Ошибок не обнаружено\r\nextra\r\n".as_bytes(),
            0,
            &no_diagnostics,
            Mode::ThickClientManagedApplication,
        ));
        assert!(!native_success_verdict(
            russian_check_config,
            1,
            &no_diagnostics,
            Mode::ThickClientManagedApplication,
        ));
        assert!(!native_success_verdict(
            b"\xef\xbb\xbf{CommonModule.BA023_Extra.Module(2,9)}: warning\r\nNo errors found\r\n",
            0,
            &parsed,
            Mode::ThickClientManagedApplication,
        ));
        assert!(!native_success_verdict(
            b"\xef\xbb\xbf{CommonModule.BA023_Extra.Module(2,9)}: warning\r\nNo syntax errors found!\r\ntrailing text\r\n",
            0,
            &parsed,
            Mode::ThinClient,
        ));
        assert!(!native_success_verdict(log, 101, &parsed, Mode::ThinClient));
        assert!(!native_success_verdict(
            log,
            0,
            &crate::native_check::compiler::ParsedDiagnostics { issues: vec![], truncated: true },
            Mode::ThinClient,
        ));
    }

    #[test]
    fn extension_module_names_and_diagnostic_owners_use_the_extension_script_variant() {
        use crate::native_check::source::ScriptVariant;
        use crate::native_check::source::{flat_module_export_name, native_diagnostic_owner};
        use crate::native_check::types::ModuleType;

        let cases = [
            (
                ModuleType::Object,
                "Catalog.BA023Catalog",
                "Catalog.BA023Catalog.ObjectModule.txt",
                "Catalog.BA023Catalog.ObjectModule",
                "Справочник.BA023Catalog.МодульОбъекта.txt",
                "Справочник.BA023Catalog.МодульОбъекта",
            ),
            (
                ModuleType::Manager,
                "Catalog.BA023Catalog",
                "Catalog.BA023Catalog.ManagerModule.txt",
                "Catalog.BA023Catalog.ManagerModule",
                "Справочник.BA023Catalog.МодульМенеджера.txt",
                "Справочник.BA023Catalog.МодульМенеджера",
            ),
            (
                ModuleType::ManagedForm,
                "CommonForm.BA023Managed",
                "CommonForm.BA023Managed.Form.Module.txt",
                "CommonForm.BA023Managed.Form",
                "ОбщаяФорма.BA023Managed.Форма.Модуль.txt",
                "ОбщаяФорма.BA023Managed.Форма",
            ),
            (
                ModuleType::OrdinaryForm,
                "CommonForm.BA023Ordinary",
                "CommonForm.BA023Ordinary.Form.Module.txt",
                "CommonForm.BA023Ordinary.Form",
                "ОбщаяФорма.BA023Ordinary.Форма.Модуль.txt",
                "ОбщаяФорма.BA023Ordinary.Форма",
            ),
            (
                ModuleType::Common,
                "CommonModule.BA023Common",
                "CommonModule.BA023Common.Module.txt",
                "CommonModule.BA023Common.Module",
                "ОбщийМодуль.BA023Common.Модуль.txt",
                "ОбщийМодуль.BA023Common.Модуль",
            ),
        ];

        for (base, extension, expected) in [
            ("Russian", "English", ScriptVariant::English),
            ("English", "Russian", ScriptVariant::Russian),
        ] {
            let root = stdx::test_temp::tempdir().unwrap();
            let base_xml = root.path().join("base");
            let extension_xml = root.path().join("extension");
            for (path, variant) in [(&base_xml, base), (&extension_xml, extension)] {
                fs::create_dir(path).unwrap();
                fs::write(
                    path.join("Configuration.xml"),
                    format!(
                        "<Configuration><Properties><ScriptVariant>{variant}</ScriptVariant></Properties></Configuration>"
                    ),
                )
                .unwrap();
            }

            let base_variant =
                if base == "Russian" { ScriptVariant::Russian } else { ScriptVariant::English };
            assert_eq!(module_script_variant(&base_xml, None), Ok(base_variant));
            assert_eq!(module_script_variant(&base_xml, Some(&extension_xml)), Ok(expected));

            for (module_type, owner, english_file, english_owner, russian_file, russian_owner) in
                cases
            {
                let (file, diagnostic_owner) = match expected {
                    ScriptVariant::English => (english_file, english_owner),
                    ScriptVariant::Russian => (russian_file, russian_owner),
                };
                assert_eq!(
                    flat_module_export_name(owner, module_type, expected).as_deref(),
                    Some(file)
                );
                assert_eq!(
                    native_diagnostic_owner(owner, module_type, expected).as_deref(),
                    Some(diagnostic_owner)
                );
            }
        }
    }

    #[test]
    fn check_action_uses_base_scope_or_the_named_extension_scope() {
        use crate::native_check::commands::CheckModulesMode::Server;

        fn arguments(action: super::super::commands::LocalAction<'_>) -> Vec<String> {
            super::super::commands::local_action_args(Path::new("/private/job/ib"), action)
                .unwrap()
                .iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        }
        assert_eq!(
            arguments(check_modules_action(Server, None)),
            [
                "DESIGNER",
                "/F",
                "/private/job/ib",
                "/DisableStartupMessages",
                "/DisableStartupDialogs",
                "/CheckModules",
                "-Server",
            ]
        );
        assert_eq!(
            arguments(check_modules_action(Server, Some("BA023Extension"))),
            [
                "DESIGNER",
                "/F",
                "/private/job/ib",
                "/DisableStartupMessages",
                "/DisableStartupDialogs",
                "/CheckModules",
                "-Server",
                "-Extension",
                "BA023Extension",
            ]
        );
    }

    #[test]
    fn synthetic_common_module_is_discoverable_from_its_owned_source_tree() {
        let root = stdx::test_temp::tempdir().unwrap();
        let common_modules = root.path().join("CommonModules");
        fs::create_dir(&common_modules).unwrap();
        fs::write(
            root.path().join("Configuration.xml"),
            include_str!("../../../bsl-metadata/fixtures/designer/Configuration.xml"),
        )
        .unwrap();
        let name = "BslCheckSynthetic";

        add_synthetic_owner(
            root.path(),
            crate::native_check::types::ModuleType::Common,
            name,
            true,
        )
        .unwrap();

        let module_path = common_modules.join(name).join("Ext/Module.bsl");
        assert!(module_path.is_file());
        let config = bsl_metadata::load_from_directory(root.path()).unwrap();
        use bsl_metadata::Module;
        let module = config.find_common_module(name).unwrap();
        assert_eq!(module.uri(), Some("CommonModules/BslCheckSynthetic/Ext/Module.bsl"));
        assert!(module.is_server());
    }

    #[test]
    fn extension_managed_form_applicability_uses_base_configuration_property() {
        use crate::native_check::commands::CheckModulesMode as Mode;
        use crate::native_check::types::ModuleType;

        let base = stdx::test_temp::tempdir().unwrap();
        let extension = stdx::test_temp::tempdir().unwrap();
        fs::write(
            base.path().join("Configuration.xml"),
            "<Configuration><UseManagedFormInOrdinaryApplication>true</UseManagedFormInOrdinaryApplication></Configuration>",
        )
        .unwrap();
        fs::write(extension.path().join("Configuration.xml"), "<Configuration />").unwrap();

        let modes = applicable_modes(
            base.path(),
            extension.path(),
            "CommonForm.ExtensionManaged",
            ModuleType::ManagedForm,
        )
        .unwrap();
        assert_eq!(
            modes,
            [
                Mode::ThinClient,
                Mode::ThickClientManagedApplication,
                Mode::Server,
                Mode::WebClient,
                Mode::ThickClientOrdinaryApplication,
            ]
        );
    }

    #[test]
    fn extension_name_reconciliation_uses_source_order_and_exact_membership() {
        let a = FileExtensionProperties {
            name: "A".to_owned(),
            version: String::new(),
            active: true,
            purpose: "customization".to_owned(),
            safe_mode: true,
            security_profile: String::new(),
            unsafe_action_protection: true,
            used_in_distributed_infobase: false,
            scope: "infobase".to_owned(),
            hash_sum: "hash-a".to_owned(),
        };
        let b = FileExtensionProperties { name: "B".to_owned(), ..a.clone() };
        let reconciled = reconcile_file_extension_names(
            &["B".to_owned(), "A".to_owned()],
            vec![a.clone(), b.clone()],
        )
        .unwrap();
        assert_eq!(
            reconciled.iter().map(|item| item.name.as_str()).collect::<Vec<_>>(),
            ["B", "A"]
        );
        assert!(reconcile_file_extension_names(&["A".to_owned()], vec![a, b]).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_cleanup_removes_only_owned_directories_and_never_follows_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = stdx::test_temp::tempdir().unwrap();
        let jobs = root.path().join("owned-jobs");
        fs::create_dir(&jobs).unwrap();
        fs::set_permissions(&jobs, fs::Permissions::from_mode(0o700)).unwrap();

        let mut dead_creator = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let creator_pid = dead_creator.id();
        dead_creator.kill().unwrap();
        super::super::tests::wait_child(dead_creator, "dead job creator exit").unwrap();
        let owned_id = format!("{creator_pid}-456-0");
        let owned = jobs.join(&owned_id);
        fs::create_dir(&owned).unwrap();
        fs::set_permissions(&owned, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(owned.join(OWNER_MARKER), test_owner_marker(&owned_id)).unwrap();
        fs::set_permissions(owned.join(OWNER_MARKER), fs::Permissions::from_mode(0o600)).unwrap();

        let foreign = jobs.join("foreign");
        fs::create_dir(&foreign).unwrap();
        fs::write(foreign.join("keep"), b"foreign").unwrap();
        let link = jobs.join("foreign-link");
        symlink(&foreign, &link).unwrap();

        super::super::tests::guard_future(
            cleanup_owned_jobs(&jobs, &super::super::compiler::stop_clock_not_under_test()),
            "startup cleanup of dead owned job",
        )
        .await
        .unwrap();

        assert!(!owned.exists());
        assert!(foreign.join("keep").exists());
        assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_cleanup_skips_job_whose_creator_process_is_still_live() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        let root = stdx::test_temp::tempdir().unwrap();
        let jobs = root.path().join("owned-jobs");
        fs::create_dir(&jobs).unwrap();
        fs::set_permissions(&jobs, fs::Permissions::from_mode(0o700)).unwrap();
        let mut creator = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let id = format!("{}-123-0", creator.id());
        let owned = jobs.join(&id);
        fs::create_dir(&owned).unwrap();
        fs::set_permissions(&owned, fs::Permissions::from_mode(0o700)).unwrap();
        let marker = owned.join(OWNER_MARKER);
        fs::write(&marker, test_owner_marker(&id)).unwrap();
        fs::set_permissions(marker, fs::Permissions::from_mode(0o600)).unwrap();

        super::super::tests::guard_future(
            cleanup_owned_jobs(&jobs, &super::super::compiler::stop_clock_not_under_test()),
            "startup cleanup with live creator",
        )
        .await
        .unwrap();
        let preserved = owned.is_dir();
        let _ = creator.kill();
        let _ = super::super::tests::wait_child(creator, "live job creator cleanup");
        assert!(preserved, "startup cleanup removed a live foreign worker's job");
    }

    #[test]
    fn dropping_a_workspace_preserves_process_recovery_manifest() {
        let root = super::super::tests::canonical_tempdir();
        let jobs = root.path().join("owned-jobs");
        fs::create_dir(&jobs).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&jobs, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let workspace = JobWorkspace::create(root.path()).unwrap();
        let manifest = workspace.path().join(".native-check-active-pgid");
        fs::write(&manifest, b"123:456\n").unwrap();
        let workspace_path = workspace.path().to_owned();
        drop(workspace);
        assert!(workspace_path.is_dir());
        assert!(manifest.is_file());
    }

    #[tokio::test]
    async fn expired_cleanup_deadline_preserves_the_owner_manifest() {
        let root = super::super::tests::canonical_tempdir();
        let jobs = root.path().join("owned-jobs");
        #[cfg(not(windows))]
        fs::create_dir(&jobs).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&jobs, fs::Permissions::from_mode(0o700)).unwrap();
        }
        #[cfg(windows)]
        super::super::windows_acl::private_directory(&jobs).unwrap();
        let workspace = JobWorkspace::create(root.path()).unwrap();
        let path = workspace.path().to_owned();
        let marker = path.join(OWNER_MARKER);
        let deadline = Instant::now() - std::time::Duration::from_millis(1);

        assert_eq!(
            super::super::tests::guard_future(
                workspace.cleanup(deadline),
                "expired workspace cleanup",
            )
            .await,
            Err(NativeProfileError::CleanupFailed)
        );
        assert!(path.is_dir());
        assert!(marker.is_file());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recovery_refuses_to_kill_a_live_group_without_its_leader_identity() {
        use std::os::unix::process::CommandExt;
        use std::process::Command;

        let directory = stdx::test_temp::tempdir().unwrap();
        let ready = directory.path().join("group-ready");
        let child_pid_path = directory.path().join("descendant-pid");
        let body = format!(
            "/bin/sleep 30 & echo $! > '{}'; echo ready > '{}'; wait",
            child_pid_path.display(),
            ready.display()
        );
        let mut command = Command::new("/bin/sh");
        command.process_group(0).arg("-c").arg(body);
        let mut leader = command.spawn().unwrap();
        let pid = leader.id();
        super::super::tests::wait_until_sync(
            "unverified process-group fixture",
            std::time::Duration::from_secs(1),
            std::time::Duration::from_millis(5),
            || ready.is_file(),
        );
        let ready_seen = ready.is_file();
        let start_time = fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| parse_proc_identity(&stat).map(|(_, start)| start));
        let _ = leader.kill();
        let _ = super::super::tests::wait_child(leader, "unverified process-group leader exit");
        let descendant_pid = fs::read_to_string(&child_pid_path)
            .ok()
            .and_then(|value| value.trim().parse::<u32>().ok());
        let recovery = start_time
            .map(|start| {
                recover_process_group(
                    pid,
                    start,
                    directory.path(),
                    Instant::now() + std::time::Duration::from_secs(2),
                    &AtomicBool::new(false),
                )
            })
            .unwrap_or(Err(NativeProfileError::CleanupFailed));
        let descendant_survived =
            descendant_pid.is_some_and(|child| Path::new(&format!("/proc/{child}")).exists());

        let owned_group_still_exists = descendant_pid.is_some_and(|child| {
            fs::read_to_string(format!("/proc/{child}/stat"))
                .ok()
                .and_then(|stat| parse_proc_identity(&stat))
                .is_some_and(|(group, _)| group == pid)
        });
        if owned_group_still_exists {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
        super::super::tests::wait_until_sync(
            "killed unverified process group",
            std::time::Duration::from_secs(1),
            std::time::Duration::from_millis(10),
            || unsafe {
                libc::kill(-(pid as i32), 0) != 0
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            },
        );
        assert!(ready_seen);
        assert_eq!(recovery, Err(NativeProfileError::CleanupFailed));
        assert!(descendant_survived, "recovery killed an unverified surviving process group");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn startup_cleanup_recovers_a_leaderless_group_owned_by_the_private_attempt() {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        use std::os::unix::process::CommandExt;
        use std::process::Command;

        let root = stdx::test_temp::tempdir().unwrap();
        let jobs = root.path().join("owned-jobs");
        fs::create_dir(&jobs).unwrap();
        fs::set_permissions(&jobs, fs::Permissions::from_mode(0o700)).unwrap();
        let mut dead_creator = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let job_id = format!("{}-456-0", dead_creator.id());
        dead_creator.kill().unwrap();
        super::super::tests::wait_child(dead_creator, "leaderless-group job creator exit").unwrap();

        let job = jobs.join(&job_id);
        fs::create_dir(&job).unwrap();
        fs::set_permissions(&job, fs::Permissions::from_mode(0o700)).unwrap();
        let marker = job.join(OWNER_MARKER);
        fs::write(&marker, test_owner_marker(&job_id)).unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
        let attempt = job.join("attempt-0");
        fs::create_dir(&attempt).unwrap();
        fs::set_permissions(&attempt, fs::Permissions::from_mode(0o700)).unwrap();

        let ready = attempt.join("group-ready");
        let child_pid_path = attempt.join("descendant-pid");
        let body = format!(
            "/bin/sleep 30 & echo $! > '{}'; echo ready > '{}'; wait",
            child_pid_path.display(),
            ready.display()
        );
        let mut command = Command::new("/bin/sh");
        command.current_dir(&attempt).process_group(0).arg("-c").arg(body);
        let mut leader = command.spawn().unwrap();
        let pgid = leader.id();
        super::super::tests::wait_until_sync(
            "leaderless process-group fixture",
            std::time::Duration::from_secs(1),
            std::time::Duration::from_millis(5),
            || ready.is_file(),
        );
        assert!(ready.is_file());
        let start_time = fs::read_to_string(format!("/proc/{pgid}/stat"))
            .ok()
            .and_then(|stat| parse_proc_identity(&stat).map(|(_, start)| start))
            .unwrap();
        let descendant_pid =
            fs::read_to_string(&child_pid_path).unwrap().trim().parse::<u32>().unwrap();
        let descendant_start = fs::read_to_string(format!("/proc/{descendant_pid}/stat"))
            .ok()
            .and_then(|stat| parse_proc_identity(&stat).map(|(_, start)| start))
            .unwrap();
        assert!(descendant_start >= start_time);

        let active = attempt.join(".native-check-active-pgid");
        let mut manifest =
            fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(active).unwrap();
        writeln!(manifest, "{pgid}:{start_time}").unwrap();
        drop(manifest);
        leader.kill().unwrap();
        super::super::tests::wait_child(leader, "owned process-group leader exit").unwrap();
        super::super::tests::wait_until_sync(
            "leaderless group to hold the surviving member",
            std::time::Duration::from_secs(1),
            std::time::Duration::from_millis(5),
            || {
                leaderless_group_members(pgid, descendant_start, &attempt)
                    .is_ok_and(|(members, _)| members == [(descendant_pid, descendant_start)])
            },
        );

        super::super::tests::guard_future(
            cleanup_owned_jobs(&jobs, &super::super::compiler::stop_clock_not_under_test()),
            "leaderless owned-group startup cleanup",
        )
        .await
        .unwrap();

        assert!(!job.exists(), "startup cleanup retained a proven owned orphan job");
        super::super::tests::wait_until_sync(
            "the owned orphan to be reaped",
            std::time::Duration::from_secs(1),
            std::time::Duration::from_millis(5),
            || {
                !fs::read_to_string(format!("/proc/{descendant_pid}/stat"))
                    .ok()
                    .and_then(|stat| parse_proc_state_identity(&stat))
                    .is_some_and(|(state, group, start)| {
                        group == pgid && start == descendant_start && !matches!(state, b'Z' | b'X')
                    })
            },
        );
    }

    /// Every process on the machine passes through a `/proc` scan, including one that has just
    /// died: while it is reaped the kernel reports it with process group `-1`, in state `X` or in
    /// the state it had when the read began.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_proc_scan_passes_over_a_task_being_reaped() {
        let reaped = "1416293 (true) X 0 -1 -1 0 -1 4227084 60 0 0 0 0 0 0 0 20 0 0 0 68553836 0 \
                      0 0 0 0 0 0 0 0 0 0 0 1 0 0 17 27 0 0 0 0 0 0\n";
        let live = "1416293 (true) S 1 1416290 1416290 0 -1 4227084 60 0 0 0 0 0 0 0 20 0 1 0 \
                    68553836 0 0 0 0 0 0 0 0 0 0 0 0 1 0 0 17 27 0 0 0 0 0 0\n";

        assert_eq!(proc_scan_identity(reaped), Ok(None));
        for state in ["Z", "R", "S"] {
            let detached = reaped.replacen(" X ", &format!(" {state} "), 1);
            assert_eq!(proc_scan_identity(&detached), Ok(None), "{detached}");
        }
        assert_eq!(proc_scan_identity(live), Ok(Some((b'S', 1416290, 68553836))));
        assert_eq!(
            proc_scan_identity("1416293 (true) S 1"),
            Err(NativeProfileError::CleanupFailed)
        );
    }

    /// The kernel finishes a dying process between the reads of its `/proc` entry: one snapshot
    /// still sees it live, and the next read of the same entry is already gone. That is a member
    /// the wait has to pass over; it is not a cleanup failure. A live member whose working
    /// directory was deleted answers the same read, and it must still be refused.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_leaderless_scan_passes_over_a_member_reaped_between_its_proc_reads() {
        #[derive(Clone, Copy)]
        enum DirectoryRead {
            Owned,
            NotFound,
            Gone,
        }

        #[derive(Clone, Copy)]
        enum CwdRead {
            Owned,
            Foreign,
            NotFound,
            Gone,
            Denied,
        }

        #[derive(Clone, Copy)]
        enum Restat {
            Stat(&'static str),
            NotFound,
            Gone,
        }

        struct ScriptedProcEntry {
            directory: DirectoryRead,
            cwd: CwdRead,
            restat: Restat,
            owned: PathBuf,
            foreign: PathBuf,
        }

        impl ProcEntry for ScriptedProcEntry {
            fn stat(&self, _pid: u32) -> std::io::Result<String> {
                match self.restat {
                    Restat::Stat(stat) => Ok(stat.to_owned()),
                    Restat::NotFound => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
                    Restat::Gone => Err(std::io::Error::from_raw_os_error(libc::ESRCH)),
                }
            }

            fn directory_uid(&self, _pid: u32) -> std::io::Result<u32> {
                match self.directory {
                    DirectoryRead::Owned => Ok(unsafe { libc::geteuid() }),
                    DirectoryRead::NotFound => {
                        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
                    }
                    DirectoryRead::Gone => Err(std::io::Error::from_raw_os_error(libc::ESRCH)),
                }
            }

            fn cwd(&self, _pid: u32) -> std::io::Result<PathBuf> {
                match self.cwd {
                    CwdRead::Owned => Ok(self.owned.clone()),
                    CwdRead::Foreign => Ok(self.foreign.clone()),
                    CwdRead::NotFound => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
                    CwdRead::Gone => Err(std::io::Error::from_raw_os_error(libc::ESRCH)),
                    CwdRead::Denied => Err(std::io::Error::from_raw_os_error(libc::EACCES)),
                }
            }
        }

        let owned = stdx::test_temp::tempdir().unwrap().path().canonicalize().unwrap();
        let foreign = stdx::test_temp::tempdir().unwrap().path().canonicalize().unwrap();
        let pid = 1416293;
        let pgid = 1416290;
        let start = 68553836;
        let live = "1416293 (sleep) S 1 1416290 1416290 0 -1 4194304 60 0 0 0 0 0 0 0 20 0 1 \
                    0 68553836 0 0 0 0 0 0 0 0 0 0 0 0 1 0 0 17 27 0 0 0 0 0 0\n";
        let zombie = "1416293 (sleep) Z 1 1416290 1416290 0 -1 4227084 60 0 0 0 0 0 0 0 20 0 1 \
                      0 68553836 0 0 0 0 0 0 0 0 0 0 0 0 1 0 0 17 27 0 0 0 0 0 0\n";
        // A task inside `do_exit` has already released its working directory, but `stat` still
        // shows it running: `PF_EXITING` among its flags is the only witness that it is leaving.
        let exiting = "1416293 (sleep) R 1 1416290 1416290 0 -1 4227084 60 0 0 0 0 0 0 0 20 0 1 \
                       0 68553836 0 0 0 0 0 0 0 0 0 0 0 0 1 0 0 17 27 0 0 0 0 0 0\n";
        let reused = "1416293 (sleep) S 1 1416290 1416290 0 -1 4194304 60 0 0 0 0 0 0 0 20 0 1 \
                      0 68553837 0 0 0 0 0 0 0 0 0 0 0 0 1 0 0 17 27 0 0 0 0 0 0\n";
        let probe = |directory, cwd, restat| ScriptedProcEntry {
            directory,
            cwd,
            restat,
            owned: owned.clone(),
            foreign: foreign.clone(),
        };

        assert_eq!(
            leaderless_member(
                &probe(DirectoryRead::Owned, CwdRead::Owned, Restat::Stat(live)),
                pid,
                live,
                pgid,
                start,
                &owned
            ),
            Ok(LeaderlessMember::Live(start))
        );
        for gone in [DirectoryRead::NotFound, DirectoryRead::Gone] {
            assert_eq!(
                leaderless_member(
                    &probe(gone, CwdRead::Owned, Restat::Gone),
                    pid,
                    live,
                    pgid,
                    start,
                    &owned
                ),
                Ok(LeaderlessMember::Departed),
                "a member reaped while its directory is read is gone, not a failure"
            );
        }
        for gone in [CwdRead::NotFound, CwdRead::Gone, CwdRead::Denied] {
            assert_eq!(
                leaderless_member(
                    &probe(DirectoryRead::Owned, gone, Restat::Gone),
                    pid,
                    live,
                    pgid,
                    start,
                    &owned
                ),
                Ok(LeaderlessMember::Departed),
                "a member reaped while its working directory is read is gone, not a failure"
            );
            assert_eq!(
                leaderless_member(
                    &probe(DirectoryRead::Owned, gone, Restat::Stat(live)),
                    pid,
                    live,
                    pgid,
                    start,
                    &owned
                ),
                Err(NativeProfileError::CleanupFailed),
                "a live process whose working directory was deleted cannot be proven owned"
            );
        }
        assert_eq!(
            leaderless_member(
                &probe(DirectoryRead::Owned, CwdRead::NotFound, Restat::Stat(zombie)),
                pid,
                live,
                pgid,
                start,
                &owned
            ),
            Ok(LeaderlessMember::Departed),
            "a member that became a zombie while its working directory is read is gone"
        );
        assert_eq!(
            leaderless_member(
                &probe(DirectoryRead::Owned, CwdRead::NotFound, Restat::NotFound),
                pid,
                live,
                pgid,
                start,
                &owned
            ),
            Ok(LeaderlessMember::Departed),
            "a member whose re-read stat is gone is gone"
        );
        assert_eq!(
            leaderless_member(
                &probe(DirectoryRead::Owned, CwdRead::NotFound, Restat::Stat(exiting)),
                pid,
                live,
                pgid,
                start,
                &owned
            ),
            Ok(LeaderlessMember::Departed),
            "a task inside do_exit has released its cwd but is still leaving"
        );
        assert_eq!(
            leaderless_member(
                &probe(DirectoryRead::Owned, CwdRead::NotFound, Restat::Stat(reused)),
                pid,
                live,
                pgid,
                start,
                &owned
            ),
            Ok(LeaderlessMember::Departed),
            "a reused pid with a different start time is not the snapshot's member"
        );
        assert_eq!(
            leaderless_member(
                &probe(DirectoryRead::Owned, CwdRead::Foreign, Restat::Stat(live)),
                pid,
                live,
                pgid,
                start,
                &owned
            ),
            Err(NativeProfileError::CleanupFailed),
            "a live member outside the owned directory still fails the cleanup"
        );

        assert_eq!(
            leaderless_member_is_owned(
                &probe(DirectoryRead::Owned, CwdRead::Owned, Restat::Stat(live)),
                pid,
                pgid,
                start,
                &owned
            ),
            Ok(Some(()))
        );
        assert_eq!(
            leaderless_member_is_owned(
                &probe(DirectoryRead::Owned, CwdRead::Owned, Restat::Stat(live)),
                pid,
                pgid,
                start + 1,
                &owned
            ),
            Ok(None),
            "a reused pid is not the member from the snapshot"
        );
        assert_eq!(
            leaderless_member_is_owned(
                &probe(DirectoryRead::Owned, CwdRead::NotFound, Restat::Stat(live)),
                pid,
                pgid,
                start,
                &owned
            ),
            Err(NativeProfileError::CleanupFailed),
            "a live member whose working directory was deleted cannot be proven owned"
        );
        assert_eq!(
            leaderless_member_is_owned(
                &probe(DirectoryRead::Owned, CwdRead::Gone, Restat::Gone),
                pid,
                pgid,
                start,
                &owned
            ),
            Ok(None)
        );
        assert_eq!(
            leaderless_member_is_owned(
                &probe(DirectoryRead::Owned, CwdRead::NotFound, Restat::Stat(exiting)),
                pid,
                pgid,
                start,
                &owned
            ),
            Ok(None),
            "a task inside do_exit is leaving and cannot be signalled"
        );
        assert_eq!(
            leaderless_member_is_owned(
                &probe(DirectoryRead::Owned, CwdRead::NotFound, Restat::Stat(reused)),
                pid,
                pgid,
                start,
                &owned
            ),
            Ok(None),
            "a reused pid with a different start time is not the snapshot's member"
        );
    }

    /// Reads real members while the kernel tears them down. A scripted entry only repeats what its
    /// author believes about `/proc`; this one is the kernel's own. A single round may miss the
    /// short window between the released working directory and the zombie, so there are many.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_member_read_while_the_kernel_tears_it_down_is_never_a_cleanup_failure() {
        use std::os::unix::process::CommandExt;
        use std::process::Command;

        let directory = stdx::test_temp::tempdir().unwrap();
        let owned = directory.path().canonicalize().unwrap();
        for round in 0..200 {
            let mut member = Command::new("/bin/sleep")
                .arg("30")
                .current_dir(&owned)
                .process_group(0)
                .spawn()
                .unwrap();
            let pid = member.id();
            let (_, start) = parse_proc_identity(&RealProcEntry.stat(pid).unwrap()).unwrap();
            member.kill().unwrap();
            let deadline = Instant::now() + super::super::tests::HANG_GUARD;
            // The member stays unreaped until the loop ends, so its entry cannot vanish.
            let last = loop {
                let stat = RealProcEntry.stat(pid).unwrap();
                match leaderless_member(&RealProcEntry, pid, &stat, pid, start, &owned) {
                    Ok(LeaderlessMember::Live(_)) => {
                        assert!(
                            Instant::now() < deadline,
                            "round {round}: timed out waiting for killed group member to depart"
                        );
                        std::hint::spin_loop();
                    }
                    other => break other,
                }
            };
            super::super::tests::wait_child(member, "killed group member exit").unwrap();
            assert_eq!(last, Ok(LeaderlessMember::Departed), "round {round}");
        }
    }
}
