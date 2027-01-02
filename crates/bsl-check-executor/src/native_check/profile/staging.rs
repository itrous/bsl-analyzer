//! Designer process stages, private file staging, synthetic XML fixtures, and diagnostics mapping.

use std::fs;
use std::path::Path;

use super::{check_error, process_error, NativeCheckError, NativeProfile};

pub(super) fn path_option_argument(prefix: &str, path: &Path) -> std::ffi::OsString {
    let mut argument = std::ffi::OsString::from(prefix);
    argument.push(path.as_os_str());
    argument
}

pub(super) async fn run_designer_stage(
    profile: &NativeProfile,
    args: &[std::ffi::OsString],
    cwd: &Path,
    log_name: &str,
    deadline: std::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<u8>, NativeCheckError> {
    run_designer_stage_with_exit(profile, args, cwd, log_name, deadline, cancel, false)
        .await
        .map(|(log, _)| log)
}

pub(super) async fn run_check_stage(
    profile: &NativeProfile,
    args: &[std::ffi::OsString],
    cwd: &Path,
    log_name: &str,
    deadline: std::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
    permit_invalid: bool,
) -> Result<(Vec<u8>, i32), NativeCheckError> {
    run_designer_stage_with_exit(profile, args, cwd, log_name, deadline, cancel, permit_invalid)
        .await
}

async fn run_designer_stage_with_exit(
    profile: &NativeProfile,
    args: &[std::ffi::OsString],
    cwd: &Path,
    log_name: &str,
    deadline: std::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
    permit_invalid: bool,
) -> Result<(Vec<u8>, i32), NativeCheckError> {
    use crate::native_check::compiler::{read_bounded_log, run_designer, Termination};
    let log_path = cwd.join(log_name);
    let output =
        run_designer(profile, args, cwd, &log_path, deadline, cancel, profile.max_log_bytes)
            .await
            .map_err(|error| {
                process_error(
                    error,
                    "native_process_failed",
                    "The local native compiler could not be started",
                )
            })?;
    if output.truncated {
        return Err(check_error(
            "native_output_truncated",
            "The local native compiler output exceeded its limit",
        ));
    }
    let exit_code = match output.termination {
        Termination::Completed(Some(0)) => 0,
        Termination::Completed(Some(101)) if permit_invalid => 101,
        Termination::Cancelled => {
            return Err(check_error("cancelled", "Native module check was cancelled"));
        }
        Termination::Deadline => {
            return Err(check_error(
                "deadline_exceeded",
                "Native module check exceeded its deadline",
            ));
        }
        Termination::OutputLimit => {
            return Err(check_error(
                "native_output_truncated",
                "The local native compiler output exceeded its limit",
            ));
        }
        _ => {
            return Err(check_error(
                "native_process_failed",
                "The local native compiler reported a failure",
            ));
        }
    };
    let (log, truncated) = read_bounded_log(&log_path, profile.max_log_bytes).map_err(|_| {
        check_error("native_log_unavailable", "The local native compiler log is unavailable")
    })?;
    if truncated {
        return Err(check_error(
            "native_output_truncated",
            "The local native compiler output exceeded its limit",
        ));
    }
    Ok((log, exit_code))
}

pub(super) fn set_private_dir(_path: &Path) -> Result<(), NativeCheckError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(_path, fs::Permissions::from_mode(0o700)).map_err(|_| {
            check_error(
                "workspace_unavailable",
                "The private native-check workspace cannot be secured",
            )
        })?;
    }
    Ok(())
}

pub(super) fn secure_private_file(path: &Path) -> Result<(), NativeCheckError> {
    let metadata = fs::symlink_metadata(path).map_err(|_| {
        check_error("workspace_unavailable", "A private native-check file is unavailable")
    })?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(check_error(
            "workspace_unavailable",
            "A private native-check file is unavailable",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|_| {
            check_error("workspace_unavailable", "A private native-check file cannot be secured")
        })?;
    }
    Ok(())
}

pub(super) fn secure_module_files(directory: &Path) -> Result<(), NativeCheckError> {
    let entries = fs::read_dir(directory).map_err(|_| {
        check_error("module_source_unavailable", "The private module files are unavailable")
    })?;
    for entry in entries {
        let entry = entry.map_err(|_| {
            check_error("module_source_unavailable", "The private module files are unavailable")
        })?;
        secure_private_file(&entry.path())?;
    }
    Ok(())
}

pub(super) fn create_private_file(path: &Path) -> Result<(), NativeCheckError> {
    use std::fs::OpenOptions;
    let _file = OpenOptions::new().write(true).create_new(true).open(path).map_err(|_| {
        check_error("module_source_unavailable", "The private module source cannot be created")
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        _file.set_permissions(fs::Permissions::from_mode(0o600)).map_err(|_| {
            check_error("module_source_unavailable", "The private module source cannot be secured")
        })?;
    }
    Ok(())
}

pub(super) fn add_synthetic_owner(
    xml_root: &Path,
    module_type: crate::native_check::types::ModuleType,
    name: &str,
    snippet: bool,
) -> Result<(), NativeCheckError> {
    use crate::native_check::types::ModuleType;

    if !name.starts_with("BslCheck")
        || name.len() > 48
        || !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(check_error(
            "source_metadata_unavailable",
            "The synthetic module name is invalid",
        ));
    }
    let (folder, object_kind, template) = match module_type {
        ModuleType::Object | ModuleType::Manager => {
            ("Catalogs", "Catalog", include_str!("../fixtures/catalog.xml"))
        }
        ModuleType::ManagedForm => {
            ("CommonForms", "CommonForm", include_str!("../fixtures/managed_form.xml"))
        }
        ModuleType::OrdinaryForm => {
            ("CommonForms", "CommonForm", include_str!("../fixtures/ordinary_form.xml"))
        }
        ModuleType::Common => (
            "CommonModules",
            bsl_metadata::MdoType::CommonModule.english_name(),
            include_str!("../fixtures/common_module.xml"),
        ),
    };
    validate_fixture_template(template)?;
    let folder_path = xml_root.join(folder);
    ensure_private_directory(&folder_path)?;
    let uuid = bsl_metadata::Uuid::new_v4().to_string();
    let mut rendered = template.replace("{{MODULE_NAME}}", name);
    rendered = rendered.replace("{{MODULE_UUID}}", &uuid);
    rendered = rendered.replace("{{CATALOG_NAME}}", name);
    rendered = rendered.replace("{{CATALOG_UUID}}", &uuid);
    rendered = rendered.replace("{{FORM_NAME}}", name);
    rendered = rendered.replace("{{FORM_UUID}}", &uuid);
    for property in ["OBJECT", "REF", "SELECTION", "LIST", "MANAGER"] {
        rendered = rendered.replace(
            &format!("{{{{TYPE_ID_{property}}}}}"),
            &bsl_metadata::Uuid::new_v4().to_string(),
        );
        rendered = rendered.replace(
            &format!("{{{{VALUE_ID_{property}}}}}"),
            &bsl_metadata::Uuid::new_v4().to_string(),
        );
    }
    if rendered.contains("{{") || rendered.contains("}}") {
        return Err(check_error(
            "source_metadata_unavailable",
            "The synthetic module template is incomplete",
        ));
    }
    if module_type == ModuleType::Common && !snippet {
        for property in
            ["ClientManagedApplication", "ExternalConnection", "ClientOrdinaryApplication"]
        {
            replace_xml_once(
                &mut rendered,
                &format!("<{property}>false</{property}>"),
                &format!("<{property}>true</{property}>"),
            )?;
        }
    }
    let object_path = folder_path.join(format!("{name}.{}", bsl_conventions::XML_EXTENSION));
    create_private_file(&object_path)?;
    write_private_existing(&object_path, rendered.as_bytes())?;

    if matches!(module_type, ModuleType::ManagedForm) {
        let form_root = folder_path.join(name);
        ensure_private_directory(&form_root)?;
        let form_dir = form_root.join(bsl_conventions::ConventionalName::Ext.canonical());
        ensure_private_directory(&form_dir)?;
        let body_path = form_dir.join(bsl_conventions::ConventionalName::FormXml.canonical());
        create_private_file(&body_path)?;
        let body = include_str!("../fixtures/managed_form_body.xml");
        validate_fixture_template(body)?;
        write_private_existing(&body_path, body.as_bytes())?;
    }
    if matches!(module_type, ModuleType::Common) {
        // The metadata loader discovers common modules from their object directory plus
        // sibling XML; the empty module file makes this a real owner without source reuse.
        let module_root = folder_path.join(name);
        ensure_private_directory(&module_root)?;
        let ext_root = module_root.join(bsl_conventions::ConventionalName::Ext.canonical());
        ensure_private_directory(&ext_root)?;
        let module_path = ext_root.join(bsl_conventions::ConventionalName::Module.canonical());
        create_private_file(&module_path)?;
        write_private_existing(&module_path, b"")?;
    }

    let configuration_path =
        xml_root.join(bsl_conventions::ConventionalName::ConfigurationXml.canonical());
    let metadata = fs::symlink_metadata(&configuration_path).map_err(|_| {
        check_error("source_metadata_unavailable", "The configuration template is unavailable")
    })?;
    if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > 2 * 1024 * 1024
    {
        return Err(check_error(
            "source_metadata_unavailable",
            "The configuration template is unavailable",
        ));
    }
    let mut configuration = fs::read_to_string(&configuration_path).map_err(|_| {
        check_error("source_metadata_unavailable", "The configuration template is unavailable")
    })?;
    let entry = format!("<{object_kind}>{name}</{object_kind}>");
    if configuration.contains(&entry) {
        return Err(check_error(
            "source_metadata_unavailable",
            "The synthetic module owner already exists",
        ));
    }
    let closings: Vec<usize> =
        configuration.match_indices("</ChildObjects>").map(|(index, _)| index).collect();
    if closings.len() != 1 {
        return Err(check_error(
            "source_metadata_unavailable",
            "The configuration template is ambiguous",
        ));
    }
    configuration.insert_str(closings[0], &entry);
    write_private_existing(&configuration_path, configuration.as_bytes())?;
    Ok(())
}

fn validate_fixture_template(template: &str) -> Result<(), NativeCheckError> {
    if template.len() > 128 * 1024
        || !template.starts_with("<?xml")
        || !template.contains("version=\"2.20\"")
        || template.contains("<!DOCTYPE")
        || template.contains("<!ENTITY")
    {
        return Err(check_error(
            "source_metadata_unavailable",
            "The synthetic module template is unsupported",
        ));
    }
    Ok(())
}

pub(super) fn ensure_private_directory(path: &Path) -> Result<(), NativeCheckError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(()),
        Ok(_) => Err(check_error(
            "workspace_unavailable",
            "The private metadata directory is unavailable",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(path).map_err(|_| {
                check_error(
                    "workspace_unavailable",
                    "The private metadata directory is unavailable",
                )
            })?;
            set_private_dir(path)
        }
        Err(_) => Err(check_error(
            "workspace_unavailable",
            "The private metadata directory is unavailable",
        )),
    }
}

fn replace_xml_once(xml: &mut String, from: &str, to: &str) -> Result<(), NativeCheckError> {
    let mut matches = xml.match_indices(from);
    let (index, _) = matches.next().ok_or_else(|| {
        check_error("source_metadata_unavailable", "The synthetic module template is unsupported")
    })?;
    if matches.next().is_some() {
        return Err(check_error(
            "source_metadata_unavailable",
            "The synthetic module template is ambiguous",
        ));
    }
    xml.replace_range(index..index + from.len(), to);
    Ok(())
}

fn write_private_existing(path: &Path, bytes: &[u8]) -> Result<(), NativeCheckError> {
    use std::fs::OpenOptions;
    use std::io::Write;
    let metadata = fs::symlink_metadata(path).map_err(|_| {
        check_error("workspace_unavailable", "The private configuration file is unavailable")
    })?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(check_error(
            "workspace_unavailable",
            "The private configuration file is unavailable",
        ));
    }
    let mut options = OpenOptions::new();
    options.write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(path).map_err(|_| {
        check_error("workspace_unavailable", "The private configuration file cannot be written")
    })?;
    file.write_all(bytes).and_then(|_| file.sync_all()).map_err(|_| {
        check_error("workspace_unavailable", "The private configuration file cannot be written")
    })
}

pub(super) fn write_native_module(path: &Path, code: &str) -> Result<(), NativeCheckError> {
    use std::fs::OpenOptions;
    use std::io::Write;
    let metadata = fs::symlink_metadata(path).map_err(|_| {
        check_error("module_source_unavailable", "The private module source is unavailable")
    })?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(check_error(
            "module_source_unavailable",
            "The private module source is unavailable",
        ));
    }
    let mut options = OpenOptions::new();
    options.write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(path).map_err(|_| {
        check_error("module_source_unavailable", "The private module source cannot be written")
    })?;
    file.write_all(b"\xef\xbb\xbf")
        .and_then(|_| file.write_all(code.as_bytes()))
        .and_then(|_| file.sync_all())
        .map_err(|_| {
            check_error("module_source_unavailable", "The private module source cannot be written")
        })
}

fn has_success_marker(log: &[u8], mode: crate::native_check::commands::CheckModulesMode) -> bool {
    let Ok(text) = std::str::from_utf8(log) else { return false };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let final_line = text.lines().rfind(|line| !line.trim().is_empty());
    match mode {
        crate::native_check::commands::CheckModulesMode::ThickClientManagedApplication => {
            matches!(final_line, Some("No errors found" | "Ошибок не обнаружено"))
        }
        _ => matches!(
            final_line,
            Some("No syntax errors found!" | "Синтаксических ошибок не обнаружено!")
        ),
    }
}

pub(super) fn parse_input_diagnostics(
    log: &[u8],
    exit_code: i32,
) -> Result<crate::native_check::compiler::ParsedDiagnostics, NativeCheckError> {
    match crate::native_check::compiler::parse_diagnostics(log) {
        Ok(parsed) => Ok(parsed),
        Err(_) if exit_code == 101 => Err(position_unavailable_error()),
        Err(_) => Err(check_error(
            "diagnostics_unavailable",
            "The native compiler output cannot be interpreted safely",
        )),
    }
}

pub(super) fn position_unavailable_error() -> NativeCheckError {
    let mut error = check_error(
        "position_unavailable",
        "A native diagnostic position could not be mapped to the input",
    );
    error.compilation_status = Some(crate::native_check::types::CompilationStatus::Invalid);
    error
}

pub(super) fn native_success_verdict(
    log: &[u8],
    exit_code: i32,
    parsed: &crate::native_check::compiler::ParsedDiagnostics,
    mode: crate::native_check::commands::CheckModulesMode,
) -> bool {
    exit_code == 0 && has_success_marker(log, mode) && parsed.issues.is_empty() && !parsed.truncated
}

pub(super) fn hash_file(path: &Path) -> Result<blake3::Hash, NativeCheckError> {
    use std::io::Read;
    let metadata = fs::symlink_metadata(path).map_err(|_| {
        check_error("source_unavailable", "The source configuration snapshot is unavailable")
    })?;
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.len() > 256 * 1024 * 1024
    {
        return Err(check_error(
            "source_unavailable",
            "The source configuration snapshot is unavailable",
        ));
    }
    let mut file = fs::File::open(path).map_err(|_| {
        check_error("source_unavailable", "The source configuration snapshot is unavailable")
    })?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|_| {
            check_error("source_unavailable", "The source configuration snapshot is unavailable")
        })?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(hasher.finalize())
}

pub(super) fn synthetic_owner(
    module_type: crate::native_check::types::ModuleType,
    name: &str,
) -> String {
    use crate::native_check::types::ModuleType;
    let kind = match module_type {
        ModuleType::Object | ModuleType::Manager => "Справочник",
        ModuleType::ManagedForm | ModuleType::OrdinaryForm => "ОбщаяФорма",
        ModuleType::Common => "ОбщийМодуль",
    };
    format!("{kind}.{name}")
}

pub(super) fn validate_module_owner(
    xml: &Path,
    owner: &str,
    module_type: crate::native_check::types::ModuleType,
) -> Result<(), NativeCheckError> {
    use crate::native_check::source::resolve_form_kind;
    use crate::native_check::types::ModuleType;
    match module_type {
        ModuleType::ManagedForm | ModuleType::OrdinaryForm => {
            let kind = resolve_form_kind(xml, owner).map_err(|_| {
                check_error(
                    "source_metadata_unavailable",
                    "The source module metadata cannot be resolved",
                )
            })?;
            let expected = match module_type {
                ModuleType::ManagedForm => bsl_metadata::FormType::Managed,
                ModuleType::OrdinaryForm => bsl_metadata::FormType::Ordinary,
                _ => unreachable!(),
            };
            if kind != Some(expected) {
                return Err(check_error(
                    "module_context_unsupported",
                    "The module owner does not match the requested form type",
                ));
            }
        }
        ModuleType::Common => {
            let name = owner.rsplit('.').next().ok_or_else(|| {
                check_error(
                    "module_context_unsupported",
                    "The requested module owner is not supported",
                )
            })?;
            let config = bsl_metadata::load_from_directory(xml).map_err(|_| {
                check_error(
                    "source_metadata_unavailable",
                    "The source module metadata cannot be resolved",
                )
            })?;
            use bsl_metadata::traits::MdObject;
            if !config.common_modules().iter().any(|module| module.name() == name) {
                return Err(check_error(
                    "module_context_unsupported",
                    "The requested module owner does not exist",
                ));
            }
        }
        ModuleType::Object | ModuleType::Manager => {
            let (kind_name, name) = owner.split_once('.').ok_or_else(|| {
                check_error(
                    "module_context_unsupported",
                    "The requested module owner is not supported",
                )
            })?;
            let kind = kind_name.parse::<bsl_metadata::MdoType>().map_err(|_| {
                check_error(
                    "module_context_unsupported",
                    "The requested module owner is not supported",
                )
            })?;
            let config = bsl_metadata::load_from_directory(xml).map_err(|_| {
                check_error(
                    "source_metadata_unavailable",
                    "The source module metadata cannot be resolved",
                )
            })?;
            if !config.has_metadata_object(kind, name)
                || (module_type == ModuleType::Manager && kind.russian_plural().is_none())
            {
                return Err(check_error(
                    "module_context_unsupported",
                    "The requested module owner does not exist",
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn applicable_modes(
    configuration_xml_root: &Path,
    owner_xml_root: &Path,
    owner: &str,
    module_type: crate::native_check::types::ModuleType,
) -> Result<Vec<crate::native_check::commands::CheckModulesMode>, NativeCheckError> {
    use crate::native_check::commands::CheckModulesMode as Mode;
    use crate::native_check::types::ModuleType;
    let modes = match module_type {
        ModuleType::OrdinaryForm => vec![Mode::ThickClientOrdinaryApplication],
        ModuleType::ManagedForm => {
            let mut modes = vec![
                Mode::ThinClient,
                Mode::ThickClientManagedApplication,
                Mode::Server,
                Mode::WebClient,
            ];
            let managed_form_in_ordinary =
                crate::native_check::source::parse_configuration_boolean(
                    configuration_xml_root,
                    "UseManagedFormInOrdinaryApplication",
                )
                .map_err(|_| {
                    check_error(
                        "source_metadata_unavailable",
                        "The source form applicability cannot be verified",
                    )
                })?;
            if managed_form_in_ordinary {
                modes.push(Mode::ThickClientOrdinaryApplication);
            }
            modes
        }
        ModuleType::Object | ModuleType::Manager => {
            vec![Mode::Server, Mode::ExternalConnection, Mode::ThickClientOrdinaryApplication]
        }
        ModuleType::Common => {
            let name = owner.rsplit('.').next().ok_or_else(|| {
                check_error(
                    "module_context_unsupported",
                    "The requested module owner is not supported",
                )
            })?;
            let configuration =
                bsl_metadata::load_from_directory(owner_xml_root).map_err(|_| {
                    check_error(
                        "source_metadata_unavailable",
                        "The source module metadata cannot be resolved",
                    )
                })?;
            use bsl_metadata::traits::MdObject;
            let module = configuration
                .common_modules()
                .iter()
                .find(|module| module.name() == name)
                .ok_or_else(|| {
                    check_error(
                        "module_context_unsupported",
                        "The requested common module does not exist",
                    )
                })?;
            let mut modes = Vec::new();
            if module.is_client_managed_application() {
                modes.push(Mode::ThinClient);
                modes.push(Mode::ThickClientManagedApplication);
            }
            if module.is_server() {
                modes.push(Mode::Server);
            }
            if module.is_client_managed_application() {
                modes.push(Mode::WebClient);
            }
            if module.is_external_connection() {
                modes.push(Mode::ExternalConnection);
            }
            if module.is_client_ordinary_application() {
                modes.push(Mode::ThickClientOrdinaryApplication);
            }
            modes
        }
    };
    if modes.is_empty() {
        return Err(check_error(
            "module_context_unsupported",
            "The requested module is disabled in every native compilation context",
        ));
    }
    Ok(modes)
}

pub(super) fn mode_label(mode: crate::native_check::commands::CheckModulesMode) -> &'static str {
    use crate::native_check::commands::CheckModulesMode as Mode;
    match mode {
        Mode::ThinClient => "thin_client",
        Mode::ThickClientManagedApplication => "thick_client_managed",
        Mode::Server => "server",
        Mode::WebClient => "web_client",
        Mode::ExternalConnection => "external_connection",
        Mode::ThickClientOrdinaryApplication => "thick_client",
    }
}

pub(super) fn module_script_variant(
    base_xml_root: &Path,
    extension_xml_root: Option<&Path>,
) -> Result<
    crate::native_check::source::ScriptVariant,
    crate::native_check::source::FlatModuleResolveError,
> {
    crate::native_check::source::parse_script_variant(extension_xml_root.unwrap_or(base_xml_root))
}

pub(super) fn check_modules_action<'a>(
    mode: crate::native_check::commands::CheckModulesMode,
    extension: Option<&'a str>,
) -> crate::native_check::commands::LocalAction<'a> {
    match extension {
        Some(name) => crate::native_check::commands::LocalAction::CheckExtensionModules(mode, name),
        None => crate::native_check::commands::LocalAction::CheckModules(mode),
    }
}

pub(super) fn map_input_position(
    original: &str,
    line: u32,
    column: u32,
    kind: crate::native_check::types::InputKind,
) -> (Option<u32>, Option<u32>) {
    let original = original.strip_prefix('\u{feff}').unwrap_or(original);
    let generated_prefix_lines =
        if kind == crate::native_check::types::InputKind::Snippet { 1 } else { 0 };
    let Some(target_line) = line.checked_sub(generated_prefix_lines) else {
        return (None, None);
    };
    if target_line == 0 {
        return (None, None);
    }
    let lines: Vec<&str> = original.split('\n').collect();
    let target_index = target_line as usize - 1;
    if target_index == lines.len() {
        let Some(eof_line) = u32::try_from(lines.len()).ok() else { return (None, None) };
        let last_line = lines.last().copied().unwrap_or_default();
        let last_line = last_line.strip_suffix('\r').unwrap_or(last_line);
        let Some(eof_column) = last_line
            .encode_utf16()
            .count()
            .checked_add(1)
            .and_then(|column| u32::try_from(column).ok())
        else {
            return (None, None);
        };
        return (Some(eof_line), Some(eof_column));
    }
    if target_index > lines.len() {
        return (None, None);
    }
    let Some(raw_line) = lines.get(target_index).copied() else {
        return (None, None);
    };
    let raw_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
    let native_chars = raw_line.encode_utf16().count();
    if column as usize > native_chars.saturating_add(1) {
        return (None, None);
    }
    (Some(target_line), Some(column))
}

pub(super) fn prepare_native_module(
    code: &str,
    input_kind: crate::native_check::types::InputKind,
) -> String {
    let code = code.strip_prefix('\u{feff}').unwrap_or(code);
    match input_kind {
        crate::native_check::types::InputKind::Module => code.to_owned(),
        crate::native_check::types::InputKind::Snippet => {
            format!("Процедура BA023Snippet()\n{code}\nКонецПроцедуры")
        }
    }
}
