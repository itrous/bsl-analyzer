//! File and runtime extension inspection, reconciliation, and `ibcmd` helpers.

use std::path::{Path, PathBuf};

use super::staging::{
    ensure_private_directory, hash_file, path_option_argument, run_designer_stage,
    secure_private_file,
};
use super::{
    check_error, process_error, unsupported_error, validate_executable, NativeCheckError,
    NativeProfile, SourceKind,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum FileExtensionProbe {
    Names(Vec<String>),
    LegacyNoExtensionStorage,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FileExtensionProperties {
    pub(super) name: String,
    pub(super) version: String,
    pub(super) active: bool,
    pub(super) purpose: String,
    pub(super) safe_mode: bool,
    pub(super) security_profile: String,
    pub(super) unsafe_action_protection: bool,
    pub(super) used_in_distributed_infobase: bool,
    pub(super) scope: String,
    pub(super) hash_sum: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct EffectiveExtension {
    pub(super) name: String,
    pub(super) safe_mode: bool,
    pub(super) scope: String,
    pub(super) cfe_hash: Option<blake3::Hash>,
    pub(super) source_properties_hash: blake3::Hash,
    pub(super) file_properties: Option<FileExtensionProperties>,
    pub(super) cfe_path: Option<PathBuf>,
}

fn fingerprint_fields(fields: &[&str]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    for field in fields {
        hasher.update(&(field.len() as u64).to_le_bytes());
        hasher.update(field.as_bytes());
    }
    hasher.finalize()
}

pub(super) fn file_extension_properties_hash(extension: &FileExtensionProperties) -> blake3::Hash {
    fingerprint_fields(&[
        &extension.name,
        &extension.version,
        if extension.active { "yes" } else { "no" },
        &extension.purpose,
        if extension.safe_mode { "yes" } else { "no" },
        &extension.security_profile,
        if extension.unsafe_action_protection { "yes" } else { "no" },
        if extension.used_in_distributed_infobase { "yes" } else { "no" },
        &extension.scope,
        &extension.hash_sum,
    ])
}

pub(super) fn runtime_extension_properties_hash(
    name: &str,
    active: bool,
    safe_mode: bool,
    scope: &str,
) -> blake3::Hash {
    fingerprint_fields(&[
        name,
        if active { "yes" } else { "no" },
        if safe_mode { "yes" } else { "no" },
        scope,
    ])
}

pub(super) fn reconcile_file_extension_names(
    names: &[String],
    properties: Vec<FileExtensionProperties>,
) -> Result<Vec<FileExtensionProperties>, NativeCheckError> {
    let mut by_name = properties
        .into_iter()
        .map(|extension| (extension.name.clone(), extension))
        .collect::<std::collections::HashMap<_, _>>();
    if names.len() != by_name.len() {
        return Err(check_error(
            "extension_snapshot_unavailable",
            "The extension name and property snapshots do not match",
        ));
    }
    names
        .iter()
        .map(|name| {
            by_name.remove(name).ok_or_else(|| {
                check_error(
                    "extension_snapshot_unavailable",
                    "The extension name and property snapshots do not match",
                )
            })
        })
        .collect()
}

pub(super) fn effective_extensions_from_file(
    properties: &[FileExtensionProperties],
) -> Vec<EffectiveExtension> {
    properties
        .iter()
        .filter(|extension| extension.active)
        .map(|extension| EffectiveExtension {
            name: extension.name.clone(),
            safe_mode: extension.safe_mode,
            scope: if extension.scope.eq_ignore_ascii_case("infobase") {
                "infobase".to_owned()
            } else {
                extension.scope.clone()
            },
            cfe_hash: None,
            source_properties_hash: file_extension_properties_hash(extension),
            file_properties: Some(extension.clone()),
            cfe_path: None,
        })
        .collect()
}

pub(super) fn effective_extensions_from_runtime(
    passport: &crate::native_check::runtime::ServerRuntimePassport,
) -> Result<Vec<EffectiveExtension>, NativeCheckError> {
    if passport.applied.iter().any(|extension| extension.active && extension.scope != "infobase") {
        return Err(unsupported_error(
            "effective_extension_snapshot_unavailable",
            "The runtime extension state includes an unsupported active extension scope",
        ));
    }
    Ok(passport
        .applied
        .iter()
        .filter(|extension| extension.active)
        .map(|extension| EffectiveExtension {
            name: extension.name.clone(),
            safe_mode: extension.safe_mode,
            scope: extension.scope.clone(),
            cfe_hash: None,
            source_properties_hash: runtime_extension_properties_hash(
                &extension.name,
                extension.active,
                extension.safe_mode,
                &extension.scope,
            ),
            file_properties: None,
            cfe_path: None,
        })
        .collect())
}

async fn inspect_file_extensions(
    profile: &NativeProfile,
    source: &Path,
    workspace: &Path,
    log_name: &str,
    deadline: std::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<FileExtensionProbe, NativeCheckError> {
    use crate::native_check::compiler::{read_bounded_log, run_designer};

    if source.to_str().is_none_or(|value| value.chars().any(char::is_control)) {
        return Err(check_error("source_unavailable", "The configured file source is unavailable"));
    }
    let args = [
        std::ffi::OsString::from("DESIGNER"),
        std::ffi::OsString::from("/F"),
        source.as_os_str().to_owned(),
        std::ffi::OsString::from("/DisableStartupMessages"),
        std::ffi::OsString::from("/DisableStartupDialogs"),
        std::ffi::OsString::from("/DumpDBCfgList"),
        std::ffi::OsString::from("-AllExtensions"),
    ];
    let log_path = workspace.join(log_name);
    let output =
        run_designer(profile, &args, workspace, &log_path, deadline, cancel, profile.max_log_bytes)
            .await;
    inspect_file_extension_output(output, || read_bounded_log(&log_path, profile.max_log_bytes))
}

pub(super) fn inspect_file_extension_output<E>(
    output: Result<
        crate::native_check::compiler::ProcessOutput,
        crate::native_check::compiler::ProcessFailure,
    >,
    read_log: impl FnOnce() -> Result<(Vec<u8>, bool), E>,
) -> Result<FileExtensionProbe, NativeCheckError> {
    use crate::native_check::compiler::Termination;

    let output = output.map_err(|error| {
        warn_file_extension_probe("process_error", Some(error), None, None);
        process_error(
            error,
            "extension_snapshot_unavailable",
            "The extension list cannot be verified",
        )
    })?;
    let exit_code = match output.termination {
        Termination::Completed(Some(code @ (0 | 1))) => code,
        Termination::Cancelled => {
            return Err(check_error("cancelled", "Native module check was cancelled"));
        }
        Termination::Deadline => {
            return Err(check_error(
                "deadline_exceeded",
                "Native module check exceeded its deadline",
            ));
        }
        _ => {
            warn_file_extension_probe("unexpected_termination", None, Some(&output), None);
            return Err(check_error(
                "extension_snapshot_unavailable",
                "The extension list cannot be verified",
            ));
        }
    };
    if output.truncated || !output.stdout.is_empty() || !output.stderr.is_empty() {
        warn_file_extension_probe("streams", None, Some(&output), None);
        return Err(check_error(
            "extension_snapshot_unavailable",
            "The extension list cannot be verified",
        ));
    }
    let (log, truncated) = read_log().map_err(|_| {
        warn_file_extension_probe("log_read", None, Some(&output), None);
        check_error("extension_snapshot_unavailable", "The extension list cannot be verified")
    })?;
    if truncated {
        warn_file_extension_probe("log_truncated", None, Some(&output), Some((&log, truncated)));
        return Err(check_error(
            "extension_snapshot_unavailable",
            "The extension list cannot be verified",
        ));
    }
    classify_file_extension_list(exit_code, &log).inspect_err(|_| {
        warn_file_extension_probe("classification", None, Some(&output), Some((&log, false)));
    })
}

fn warn_file_extension_probe(
    failure: &'static str,
    error: Option<crate::native_check::compiler::ProcessFailure>,
    output: Option<&crate::native_check::compiler::ProcessOutput>,
    log: Option<(&[u8], bool)>,
) {
    use crate::native_check::compiler::{ProcessFailure, Termination};

    let termination = match output.map(|value| value.termination) {
        None => "unavailable",
        Some(Termination::Completed(_)) => "completed",
        Some(Termination::Cancelled) => "cancelled",
        Some(Termination::Deadline) => "deadline",
        Some(Termination::OutputLimit) => "output_limit",
    };
    let exit_code = output.and_then(|value| match value.termination {
        Termination::Completed(code) => code,
        _ => None,
    });
    let process_error = error.map(|value| match value {
        ProcessFailure::Spawn => "spawn",
        ProcessFailure::Wait => "wait",
        ProcessFailure::OutputRead => "output_read",
        ProcessFailure::Cleanup => "cleanup",
    });
    tracing::warn!(
        target: "native_check::file_extensions",
        stage = "inspect_file_extensions",
        failure,
        termination,
        exit_code,
        process_error,
        stdout_bytes = output.map(|value| value.stdout.len() as u64),
        stderr_bytes = output.map(|value| value.stderr.len() as u64),
        streams_truncated = output.map(|value| value.truncated),
        log_bytes = log.map(|(bytes, _)| bytes.len() as u64),
        log_truncated = log.map(|(_, truncated)| truncated),
        "File extension probe failed"
    );
}

pub(super) fn classify_file_extension_list(
    exit_code: i32,
    log: &[u8],
) -> Result<FileExtensionProbe, NativeCheckError> {
    match exit_code {
        0 => parse_file_extension_names(log).map(FileExtensionProbe::Names),
        1 if is_legacy_no_extension_storage_message(log) => {
            Ok(FileExtensionProbe::LegacyNoExtensionStorage)
        }
        _ => Err(check_error(
            "extension_snapshot_unavailable",
            "The extension list cannot be verified",
        )),
    }
}

fn is_legacy_no_extension_storage_message(log: &[u8]) -> bool {
    const MESSAGE: &str =
        "The database structure does not support extensions. Turn the compatibility mode off.";
    const RUSSIAN_MESSAGE: &str = "Структура данных не поддерживает хранение расширений. Необходимо отключить режим совместимости.";
    let Ok(text) = std::str::from_utf8(log) else { return false };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    text.strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .is_some_and(|message| message == MESSAGE || message == RUSSIAN_MESSAGE)
}

fn parse_file_extension_names(log: &[u8]) -> Result<Vec<String>, NativeCheckError> {
    let text = std::str::from_utf8(log).map_err(|_| {
        check_error("extension_snapshot_unavailable", "The extension list cannot be verified")
    })?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut names = Vec::new();
    for line in text.lines() {
        let name = line.trim();
        if name.is_empty() {
            continue;
        }
        if name.len() > 128
            || name.chars().any(char::is_control)
            || names.iter().any(|old| old == name)
        {
            return Err(check_error(
                "extension_snapshot_unavailable",
                "The extension list cannot be verified",
            ));
        }
        names.push(name.to_owned());
        if names.len() > 128 {
            return Err(check_error(
                "extension_snapshot_unavailable",
                "The extension list cannot be verified",
            ));
        }
    }
    Ok(names)
}

pub(super) fn parse_ibcmd_extension_list(
    output: &[u8],
) -> Result<Vec<FileExtensionProperties>, NativeCheckError> {
    use std::collections::BTreeMap;
    const FIELDS: [&str; 10] = [
        "name",
        "version",
        "active",
        "purpose",
        "safe-mode",
        "security-profile-name",
        "unsafe-action-protection",
        "used-in-distributed-infobase",
        "scope",
        "hash-sum",
    ];
    let text = std::str::from_utf8(output).map_err(|_| {
        check_error("extension_snapshot_unavailable", "The extension properties cannot be verified")
    })?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.len() > 256 * 1024 {
        return Err(check_error(
            "extension_snapshot_unavailable",
            "The extension properties cannot be verified",
        ));
    }
    let mut records = Vec::new();
    let mut record = BTreeMap::<String, String>::new();
    let mut names = std::collections::HashSet::new();
    for line in text.lines().chain(std::iter::once("")) {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            if !record.is_empty() {
                records.push(parse_ibcmd_extension_record(&record, &FIELDS, &mut names)?);
                record.clear();
                if records.len() > 128 {
                    return Err(check_error(
                        "extension_snapshot_unavailable",
                        "The extension properties cannot be verified",
                    ));
                }
            }
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            return Err(check_error(
                "extension_snapshot_unavailable",
                "The extension properties cannot be verified",
            ));
        };
        let key = key.trim();
        let value = value.trim();
        if key.is_empty() || !FIELDS.contains(&key) || record.contains_key(key) || value.len() > 512
        {
            return Err(check_error(
                "extension_snapshot_unavailable",
                "The extension properties cannot be verified",
            ));
        }
        record.insert(key.to_owned(), value.to_owned());
    }
    Ok(records)
}

fn parse_ibcmd_extension_record(
    record: &std::collections::BTreeMap<String, String>,
    fields: &[&str],
    names: &mut std::collections::HashSet<String>,
) -> Result<FileExtensionProperties, NativeCheckError> {
    if record.len() != fields.len() || fields.iter().any(|field| !record.contains_key(*field)) {
        return Err(check_error(
            "extension_snapshot_unavailable",
            "The extension properties cannot be verified",
        ));
    }
    let unquote = |value: &str| -> Result<String, NativeCheckError> {
        let value = if value.starts_with('"') {
            value.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')).ok_or_else(|| {
                check_error(
                    "extension_snapshot_unavailable",
                    "The extension properties cannot be verified",
                )
            })?
        } else {
            if value.contains('"') {
                return Err(check_error(
                    "extension_snapshot_unavailable",
                    "The extension properties cannot be verified",
                ));
            }
            value
        };
        if value.len() > 512 || value.chars().any(char::is_control) {
            return Err(check_error(
                "extension_snapshot_unavailable",
                "The extension properties cannot be verified",
            ));
        }
        Ok(value.to_owned())
    };
    let value = |key: &str| -> Result<String, NativeCheckError> {
        unquote(record.get(key).expect("record keys validated"))
    };
    let bool_value = |key: &str| -> Result<bool, NativeCheckError> {
        match value(key)?.as_str() {
            "yes" => Ok(true),
            "no" => Ok(false),
            _ => Err(check_error(
                "extension_snapshot_unavailable",
                "The extension properties cannot be verified",
            )),
        }
    };
    let name = value("name")?;
    if name.trim().is_empty() || name.len() > 128 || !names.insert(name.clone()) {
        return Err(check_error(
            "extension_snapshot_unavailable",
            "The extension properties cannot be verified",
        ));
    }
    let scope = value("scope")?;
    Ok(FileExtensionProperties {
        name,
        version: value("version")?,
        active: bool_value("active")?,
        purpose: value("purpose")?,
        safe_mode: bool_value("safe-mode")?,
        security_profile: value("security-profile-name")?,
        unsafe_action_protection: bool_value("unsafe-action-protection")?,
        used_in_distributed_infobase: bool_value("used-in-distributed-infobase")?,
        scope,
        hash_sum: value("hash-sum")?,
    })
}

pub(super) fn ibcmd_path(profile: &NativeProfile) -> Result<PathBuf, NativeCheckError> {
    let executable_name = if cfg!(windows) { "ibcmd.exe" } else { "ibcmd" };
    let path =
        profile.designer_path.parent().map(|parent| parent.join(executable_name)).ok_or_else(
            || check_error("extension_snapshot_unavailable", "The extension tool is unavailable"),
        )?;
    validate_executable(&path).map_err(|_| {
        check_error("extension_snapshot_unavailable", "The extension tool is unavailable")
    })?;
    Ok(path)
}

async fn run_ibcmd(
    profile: &NativeProfile,
    args: &[std::ffi::OsString],
    cwd: &Path,
    deadline: std::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<u8>, NativeCheckError> {
    use crate::native_check::compiler::{run_bounded, Termination};

    let executable = ibcmd_path(profile)?;
    let output = run_bounded(&executable, args, cwd, deadline, cancel, profile.max_log_bytes)
        .await
        .map_err(|error| {
            process_error(
                error,
                "extension_tool_failed",
                "The local extension tool could not be run",
            )
        })?;
    match output.termination {
        Termination::Completed(Some(0)) if !output.truncated && output.stderr.is_empty() => {
            Ok(output.stdout)
        }
        Termination::Cancelled => {
            Err(check_error("cancelled", "Native module check was cancelled"))
        }
        Termination::Deadline => {
            Err(check_error("deadline_exceeded", "Native module check exceeded its deadline"))
        }
        Termination::OutputLimit => Err(check_error(
            "native_output_truncated",
            "The local extension tool output exceeded its limit",
        )),
        _ => Err(check_error(
            "extension_tool_failed",
            "The local extension tool could not verify the extension state",
        )),
    }
}

pub(super) async fn verify_ibcmd_build(
    profile: &NativeProfile,
    workspace: &Path,
    expected_build: &str,
    deadline: std::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), NativeCheckError> {
    use std::ffi::OsString;

    let output =
        run_ibcmd(profile, &[OsString::from("--version")], workspace, deadline, cancel).await?;
    let output = std::str::from_utf8(&output).map_err(|_| {
        check_error("compiler_build_mismatch", "The extension tool build cannot be verified")
    })?;
    if output.trim() != expected_build {
        return Err(check_error(
            "compiler_build_mismatch",
            "The extension tool does not match the selected platform build",
        ));
    }
    Ok(())
}

async fn list_file_extensions(
    profile: &NativeProfile,
    infobase: &Path,
    data_dir: &Path,
    workspace: &Path,
    deadline: std::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<FileExtensionProperties>, NativeCheckError> {
    use std::ffi::OsString;

    ensure_private_directory(data_dir)?;
    let args = [
        OsString::from("extension"),
        OsString::from("list"),
        path_option_argument("--db-path=", infobase),
        path_option_argument("--data=", data_dir),
    ];
    let output = run_ibcmd(profile, &args, workspace, deadline, cancel).await?;
    parse_ibcmd_extension_list(&output)
}

pub(super) async fn update_extension_properties(
    profile: &NativeProfile,
    infobase: &Path,
    data_dir: &Path,
    workspace: &Path,
    extension: &EffectiveExtension,
    deadline: std::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), NativeCheckError> {
    use std::ffi::OsString;

    ensure_private_directory(data_dir)?;
    let args = [
        OsString::from("extension"),
        OsString::from("update"),
        path_option_argument("--db-path=", infobase),
        path_option_argument("--data=", data_dir),
        OsString::from(format!("--name={}", extension.name)),
        OsString::from("--active=yes"),
        OsString::from(format!("--safe-mode={}", if extension.safe_mode { "yes" } else { "no" })),
        OsString::from(format!("--scope={}", extension.scope)),
    ];
    // ibcmd may emit informational stdout on success. The authoritative state check follows
    // immediately in verify_copy_extensions; run_ibcmd already requires exit 0 and empty stderr.
    run_ibcmd(profile, &args, workspace, deadline, cancel).await?;
    Ok(())
}

pub(super) async fn verify_copy_extensions(
    profile: &NativeProfile,
    infobase: &Path,
    data_dir: &Path,
    workspace: &Path,
    expected: &[EffectiveExtension],
    deadline: std::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), NativeCheckError> {
    let records =
        list_file_extensions(profile, infobase, data_dir, workspace, deadline, cancel).await?;
    if records.len() != expected.len()
        || records
            .iter()
            .map(|record| record.name.as_str())
            .ne(expected.iter().map(|extension| extension.name.as_str()))
    {
        return Err(check_error(
            "extension_properties_unavailable",
            "The copied extension set or order does not match the source",
        ));
    }
    for extension in expected {
        let Some(record) = records.iter().find(|record| record.name == extension.name) else {
            return Err(check_error(
                "extension_properties_unavailable",
                "The copied extension set does not match the source",
            ));
        };
        if !record.active
            || record.safe_mode != extension.safe_mode
            || record.scope != extension.scope
            || extension.file_properties.as_ref().is_some_and(|source| source != record)
        {
            return Err(check_error(
                "extension_properties_unavailable",
                "The copied extension properties do not match the source",
            ));
        }
    }
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "One extension export uses the source credentials and the current bounded job context"
)]
pub(super) async fn export_effective_extensions(
    profile: &NativeProfile,
    source_kind: SourceKind,
    source: &Path,
    user: Option<&std::ffi::OsStr>,
    password: Option<&std::ffi::OsStr>,
    extensions: &mut [EffectiveExtension],
    workspace: &Path,
    log_prefix: &str,
    deadline: std::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), NativeCheckError> {
    use crate::native_check::commands::source_dump_extension_args;

    for (index, extension) in extensions.iter_mut().enumerate() {
        let path = workspace.join(format!("{log_prefix}-{index}.cfe"));
        let args = source_dump_extension_args(
            source_kind,
            source.as_os_str(),
            user,
            password,
            &path,
            Some(&extension.name),
        )
        .ok_or_else(|| {
            check_error("extension_snapshot_unavailable", "The extension snapshot is unavailable")
        })?;
        run_designer_stage(
            profile,
            &args,
            workspace,
            &format!("{log_prefix}-{index}.log"),
            deadline,
            cancel,
        )
        .await?;
        secure_private_file(&path)?;
        extension.cfe_hash = Some(hash_file(&path)?);
        extension.cfe_path = Some(path);
    }
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "Each source hash recheck uses the same independent bounded snapshot inputs"
)]
pub(super) async fn verify_effective_extension_hashes(
    profile: &NativeProfile,
    source_kind: SourceKind,
    source: &Path,
    user: Option<&std::ffi::OsStr>,
    password: Option<&std::ffi::OsStr>,
    extensions: &[EffectiveExtension],
    workspace: &Path,
    log_prefix: &str,
    deadline: std::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), NativeCheckError> {
    use crate::native_check::commands::source_dump_extension_args;

    for (index, extension) in extensions.iter().enumerate() {
        let path = workspace.join(format!("{log_prefix}-{index}.cfe"));
        let args = source_dump_extension_args(
            source_kind,
            source.as_os_str(),
            user,
            password,
            &path,
            Some(&extension.name),
        )
        .ok_or_else(|| {
            check_error("extension_snapshot_unavailable", "The extension snapshot is unavailable")
        })?;
        run_designer_stage(
            profile,
            &args,
            workspace,
            &format!("{log_prefix}-{index}.log"),
            deadline,
            cancel,
        )
        .await?;
        secure_private_file(&path)?;
        if Some(hash_file(&path)?) != extension.cfe_hash {
            return Err(check_error(
                "source_snapshot_stale",
                "An applied source extension changed during native compilation",
            ));
        }
    }
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "The file extension manifest combines source identity with this attempt's tool limits"
)]
pub(super) async fn file_extension_manifest(
    profile: &NativeProfile,
    source: &Path,
    attempt: &Path,
    data_dir: &Path,
    expected_build: &str,
    log_prefix: &str,
    deadline: std::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(FileExtensionProbe, Vec<FileExtensionProperties>), NativeCheckError> {
    let probe = inspect_file_extensions(
        profile,
        source,
        attempt,
        &format!("{log_prefix}.log"),
        deadline,
        cancel,
    )
    .await?;
    match probe.clone() {
        FileExtensionProbe::LegacyNoExtensionStorage => Ok((probe, Vec::new())),
        FileExtensionProbe::Names(names) if names.is_empty() => Ok((probe, Vec::new())),
        FileExtensionProbe::Names(names) => {
            verify_ibcmd_build(profile, attempt, expected_build, deadline, cancel).await?;
            let properties =
                list_file_extensions(profile, source, data_dir, attempt, deadline, cancel).await?;
            let properties = reconcile_file_extension_names(&names, properties)?;
            if properties.iter().any(|extension| {
                extension.active && !extension.scope.eq_ignore_ascii_case("infobase")
            }) {
                return Err(unsupported_error(
                    "unsupported_extension_scope",
                    "The source uses an unsupported extension scope",
                ));
            }
            Ok((probe, properties))
        }
    }
}
