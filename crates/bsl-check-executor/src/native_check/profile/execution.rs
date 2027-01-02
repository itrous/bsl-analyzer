//! Core native compile/check execution pipeline for one attempt.

use std::fs;
use std::path::Path;

use super::extensions::{
    effective_extensions_from_file, effective_extensions_from_runtime, export_effective_extensions,
    file_extension_manifest, file_extension_properties_hash, runtime_extension_properties_hash,
    update_extension_properties, verify_copy_extensions, verify_effective_extension_hashes,
    verify_ibcmd_build, FileExtensionProbe,
};
use super::staging::{
    add_synthetic_owner, applicable_modes, check_modules_action, create_private_file, hash_file,
    map_input_position, mode_label, module_script_variant, native_success_verdict,
    parse_input_diagnostics, position_unavailable_error, prepare_native_module, run_check_stage,
    run_designer_stage, secure_module_files, secure_private_file, set_private_dir, synthetic_owner,
    validate_module_owner, write_native_module,
};
use super::workspace::JobWorkspace;
use super::{
    check_error, file_source, runtime_env, unsupported_error, NativeCheckError, NativeProfile,
    SourceKind,
};

#[allow(
    clippy::too_many_arguments,
    reason = "One native compile attempt needs its independent source, request, deadline, and passport inputs"
)]
pub(super) async fn run_native_check(
    profile: &NativeProfile,
    client: &onec_client::Client,
    request: &crate::native_check::types::CheckRequest,
    code: &str,
    workspace: &Path,
    attempt_index: u8,
    deadline: std::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
    actual_build: &str,
    initial_passport: Option<&crate::native_check::runtime::ServerRuntimePassport>,
) -> Result<crate::native_check::types::CheckResult, NativeCheckError> {
    use crate::native_check::commands::{
        create_file_infobase_args, local_action_args, source_dump_args, LocalAction,
    };
    use crate::native_check::source::{
        canonical_file_source, flat_module_export_name, native_diagnostic_owner,
        resolve_flat_module_export, FlatModuleResolveError,
    };
    use crate::native_check::types::{
        CheckContext, CheckIssue, CheckStatus, CompilationStatus, InputKind, ModuleOrigin,
        ModuleType,
    };

    let configured_source = runtime_env(&profile.source_connection_env).map_err(|_| {
        check_error("source_unavailable", "The configured file source is unavailable")
    })?;
    let source_path = Path::new(&configured_source);
    let source = match profile.source_kind {
        SourceKind::File => canonical_file_source(source_path).ok_or_else(|| {
            check_error("source_unavailable", "The configured file source is unavailable")
        })?,
        SourceKind::Server => source_path.to_path_buf(),
    };
    if profile.source_kind == SourceKind::File {
        file_source::validate_locations(&source, workspace)?;
    }
    let user =
        profile.user_env.as_deref().map(runtime_env).transpose().map_err(|_| {
            check_error("source_unavailable", "The configured source is unavailable")
        })?;
    let password =
        profile.password_env.as_deref().map(runtime_env).transpose().map_err(|_| {
            check_error("source_unavailable", "The configured source is unavailable")
        })?;

    let synthetic_name =
        format!("BslCheck{}", bsl_metadata::Uuid::new_v4().to_string().replace('-', ""));
    let (module_type, owner, input_kind, synthetic, selected_extension) =
        match (&request.context, request.input_kind) {
            (
                Some(CheckContext::Metadata { owner, origin: ModuleOrigin::Configuration }),
                InputKind::Module,
            ) => {
                let module_type = request.module_type.ok_or_else(|| {
                    check_error(
                        "module_type_required",
                        "The module type is required for this owner",
                    )
                })?;
                (module_type, owner.clone(), InputKind::Module, false, None)
            }
            (
                Some(CheckContext::Metadata { owner, origin: ModuleOrigin::Extension { name } }),
                InputKind::Module,
            ) => {
                let module_type = request.module_type.ok_or_else(|| {
                    check_error(
                        "module_type_required",
                        "The module type is required for this owner",
                    )
                })?;
                (module_type, owner.clone(), InputKind::Module, false, Some(name.clone()))
            }
            (Some(CheckContext::Synthetic { module_type }), InputKind::Module) => (
                *module_type,
                synthetic_owner(*module_type, &synthetic_name),
                InputKind::Module,
                true,
                None,
            ),
            (None, InputKind::Snippet) => (
                ModuleType::Common,
                synthetic_owner(ModuleType::Common, &synthetic_name),
                InputKind::Snippet,
                true,
                None,
            ),
            _ => {
                return Err(check_error(
                    "module_context_required",
                    "A supported module context is required",
                ));
            }
        };
    let attempt = workspace.join(format!("attempt-{attempt_index}"));
    #[cfg(windows)]
    let create_attempt = if profile.source_kind == SourceKind::File {
        crate::native_check::windows_acl::new_private_directory(&attempt)
    } else {
        fs::create_dir(&attempt)
    };
    #[cfg(not(windows))]
    let create_attempt = fs::create_dir(&attempt);
    create_attempt.map_err(|_| {
        check_error("workspace_unavailable", "The private native-check workspace is unavailable")
    })?;
    set_private_dir(&attempt)?;
    let file_source = if profile.source_kind == SourceKind::File {
        Some(file_source::FileSourceSnapshot::create(&source, &attempt, deadline, cancel).await?)
    } else {
        None
    };
    let source = file_source.as_ref().map_or(source, |snapshot| snapshot.path().to_path_buf());
    let source_extensions_data = attempt.join("ibcmd-source-data");
    let copy_extensions_data = attempt.join("ibcmd-copy-data");
    let file_extension_state = if profile.source_kind == SourceKind::File {
        Some(
            file_extension_manifest(
                profile,
                &source,
                &attempt,
                &source_extensions_data,
                actual_build,
                "extensions",
                deadline,
                cancel,
            )
            .await?,
        )
    } else {
        None
    };
    let applied_cf = attempt.join("source-applied.cf");
    let source_args = source_dump_args(
        profile.source_kind,
        source.as_os_str(),
        user.as_deref(),
        password.as_deref(),
        &applied_cf,
    )
    .ok_or_else(|| check_error("source_unavailable", "The configured source is unavailable"))?;
    run_designer_stage(profile, &source_args, &attempt, "source-dump.log", deadline, cancel)
        .await?;
    secure_private_file(&applied_cf)?;
    let before_hash = hash_file(&applied_cf)?;

    let file_properties =
        file_extension_state.as_ref().map(|(_, properties)| properties.clone()).unwrap_or_default();
    let mut effective_extensions = match profile.source_kind {
        SourceKind::File => effective_extensions_from_file(&file_properties),
        SourceKind::Server => {
            effective_extensions_from_runtime(initial_passport.ok_or_else(|| {
                check_error(
                    "runtime_passport_unavailable",
                    "The source runtime state is unavailable",
                )
            })?)?
        }
    };
    if let Some(extension_name) = selected_extension.as_deref() {
        if !effective_extensions.iter().any(|extension| extension.name == extension_name) {
            return Err(unsupported_error(
                "extension_not_active",
                "The requested extension is not active in the source configuration",
            ));
        }
    }
    if !effective_extensions.is_empty() && profile.source_kind == SourceKind::Server {
        verify_ibcmd_build(profile, &attempt, actual_build, deadline, cancel).await?;
    }
    export_effective_extensions(
        profile,
        profile.source_kind,
        &source,
        user.as_deref(),
        password.as_deref(),
        &mut effective_extensions,
        &attempt,
        "source-extension",
        deadline,
        cancel,
    )
    .await?;

    let ib = attempt.join("ib");
    let create_args = create_file_infobase_args(&ib).ok_or_else(|| {
        check_error("workspace_unavailable", "The private infobase path is invalid")
    })?;
    run_designer_stage(profile, &create_args, &attempt, "create.log", deadline, cancel).await?;
    let load =
        local_action_args(&ib, LocalAction::LoadConfig(&applied_cf)).expect("absolute job paths");
    run_designer_stage(profile, &load, &attempt, "load.log", deadline, cancel).await?;
    let update = local_action_args(&ib, LocalAction::UpdateDatabase).expect("absolute job paths");
    run_designer_stage(profile, &update, &attempt, "update.log", deadline, cancel).await?;

    if !effective_extensions.is_empty() {
        for (index, extension) in effective_extensions.iter().enumerate() {
            let cfe_path = extension.cfe_path.as_deref().ok_or_else(|| {
                check_error(
                    "extension_snapshot_unavailable",
                    "The extension snapshot is unavailable",
                )
            })?;
            let load =
                local_action_args(&ib, LocalAction::LoadExtensionConfig(cfe_path, &extension.name))
                    .ok_or_else(|| {
                        check_error(
                            "extension_snapshot_unavailable",
                            "The extension snapshot is unavailable",
                        )
                    })?;
            run_designer_stage(
                profile,
                &load,
                &attempt,
                &format!("extension-load-{index}.log"),
                deadline,
                cancel,
            )
            .await?;
            let update =
                local_action_args(&ib, LocalAction::UpdateExtensionDatabase(&extension.name))
                    .ok_or_else(|| {
                        check_error(
                            "extension_snapshot_unavailable",
                            "The extension snapshot is unavailable",
                        )
                    })?;
            run_designer_stage(
                profile,
                &update,
                &attempt,
                &format!("extension-apply-{index}.log"),
                deadline,
                cancel,
            )
            .await?;
            update_extension_properties(
                profile,
                &ib,
                &copy_extensions_data,
                &attempt,
                extension,
                deadline,
                cancel,
            )
            .await?;
        }
        verify_copy_extensions(
            profile,
            &ib,
            &copy_extensions_data,
            &attempt,
            &effective_extensions,
            deadline,
            cancel,
        )
        .await?;
        let applicability = local_action_args(&ib, LocalAction::CheckExtensionApplicability)
            .expect("absolute job paths");
        run_designer_stage(
            profile,
            &applicability,
            &attempt,
            "extensions-applicability.log",
            deadline,
            cancel,
        )
        .await?;
    }

    let xml = attempt.join("configuration-files");
    let modules = attempt.join("modules");
    fs::create_dir(&xml).map_err(|_| {
        check_error("workspace_unavailable", "The private module workspace is unavailable")
    })?;
    fs::create_dir(&modules).map_err(|_| {
        check_error("workspace_unavailable", "The private module workspace is unavailable")
    })?;
    set_private_dir(&xml)?;
    set_private_dir(&modules)?;
    let dump_xml =
        local_action_args(&ib, LocalAction::DumpConfigToFiles(&xml)).expect("absolute job paths");
    run_designer_stage(profile, &dump_xml, &attempt, "dump-config.log", deadline, cancel).await?;
    let compatibility =
        crate::native_check::source::parse_compatibility_mode(&xml).map_err(|_| {
            check_error(
                "source_metadata_unavailable",
                "The source compatibility mode cannot be verified",
            )
        })?;
    if file_extension_state
        .as_ref()
        .is_some_and(|(probe, _)| matches!(probe, FileExtensionProbe::LegacyNoExtensionStorage))
        && compatibility != "Version8_2_16"
    {
        return Err(check_error(
            "extension_snapshot_unavailable",
            "The file source compatibility does not support the verified empty-extension rule",
        ));
    }
    if synthetic {
        add_synthetic_owner(&xml, module_type, &synthetic_name, input_kind == InputKind::Snippet)?;
    }
    let load_xml =
        local_action_args(&ib, LocalAction::LoadConfigFromFiles(&xml)).expect("absolute job paths");
    run_designer_stage(profile, &load_xml, &attempt, "load-config-files.log", deadline, cancel)
        .await?;
    let dump_modules =
        local_action_args(&ib, LocalAction::DumpModuleFiles(&modules)).expect("absolute job paths");
    run_designer_stage(profile, &dump_modules, &attempt, "dump-modules.log", deadline, cancel)
        .await?;
    secure_module_files(&modules)?;

    let target_xml = if let Some(extension_name) = selected_extension.as_deref() {
        let extension_xml = attempt.join("extension-xml");
        let extension_modules = attempt.join("extension-modules");
        fs::create_dir(&extension_xml).map_err(|_| {
            check_error("workspace_unavailable", "The private extension workspace is unavailable")
        })?;
        fs::create_dir(&extension_modules).map_err(|_| {
            check_error("workspace_unavailable", "The private extension workspace is unavailable")
        })?;
        set_private_dir(&extension_xml)?;
        set_private_dir(&extension_modules)?;
        let dump_extension_xml = local_action_args(
            &ib,
            LocalAction::DumpExtensionConfigToFiles(&extension_xml, extension_name),
        )
        .ok_or_else(|| {
            check_error("extension_snapshot_unavailable", "The extension metadata is unavailable")
        })?;
        run_designer_stage(
            profile,
            &dump_extension_xml,
            &attempt,
            "dump-extension-config.log",
            deadline,
            cancel,
        )
        .await?;
        let dump_extension_modules = local_action_args(
            &ib,
            LocalAction::DumpExtensionModuleFiles(&extension_modules, extension_name),
        )
        .ok_or_else(|| {
            check_error("extension_snapshot_unavailable", "The extension module is unavailable")
        })?;
        run_designer_stage(
            profile,
            &dump_extension_modules,
            &attempt,
            "dump-extension-modules.log",
            deadline,
            cancel,
        )
        .await?;
        secure_module_files(&extension_modules)?;
        Some((extension_xml, extension_modules))
    } else {
        None
    };

    let extension_xml_root = target_xml.as_ref().map(|(xml, _)| xml.as_path());
    let owner_xml = extension_xml_root.unwrap_or(xml.as_path());
    let variant = module_script_variant(&xml, extension_xml_root).map_err(|_| {
        check_error("source_metadata_unavailable", "The source module metadata cannot be resolved")
    })?;
    let target_modules =
        target_xml.as_ref().map_or_else(|| modules.clone(), |(_, modules)| modules.clone());
    validate_module_owner(owner_xml, &owner, module_type)?;
    let export = flat_module_export_name(&owner, module_type, variant).ok_or_else(|| {
        check_error("module_context_unsupported", "The requested module owner is not supported")
    })?;
    let module_path =
        match resolve_flat_module_export(&target_modules, &owner, module_type, variant) {
            Ok(path) => path,
            Err(FlatModuleResolveError::NotFound) => {
                let path = target_modules.join(export);
                create_private_file(&path)?;
                path
            }
            Err(_) => {
                return Err(check_error(
                    "module_source_unavailable",
                    "The native module source cannot be resolved",
                ));
            }
        };
    let mut diagnostic_owner =
        native_diagnostic_owner(&owner, module_type, variant).ok_or_else(|| {
            check_error("module_context_unsupported", "The requested module owner is not supported")
        })?;
    if let Some(extension_name) = selected_extension.as_deref() {
        diagnostic_owner = format!("{extension_name} {diagnostic_owner}");
    }
    let passes = applicable_modes(&xml, owner_xml, &owner, module_type)?;

    // A clean baseline prevents unrelated configuration errors from being attributed to input.
    for (index, mode) in passes.iter().enumerate() {
        let baseline_action = check_modules_action(*mode, selected_extension.as_deref());
        let args = local_action_args(&ib, baseline_action).expect("absolute job paths");
        let log_name = format!("baseline-{index}.log");
        let (log, exit_code) =
            run_check_stage(profile, &args, &attempt, &log_name, deadline, cancel, true).await?;
        if !log.is_empty() {
            let parsed = crate::native_check::compiler::parse_diagnostics(&log).map_err(|_| {
                check_error(
                    "diagnostics_unavailable",
                    "The native compiler output cannot be interpreted safely",
                )
            })?;
            if !native_success_verdict(&log, exit_code, &parsed, *mode) {
                return Err(check_error(
                    "baseline_compilation_failed",
                    "The source configuration has unrelated compilation diagnostics",
                ));
            }
        } else {
            return Err(check_error(
                "compiler_unavailable",
                "The native compiler did not provide a completion record",
            ));
        }
    }

    let calibration = "Процедура BA023Calibration()\n@\nКонецПроцедуры";
    write_native_module(&module_path, calibration)?;
    for (index, mode) in passes.iter().enumerate() {
        let load_action = if let Some(extension_name) = selected_extension.as_deref() {
            LocalAction::LoadExtensionModuleFiles(&target_modules, extension_name)
        } else {
            LocalAction::LoadModuleFiles(&target_modules)
        };
        let args = local_action_args(&ib, load_action).expect("absolute job paths");
        run_designer_stage(
            profile,
            &args,
            &attempt,
            &format!("calibration-load-{index}.log"),
            deadline,
            cancel,
        )
        .await?;
        let check_action = check_modules_action(*mode, selected_extension.as_deref());
        let args = local_action_args(&ib, check_action).expect("absolute job paths");
        let (log, exit_code) = run_check_stage(
            profile,
            &args,
            &attempt,
            &format!("calibration-{index}.log"),
            deadline,
            cancel,
            true,
        )
        .await?;
        let parsed = crate::native_check::compiler::parse_diagnostics(&log).map_err(|_| {
            check_error(
                "compiler_calibration_failed",
                "The native compiler context could not be calibrated",
            )
        })?;
        if exit_code != 101
            || !parsed.issues.iter().any(|issue| issue.owner == diagnostic_owner)
            || parsed.truncated
        {
            return Err(check_error(
                "compiler_calibration_failed",
                "The native compiler context could not be calibrated",
            ));
        }
    }

    let transformed = prepare_native_module(code, input_kind);
    write_native_module(&module_path, &transformed)?;
    let mut result = crate::native_check::echoed_result(request, CheckStatus::Valid);
    result.module_type = Some(module_type);
    result.owner = Some(owner);
    result.contexts_required = passes.iter().map(|mode| mode_label(*mode).to_owned()).collect();
    for (index, mode) in passes.iter().enumerate() {
        let load_action = if let Some(extension_name) = selected_extension.as_deref() {
            LocalAction::LoadExtensionModuleFiles(&target_modules, extension_name)
        } else {
            LocalAction::LoadModuleFiles(&target_modules)
        };
        let args = local_action_args(&ib, load_action).expect("absolute job paths");
        run_designer_stage(
            profile,
            &args,
            &attempt,
            &format!("input-load-{index}.log"),
            deadline,
            cancel,
        )
        .await?;
        let check_action = check_modules_action(*mode, selected_extension.as_deref());
        let args = local_action_args(&ib, check_action).expect("absolute job paths");
        let (log, exit_code) = run_check_stage(
            profile,
            &args,
            &attempt,
            &format!("input-check-{index}.log"),
            deadline,
            cancel,
            true,
        )
        .await?;
        result.contexts_checked.push(mode_label(*mode).to_owned());
        let parsed = parse_input_diagnostics(&log, exit_code)?;
        result.truncated |= parsed.truncated;
        let successful = native_success_verdict(&log, exit_code, &parsed, *mode);
        if !successful {
            if log.is_empty() {
                return Err(check_error(
                    "compiler_unavailable",
                    "The native compiler did not provide a completion record",
                ));
            }
            if parsed.truncated || parsed.issues.is_empty() {
                return Err(check_error(
                    "compiler_unavailable",
                    "The native compiler did not confirm a usable result",
                ));
            }
            if exit_code != 101 {
                return Err(check_error(
                    "diagnostics_unavailable",
                    "The native compiler reported diagnostics without an invalid status",
                ));
            }
            let mut user_issues = Vec::new();
            for issue in parsed.issues {
                if issue.owner != diagnostic_owner {
                    return Err(check_error(
                        "unrelated_compilation_error",
                        "The native check encountered an unrelated compilation diagnostic",
                    ));
                }
                let (line, column) = map_input_position(code, issue.line, issue.column, input_kind);
                let (Some(line), Some(column)) = (line, column) else {
                    return Err(position_unavailable_error());
                };
                user_issues.push(CheckIssue {
                    message: issue.message,
                    line: Some(line),
                    column: Some(column),
                });
            }
            result.issues.extend(user_issues);
        }
    }

    // Recheck the platform-facing state; the original FILE bytes are verified separately.
    let verify = attempt.join("source-verify.cf");
    let source_args = source_dump_args(
        profile.source_kind,
        source.as_os_str(),
        user.as_deref(),
        password.as_deref(),
        &verify,
    )
    .ok_or_else(|| check_error("source_unavailable", "The configured source is unavailable"))?;
    run_designer_stage(profile, &source_args, &attempt, "source-verify.log", deadline, cancel)
        .await?;
    secure_private_file(&verify)?;
    if hash_file(&verify)? != before_hash {
        return Err(check_error(
            "source_snapshot_stale",
            "The source configuration changed during native compilation",
        ));
    }
    if let Some((initial_probe, initial_properties)) = &file_extension_state {
        let current = file_extension_manifest(
            profile,
            &source,
            &attempt,
            &source_extensions_data,
            actual_build,
            "extensions-verify",
            deadline,
            cancel,
        )
        .await?;
        if &current.0 != initial_probe || &current.1 != initial_properties {
            return Err(check_error(
                "source_snapshot_stale",
                "The source extension state changed during native compilation",
            ));
        }
    }
    if let Some(initial) = initial_passport {
        let configured_source = source.to_str().ok_or_else(|| {
            check_error("source_unavailable", "The configured source is unavailable")
        })?;
        let current = crate::native_check::runtime::server_runtime_passport(
            client,
            configured_source,
            actual_build,
            deadline,
            cancel,
        )
        .await
        .map_err(|error| check_error(error.code(), error.message()))?;
        if &current != initial {
            return Err(check_error(
                "source_snapshot_stale",
                "The source runtime configuration changed during native compilation",
            ));
        }
    }
    verify_effective_extension_hashes(
        profile,
        profile.source_kind,
        &source,
        user.as_deref(),
        password.as_deref(),
        &effective_extensions,
        &attempt,
        "source-extension-verify",
        deadline,
        cancel,
    )
    .await?;
    if let Some(snapshot) = &file_source {
        snapshot.verify_original(deadline, cancel).await?;
    }
    if result.issues.is_empty() {
        result.status = CheckStatus::Valid;
        result.valid = Some(true);
        result.compilation_status = Some(CompilationStatus::Valid);
    } else {
        result.status = CheckStatus::Invalid;
        result.valid = Some(false);
        result.compilation_status = Some(CompilationStatus::Invalid);
    }
    let mut fingerprint = blake3::Hasher::new();
    fingerprint.update(before_hash.as_bytes());
    fingerprint.update(&(compatibility.len() as u64).to_le_bytes());
    fingerprint.update(compatibility.as_bytes());
    match &file_extension_state {
        Some((FileExtensionProbe::LegacyNoExtensionStorage, _)) => {
            fingerprint.update(b"\0legacy-no-extension-storage\0");
        }
        Some((FileExtensionProbe::Names(names), properties)) => {
            fingerprint.update(b"\0file-extension-list\0");
            for name in names {
                fingerprint.update(&(name.len() as u64).to_le_bytes());
                fingerprint.update(name.as_bytes());
            }
            for extension in properties {
                fingerprint.update(file_extension_properties_hash(extension).as_bytes());
            }
        }
        None => {
            fingerprint.update(b"\0server-extension-list\0");
            if let Some(passport) = initial_passport {
                for extension in &passport.applied {
                    fingerprint.update(
                        runtime_extension_properties_hash(
                            &extension.name,
                            extension.active,
                            extension.safe_mode,
                            &extension.scope,
                        )
                        .as_bytes(),
                    );
                }
                for disabled in &passport.disabled {
                    fingerprint.update(&(disabled.len() as u64).to_le_bytes());
                    fingerprint.update(disabled.as_bytes());
                }
            }
        }
    }
    for extension in &effective_extensions {
        fingerprint.update(&(extension.name.len() as u64).to_le_bytes());
        fingerprint.update(extension.name.as_bytes());
        fingerprint.update(extension.source_properties_hash.as_bytes());
        fingerprint.update(
            extension
                .cfe_hash
                .as_ref()
                .ok_or_else(|| {
                    check_error(
                        "extension_snapshot_unavailable",
                        "The extension snapshot is unavailable",
                    )
                })?
                .as_bytes(),
        );
    }
    result.compiler = Some(crate::native_check::types::CompilerInfo {
        build: Some(actual_build.to_owned()),
        compatibility: Some(compatibility),
        fingerprint: Some(fingerprint.finalize().to_hex().to_string()),
    });
    Ok(result)
}

pub(super) async fn finish_with_cleanup(
    mut result: crate::native_check::types::CheckResult,
    workspace: JobWorkspace,
) -> crate::native_check::types::CheckResult {
    if result.failure.as_ref().is_some_and(|failure| failure.code == "cleanup_failed") {
        workspace.preserve();
        result.cleanup_status = crate::native_check::types::CleanupStatus::Pending;
        return result;
    }
    let deadline = crate::native_check::compiler::current_stop_clock().cleanup_deadline();
    match workspace.cleanup(deadline).await {
        Ok(()) => result.cleanup_status = crate::native_check::types::CleanupStatus::Complete,
        Err(_) => {
            result.cleanup_status = crate::native_check::types::CleanupStatus::Pending;
            result.status = crate::native_check::types::CheckStatus::Error;
            result.valid = None;
            result.failure = Some(crate::native_check::types::CheckFailure {
                code: "cleanup_failed".to_owned(),
                message: "The private native-check workspace could not be removed".to_owned(),
            });
        }
    }
    result
}
