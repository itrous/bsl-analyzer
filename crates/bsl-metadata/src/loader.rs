use crate::configuration::Configuration;
use crate::error::Result;
use crate::metadata_object::{MdoType, MetadataObject};
use crate::xml_parser;
use bsl_conventions::DirTree;
use rayon::prelude::*;
#[cfg(test)]
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use stdx::case::{eq_ignore_case, CaseExt};
use stdx::path_exclusion::ExcludedPaths;

use crate::scoped_fs::ScopedFs;

pub fn load_from_directory(path: impl AsRef<Path>) -> Result<Configuration> {
    load_from_directory_scoped(path, &ExcludedPaths::default())
}

/// [`load_from_directory`] that reads nothing inside a directory the user excluded:
/// no collection, object or module there is listed, probed or read. An excluded root
/// loads as an empty configuration.
pub fn load_from_directory_scoped(
    path: impl AsRef<Path>,
    excluded: &ExcludedPaths,
) -> Result<Configuration> {
    load_from_directory_scoped_with_origins(path, excluded, &|_| String::new())
}

/// Read one root and attach caller-attested origins to properties before composing overlays.
/// The callback receives the actual main XML path and runs concurrently across files.
pub fn load_from_directory_scoped_with_origins(
    path: impl AsRef<Path>,
    excluded: &ExcludedPaths,
    source_origin: &(dyn Fn(&Path) -> String + Sync),
) -> Result<Configuration> {
    load_from_directory_impl(path.as_ref(), excluded, source_origin, true)
}

/// Read one root for semantic analysis (type inference, diagnostics, graph building,
/// completion), omitting inspection-only `ObjectReadProperties` (member synonyms, choice
/// trees, fill values, property origins, exchange-plan content, predefined accounts) and
/// `read_objects` (functional options, common commands, common pictures). Those payloads
/// are read only by the metadata inspection cards and would otherwise add hundreds of MiB
/// per loaded configuration.
pub fn load_from_directory_semantic(
    path: impl AsRef<Path>,
    excluded: &ExcludedPaths,
) -> Result<Configuration> {
    load_from_directory_impl(path.as_ref(), excluded, &|_| String::new(), false)
}

fn load_from_directory_impl(
    path: &Path,
    excluded: &ExcludedPaths,
    source_origin: &(dyn Fn(&Path) -> String + Sync),
    include_inspection: bool,
) -> Result<Configuration> {
    let scope = ScopedFs::new(excluded);
    let _span = tracing::info_span!("load_from_directory", ?path, include_inspection).entered();

    // Held back, never refused: a caller above turns a failed load into an empty configuration
    // and caches it, so an error here would outlive the pause it was caused by. The wait is
    // bounded by the pause lease. A load already past this point is not interrupted.
    stdx::read_gate::wait_until_open(path, &|| false);

    // Reaching this under an exclusive-pool job means a pre-pool warm-up missed
    // this config root: the load is about to park a build worker for a whole
    // configuration's XML parse. `off_exclusive_pool` keeps that from
    // deadlocking, but the miss itself stays a defect worth naming.
    if stdx::par_guard::no_nested_parallelism() {
        tracing::error!(
            ?path,
            "whole-config metadata load entered from a no-nested-parallelism job; \
             the pre-pool warm-up did not cover this config root"
        );
    }

    let descriptor = crate::source_layout::configuration_descriptor_in(path, &scope);
    let format =
        descriptor.as_ref().map_or(crate::source_layout::SourceFormat::Designer, |d| d.format);
    let header_path = descriptor.map(|d| d.path);
    let has_configuration_header = header_path.is_some();
    let external = crate::external_object::load_external_object_in(path, &scope);
    let journals_complete = has_configuration_header || external.is_some();
    let loaded = off_exclusive_pool(|| {
        if format == crate::source_layout::SourceFormat::Edt {
            load_all_edt_metadata_parallel(path, &scope, source_origin, include_inspection)
        } else {
            load_all_metadata_parallel(path, &scope, source_origin, include_inspection)
        }
    });
    let mut config = build_configuration(loaded, journals_complete);
    if let Some(header) = header_path
        .and_then(|file| stdx::read_gate::read_to_string(file).ok())
        .and_then(|xml| Configuration::from_xml_str(&xml).ok())
    {
        config.apply_source_header(&header);
    }
    if include_inspection {
        for object in discover_read_object_structure(path, &scope) {
            if let Some(value) = stdx::read_gate::read_to_string(object.main)
                .ok()
                .and_then(|xml| crate::read_object::ReadObject::from_xml(&xml, object.kind).ok())
            {
                config.add_read_object(value);
            }
        }
    }
    // An export root holds no collection at all; its one object is the whole
    // configuration this root contributes to a visibility chain.
    if let Some(mut external) = external {
        if include_inspection {
            if let Some(main) = crate::external_object::external_object_xml(path, &scope) {
                let origin = source_origin(&main);
                if !origin.is_empty() {
                    external.read_properties.set_source_origin(&origin);
                }
            }
        } else {
            external.read_properties = Default::default();
        }
        config.add_metadata_object(external);
    }

    tracing::info!(
        common_modules = config.common_modules().len(),
        metadata_objects = config.metadata_objects().len(),
        registers = config.registers().len(),
        event_subscriptions = config.event_subscriptions().len(),
        scheduled_jobs = config.scheduled_jobs().len(),
        roles = config.roles().len(),
        defined_types = config.defined_types().len(),
        http_services = config.http_services().len(),
        web_services = config.web_services().len(),
        "configuration loaded"
    );

    Ok(config)
}

/// Run `f` off the pool of a job that forbids nested parallelism, and directly
/// otherwise.
///
/// The whole-config load fans out over a `rayon::scope` on the CURRENT pool.
/// Under an exclusive-pool job (a graph-build worker) that nesting can deadlock:
/// rayon keeps stealing while a worker waits on a latch, so the waiting worker
/// can pick up a sibling job whose query re-enters a memo suspended on this very
/// thread. Handing the work to a plain OS thread moves the fan-out to the global
/// pool and parks the caller in `join`, which steals nothing. Installing on
/// another rayon pool would NOT do: the caller would still wait on a latch.
/// Probe `Ext/<name>` under an object directory; the returned path carries the
/// REAL on-disk spelling (it flows into `module_file` and URIs, which must agree
/// with the scanned universe).
fn probe_ext_child(
    tree: &dyn DirTree,
    dir: &Path,
    name: bsl_conventions::ConventionalName,
) -> Option<std::path::PathBuf> {
    bsl_conventions::resolve_stored_chain_ci_in(
        tree,
        dir,
        &[bsl_conventions::ConventionalName::Ext.canonical(), name.canonical()],
    )
}

/// The `<name>.xml` sibling of an object directory: the stem is the OBJECT's
/// name and matches exactly, only the extension is case-insensitive. Probes the
/// canonical spelling first, so a full load, which only reads the file, does not
/// list a large collection once per object; discovery, whose paths must agree
/// with another source's, takes the sibling from its listing instead.
fn probe_sibling_xml(tree: &dyn DirTree, dir: &Path, name: &str) -> Option<std::path::PathBuf> {
    bsl_conventions::find_child_stem_exact_in(tree, dir, name, bsl_conventions::XML_EXTENSION)
}

/// A collection directory under the root, named as the tree stores it. Falls
/// back to the constructed path so an absent collection keeps reading as empty.
fn collection_dir(tree: &dyn DirTree, root: &Path, name: &str) -> std::path::PathBuf {
    bsl_conventions::find_stored_child_ci_in(tree, root, name).unwrap_or_else(|| root.join(name))
}

/// O(1) companion-directory resolver for one collection directory.
/// Matches byte-exact names first, then Unicode NFC-equivalent stored names,
/// and falls back to the caller's raw stem so excluded directories keep their
/// original on-disk path for `is_excluded` checks.
struct ChildDirIndex {
    exact: rustc_hash::FxHashSet<std::ffi::OsString>,
    nfc: rustc_hash::FxHashMap<String, std::ffi::OsString>,
}

impl ChildDirIndex {
    fn from_dir(tree: &dyn DirTree, dir: &Path) -> Self {
        let mut exact = rustc_hash::FxHashSet::default();
        let mut nfc = rustc_hash::FxHashMap::default();
        for name in tree.child_names(dir) {
            if let Some(s) = name.to_str() {
                if !stdx::unicode::is_nfc(s) {
                    nfc.entry(stdx::unicode::normalize_nfc(s).into_owned())
                        .or_insert_with(|| name.clone());
                }
            }
            exact.insert(name);
        }
        Self { exact, nfc }
    }

    fn resolve(&self, dir: &Path, raw_name: &str) -> std::path::PathBuf {
        let raw_os = std::ffi::OsStr::new(raw_name);
        if self.exact.contains(raw_os) {
            return dir.join(raw_os);
        }
        let nfc_name = stdx::unicode::normalize_nfc(raw_name);
        if let Some(stored) = self.nfc.get(nfc_name.as_ref()) {
            return dir.join(stored);
        }
        if !stdx::unicode::is_nfc(raw_name) {
            let nfc_os = std::ffi::OsStr::new(nfc_name.as_ref());
            if self.exact.contains(nfc_os) {
                return dir.join(nfc_os);
            }
        }
        dir.join(raw_os)
    }
}

fn off_exclusive_pool<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    if !stdx::par_guard::no_nested_parallelism() {
        return f();
    }

    std::thread::scope(|scope| scope.spawn(f).join())
        .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
}

struct LoadedMetadata {
    common_modules: Vec<crate::common_module::CommonModule>,
    catalogs: Vec<MetadataObject>,
    documents: Vec<MetadataObject>,
    info_registers: Vec<crate::register::Register>,
    accum_registers: Vec<crate::register::Register>,
    account_registers: Vec<crate::register::Register>,
    calc_registers: Vec<crate::register::Register>,
    event_subscriptions: Vec<crate::event_subscription::EventSubscription>,
    scheduled_jobs: Vec<crate::scheduled_job::ScheduledJob>,
    roles: Vec<crate::role::Role>,
    defined_types: Vec<crate::defined_type::DefinedType>,
    charts_char_types: Vec<MetadataObject>,
    constants: Vec<MetadataObject>,
    exchange_plans: Vec<MetadataObject>,
    business_processes: Vec<MetadataObject>,
    enums: Vec<MetadataObject>,
    tasks: Vec<MetadataObject>,
    charts_accounts: Vec<MetadataObject>,
    charts_calc_types: Vec<MetadataObject>,
    external_data_sources: Vec<MetadataObject>,
    http_services: Vec<crate::http_service::HTTPService>,
    web_services: Vec<crate::web_service::WebService>,
    integration_services: Vec<crate::integration_service::IntegrationService>,
    data_processors: Vec<MetadataObject>,
    reports: Vec<MetadataObject>,
    queues: Vec<MetadataObject>,
    palette_colors: Vec<MetadataObject>,
    subsystems: Vec<crate::subsystem::Subsystem>,
    common_attributes: crate::common_attribute::CommonAttributeSet,
    document_journals: Vec<String>,
}

fn relative_module_uri(root: &Path, body: &Path) -> String {
    body.strip_prefix(root).unwrap_or(body).to_string_lossy().replace('\\', "/")
}

fn load_all_edt_metadata_parallel(
    path: &Path,
    scope: &ScopedFs<'_>,
    source_origin: &(dyn Fn(&Path) -> String + Sync),
    include_inspection: bool,
) -> LoadedMetadata {
    let start = std::time::Instant::now();
    let common_modules = discover_common_module_structure(path, scope)
        .into_par_iter()
        .filter_map(|item| {
            let xml = stdx::read_gate::read_to_string(&item.main).ok()?;
            let mut cm = parse_common_module_from_text(&xml)?;
            if let Some(body) = item.module_file {
                if crate::source_layout::is_protected_module_file(&body) {
                    cm.set_uri(None);
                    cm.set_protected(true);
                } else {
                    cm.set_uri(Some(relative_module_uri(path, &body)));
                    cm.set_protected(false);
                }
            }
            Some(cm)
        })
        .collect();

    let all_mdos: Vec<MetadataObject> = discover_metadata_structure(path, scope)
        .into_par_iter()
        .filter_map(|item| {
            let xml = stdx::read_gate::read_to_string(&item.main).ok()?;
            let mut obj = if include_inspection {
                parse_metadata_object_from_texts(item.mdo_type, &xml, None)?
            } else {
                parse_metadata_object_from_texts_semantic(item.mdo_type, &xml, None)?
            };
            if include_inspection {
                let origin = source_origin(&item.main);
                if !origin.is_empty() {
                    obj.read_properties.set_source_origin(&origin);
                }
            }
            Some(obj)
        })
        .collect();

    let mut catalogs = Vec::new();
    let mut documents = Vec::new();
    let mut charts_char_types = Vec::new();
    let mut constants = Vec::new();
    let mut exchange_plans = Vec::new();
    let mut business_processes = Vec::new();
    let mut enums = Vec::new();
    let mut tasks = Vec::new();
    let mut charts_accounts = Vec::new();
    let mut charts_calc_types = Vec::new();
    let mut data_processors = Vec::new();
    let mut reports = Vec::new();
    let mut queues = Vec::new();
    let mut palette_colors = Vec::new();
    for obj in all_mdos {
        match obj.mdo_type {
            MdoType::Catalog => catalogs.push(obj),
            MdoType::Document => documents.push(obj),
            MdoType::ChartOfCharacteristicTypes => charts_char_types.push(obj),
            MdoType::Constant => constants.push(obj),
            MdoType::ExchangePlan => exchange_plans.push(obj),
            MdoType::BusinessProcess => business_processes.push(obj),
            MdoType::Enum => enums.push(obj),
            MdoType::Task => tasks.push(obj),
            MdoType::ChartOfAccounts => charts_accounts.push(obj),
            MdoType::ChartOfCalculationTypes => charts_calc_types.push(obj),
            MdoType::DataProcessor => data_processors.push(obj),
            MdoType::Report => reports.push(obj),
            MdoType::Queue => queues.push(obj),
            MdoType::PaletteColor => palette_colors.push(obj),
            _ => {}
        }
    }

    let external_data_sources =
        edt_mdo_children(scope, &collection_dir(scope, path, "ExternalDataSources"))
            .into_iter()
            .map(|(name, _)| {
                let mut object = MetadataObject::new(
                    MdoType::ExternalDataSource,
                    stdx::unicode::normalize_nfc(&name).into_owned(),
                );
                // Loaded by name without parsing XML, so extension ownership is unread.
                object.set_object_belonging(crate::ObjectBelonging::Unknown);
                object
            })
            .collect();

    let all_registers: Vec<crate::register::Register> = discover_register_structure(path, scope)
        .into_par_iter()
        .filter_map(|item| {
            let xml = stdx::read_gate::read_to_string(&item.main).ok()?;
            let mut reg = if include_inspection {
                parse_register_from_text(item.mdo_type, &xml)?
            } else {
                parse_register_from_text_semantic(item.mdo_type, &xml)?
            };
            if include_inspection {
                let origin = source_origin(&item.main);
                if !origin.is_empty() {
                    reg.read_properties_mut().set_source_origin(&origin);
                }
            }
            Some(reg)
        })
        .collect();
    let mut info_registers = Vec::new();
    let mut accum_registers = Vec::new();
    let mut account_registers = Vec::new();
    let mut calc_registers = Vec::new();
    for reg in all_registers {
        match reg.mdo_type() {
            MdoType::InformationRegister => info_registers.push(reg),
            MdoType::AccumulationRegister => accum_registers.push(reg),
            MdoType::AccountingRegister => account_registers.push(reg),
            MdoType::CalculationRegister => calc_registers.push(reg),
            _ => {}
        }
    }

    let event_subscriptions = discover_event_subscription_structure(path, scope)
        .into_par_iter()
        .filter_map(|item| {
            let xml = stdx::read_gate::read_to_string(&item.main).ok()?;
            parse_event_subscription_from_text(&xml)
        })
        .collect();
    let scheduled_jobs = discover_scheduled_job_structure(path, scope)
        .into_par_iter()
        .filter_map(|item| {
            let xml = stdx::read_gate::read_to_string(&item.main).ok()?;
            parse_scheduled_job_from_text(&xml)
        })
        .collect();
    let roles = discover_role_structure(path, scope)
        .into_par_iter()
        .filter_map(|item| {
            let xml = stdx::read_gate::read_to_string(&item.main).ok()?;
            let rights = item.rights.and_then(|p| stdx::read_gate::read_to_string(p).ok());
            parse_role_from_texts(&xml, rights.as_deref())
        })
        .collect();
    let defined_types = discover_defined_type_structure(path, scope)
        .into_par_iter()
        .filter_map(|item| {
            let xml = stdx::read_gate::read_to_string(&item.main).ok()?;
            parse_defined_type_from_text(&xml)
        })
        .collect();
    let http_services = discover_http_service_structure(path, scope)
        .into_par_iter()
        .filter_map(|item| {
            let xml = stdx::read_gate::read_to_string(&item.main).ok()?;
            let mut svc = parse_http_service_from_text(&xml, &item.name)?;
            if let Some(body) = item.module_file {
                svc.set_uri(relative_module_uri(path, &body));
            }
            Some(svc)
        })
        .collect();
    let web_services = discover_web_service_structure(path, scope)
        .into_par_iter()
        .filter_map(|item| {
            let xml = stdx::read_gate::read_to_string(&item.main).ok()?;
            let mut svc = parse_web_service_from_text(&xml, &item.name)?;
            if let Some(body) = item.module_file {
                svc.set_uri(relative_module_uri(path, &body));
            }
            Some(svc)
        })
        .collect();
    let integration_services = discover_integration_service_structure(path, scope)
        .into_par_iter()
        .filter_map(|item| {
            let xml = stdx::read_gate::read_to_string(&item.main).ok()?;
            parse_integration_service_from_text(&xml, &item.name)
        })
        .collect();
    let subsystems = discover_subsystem_structure(path, scope)
        .into_par_iter()
        .filter_map(|item| {
            let xml = stdx::read_gate::read_to_string(&item.main).ok()?;
            let mut sub = parse_subsystem_from_text(&xml)?;
            sub.set_source_identity(path, &item.main);
            Some(sub)
        })
        .collect();
    let mut common_attributes = crate::common_attribute::CommonAttributeSet::default();
    for item in discover_common_attribute_structure(path, scope) {
        let parsed = stdx::read_gate::read_to_string(&item.main)
            .ok()
            .and_then(|xml| parse_common_attribute_from_text(&xml));
        common_attributes.push_parsed(parsed);
    }
    let document_journals = discover_document_journal_structure(path, scope);

    tracing::debug!(
        elapsed_ms = start.elapsed().as_millis(),
        "parallel EDT metadata load finished"
    );
    LoadedMetadata {
        common_modules,
        catalogs,
        documents,
        info_registers,
        accum_registers,
        account_registers,
        calc_registers,
        event_subscriptions,
        scheduled_jobs,
        roles,
        defined_types,
        charts_char_types,
        constants,
        exchange_plans,
        business_processes,
        enums,
        tasks,
        charts_accounts,
        charts_calc_types,
        external_data_sources,
        http_services,
        web_services,
        integration_services,
        data_processors,
        reports,
        queues,
        palette_colors,
        subsystems,
        common_attributes,
        document_journals,
    }
}

fn load_all_metadata_parallel(
    path: &Path,
    scope: &ScopedFs<'_>,
    source_origin: &(dyn Fn(&Path) -> String + Sync),
    include_inspection: bool,
) -> LoadedMetadata {
    let start = std::time::Instant::now();
    let common_modules = Mutex::new(Vec::new());
    let catalogs = Mutex::new(Vec::new());
    let documents = Mutex::new(Vec::new());
    let info_registers = Mutex::new(Vec::new());
    let accum_registers = Mutex::new(Vec::new());
    let account_registers = Mutex::new(Vec::new());
    let calc_registers = Mutex::new(Vec::new());
    let event_subscriptions = Mutex::new(Vec::new());
    let scheduled_jobs = Mutex::new(Vec::new());
    let roles = Mutex::new(Vec::new());
    let defined_types = Mutex::new(Vec::new());
    let charts_char_types = Mutex::new(Vec::new());
    let constants = Mutex::new(Vec::new());
    let exchange_plans = Mutex::new(Vec::new());
    let business_processes = Mutex::new(Vec::new());
    let enums = Mutex::new(Vec::new());
    let tasks = Mutex::new(Vec::new());
    let charts_accounts = Mutex::new(Vec::new());
    let charts_calc_types = Mutex::new(Vec::new());
    let external_data_sources = Mutex::new(Vec::new());
    let http_services = Mutex::new(Vec::new());
    let web_services = Mutex::new(Vec::new());
    let integration_services = Mutex::new(Vec::new());
    let data_processors = Mutex::new(Vec::new());
    let reports = Mutex::new(Vec::new());
    let queues = Mutex::new(Vec::new());
    let palette_colors = Mutex::new(Vec::new());
    let subsystems = Mutex::new(Vec::new());
    let common_attributes = Mutex::new(crate::common_attribute::CommonAttributeSet::default());
    let document_journals = Mutex::new(Vec::new());

    rayon::scope(|s| {
        s.spawn(|_| {
            *common_modules.lock().unwrap() =
                load_common_modules_parallel(scope, &collection_dir(scope, path, "CommonModules"))
        });
        s.spawn(|_| {
            *catalogs.lock().unwrap() = load_metadata_objects_by_type_parallel(
                scope,
                &collection_dir(scope, path, "Catalogs"),
                MdoType::Catalog,
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *documents.lock().unwrap() = load_metadata_objects_by_type_parallel(
                scope,
                &collection_dir(scope, path, "Documents"),
                MdoType::Document,
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *info_registers.lock().unwrap() = load_registers_by_type_parallel(
                scope,
                &collection_dir(scope, path, "InformationRegisters"),
                MdoType::InformationRegister,
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *accum_registers.lock().unwrap() = load_registers_by_type_parallel(
                scope,
                &collection_dir(scope, path, "AccumulationRegisters"),
                MdoType::AccumulationRegister,
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *account_registers.lock().unwrap() = load_registers_by_type_parallel(
                scope,
                &collection_dir(scope, path, "AccountingRegisters"),
                MdoType::AccountingRegister,
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *calc_registers.lock().unwrap() = load_registers_by_type_parallel(
                scope,
                &collection_dir(scope, path, "CalculationRegisters"),
                MdoType::CalculationRegister,
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *event_subscriptions.lock().unwrap() = load_event_subscriptions_parallel(
                scope,
                &collection_dir(scope, path, "EventSubscriptions"),
            )
        });
        s.spawn(|_| {
            *scheduled_jobs.lock().unwrap() =
                load_scheduled_jobs_parallel(scope, &collection_dir(scope, path, "ScheduledJobs"))
        });
        s.spawn(|_| {
            let en_dir = collection_dir(scope, path, "Roles");
            let mut loaded = load_roles_parallel(scope, &en_dir);
            let ru_dir = collection_dir(scope, path, "Роли");
            if scope.kind_of(&ru_dir) == Some(bsl_conventions::EntryKind::Dir) {
                let mut en_seen: rustc_hash::FxHashSet<String> =
                    loaded.iter().map(|r| r.name().fold_lower()).collect();
                if let Ok(entries) = scope.read_dir(&en_dir) {
                    for entry in entries.flatten() {
                        let p = entry.path();
                        if p.is_file()
                            && bsl_conventions::has_extension(&p, bsl_conventions::XML_EXTENSION)
                        {
                            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                                en_seen.insert(stem.fold_lower());
                            }
                        }
                    }
                }
                for role in load_roles_parallel(scope, &ru_dir) {
                    if !en_seen.contains(&role.name().fold_lower()) {
                        loaded.push(role);
                    }
                }
            }
            *roles.lock().unwrap() = loaded;
        });
        s.spawn(|_| {
            *defined_types.lock().unwrap() =
                load_defined_types_parallel(scope, &collection_dir(scope, path, "DefinedTypes"))
        });
        s.spawn(|_| {
            *charts_char_types.lock().unwrap() = load_metadata_objects_by_type_parallel(
                scope,
                &collection_dir(scope, path, "ChartsOfCharacteristicTypes"),
                MdoType::ChartOfCharacteristicTypes,
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *constants.lock().unwrap() = load_constants_parallel(
                scope,
                &collection_dir(scope, path, "Constants"),
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *exchange_plans.lock().unwrap() = load_metadata_objects_by_type_parallel(
                scope,
                &collection_dir(scope, path, "ExchangePlans"),
                MdoType::ExchangePlan,
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *business_processes.lock().unwrap() = load_metadata_objects_by_type_parallel(
                scope,
                &collection_dir(scope, path, "BusinessProcesses"),
                MdoType::BusinessProcess,
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *enums.lock().unwrap() = load_enums_parallel(
                scope,
                &collection_dir(scope, path, "Enums"),
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *tasks.lock().unwrap() = load_metadata_objects_by_type_parallel(
                scope,
                &collection_dir(scope, path, "Tasks"),
                MdoType::Task,
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *charts_accounts.lock().unwrap() = load_metadata_objects_by_type_parallel(
                scope,
                &collection_dir(scope, path, "ChartsOfAccounts"),
                MdoType::ChartOfAccounts,
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *charts_calc_types.lock().unwrap() = load_metadata_objects_by_type_parallel(
                scope,
                &collection_dir(scope, path, "ChartsOfCalculationTypes"),
                MdoType::ChartOfCalculationTypes,
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *external_data_sources.lock().unwrap() = load_simple_metadata_objects_parallel(
                scope,
                &collection_dir(scope, path, "ExternalDataSources"),
                MdoType::ExternalDataSource,
            )
        });
        s.spawn(|_| {
            *http_services.lock().unwrap() =
                load_http_services_parallel(scope, &collection_dir(scope, path, "HTTPServices"))
        });
        s.spawn(|_| {
            *web_services.lock().unwrap() =
                load_web_services_parallel(scope, &collection_dir(scope, path, "WebServices"))
        });
        s.spawn(|_| {
            *integration_services.lock().unwrap() = load_integration_services_parallel(
                scope,
                &collection_dir(scope, path, "IntegrationServices"),
            )
        });
        s.spawn(|_| {
            *data_processors.lock().unwrap() = load_metadata_objects_by_type_parallel(
                scope,
                &collection_dir(scope, path, "DataProcessors"),
                MdoType::DataProcessor,
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *reports.lock().unwrap() = load_metadata_objects_by_type_parallel(
                scope,
                &collection_dir(scope, path, "Reports"),
                MdoType::Report,
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *queues.lock().unwrap() = load_metadata_objects_by_type_parallel(
                scope,
                &collection_dir(scope, path, "Queues"),
                MdoType::Queue,
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *palette_colors.lock().unwrap() = load_metadata_objects_by_type_parallel(
                scope,
                &collection_dir(scope, path, "PaletteColors"),
                MdoType::PaletteColor,
                source_origin,
                include_inspection,
            )
        });
        s.spawn(|_| {
            *subsystems.lock().unwrap() =
                load_subsystems(scope, &collection_dir(scope, path, "Subsystems"))
        });
        s.spawn(|_| {
            *common_attributes.lock().unwrap() =
                load_common_attributes(scope, &collection_dir(scope, path, "CommonAttributes"))
        });
        s.spawn(|_| {
            *document_journals.lock().unwrap() = discover_document_journal_structure(path, scope)
        });
    });

    let result = LoadedMetadata {
        common_modules: common_modules.into_inner().unwrap(),
        catalogs: catalogs.into_inner().unwrap(),
        documents: documents.into_inner().unwrap(),
        info_registers: info_registers.into_inner().unwrap(),
        accum_registers: accum_registers.into_inner().unwrap(),
        account_registers: account_registers.into_inner().unwrap(),
        calc_registers: calc_registers.into_inner().unwrap(),
        event_subscriptions: event_subscriptions.into_inner().unwrap(),
        scheduled_jobs: scheduled_jobs.into_inner().unwrap(),
        roles: roles.into_inner().unwrap(),
        defined_types: defined_types.into_inner().unwrap(),
        charts_char_types: charts_char_types.into_inner().unwrap(),
        constants: constants.into_inner().unwrap(),
        exchange_plans: exchange_plans.into_inner().unwrap(),
        business_processes: business_processes.into_inner().unwrap(),
        enums: enums.into_inner().unwrap(),
        tasks: tasks.into_inner().unwrap(),
        charts_accounts: charts_accounts.into_inner().unwrap(),
        charts_calc_types: charts_calc_types.into_inner().unwrap(),
        external_data_sources: external_data_sources.into_inner().unwrap(),
        http_services: http_services.into_inner().unwrap(),
        web_services: web_services.into_inner().unwrap(),
        integration_services: integration_services.into_inner().unwrap(),
        data_processors: data_processors.into_inner().unwrap(),
        reports: reports.into_inner().unwrap(),
        queues: queues.into_inner().unwrap(),
        palette_colors: palette_colors.into_inner().unwrap(),
        subsystems: subsystems.into_inner().unwrap(),
        common_attributes: common_attributes.into_inner().unwrap(),
        document_journals: document_journals.into_inner().unwrap(),
    };

    tracing::info!(
        path = %path.display(),
        elapsed_ms = start.elapsed().as_millis() as u64,
        common_modules = result.common_modules.len(),
        catalogs = result.catalogs.len(),
        documents = result.documents.len(),
        data_processors = result.data_processors.len(),
        reports = result.reports.len(),
        "load_all_metadata_parallel complete",
    );

    result
}

fn build_configuration(loaded: LoadedMetadata, journals_complete: bool) -> Configuration {
    let mut config = Configuration::new("Configuration");
    let objects = [
        loaded.catalogs.len(),
        loaded.documents.len(),
        loaded.charts_char_types.len(),
        loaded.constants.len(),
        loaded.exchange_plans.len(),
        loaded.business_processes.len(),
        loaded.enums.len(),
        loaded.tasks.len(),
        loaded.charts_accounts.len(),
        loaded.charts_calc_types.len(),
        loaded.external_data_sources.len(),
        loaded.data_processors.len(),
        loaded.reports.len(),
        loaded.queues.len(),
        loaded.palette_colors.len(),
    ]
    .into_iter()
    .sum();
    let registers = loaded.info_registers.len()
        + loaded.accum_registers.len()
        + loaded.account_registers.len()
        + loaded.calc_registers.len();
    config.reserve_loaded_storage(loaded.common_modules.len(), objects, registers);

    for module in loaded.common_modules {
        config.add_common_module(module);
    }
    for obj in loaded.catalogs {
        config.add_metadata_object(obj);
    }
    for obj in loaded.documents {
        config.add_metadata_object(obj);
    }
    for reg in loaded.info_registers {
        config.add_register(reg);
    }
    for reg in loaded.accum_registers {
        config.add_register(reg);
    }
    for reg in loaded.account_registers {
        config.add_register(reg);
    }
    for reg in loaded.calc_registers {
        config.add_register(reg);
    }
    for sub in loaded.event_subscriptions {
        config.add_event_subscription(sub);
    }
    for job in loaded.scheduled_jobs {
        config.add_scheduled_job(job);
    }
    for role in loaded.roles {
        config.add_role(role);
    }
    for dt in loaded.defined_types {
        config.add_defined_type(dt);
    }
    for obj in loaded.charts_char_types {
        config.add_metadata_object(obj);
    }
    for obj in loaded.constants {
        config.add_metadata_object(obj);
    }
    for obj in loaded.exchange_plans {
        config.add_metadata_object(obj);
    }
    for obj in loaded.business_processes {
        config.add_metadata_object(obj);
    }
    for obj in loaded.enums {
        config.add_metadata_object(obj);
    }
    for obj in loaded.tasks {
        config.add_metadata_object(obj);
    }
    for obj in loaded.charts_accounts {
        config.add_metadata_object(obj);
    }
    for obj in loaded.charts_calc_types {
        config.add_metadata_object(obj);
    }
    for obj in loaded.external_data_sources {
        config.add_metadata_object(obj);
    }
    for obj in loaded.data_processors {
        config.add_metadata_object(obj);
    }
    for obj in loaded.reports {
        config.add_metadata_object(obj);
    }
    for obj in loaded.queues {
        config.add_metadata_object(obj);
    }
    for obj in loaded.palette_colors {
        config.add_metadata_object(obj);
    }
    for svc in loaded.http_services {
        config.add_http_service(svc);
    }
    for svc in loaded.web_services {
        config.add_web_service(svc);
    }
    for svc in loaded.integration_services {
        config.add_integration_service(svc);
    }
    for subsystem in loaded.subsystems {
        config.add_subsystem(subsystem);
    }
    config.apply_common_attributes(&loaded.common_attributes);
    if journals_complete {
        config.set_document_journals(loaded.document_journals);
    } else {
        config.set_document_journals_partial(loaded.document_journals);
    }

    config
}

/// Read every `CommonAttributes/<Name>.xml` of one root. A file that exists but does not
/// parse is remembered rather than dropped: the field it would add is unknown, so the field
/// sets of the objects it could reach are no longer exhaustive.
fn load_common_attributes(
    scope: &ScopedFs<'_>,
    dir: &Path,
) -> crate::common_attribute::CommonAttributeSet {
    let mut set = crate::common_attribute::CommonAttributeSet::default();
    for (_, path) in loose_xml_children(scope, dir) {
        match stdx::read_gate::read_to_string(&path) {
            Ok(xml) => set.push_parsed(parse_common_attribute_from_text(&xml)),
            Err(error) => {
                tracing::warn!(?path, %error, "common attribute XML is unreadable");
                set.unreadable = true;
            }
        }
    }
    set
}

/// Load every subsystem `.xml` under `Subsystems/`, recursing into nested
/// `<Name>/Subsystems/` directories. Each file directly inside a `Subsystems` directory is
/// one subsystem; the parent/child relationship is carried in each subsystem's
/// `child_subsystems`, not inferred from the directory layout.
fn load_subsystems(scope: &ScopedFs<'_>, dir: &Path) -> Vec<crate::subsystem::Subsystem> {
    let mut out = Vec::new();
    collect_subsystems(scope, dir.parent().unwrap_or(dir), dir, &mut out);
    out
}

fn collect_subsystems(
    scope: &ScopedFs<'_>,
    root: &Path,
    dir: &Path,
    out: &mut Vec<crate::subsystem::Subsystem>,
) {
    if !dir.exists() {
        return;
    }
    let entries: Vec<_> = match scope.read_dir(dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).collect(),
        Err(_) => return,
    };
    for entry in entries {
        let path = entry.path();
        if path.is_file() && bsl_conventions::has_extension(&path, bsl_conventions::XML_EXTENSION) {
            if let Ok(xml) = stdx::read_gate::read_to_string(&path) {
                if let Ok(mut subsystem) = xml_parser::parse_subsystem_xml(&xml) {
                    subsystem.set_source_identity(root, &path);
                    out.push(subsystem);
                }
            }
        } else if path.is_dir() {
            // Nested subsystems live under `<Name>/Subsystems/`.
            collect_subsystems(scope, root, &collection_dir(scope, &path, "Subsystems"), out);
        }
    }
}

fn load_common_modules_parallel(
    scope: &ScopedFs<'_>,
    dir: &Path,
) -> Vec<crate::common_module::CommonModule> {
    if !dir.exists() {
        return Vec::new();
    }

    // The XML declares the module and the directory only accompanies a body, the
    // rule `discover_common_module_structure` keys the structure listing on: a
    // module checked out without its directory is still a module of the configuration.
    let child_dirs = ChildDirIndex::from_dir(scope, dir);
    loose_xml_children(scope, dir)
        .into_par_iter()
        .filter_map(|(name, xml_path)| {
            let name = name.as_str();
            // Check exclusion on the descriptor's exact companion path BEFORE falling back to
            // an NFC-equivalent sibling so an excluded directory cannot be bypassed.
            if scope.is_excluded(&dir.join(name)) {
                return None;
            }
            let module_dir = child_dirs.resolve(dir, name);
            if scope.is_excluded(&module_dir) {
                return None;
            }
            let module_bsl_path =
                probe_ext_child(scope, &module_dir, bsl_conventions::ConventionalName::Module);
            let module_bin_path =
                probe_ext_child(scope, &module_dir, bsl_conventions::ConventionalName::ModuleBin);

            let xml = stdx::read_gate::read_to_string(&xml_path).ok()?;
            let mut module = xml_parser::parse_common_module_xml(&xml).ok()?;

            let bsl_is_protected = module_bsl_path
                .as_ref()
                .is_some_and(|p| crate::source_layout::is_protected_module_file(p));
            let is_protected =
                bsl_is_protected || (module_bin_path.is_some() && module_bsl_path.is_none());

            if let Some(found) = module_bsl_path.as_ref().filter(|_| !bsl_is_protected) {
                let suffix = found
                    .strip_prefix(&module_dir)
                    .unwrap_or(found.as_path())
                    .to_string_lossy()
                    .replace('\\', "/");
                // Сегмент коллекции и имя каталога — реальное написание с диска.
                let collection =
                    dir.file_name().and_then(|n| n.to_str()).unwrap_or("CommonModules");
                let dir_name = module_dir.file_name().and_then(|n| n.to_str()).unwrap_or(name);
                let uri = format!("{}/{}/{}", collection, dir_name, suffix);
                module.set_uri(Some(uri));
                module.set_protected(false);
            } else if is_protected {
                module.set_uri(None);
                module.set_protected(true);
            }

            Some(module)
        })
        .collect()
}

fn load_metadata_objects_by_type_parallel(
    scope: &ScopedFs<'_>,
    dir: &Path,
    mdo_type: MdoType,
    source_origin: &(dyn Fn(&Path) -> String + Sync),
    include_inspection: bool,
) -> Vec<MetadataObject> {
    load_metadata_objects_parallel(
        scope,
        dir,
        |xml| xml_parser::parse_metadata_object_xml_with_options(xml, mdo_type, include_inspection),
        source_origin,
        include_inspection,
    )
}

fn load_metadata_objects_parallel<F>(
    scope: &ScopedFs<'_>,
    dir: &Path,
    parser: F,
    source_origin: &(dyn Fn(&Path) -> String + Sync),
    include_inspection: bool,
) -> Vec<MetadataObject>
where
    F: Fn(&str) -> Result<MetadataObject> + Sync,
{
    if !dir.exists() {
        return Vec::new();
    }

    let entries: Vec<_> = match scope.read_dir(dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).collect(),
        Err(_) => return Vec::new(),
    };

    let dir_names: std::collections::HashSet<String> = entries
        .iter()
        .filter_map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                path.file_name()?.to_str().map(|s| stdx::unicode::normalize_nfc(s).into_owned())
            } else {
                None
            }
        })
        .collect();

    entries
        .into_par_iter()
        .filter_map(|entry| {
            let path = entry.path();

            if path.is_dir() {
                let name = path.file_name()?.to_str()?;
                let xml_path = probe_sibling_xml(scope, dir, name)?;
                let main_xml = stdx::read_gate::read_to_string(&xml_path).ok()?;
                // A sidecar that exists but cannot be read as text goes on as empty text:
                // it does not parse, so the items are recorded as unreadable, not absent.
                let predefined_xml =
                    probe_ext_child(scope, &path, bsl_conventions::ConventionalName::PredefinedXml)
                        .map(|p| {
                            stdx::read_gate::read_to_string(&p).unwrap_or_else(|error| {
                        tracing::warn!(%error, path = %p.display(), "cannot read Predefined.xml");
                        String::new()
                    })
                        });

                let mut object = build_metadata_object(
                    &main_xml,
                    predefined_xml.as_deref(),
                    &parser,
                    include_inspection,
                )?;
                if include_inspection {
                    let origin = source_origin(&xml_path);
                    if !origin.is_empty() {
                        object.read_properties.set_source_origin(&origin);
                    }
                    if object.mdo_type == MdoType::ExchangePlan {
                        let content = bsl_conventions::resolve_stored_chain_ci_in(
                            scope,
                            &path,
                            &[
                                bsl_conventions::ConventionalName::Ext.canonical(),
                                bsl_conventions::ConventionalName::ContentXml.canonical(),
                            ],
                        )
                        .and_then(|file| stdx::read_gate::read_to_string(file).ok())
                        .and_then(|xml| crate::source_content::parse_exchange_plan_content(&xml));
                        object.read_properties.exchange_plan_content_complete = content.is_some();
                        object.read_properties.exchange_plan_content = content;
                    }
                }
                Some(object)
            } else if bsl_conventions::has_extension(&path, bsl_conventions::XML_EXTENSION) {
                let file_stem = path.file_stem()?.to_str()?;

                if dir_names.contains(stdx::unicode::normalize_nfc(file_stem).as_ref()) {
                    return None;
                }

                let xml = stdx::read_gate::read_to_string(&path).ok()?;
                let mut object = build_metadata_object(&xml, None, &parser, include_inspection)?;
                if include_inspection {
                    let origin = source_origin(&path);
                    if !origin.is_empty() {
                        object.read_properties.set_source_origin(&origin);
                    }
                }
                Some(object)
            } else {
                None
            }
        })
        .collect()
}

/// Build one metadata object from its already-read composing XML texts: the main
/// `<name>.xml` plus an optional `Ext/Predefined.xml`. Pure (no filesystem access)
/// so it can back a per-MDO Salsa parse query whose reads go through the versioned
/// VFS, while the directory loaders above supply the texts from disk.
fn build_metadata_object<F>(
    main_xml: &str,
    predefined_xml: Option<&str>,
    parser: &F,
    include_inspection: bool,
) -> Option<MetadataObject>
where
    F: Fn(&str) -> Result<MetadataObject> + ?Sized,
{
    let mut mdo = parser(main_xml).ok()?;

    if let Some(predefined_xml) = predefined_xml {
        if include_inspection && mdo.mdo_type == MdoType::ChartOfAccounts {
            mdo.read_properties.predefined_accounts =
                crate::source_content::parse_predefined_accounts(predefined_xml);
        }
        match xml_parser::parse_predefined_xml(predefined_xml) {
            Some(items) => {
                mdo.predefined_items = items;
                mdo.predefined_read = true;
            }
            None => mdo.predefined_unread = true,
        }
        tracing::debug!(
            name = %mdo.name,
            count = mdo.predefined_items.len(),
            "Loaded predefined items"
        );
    }

    Some(mdo)
}

/// The XML parser for a content-parsed metadata-object kind, or `None` for kinds
/// that are not assembled into a [`MetadataObject`] from a single XML text here
/// (registers, roles, subsystems, defined types, services, and name-only "simple"
/// objects, which have their own loaders / are constructed by name).
fn metadata_object_parser(mdo_type: MdoType) -> Option<fn(&str) -> Result<MetadataObject>> {
    use xml_parser::*;
    Some(match mdo_type {
        MdoType::Catalog => parse_catalog_xml,
        MdoType::Document => parse_document_xml,
        MdoType::BusinessProcess => parse_business_process_xml,
        MdoType::Task => parse_task_xml,
        MdoType::ExchangePlan => parse_exchange_plan_xml,
        MdoType::ChartOfCharacteristicTypes => parse_chart_of_characteristic_types_xml,
        MdoType::ChartOfCalculationTypes => parse_chart_of_calculation_types_xml,
        MdoType::ChartOfAccounts => parse_chart_of_accounts_xml,
        MdoType::DataProcessor => parse_data_processor_xml,
        MdoType::Report => parse_report_xml,
        MdoType::Queue => parse_queue_xml,
        MdoType::PaletteColor => parse_palette_color_xml,
        MdoType::ExternalDataProcessor => parse_external_data_processor_xml,
        MdoType::ExternalReport => parse_external_report_xml,
        MdoType::Enum => parse_enum_xml,
        MdoType::Constant => parse_constant_xml,
        _ => return None,
    })
}

/// Parse one metadata object of `mdo_type` from its already-read composing XML
/// texts (the main `<Name>.xml` plus an optional `Ext/Predefined.xml`). This is
/// the content-parsing entry the per-MDO Salsa query calls after reading the
/// texts through the versioned VFS. Returns `None` for kinds not content-parsed
/// into a [`MetadataObject`] here (see [`metadata_object_parser`]).
pub fn parse_metadata_object_from_texts(
    mdo_type: MdoType,
    main_xml: &str,
    predefined_xml: Option<&str>,
) -> Option<MetadataObject> {
    let parser = metadata_object_parser(mdo_type)?;
    build_metadata_object(main_xml, predefined_xml, &parser, true)
}

/// Semantic counterpart of [`parse_metadata_object_from_texts`]: omits inspection-only
/// `ObjectReadProperties` (member synonyms, choice trees, fill values, property origins,
/// predefined accounts) so per-MDO queries used by type inference, SDBL lowering, and
/// diagnostics do not retain hundreds of MiB of inspection payloads.
pub fn parse_metadata_object_from_texts_semantic(
    mdo_type: MdoType,
    main_xml: &str,
    predefined_xml: Option<&str>,
) -> Option<MetadataObject> {
    match mdo_type {
        MdoType::Catalog
        | MdoType::Document
        | MdoType::BusinessProcess
        | MdoType::Task
        | MdoType::ExchangePlan
        | MdoType::ChartOfCharacteristicTypes
        | MdoType::ChartOfCalculationTypes
        | MdoType::ChartOfAccounts
        | MdoType::DataProcessor
        | MdoType::Report
        | MdoType::Queue
        | MdoType::PaletteColor
        | MdoType::ExternalDataProcessor
        | MdoType::ExternalReport => build_metadata_object(
            main_xml,
            predefined_xml,
            &|xml| xml_parser::parse_metadata_object_xml_with_options(xml, mdo_type, false),
            false,
        ),
        MdoType::Enum => build_metadata_object(
            main_xml,
            predefined_xml,
            &|xml| xml_parser::parse_enum_xml_with_options(xml, false),
            false,
        ),
        MdoType::Constant => build_metadata_object(
            main_xml,
            predefined_xml,
            &|xml| xml_parser::parse_constant_xml_with_options(xml, false),
            false,
        ),
        _ => None,
    }
}

/// One discovered metadata object's *structure*: its kind and the disk paths of
/// its composing files (the main `<Name>.xml` and an optional `Ext/Predefined.xml`),
/// without reading or parsing any content. The `name` is the file/dir stem, which
/// the designer export keeps equal to the object's `<Name>` (the same invariant the
/// directory loaders rely on when locating `<name>.xml` inside a `<name>/` dir).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredMdo {
    pub mdo_type: MdoType,
    pub name: String,
    pub main: PathBuf,
    pub predefined: Option<PathBuf>,
}

/// Designer folder names for the content-parsed MetadataObject kinds that use the
/// `<name>/` dir + sibling `<name>.xml` + optional `Ext/Predefined.xml` layout.
const METADATA_OBJECT_DIRS: &[(&str, MdoType)] = &[
    ("Catalogs", MdoType::Catalog),
    ("Documents", MdoType::Document),
    ("BusinessProcesses", MdoType::BusinessProcess),
    ("Tasks", MdoType::Task),
    ("ExchangePlans", MdoType::ExchangePlan),
    ("ChartsOfCharacteristicTypes", MdoType::ChartOfCharacteristicTypes),
    ("ChartsOfCalculationTypes", MdoType::ChartOfCalculationTypes),
    ("ChartsOfAccounts", MdoType::ChartOfAccounts),
    ("DataProcessors", MdoType::DataProcessor),
    ("Reports", MdoType::Report),
    ("Queues", MdoType::Queue),
];

/// Designer folder names for the content-parsed kinds stored as a loose
/// `<name>.xml` per object (no dir, no predefined sidecar).
const SIMPLE_XML_DIRS: &[(&str, MdoType)] = &[
    ("Enums", MdoType::Enum),
    ("Constants", MdoType::Constant),
    ("PaletteColors", MdoType::PaletteColor),
];

/// Walk one config root and list its content-parsed MetadataObject-family MDOs by
/// structure only (kind + composing-file paths), reusing the same per-kind layout
/// rules as the directory loaders without reading content. This backs the per-MDO
/// Salsa substrate: each composing file becomes a versioned VFS input, and parsing
/// happens lazily in the per-MDO query. Kinds with their own shapes (registers,
/// roles, subsystems, services, name-only objects) are out of scope here.
pub fn discover_metadata_structure(root: &Path, tree: &dyn DirTree) -> Vec<DiscoveredMdo> {
    let format = crate::source_layout::detect_root_format_in(root, tree);
    let mut out = Vec::new();
    match format {
        crate::source_layout::SourceFormat::Designer => {
            for (subdir, mdo_type) in METADATA_OBJECT_DIRS {
                discover_dir_with_predefined(
                    tree,
                    &collection_dir(tree, root, subdir),
                    *mdo_type,
                    &mut out,
                );
            }
            for (subdir, mdo_type) in SIMPLE_XML_DIRS {
                for (name, main) in loose_xml_children(tree, &collection_dir(tree, root, subdir)) {
                    out.push(DiscoveredMdo {
                        mdo_type: *mdo_type,
                        name: stdx::unicode::normalize_nfc(&name).into_owned(),
                        main,
                        predefined: None,
                    });
                }
            }
        }
        crate::source_layout::SourceFormat::Edt => {
            for (subdir, mdo_type) in METADATA_OBJECT_DIRS.iter().chain(SIMPLE_XML_DIRS.iter()) {
                for (name, main) in edt_mdo_children(tree, &collection_dir(tree, root, subdir)) {
                    out.push(DiscoveredMdo {
                        mdo_type: *mdo_type,
                        name: stdx::unicode::normalize_nfc(&name).into_owned(),
                        main,
                        predefined: None,
                    });
                }
            }
        }
    }
    // `read_dir` yields entries in an unspecified order, so sort to a stable key:
    // a structure listing built from this must compare equal across calls when the
    // filesystem is unchanged, otherwise every watch event would needlessly re-set
    // the listing input.
    out.sort_by(|a, b| {
        (a.mdo_type as u32, a.name.fold_lower(), &a.main).cmp(&(
            b.mdo_type as u32,
            b.name.fold_lower(),
            &b.main,
        ))
    });
    out
}

fn discover_dir_with_predefined(
    tree: &dyn DirTree,
    dir: &Path,
    mdo_type: MdoType,
    out: &mut Vec<DiscoveredMdo>,
) {
    let entries = tree.entries(dir);

    let dir_names: std::collections::HashSet<String> = entries
        .iter()
        .filter(|entry| entry.is_dir())
        .filter_map(|entry| {
            entry.path.file_name()?.to_str().map(|s| stdx::unicode::normalize_nfc(s).into_owned())
        })
        .collect();

    for entry in &entries {
        let path = &entry.path;
        if entry.is_dir() {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            let Some(main) = bsl_conventions::find_listed_child_stem_exact(
                dir,
                entries.iter().filter_map(|entry| entry.path.file_name()),
                name,
                bsl_conventions::XML_EXTENSION,
            ) else {
                continue;
            };
            let predefined =
                probe_ext_child(tree, path, bsl_conventions::ConventionalName::PredefinedXml);
            out.push(DiscoveredMdo {
                mdo_type,
                name: stdx::unicode::normalize_nfc(name).into_owned(),
                main,
                predefined,
            });
        } else if bsl_conventions::has_extension(path, bsl_conventions::XML_EXTENSION) {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { continue };
            let nfc_stem = stdx::unicode::normalize_nfc(stem);
            if dir_names.contains(nfc_stem.as_ref()) {
                continue;
            }
            out.push(DiscoveredMdo {
                mdo_type,
                name: nfc_stem.into_owned(),
                main: path.clone(),
                predefined: None,
            });
        }
    }
}

/// The `<name>.xml` files directly under a collection directory, each with its
/// raw on-disk stem. Callers that emit logical names normalize to NFC while
/// keeping the raw stem for companion-directory lookup and exclusion checks.
fn loose_xml_children(tree: &dyn DirTree, dir: &Path) -> Vec<(String, PathBuf)> {
    tree.entries(dir)
        .into_iter()
        .filter(|entry| {
            entry.is_file()
                && bsl_conventions::has_extension(&entry.path, bsl_conventions::XML_EXTENSION)
        })
        .filter_map(|entry| {
            let name = entry.path.file_stem()?.to_str()?.to_string();
            Some((name, entry.path))
        })
        .collect()
}

/// Find `<name>.mdo` inside `obj_dir` preserving the actual on-disk filename casing
/// (required on case-insensitive filesystems so `RealFs` and `PathSetTree` agree).
fn find_stored_mdo_file(tree: &dyn DirTree, obj_dir: &Path, name: &str) -> Option<PathBuf> {
    let names = tree.child_names(obj_dir);
    let path = bsl_conventions::find_listed_child_stem_exact(
        obj_dir,
        names.iter().map(std::ffi::OsString::as_os_str),
        name,
        bsl_conventions::MDO_EXTENSION,
    )?;
    (tree.kind_of(&path) == Some(bsl_conventions::EntryKind::File)).then_some(path)
}

/// The `<name>/<name>.mdo` entries under an EDT collection directory, carrying
/// each object's raw on-disk directory name alongside the stored `.mdo` path.
fn edt_mdo_children(tree: &dyn DirTree, dir: &Path) -> Vec<(String, PathBuf)> {
    tree.entries(dir)
        .into_iter()
        .filter(|entry| entry.is_dir())
        .filter_map(|entry| {
            let raw_name = entry.path.file_name()?.to_str()?;
            let main = find_stored_mdo_file(tree, &entry.path, raw_name)?;
            Some((raw_name.to_string(), main))
        })
        .collect()
}

fn collection_items(
    format: crate::source_layout::SourceFormat,
    tree: &dyn DirTree,
    dir: &Path,
) -> Vec<(String, PathBuf)> {
    match format {
        crate::source_layout::SourceFormat::Designer => loose_xml_children(tree, dir),
        crate::source_layout::SourceFormat::Edt => edt_mdo_children(tree, dir),
    }
}

fn probe_module_body(
    format: crate::source_layout::SourceFormat,
    tree: &dyn DirTree,
    obj_dir: &Path,
) -> Option<PathBuf> {
    match format {
        crate::source_layout::SourceFormat::Designer => {
            probe_ext_child(tree, obj_dir, bsl_conventions::ConventionalName::Module)
        }
        crate::source_layout::SourceFormat::Edt => bsl_conventions::find_stored_child_ci_in(
            tree,
            obj_dir,
            bsl_conventions::ConventionalName::Module.canonical(),
        )
        .filter(|p| tree.kind_of(p) == Some(bsl_conventions::EntryKind::File)),
    }
}

/// Designer folder names for the register kinds, each stored as a loose
/// `<name>.xml` (no dir, no predefined) like enums/constants.
const REGISTER_DIRS: &[(&str, MdoType)] = &[
    ("InformationRegisters", MdoType::InformationRegister),
    ("AccumulationRegisters", MdoType::AccumulationRegister),
    ("AccountingRegisters", MdoType::AccountingRegister),
    ("CalculationRegisters", MdoType::CalculationRegister),
];

/// Walk one config root and list its registers by structure only (kind + main XML
/// path), the register counterpart of [`discover_metadata_structure`]. Registers
/// are a separate type (`Register`, not `MetadataObject`) parsed by
/// [`parse_register_from_text`], so they get their own discovery + parse query
/// while sharing the per-config-root structure listing and `config_index`.
pub fn discover_register_structure(root: &Path, tree: &dyn DirTree) -> Vec<DiscoveredMdo> {
    let format = crate::source_layout::detect_root_format_in(root, tree);
    let mut out = Vec::new();
    for (subdir, mdo_type) in REGISTER_DIRS {
        for (name, main) in collection_items(format, tree, &collection_dir(tree, root, subdir)) {
            out.push(DiscoveredMdo {
                mdo_type: *mdo_type,
                name: stdx::unicode::normalize_nfc(&name).into_owned(),
                main,
                predefined: None,
            });
        }
    }
    out.sort_by(|a, b| {
        (a.mdo_type as u32, a.name.fold_lower(), &a.main).cmp(&(
            b.mdo_type as u32,
            b.name.fold_lower(),
            &b.main,
        ))
    });
    out
}

/// The XML parser for a register kind, or `None` for non-register kinds.
fn register_parser(mdo_type: MdoType) -> Option<fn(&str) -> Result<crate::register::Register>> {
    use xml_parser::*;
    Some(match mdo_type {
        MdoType::InformationRegister => parse_information_register_xml,
        MdoType::AccumulationRegister => parse_accumulation_register_xml,
        MdoType::AccountingRegister => parse_accounting_register_xml,
        MdoType::CalculationRegister => parse_calculation_register_xml,
        _ => return None,
    })
}

/// Parse one register of `mdo_type` from its main XML text. The register
/// counterpart of [`parse_metadata_object_from_texts`]; the per-register Salsa
/// query calls it after reading the text through the versioned VFS. Returns `None`
/// for non-register kinds.
pub fn parse_register_from_text(
    mdo_type: MdoType,
    main_xml: &str,
) -> Option<crate::register::Register> {
    register_parser(mdo_type)?(main_xml).ok()
}

/// Semantic counterpart of [`parse_register_from_text`]: keeps the scalar `write_mode`
/// needed by [`Register::recorder_subordination`] while omitting inspection-only
/// `ObjectReadProperties` (member synonyms, choice trees, fill values, property origins).
pub fn parse_register_from_text_semantic(
    mdo_type: MdoType,
    main_xml: &str,
) -> Option<crate::register::Register> {
    if !mdo_type.is_register() {
        return None;
    }
    xml_parser::parse_register_xml_with_options(main_xml, mdo_type, false).ok()
}

/// One discovered defined type in a config root's *structure* listing: its name
/// and the main XML path. Defined types are global (keyed by name, no `MdoType`,
/// no predefined sidecar), so they get a dedicated discovery struct rather than
/// riding [`DiscoveredMdo`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredDefinedType {
    pub name: String,
    pub main: PathBuf,
}

/// One discovered event subscription in a config root's *structure* listing: its
/// name and the main XML path. Event subscriptions are flat loose XML files under
/// `EventSubscriptions/`, so they get a dedicated one-file discovery struct rather
/// than riding [`DiscoveredMdo`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredEventSubscription {
    pub name: String,
    pub main: PathBuf,
}

/// One discovered scheduled job in a config root's *structure* listing: its name
/// and its main XML path. Scheduled jobs are stored as loose `<name>.xml` files under
/// `ScheduledJobs/`, so they get their own discovery + parse query while sharing the
/// per-config-root structure listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredScheduledJob {
    pub name: String,
    pub main: PathBuf,
}

/// One discovered role in a config root's *structure* listing: its name, main XML
/// path, and optional `Ext/Rights.xml` sidecar. Roles are stored as loose
/// `Roles/<name>.xml` files, with the rights sidecar under a same-named directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredRole {
    pub name: String,
    pub main: PathBuf,
    pub rights: Option<PathBuf>,
}

/// Walk one config root and list its defined types by structure only (name + main
/// XML path), the defined-type counterpart of [`discover_register_structure`].
/// Defined types are stored as loose `<name>.xml` under `DefinedTypes/` and parsed
/// by [`parse_defined_type_from_text`], so they get their own discovery + parse
/// query while sharing the per-config-root structure listing.
pub fn discover_defined_type_structure(
    root: &Path,
    tree: &dyn DirTree,
) -> Vec<DiscoveredDefinedType> {
    let format = crate::source_layout::detect_root_format_in(root, tree);
    let dir = collection_dir(tree, root, "DefinedTypes");
    let mut out: Vec<DiscoveredDefinedType> = collection_items(format, tree, &dir)
        .into_iter()
        .map(|(name, main)| DiscoveredDefinedType {
            name: stdx::unicode::normalize_nfc(&name).into_owned(),
            main,
        })
        .collect();
    // Stable order so a structure listing built from this compares equal across
    // watch events on an unchanged filesystem (see `discover_metadata_structure`).
    out.sort_by(|a, b| (a.name.fold_lower(), &a.main).cmp(&(b.name.fold_lower(), &b.main)));
    out
}

/// Walk one config root and list its event subscriptions by structure only (name +
/// main XML path), the event-subscription counterpart of
/// [`discover_defined_type_structure`].
pub fn discover_event_subscription_structure(
    root: &Path,
    tree: &dyn DirTree,
) -> Vec<DiscoveredEventSubscription> {
    let format = crate::source_layout::detect_root_format_in(root, tree);
    let dir = collection_dir(tree, root, "EventSubscriptions");
    let mut out: Vec<DiscoveredEventSubscription> = collection_items(format, tree, &dir)
        .into_iter()
        .map(|(name, main)| DiscoveredEventSubscription {
            name: stdx::unicode::normalize_nfc(&name).into_owned(),
            main,
        })
        .collect();
    out.sort_by(|a, b| (a.name.fold_lower(), &a.main).cmp(&(b.name.fold_lower(), &b.main)));
    out
}

/// Walk one config root and list its scheduled jobs by structure only (name + main
/// XML path), the scheduled-job counterpart of
/// [`discover_event_subscription_structure`].
pub fn discover_scheduled_job_structure(
    root: &Path,
    tree: &dyn DirTree,
) -> Vec<DiscoveredScheduledJob> {
    let format = crate::source_layout::detect_root_format_in(root, tree);
    let dir = collection_dir(tree, root, "ScheduledJobs");
    let mut out: Vec<DiscoveredScheduledJob> = collection_items(format, tree, &dir)
        .into_iter()
        .map(|(name, main)| DiscoveredScheduledJob {
            name: stdx::unicode::normalize_nfc(&name).into_owned(),
            main,
        })
        .collect();
    out.sort_by(|a, b| (a.name.fold_lower(), &a.main).cmp(&(b.name.fold_lower(), &b.main)));
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredReadObject {
    pub kind: crate::read_object::ReadObjectKind,
    pub name: String,
    pub main: PathBuf,
}

pub fn discover_read_object_structure(
    root: &Path,
    tree: &dyn DirTree,
) -> Vec<DiscoveredReadObject> {
    let format = crate::source_layout::detect_root_format_in(root, tree);
    let mut objects = Vec::new();
    for dir_os in tree.child_names(root) {
        let Some(dir_name) = dir_os.to_str() else {
            continue;
        };
        let Some(kind) = crate::read_object::ReadObjectKind::parse(dir_name) else {
            continue;
        };
        let dir_path = root.join(&dir_os);
        if tree.kind_of(&dir_path) != Some(bsl_conventions::EntryKind::Dir) {
            continue;
        }
        objects.extend(collection_items(format, tree, &dir_path).into_iter().map(
            |(name, main)| DiscoveredReadObject {
                kind,
                name: stdx::unicode::normalize_nfc(&name).into_owned(),
                main,
            },
        ));
    }
    objects.sort_by(|a, b| a.main.cmp(&b.main));
    objects.dedup_by(|a, b| a.main == b.main);
    objects
}

fn is_nested_designer_collection_dir(name: &str) -> bool {
    name.eq_ignore_ascii_case("Tables")
        || stdx::case::eq_ignore_case(name, "Таблицы")
        || name.eq_ignore_ascii_case("Cubes")
        || stdx::case::eq_ignore_case(name, "Кубы")
        || name.eq_ignore_ascii_case("DimensionTables")
        || stdx::case::eq_ignore_case(name, "ТаблицыИзмерений")
}

fn collect_designer_object_commands(
    object_dir: &Path,
    tree: &dyn DirTree,
    files: &mut Vec<PathBuf>,
) {
    for child_os in tree.child_names(object_dir) {
        let Some(child_name) = child_os.to_str() else {
            continue;
        };
        let child_path = object_dir.join(&child_os);
        if child_name.eq_ignore_ascii_case(bsl_conventions::ConventionalName::Commands.canonical())
            || stdx::case::eq_ignore_case(child_name, "Команды")
        {
            if tree.kind_of(&child_path) != Some(bsl_conventions::EntryKind::Dir) {
                continue;
            }
            for entry in tree.entries(&child_path) {
                if entry.kind == bsl_conventions::EntryKind::File
                    && bsl_conventions::has_extension(&entry.path, bsl_conventions::XML_EXTENSION)
                {
                    files.push(entry.path);
                }
            }
        } else if is_nested_designer_collection_dir(child_name)
            && tree.kind_of(&child_path) == Some(bsl_conventions::EntryKind::Dir)
        {
            for nested in tree
                .entries(&child_path)
                .into_iter()
                .filter(|e| e.kind == bsl_conventions::EntryKind::Dir)
            {
                collect_designer_object_commands(&nested.path, tree, files);
            }
        }
    }
}

/// Designer collections no listing reads, enrolled because a rename needs the whole dump.
const RENAME_ONLY_COLLECTIONS: &[&str] = &["Languages", "SessionParameters"];

/// Main discovery (`discover_metadata_structure` / `discover_register_structure`) only walks
/// English collection directories; Russian-named directories (e.g. `Справочники`) and non-`MdoType`
/// or external collections must be enrolled by `discover_read_metadata_files`.
fn is_enrolled_by_main_discovery(dir_name: &str) -> bool {
    dir_name.is_ascii()
        && (dir_name.eq_ignore_ascii_case("EventSubscriptions")
            || crate::module_path::collection_directory(dir_name).is_some_and(|mdo| {
                !matches!(
                    mdo,
                    MdoType::ExternalDataSource
                        | MdoType::ExternalDataProcessor
                        | MdoType::ExternalReport
                )
            }))
}

/// Additional read-only metadata inputs stored in the same versioned source root.
pub fn discover_read_metadata_files(root: &Path, tree: &dyn DirTree) -> Vec<PathBuf> {
    let format = crate::source_layout::detect_root_format_in(root, tree);
    let mut files: Vec<_> =
        discover_read_object_structure(root, tree).into_iter().map(|value| value.main).collect();
    if format == crate::source_layout::SourceFormat::Designer {
        let directory = collection_dir(tree, root, "ExchangePlans");
        let ep_dirs = ChildDirIndex::from_dir(tree, &directory);
        for (name, _) in loose_xml_children(tree, &directory) {
            let ep_dir = ep_dirs.resolve(&directory, &name);
            if let Some(file) = bsl_conventions::resolve_stored_chain_ci_in(
                tree,
                &ep_dir,
                &[
                    bsl_conventions::ConventionalName::Ext.canonical(),
                    bsl_conventions::ConventionalName::ContentXml.canonical(),
                ],
            ) {
                files.push(file);
            }
        }
        for collection in RENAME_ONLY_COLLECTIONS {
            let directory = collection_dir(tree, root, collection);
            files.extend(loose_xml_children(tree, &directory).into_iter().map(|(_, file)| file));
        }
        files.extend(
            bsl_conventions::find_stored_child_ci_in(
                tree,
                root,
                bsl_conventions::ConventionalName::ConfigDumpInfoXml.canonical(),
            )
            .filter(|file| tree.kind_of(file) == Some(bsl_conventions::EntryKind::File)),
        );
    }
    files.extend(crate::inspection_sources::discover(root, tree));
    match format {
        crate::source_layout::SourceFormat::Designer => {
            for dir_os in tree.child_names(root) {
                let Some(dir_name) = dir_os.to_str() else {
                    continue;
                };
                if !crate::inspection_sources::is_owner_collection_dir(dir_name) {
                    continue;
                }
                let dir_path = root.join(&dir_os);
                if tree.kind_of(&dir_path) != Some(bsl_conventions::EntryKind::Dir) {
                    continue;
                }
                if !is_enrolled_by_main_discovery(dir_name) {
                    files.extend(
                        loose_xml_children(tree, &dir_path).into_iter().map(|(_, file)| file),
                    );
                }
                for object in tree
                    .entries(&dir_path)
                    .into_iter()
                    .filter(|e| e.kind == bsl_conventions::EntryKind::Dir)
                {
                    collect_designer_object_commands(&object.path, tree, &mut files);
                }
            }
            let mut command_owners = vec![root.to_path_buf()];
            command_owners.extend(
                discover_subsystem_structure(root, tree)
                    .into_iter()
                    .map(|subsystem| subsystem.main.with_extension("")),
            );
            for owner in command_owners {
                if let Some(file) = bsl_conventions::resolve_stored_chain_ci_in(
                    tree,
                    &owner,
                    &[
                        bsl_conventions::ConventionalName::Ext.canonical(),
                        bsl_conventions::ConventionalName::CommandInterfaceXml.canonical(),
                    ],
                ) {
                    files.push(file);
                }
            }
        }
        crate::source_layout::SourceFormat::Edt => {
            // Enroll EDT owner `<Object>/<Object>.mdo` for collections that can hold inline
            // `<forms>`/`<commands>` but are not already enrolled by `discover_metadata_structure`
            // or `discover_register_structure` (e.g. `DocumentJournals`, `ExternalDataSources`,
            // `FilterCriteria`, `SettingsStorages`).
            for dir_os in tree.child_names(root) {
                let Some(dir_name) = dir_os.to_str() else {
                    continue;
                };
                if !crate::inspection_sources::is_owner_collection_dir(dir_name) {
                    continue;
                }
                if is_enrolled_by_main_discovery(dir_name) {
                    continue;
                }
                let dir_path = root.join(&dir_os);
                if tree.kind_of(&dir_path) != Some(bsl_conventions::EntryKind::Dir) {
                    continue;
                }
                for (_, mdo_path) in edt_mdo_children(tree, &dir_path) {
                    files.push(mdo_path);
                }
            }
            if let Some(file) = bsl_conventions::resolve_stored_chain_ci_in(
                tree,
                root,
                &[
                    bsl_conventions::ConventionalName::Configuration.canonical(),
                    bsl_conventions::ConventionalName::CommandInterfaceCmi.canonical(),
                ],
            )
            .filter(|p| tree.kind_of(p) == Some(bsl_conventions::EntryKind::File))
            {
                files.push(file);
            }
            for subsystem in discover_subsystem_structure(root, tree) {
                if let Some(dir) = subsystem.main.parent() {
                    if let Some(file) = bsl_conventions::find_stored_child_ci_in(
                        tree,
                        dir,
                        bsl_conventions::ConventionalName::CommandInterfaceCmi.canonical(),
                    )
                    .filter(|p| tree.kind_of(p) == Some(bsl_conventions::EntryKind::File))
                    {
                        files.push(file);
                    }
                }
            }
        }
    }
    files.sort();
    files.dedup();
    files
}

pub fn is_read_metadata_file(root: &Path, path: &Path) -> bool {
    if crate::inspection_sources::is_input(root, path) {
        return true;
    }
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let Some(parts) = relative.iter().map(|part| part.to_str()).collect::<Option<Vec<_>>>() else {
        return false;
    };
    if let [owners @ .., ext, file] = parts.as_slice() {
        if ext.eq_ignore_ascii_case(bsl_conventions::ConventionalName::Ext.canonical())
            && file.eq_ignore_ascii_case(
                bsl_conventions::ConventionalName::CommandInterfaceXml.canonical(),
            )
            && owners.len() % 2 == 0
            && owners
                .as_chunks::<2>()
                .0
                .iter()
                .all(|pair| pair[0].eq_ignore_ascii_case("Subsystems"))
        {
            return true;
        }
    }
    // EDT `Configuration/CommandInterface.cmi` or `Subsystems/.../CommandInterface.cmi`.
    if let [owners @ .., file] = parts.as_slice() {
        if file.eq_ignore_ascii_case(
            bsl_conventions::ConventionalName::CommandInterfaceCmi.canonical(),
        ) && (matches!(
            owners,
            [dir] if bsl_conventions::conventional_of(dir)
                == Some(bsl_conventions::ConventionalName::Configuration)
        ) || (!owners.is_empty()
            && owners.len() % 2 == 0
            && owners
                .as_chunks::<2>()
                .0
                .iter()
                .all(|pair| pair[0].eq_ignore_ascii_case("Subsystems"))))
        {
            return true;
        }
    }
    match parts.as_slice() {
        [file] => {
            bsl_conventions::conventional_of(file)
                == Some(bsl_conventions::ConventionalName::ConfigDumpInfoXml)
        }
        [collection, file] => {
            (crate::read_object::ReadObjectKind::parse(collection).is_some()
                || RENAME_ONLY_COLLECTIONS.iter().any(|c| c.eq_ignore_ascii_case(collection))
                || (crate::inspection_sources::is_owner_collection_dir(collection)
                    && !is_enrolled_by_main_discovery(collection)))
                && bsl_conventions::has_extension(Path::new(file), bsl_conventions::XML_EXTENSION)
        }
        [collection, name, file] => {
            (crate::read_object::ReadObjectKind::parse(collection).is_some()
                || crate::inspection_sources::is_owner_collection_dir(collection))
                && bsl_conventions::has_extension(Path::new(file), bsl_conventions::MDO_EXTENSION)
                && Path::new(file).file_stem().and_then(|s| s.to_str()) == Some(*name)
        }
        [collection, _, ext, file]
            if collection.eq_ignore_ascii_case("ExchangePlans")
                && ext.eq_ignore_ascii_case(bsl_conventions::ConventionalName::Ext.canonical())
                && file.eq_ignore_ascii_case(
                    bsl_conventions::ConventionalName::ContentXml.canonical(),
                ) =>
        {
            true
        }
        [collection, _, rest @ ..]
            if crate::inspection_sources::is_owner_collection_dir(collection) =>
        {
            let mut cur = rest;
            while let [nested_col, _, after @ ..] = cur {
                if is_nested_designer_collection_dir(nested_col) {
                    cur = after;
                } else {
                    break;
                }
            }
            matches!(
                cur,
                [commands, file]
                    if (commands
                        .eq_ignore_ascii_case(bsl_conventions::ConventionalName::Commands.canonical())
                        || stdx::case::eq_ignore_case(commands, "Команды"))
                        && bsl_conventions::has_extension(
                            Path::new(file),
                            bsl_conventions::XML_EXTENSION,
                        )
            )
        }
        _ => false,
    }
}

pub fn discover_subsystem_structure(root: &Path, tree: &dyn DirTree) -> Vec<DiscoveredSubsystem> {
    let format = crate::source_layout::detect_root_format_in(root, tree);
    let mut out = Vec::new();
    match format {
        crate::source_layout::SourceFormat::Designer => {
            collect_subsystem_structure(tree, &collection_dir(tree, root, "Subsystems"), &mut out);
        }
        crate::source_layout::SourceFormat::Edt => {
            collect_edt_subsystem_structure(
                tree,
                &collection_dir(tree, root, "Subsystems"),
                &mut out,
            );
        }
    }
    out.sort_by(|a, b| (a.name.fold_lower(), &a.main).cmp(&(b.name.fold_lower(), &b.main)));
    out
}

fn collect_edt_subsystem_structure(
    tree: &dyn DirTree,
    dir: &Path,
    out: &mut Vec<DiscoveredSubsystem>,
) {
    let mut stack = vec![dir.to_path_buf()];
    let mut visited = std::collections::HashSet::new();
    while let Some(dir) = stack.pop() {
        let canonical = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if !visited.insert(canonical) {
            continue;
        }
        for entry in tree.entries(&dir) {
            if entry.kind != bsl_conventions::EntryKind::Dir {
                continue;
            }
            let path = entry.path;
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else { continue };
            if let Some(mdo) = find_stored_mdo_file(tree, &path, name) {
                out.push(DiscoveredSubsystem {
                    name: stdx::unicode::normalize_nfc(name).into_owned(),
                    main: mdo,
                });
            }
            let nested = collection_dir(tree, &path, "Subsystems");
            if tree.kind_of(&nested) == Some(bsl_conventions::EntryKind::Dir) {
                stack.push(nested);
            }
        }
    }
}

fn collect_subsystem_structure(tree: &dyn DirTree, dir: &Path, out: &mut Vec<DiscoveredSubsystem>) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in tree.entries(&dir) {
            let path = entry.path;
            if entry.kind == bsl_conventions::EntryKind::File
                && bsl_conventions::has_extension(&path, bsl_conventions::XML_EXTENSION)
            {
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { continue };
                out.push(DiscoveredSubsystem {
                    name: stdx::unicode::normalize_nfc(stem).into_owned(),
                    main: path,
                });
            } else if entry.kind == bsl_conventions::EntryKind::Dir {
                stack.push(collection_dir(tree, &path, "Subsystems"));
            }
        }
    }
}

/// One discovered common module in a config root's *structure* listing: its name,
/// its metadata XML path, and the path of its `Ext/Module.bsl` if present. Common
/// modules carry only metadata (flags + name), so they get a dedicated discovery
/// struct rather than riding [`DiscoveredMdo`]; `module_file` backs a reverse
/// "which common module owns this `.bsl`" lookup that the metadata-XML identity
/// alone cannot answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredCommonModule {
    pub name: String,
    pub main: PathBuf,
    pub module_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSubsystem {
    pub name: String,
    pub main: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredHTTPService {
    pub name: String,
    pub main: PathBuf,
    pub module_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredWebService {
    pub name: String,
    pub main: PathBuf,
    pub module_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredIntegrationService {
    pub name: String,
    pub main: PathBuf,
    pub module_file: Option<PathBuf>,
}

/// Walk one config root and list its common modules by structure only (name + main
/// XML path + `Ext/Module.bsl` path). Common modules use the `<name>/` dir + sibling
/// `<name>.xml` layout (the module source lives at `<name>/Ext/Module.bsl`), parsed
/// by [`parse_common_module_from_text`], so they get their own discovery + parse
/// query while sharing the per-config-root structure listing.
///
/// The XML names the module, exactly as it does for the services below; the
/// directory only accompanies a body. Keying on the directory instead would lose
/// a protected module — whose directory holds nothing a scan collects — to any
/// tree source that knows files rather than directories.
pub fn discover_common_module_structure(
    root: &Path,
    tree: &dyn DirTree,
) -> Vec<DiscoveredCommonModule> {
    let format = crate::source_layout::detect_root_format_in(root, tree);
    let dir = collection_dir(tree, root, "CommonModules");
    let child_dirs = ChildDirIndex::from_dir(tree, &dir);
    let mut out: Vec<DiscoveredCommonModule> = collection_items(format, tree, &dir)
        .into_iter()
        .filter_map(|(raw_name, main)| {
            if tree.is_excluded(&dir.join(&raw_name)) {
                return None;
            }
            let obj_dir = child_dirs.resolve(&dir, &raw_name);
            if tree.is_excluded(&obj_dir) {
                return None;
            }
            let module_file = probe_module_body(format, tree, &obj_dir);
            let name = stdx::unicode::normalize_nfc(&raw_name).into_owned();
            Some(DiscoveredCommonModule { name, main, module_file })
        })
        .collect();
    // Stable order so a structure listing built from this compares equal across
    // watch events on an unchanged filesystem (see `discover_metadata_structure`).
    out.sort_by(|a, b| (a.name.fold_lower(), &a.main).cmp(&(b.name.fold_lower(), &b.main)));
    out
}

pub fn discover_http_service_structure(
    root: &Path,
    tree: &dyn DirTree,
) -> Vec<DiscoveredHTTPService> {
    let format = crate::source_layout::detect_root_format_in(root, tree);
    let dir = collection_dir(tree, root, "HTTPServices");
    let child_dirs = ChildDirIndex::from_dir(tree, &dir);
    let mut out: Vec<DiscoveredHTTPService> = collection_items(format, tree, &dir)
        .into_iter()
        .map(|(raw_name, main)| {
            let obj_dir = child_dirs.resolve(&dir, &raw_name);
            let module_file = probe_module_body(format, tree, &obj_dir);
            let name = stdx::unicode::normalize_nfc(&raw_name).into_owned();
            DiscoveredHTTPService { name, main, module_file }
        })
        .collect();

    out.sort_by(|a, b| (a.name.fold_lower(), &a.main).cmp(&(b.name.fold_lower(), &b.main)));
    out
}

pub fn discover_web_service_structure(
    root: &Path,
    tree: &dyn DirTree,
) -> Vec<DiscoveredWebService> {
    let format = crate::source_layout::detect_root_format_in(root, tree);
    let dir = collection_dir(tree, root, "WebServices");
    let child_dirs = ChildDirIndex::from_dir(tree, &dir);
    let mut out: Vec<DiscoveredWebService> = collection_items(format, tree, &dir)
        .into_iter()
        .map(|(raw_name, main)| {
            let obj_dir = child_dirs.resolve(&dir, &raw_name);
            let module_file = probe_module_body(format, tree, &obj_dir);
            let name = stdx::unicode::normalize_nfc(&raw_name).into_owned();
            DiscoveredWebService { name, main, module_file }
        })
        .collect();

    out.sort_by(|a, b| (a.name.fold_lower(), &a.main).cmp(&(b.name.fold_lower(), &b.main)));
    out
}

pub fn discover_integration_service_structure(
    root: &Path,
    tree: &dyn DirTree,
) -> Vec<DiscoveredIntegrationService> {
    let format = crate::source_layout::detect_root_format_in(root, tree);
    let dir = collection_dir(tree, root, "IntegrationServices");
    let child_dirs = ChildDirIndex::from_dir(tree, &dir);
    let mut out: Vec<DiscoveredIntegrationService> = collection_items(format, tree, &dir)
        .into_iter()
        .map(|(raw_name, main)| {
            let obj_dir = child_dirs.resolve(&dir, &raw_name);
            let module_file = probe_module_body(format, tree, &obj_dir);
            let name = stdx::unicode::normalize_nfc(&raw_name).into_owned();
            DiscoveredIntegrationService { name, main, module_file }
        })
        .collect();

    out.sort_by(|a, b| (a.name.fold_lower(), &a.main).cmp(&(b.name.fold_lower(), &b.main)));
    out
}

/// Parse one common module from its main XML text. The common-module counterpart of
/// [`parse_defined_type_from_text`]; the per-common-module Salsa query calls it after
/// reading the text through the versioned VFS. Only metadata (flags + name) is read;
/// the module body is resolved separately through the symbol tree.
/// Parse one common attribute from its main XML text. `None` when the text is not a readable
/// common attribute; callers treat that as an attribute of unknown name and composition.
pub fn parse_common_attribute_from_text(
    main_xml: &str,
) -> Option<crate::common_attribute::CommonAttribute> {
    match xml_parser::parse_common_attribute_xml(main_xml) {
        Ok(attribute) => Some(attribute),
        Err(error) => {
            tracing::warn!(%error, "common attribute XML does not parse");
            None
        }
    }
}

/// One discovered common attribute in a config root's *structure* listing: its name (file
/// stem) and main XML path. Common attributes are flat loose XML under `CommonAttributes/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredCommonAttribute {
    pub name: String,
    pub main: PathBuf,
}

/// Walk one config root and list its common attributes by structure only, the
/// common-attribute counterpart of [`discover_event_subscription_structure`].
pub fn discover_common_attribute_structure(
    root: &Path,
    tree: &dyn DirTree,
) -> Vec<DiscoveredCommonAttribute> {
    let format = crate::source_layout::detect_root_format_in(root, tree);
    let dir = collection_dir(tree, root, "CommonAttributes");
    let mut out: Vec<DiscoveredCommonAttribute> = collection_items(format, tree, &dir)
        .into_iter()
        .map(|(name, main)| DiscoveredCommonAttribute {
            name: stdx::unicode::normalize_nfc(&name).into_owned(),
            main,
        })
        .collect();
    out.sort_by(|a, b| (a.name.fold_lower(), &a.main).cmp(&(b.name.fold_lower(), &b.main)));
    out
}

/// Names of the document journals one config root declares, from the `DocumentJournals/`
/// collection alone. Only the NAME of a journal is known to the analyzer: it decides whether a
/// query source `ЖурналДокументов.<Имя>` exists, and nothing about the journal's columns.
pub fn discover_document_journal_structure(root: &Path, tree: &dyn DirTree) -> Vec<String> {
    let format = crate::source_layout::detect_root_format_in(root, tree);
    let dir = collection_dir(tree, root, "DocumentJournals");
    let mut names: Vec<String> = collection_items(format, tree, &dir)
        .into_iter()
        .map(|(name, _)| stdx::unicode::normalize_nfc(&name).into_owned())
        .collect();
    names.sort_by(|a, b| (a.fold_lower(), a.as_str()).cmp(&(b.fold_lower(), b.as_str())));
    let mut unique: Vec<String> = Vec::with_capacity(names.len());
    for name in names {
        if !unique.iter().any(|known| eq_ignore_case(known, &name)) {
            unique.push(name);
        }
    }
    unique
}

pub fn parse_common_module_from_text(main_xml: &str) -> Option<crate::common_module::CommonModule> {
    xml_parser::parse_common_module_xml(main_xml).ok()
}

/// Parse one defined type from its main XML text. The defined-type counterpart of
/// [`parse_register_from_text`]; the per-defined-type Salsa query calls it after
/// reading the text through the versioned VFS.
pub fn parse_defined_type_from_text(main_xml: &str) -> Option<crate::defined_type::DefinedType> {
    xml_parser::parse_defined_type_xml(main_xml).ok()
}

/// Parse one event subscription from its main XML text. The event-subscription
/// counterpart of [`parse_defined_type_from_text`]; the per-event-subscription Salsa
/// query calls it after reading the text through the versioned VFS.
pub fn parse_event_subscription_from_text(
    main_xml: &str,
) -> Option<crate::event_subscription::EventSubscription> {
    xml_parser::parse_event_subscription_xml(main_xml).ok()
}

/// Parse one scheduled job from its main XML text. The scheduled-job counterpart of
/// [`parse_event_subscription_from_text`]; the per-scheduled-job Salsa query calls it
/// after reading the text through the versioned VFS.
pub fn parse_scheduled_job_from_text(main_xml: &str) -> Option<crate::scheduled_job::ScheduledJob> {
    xml_parser::parse_scheduled_job_xml(main_xml).ok()
}

pub fn parse_subsystem_from_text(main_xml: &str) -> Option<crate::subsystem::Subsystem> {
    xml_parser::parse_subsystem_xml(main_xml).ok()
}

pub fn parse_http_service_from_text(
    main_xml: &str,
    name: &str,
) -> Option<crate::http_service::HTTPService> {
    xml_parser::parse_http_service_xml(main_xml, name).ok()
}

pub fn parse_web_service_from_text(
    main_xml: &str,
    name: &str,
) -> Option<crate::web_service::WebService> {
    xml_parser::parse_web_service_xml(main_xml, name).ok()
}

pub fn parse_integration_service_from_text(
    main_xml: &str,
    name: &str,
) -> Option<crate::integration_service::IntegrationService> {
    xml_parser::parse_integration_service_xml(main_xml, name).ok()
}

/// Parse one role from its main XML text plus an optional rights XML text. The role
/// counterpart of [`parse_scheduled_job_from_text`]; the per-role Salsa query calls it
/// after reading the main `<name>.xml` and optional `Ext/Rights.xml` through the
/// versioned VFS.
pub fn parse_role_from_texts(
    main_xml: &str,
    rights_xml: Option<&str>,
) -> Option<crate::role::Role> {
    let role = xml_parser::parse_role_xml(main_xml).ok()?;

    match rights_xml.and_then(|rights_xml| xml_parser::parse_rights_xml(rights_xml).ok()) {
        Some(rights_data) => {
            Some(crate::role::Role::with_data(*role.uuid(), role.name().to_string(), rights_data))
        }
        None => Some(role),
    }
}

/// Walk one config root and list its roles by structure only (name + main XML path +
/// optional rights sidecar), the role counterpart of
/// [`discover_scheduled_job_structure`]. Roles are stored as loose `Roles/<name>.xml`
/// files, with optional rights under `Roles/<name>/Ext/Rights.xml`.
pub fn discover_role_structure(root: &Path, tree: &dyn DirTree) -> Vec<DiscoveredRole> {
    let format = crate::source_layout::detect_root_format_in(root, tree);
    let mut out = Vec::new();
    let mut en_names: rustc_hash::FxHashSet<String> = rustc_hash::FxHashSet::default();
    for (dir_idx, dir_name) in ["Roles", "Роли"].into_iter().enumerate() {
        let dir = collection_dir(tree, root, dir_name);
        if tree.kind_of(&dir) != Some(bsl_conventions::EntryKind::Dir) {
            continue;
        }
        let child_dirs = ChildDirIndex::from_dir(tree, &dir);
        for (raw_name, main) in collection_items(format, tree, &dir) {
            let name = stdx::unicode::normalize_nfc(&raw_name).into_owned();
            if dir_idx == 0 {
                en_names.insert(name.fold_lower());
            } else if en_names.contains(&name.fold_lower()) {
                continue;
            }
            let role_dir = child_dirs.resolve(&dir, &raw_name);
            let rights = match format {
                crate::source_layout::SourceFormat::Designer => {
                    probe_ext_child(tree, &role_dir, bsl_conventions::ConventionalName::RightsXml)
                }
                crate::source_layout::SourceFormat::Edt => {
                    bsl_conventions::find_stored_child_ci_in(
                        tree,
                        &role_dir,
                        bsl_conventions::ConventionalName::RightsRights.canonical(),
                    )
                }
            }
            .filter(|p| tree.kind_of(p) == Some(bsl_conventions::EntryKind::File));
            out.push(DiscoveredRole { name, main, rights });
        }
    }

    out.sort_by(|a, b| (a.name.fold_lower(), &a.main).cmp(&(b.name.fold_lower(), &b.main)));
    out.dedup_by(|a, b| a.main == b.main);
    out
}

fn load_enums_parallel(
    scope: &ScopedFs<'_>,
    dir: &Path,
    source_origin: &(dyn Fn(&Path) -> String + Sync),
    include_inspection: bool,
) -> Vec<MetadataObject> {
    if !dir.exists() {
        return Vec::new();
    }

    let entries: Vec<_> = match scope.read_dir(dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).collect(),
        Err(_) => return Vec::new(),
    };

    entries
        .into_par_iter()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file()
                || !bsl_conventions::has_extension(&path, bsl_conventions::XML_EXTENSION)
            {
                return None;
            }

            let xml = stdx::read_gate::read_to_string(&path).ok()?;
            let mut object =
                xml_parser::parse_enum_xml_with_options(&xml, include_inspection).ok()?;
            if include_inspection {
                let origin = source_origin(&path);
                if !origin.is_empty() {
                    object.read_properties.set_source_origin(&origin);
                }
            }
            Some(object)
        })
        .collect()
}

fn load_constants_parallel(
    scope: &ScopedFs<'_>,
    dir: &Path,
    source_origin: &(dyn Fn(&Path) -> String + Sync),
    include_inspection: bool,
) -> Vec<MetadataObject> {
    if !dir.exists() {
        return Vec::new();
    }

    let entries: Vec<_> = match scope.read_dir(dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).collect(),
        Err(_) => return Vec::new(),
    };

    entries
        .into_par_iter()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file()
                || !bsl_conventions::has_extension(&path, bsl_conventions::XML_EXTENSION)
            {
                return None;
            }

            let xml = stdx::read_gate::read_to_string(&path).ok()?;
            let mut object =
                xml_parser::parse_constant_xml_with_options(&xml, include_inspection).ok()?;
            if include_inspection {
                let origin = source_origin(&path);
                if !origin.is_empty() {
                    object.read_properties.set_source_origin(&origin);
                }
            }
            Some(object)
        })
        .collect()
}

fn load_registers_by_type_parallel(
    scope: &ScopedFs<'_>,
    dir: &Path,
    mdo_type: MdoType,
    source_origin: &(dyn Fn(&Path) -> String + Sync),
    include_inspection: bool,
) -> Vec<crate::register::Register> {
    if !dir.exists() {
        return Vec::new();
    }

    let entries: Vec<_> = match scope.read_dir(dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).collect(),
        Err(_) => return Vec::new(),
    };

    entries
        .into_par_iter()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file()
                || !bsl_conventions::has_extension(&path, bsl_conventions::XML_EXTENSION)
            {
                return None;
            }

            let xml = stdx::read_gate::read_to_string(&path).ok()?;
            let mut register =
                xml_parser::parse_register_xml_with_options(&xml, mdo_type, include_inspection)
                    .ok()?;
            if include_inspection {
                let origin = source_origin(&path);
                if !origin.is_empty() {
                    let mut properties = register.read_properties().clone();
                    properties.set_source_origin(&origin);
                    register.set_read_properties(properties);
                }
            }
            Some(register)
        })
        .collect()
}

fn load_event_subscriptions_parallel(
    scope: &ScopedFs<'_>,
    dir: &Path,
) -> Vec<crate::event_subscription::EventSubscription> {
    if !dir.exists() {
        return Vec::new();
    }

    let entries: Vec<_> = match scope.read_dir(dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).collect(),
        Err(_) => return Vec::new(),
    };

    entries
        .into_par_iter()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file()
                || !bsl_conventions::has_extension(&path, bsl_conventions::XML_EXTENSION)
            {
                return None;
            }

            let xml = stdx::read_gate::read_to_string(&path).ok()?;
            xml_parser::parse_event_subscription_xml(&xml).ok()
        })
        .collect()
}

fn load_scheduled_jobs_parallel(
    scope: &ScopedFs<'_>,
    dir: &Path,
) -> Vec<crate::scheduled_job::ScheduledJob> {
    if !dir.exists() {
        return Vec::new();
    }

    let entries: Vec<_> = match scope.read_dir(dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).collect(),
        Err(_) => return Vec::new(),
    };

    entries
        .into_par_iter()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file()
                || !bsl_conventions::has_extension(&path, bsl_conventions::XML_EXTENSION)
            {
                return None;
            }

            let xml = stdx::read_gate::read_to_string(&path).ok()?;
            xml_parser::parse_scheduled_job_xml(&xml).ok()
        })
        .collect()
}

fn load_roles_parallel(scope: &ScopedFs<'_>, dir: &Path) -> Vec<crate::role::Role> {
    if !dir.exists() {
        return Vec::new();
    }

    let entries: Vec<_> = match scope.read_dir(dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).collect(),
        Err(_) => return Vec::new(),
    };

    let child_dirs = ChildDirIndex::from_dir(scope, dir);
    entries
        .into_par_iter()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file()
                || !bsl_conventions::has_extension(&path, bsl_conventions::XML_EXTENSION)
            {
                return None;
            }

            let name = path.file_stem()?.to_str()?;
            let xml = stdx::read_gate::read_to_string(&path).ok()?;
            let mut role = xml_parser::parse_role_xml(&xml).ok()?;

            let role_dir = child_dirs.resolve(dir, name);
            let rights_path =
                probe_ext_child(scope, &role_dir, bsl_conventions::ConventionalName::RightsXml);
            if let Some(rights_path) = rights_path {
                if let Ok(rights_xml) = stdx::read_gate::read_to_string(&rights_path) {
                    if let Ok(rights_data) = xml_parser::parse_rights_xml(&rights_xml) {
                        role = crate::role::Role::with_data(
                            *role.uuid(),
                            role.name().to_string(),
                            rights_data,
                        );
                    }
                }
            }

            Some(role)
        })
        .collect()
}

fn load_defined_types_parallel(
    scope: &ScopedFs<'_>,
    dir: &Path,
) -> Vec<crate::defined_type::DefinedType> {
    if !dir.exists() {
        return Vec::new();
    }

    let entries: Vec<_> = match scope.read_dir(dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).collect(),
        Err(_) => return Vec::new(),
    };

    entries
        .into_par_iter()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file()
                || !bsl_conventions::has_extension(&path, bsl_conventions::XML_EXTENSION)
            {
                return None;
            }

            let xml = stdx::read_gate::read_to_string(&path).ok()?;
            xml_parser::parse_defined_type_xml(&xml).ok()
        })
        .collect()
}

fn load_http_services_parallel(
    scope: &ScopedFs<'_>,
    dir: &Path,
) -> Vec<crate::http_service::HTTPService> {
    if !dir.exists() {
        return Vec::new();
    }

    let entries: Vec<_> = match scope.read_dir(dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).collect(),
        Err(_) => return Vec::new(),
    };

    entries
        .into_par_iter()
        .filter_map(|entry| {
            let service_dir = entry.path();
            if !service_dir.is_dir() {
                return None;
            }

            let name = service_dir.file_name()?.to_str()?;
            let xml_path = probe_sibling_xml(scope, dir, name)?;

            let xml = stdx::read_gate::read_to_string(&xml_path).ok()?;
            let mut service = xml_parser::parse_http_service_xml(&xml, name).ok()?;
            if let Some(found) =
                probe_ext_child(scope, &service_dir, bsl_conventions::ConventionalName::Module)
            {
                let suffix = found
                    .strip_prefix(&service_dir)
                    .unwrap_or(found.as_path())
                    .to_string_lossy()
                    .replace('\\', "/");
                let collection = dir.file_name().and_then(|n| n.to_str()).unwrap_or("HTTPServices");
                service.set_uri(format!("{}/{}/{}", collection, name, suffix));
            }
            Some(service)
        })
        .collect()
}

fn load_web_services_parallel(
    scope: &ScopedFs<'_>,
    dir: &Path,
) -> Vec<crate::web_service::WebService> {
    if !dir.exists() {
        return Vec::new();
    }

    let entries: Vec<_> = match scope.read_dir(dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).collect(),
        Err(_) => return Vec::new(),
    };

    entries
        .into_par_iter()
        .filter_map(|entry| {
            let service_dir = entry.path();
            if !service_dir.is_dir() {
                return None;
            }

            let name = service_dir.file_name()?.to_str()?;
            let xml_path = probe_sibling_xml(scope, dir, name)?;

            let xml = stdx::read_gate::read_to_string(&xml_path).ok()?;
            let mut service = xml_parser::parse_web_service_xml(&xml, name).ok()?;
            if let Some(found) =
                probe_ext_child(scope, &service_dir, bsl_conventions::ConventionalName::Module)
            {
                let suffix = found
                    .strip_prefix(&service_dir)
                    .unwrap_or(found.as_path())
                    .to_string_lossy()
                    .replace('\\', "/");
                let collection = dir.file_name().and_then(|n| n.to_str()).unwrap_or("WebServices");
                service.set_uri(format!("{}/{}/{}", collection, name, suffix));
            }
            Some(service)
        })
        .collect()
}

fn load_integration_services_parallel(
    scope: &ScopedFs<'_>,
    dir: &Path,
) -> Vec<crate::integration_service::IntegrationService> {
    if !dir.exists() {
        return Vec::new();
    }

    let entries: Vec<_> = match scope.read_dir(dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).collect(),
        Err(_) => return Vec::new(),
    };

    entries
        .into_par_iter()
        .filter_map(|entry| {
            let service_dir = entry.path();
            if !service_dir.is_dir() {
                return None;
            }

            let name = service_dir.file_name()?.to_str()?;
            let xml_path = probe_sibling_xml(scope, dir, name)?;

            let xml = stdx::read_gate::read_to_string(&xml_path).ok()?;
            xml_parser::parse_integration_service_xml(&xml, name).ok()
        })
        .collect()
}

fn load_simple_metadata_objects_parallel(
    scope: &ScopedFs<'_>,
    dir: &Path,
    mdo_type: MdoType,
) -> Vec<MetadataObject> {
    if !dir.exists() {
        return Vec::new();
    }

    let entries: Vec<_> = match scope.read_dir(dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).collect(),
        Err(_) => return Vec::new(),
    };

    entries
        .into_par_iter()
        .filter_map(|entry| {
            let obj_dir = entry.path();
            if !obj_dir.is_dir() {
                return None;
            }

            let name = obj_dir.file_name()?.to_str()?;
            probe_sibling_xml(scope, dir, name)?;

            let mut object =
                MetadataObject::new(mdo_type, stdx::unicode::normalize_nfc(name).into_owned());
            // Loaded by name without parsing XML, so extension ownership is unread.
            object.set_object_belonging(crate::ObjectBelonging::Unknown);
            Some(object)
        })
        .collect()
}

/// Does this volume keep two names that differ only in case apart?
///
/// A case-insensitive volume (APFS and NTFS in their default setup) answers a
/// lookup for any spelling, so `Alpha` and `alpha` are one entry there and a
/// fixture cannot lay both down. That is observable, so a test asks the volume
/// rather than the target OS: a case-sensitive volume mounted on macOS or
/// Windows then still gets the full assertion.
#[cfg(test)]
fn fs_keeps_case_distinct(dir: &Path) -> bool {
    let probe = dir.join("bsl_case_distinction_probe");
    if fs::write(&probe, "").is_err() {
        return false;
    }
    let distinct = fs::metadata(dir.join("BSL_CASE_DISTINCTION_PROBE")).is_err();
    let _ = fs::remove_file(&probe);
    distinct
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::Module;

    /// A checkout under the developer's home directory, resolved at RUNTIME. `env!` would
    /// resolve it when the crate is COMPILED, and `HOME` does not exist on Windows - which
    /// stopped this crate from compiling its tests there at all. The tests using this are
    /// `#[ignore]`d and skip themselves when the directory is absent, so a home variable that
    /// is unset or empty is not an error either: it only means "not this machine".
    fn home_checkout(relative: &str) -> Option<std::path::PathBuf> {
        let home = ["HOME", "USERPROFILE"]
            .into_iter()
            .filter_map(std::env::var_os)
            .find(|home| !home.is_empty())?;
        Some(std::path::PathBuf::from(home).join(relative))
    }

    /// Both polarities on purpose: a hop that never happens leaves the deadlock
    /// in place, and one that always happens pays a thread per load on every
    /// ordinary path.
    #[test]
    fn the_fan_out_leaves_the_calling_thread_only_under_the_guard() {
        let caller = std::thread::current().id();

        assert_eq!(
            off_exclusive_pool(|| std::thread::current().id()),
            caller,
            "an unguarded load must stay on the calling thread"
        );

        let _guard = stdx::par_guard::enter_no_nested_parallelism();
        assert_ne!(
            off_exclusive_pool(|| std::thread::current().id()),
            caller,
            "a guarded load must not fan out on the calling pool"
        );
    }

    /// The hop must not change what is loaded. Compared against the same
    /// directory read without the guard rather than against a fixed count, so
    /// the check keeps its meaning as the fixture grows.
    #[test]
    fn source_nested_subsystem_address_retains_its_parent() {
        let directory = stdx::test_temp::tempdir().unwrap();
        let children = directory.path().join("Subsystems/Operations/Subsystems");
        std::fs::create_dir_all(&children).unwrap();
        std::fs::write(directory.path().join("Subsystems/Operations.xml"),"<MetaDataObject><Subsystem><Properties><Name>Operations</Name><Content/></Properties></Subsystem></MetaDataObject>").unwrap();
        std::fs::write(children.join("Rules.xml"),"<MetaDataObject><Subsystem><Properties><Name>Rules</Name><Content/></Properties></Subsystem></MetaDataObject>").unwrap();
        let config = load_from_directory(directory.path()).unwrap();
        let subsystem =
            config.subsystems().iter().find(|subsystem| subsystem.name() == "Rules").unwrap();
        let value = serde_json::to_value(subsystem).unwrap();
        assert_eq!(value["qualified_name"], "Operations.Subsystem.Rules");
        assert_eq!(value["parent"], "Operations");
    }

    #[test]
    fn command_interfaces_are_prepared_at_root_and_nested_subsystems() {
        let directory = stdx::test_temp::tempdir().unwrap();
        let root = directory.path();
        let inputs = [
            "Ext/CommandInterface.xml",
            "Subsystems/Operations/Ext/CommandInterface.xml",
            "Subsystems/Operations/Subsystems/Rules/Ext/CommandInterface.xml",
        ];
        for input in inputs {
            let path = root.join(input);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "<CommandInterface/>").unwrap();
        }
        for descriptor in
            ["Subsystems/Operations.xml", "Subsystems/Operations/Subsystems/Rules.xml"]
        {
            std::fs::write(root.join(descriptor), "<MetaDataObject/>").unwrap();
        }
        let discovered = discover_read_metadata_files(root, &bsl_conventions::RealFs);
        for input in inputs {
            assert!(discovered.contains(&root.join(input)), "{input}: {discovered:?}");
            assert!(is_read_metadata_file(root, &root.join(input)));
        }
        assert!(!is_read_metadata_file(
            root,
            &root.join("Catalogs/Partners/Ext/CommandInterface.xml")
        ));
    }

    #[test]
    fn languages_session_parameters_and_the_dump_manifest_are_designer_inputs() {
        let directory = stdx::test_temp::tempdir().unwrap();
        let write = |path: &Path| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "<MetaDataObject/>").unwrap();
        };
        let inputs =
            ["Languages/Русский.xml", "SessionParameters/Область.xml", "ConfigDumpInfo.xml"];
        let designer = directory.path().join("designer");
        write(&designer.join("Configuration.xml"));
        let edt = directory.path().join("edt");
        write(&edt.join("Configuration/Configuration.mdo"));
        for input in inputs {
            write(&designer.join(input));
            write(&edt.join(input));
        }
        write(&designer.join("Languages/Русский/ConfigDumpInfo.xml"));

        let discovered = discover_read_metadata_files(&designer, &bsl_conventions::RealFs);
        for input in inputs {
            assert!(discovered.contains(&designer.join(input)), "{input}: {discovered:?}");
            assert!(is_read_metadata_file(&designer, &designer.join(input)), "{input}");
        }
        assert_eq!(discovered.len(), inputs.len(), "{discovered:?}");
        assert!(!is_read_metadata_file(
            &designer,
            &designer.join("Languages/Русский/ConfigDumpInfo.xml")
        ));
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let bad = std::ffi::OsStr::from_bytes(&[0xff]);
            assert!(!is_read_metadata_file(
                &designer,
                &designer.join(bad).join("ConfigDumpInfo.xml")
            ));
            assert!(!is_read_metadata_file(
                &designer,
                &designer.join("CommonForms").join(bad).join("ConfigDumpInfo.xml")
            ));
        }
        assert!(discover_read_metadata_files(&edt, &bsl_conventions::RealFs).is_empty());
    }

    #[test]
    fn the_guarded_load_yields_the_same_configuration() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/designer");

        let direct = load_from_directory(path).unwrap();
        let off_pool = {
            let _guard = stdx::par_guard::enter_no_nested_parallelism();
            load_from_directory(path).unwrap()
        };

        assert!(!direct.metadata_objects().is_empty(), "fixture sanity: the load is not empty");
        assert_eq!(direct.metadata_objects(), off_pool.metadata_objects());
        assert_eq!(direct.common_modules(), off_pool.common_modules());
        assert_eq!(direct.registers(), off_pool.registers());
    }

    #[test]
    fn extension_metadata_loader_preserves_absent_common_module_properties() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/extension_metadata/extension");
        let loaded = load_from_directory(path).unwrap();
        let overlay = loaded.find_common_module("Сервер").expect("borrowed module is loaded");
        assert_eq!(overlay.uri(), Some("CommonModules/Сервер/Ext/Module.bsl"));
        assert!(!overlay.is_protected());

        let mut effective = crate::CommonModule::builder()
            .name("Сервер")
            .server(true)
            .global(true)
            .client_managed_application(true)
            .client_ordinary_application(true)
            .external_connection(true)
            .server_call(true)
            .privileged(true)
            .return_values_reuse(crate::ReturnValueReuse::DontUse)
            .uri(Some("base/CommonModules/Сервер/Ext/Module.bsl"))
            .protected(true)
            .build();
        effective.apply_extension_overlay(overlay);

        assert!(!effective.is_server(), "the extension explicitly disables Server");
        assert!(!effective.is_global(), "the extension explicitly disables Global");
        assert!(effective.is_client_managed_application());
        assert!(effective.is_client_ordinary_application());
        assert!(
            !effective.is_external_connection(),
            "the extension explicitly disables ExternalConnection"
        );
        assert!(!effective.is_server_call(), "the extension explicitly disables ServerCall");
        assert!(effective.is_privileged());
        assert_eq!(effective.return_values_reuse(), crate::ReturnValueReuse::DontUse);
        assert_eq!(effective.uri(), Some("CommonModules/Сервер/Ext/Module.bsl"));
        assert!(!effective.is_protected(), "URI/protected identity stays with the overlay");
    }

    #[test]
    fn extension_metadata_loader_preserves_every_absent_boolean_property() {
        let root = stdx::test_temp::tempdir().unwrap();
        let module_dir = root.path().join("CommonModules/Сервер/Ext");
        std::fs::create_dir_all(&module_dir).unwrap();
        std::fs::write(module_dir.join("Module.bsl"), "").unwrap();
        std::fs::write(
            root.path().join("CommonModules/Сервер.xml"),
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses">
<CommonModule uuid="15500000-0000-0000-0000-000000000502"><Properties>
<Name>Сервер</Name>
</Properties></CommonModule></MetaDataObject>"#,
        )
        .unwrap();

        let loaded = load_from_directory(root.path()).unwrap();
        let overlay = loaded.find_common_module("Сервер").unwrap();
        let mut effective = crate::CommonModule::builder()
            .name("Сервер")
            .server(true)
            .global(true)
            .client_managed_application(true)
            .client_ordinary_application(true)
            .external_connection(true)
            .server_call(true)
            .privileged(true)
            .build();
        effective.apply_extension_overlay(overlay);
        assert!(effective.is_server());
        assert!(effective.is_global());
        assert!(effective.is_client_managed_application());
        assert!(effective.is_client_ordinary_application());
        assert!(effective.is_external_connection());
        assert!(effective.is_server_call());
        assert!(effective.is_privileged());

        let tags = [
            "Server",
            "Global",
            "ClientManagedApplication",
            "ClientOrdinaryApplication",
            "ExternalConnection",
            "ServerCall",
            "Privileged",
        ];
        for omitted in 0..tags.len() {
            let root = stdx::test_temp::tempdir().unwrap();
            let module_dir = root.path().join("CommonModules/Сервер/Ext");
            std::fs::create_dir_all(&module_dir).unwrap();
            std::fs::write(module_dir.join("Module.bsl"), "").unwrap();
            let properties = tags
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != omitted)
                .map(|(_, tag)| format!("<{tag}>false</{tag}>"))
                .collect::<String>();
            std::fs::write(
                root.path().join("CommonModules/Сервер.xml"),
                format!(
                    r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses">
<CommonModule uuid="15500000-0000-0000-0000-000000000503"><Properties>
<Name>Сервер</Name>{properties}
</Properties></CommonModule></MetaDataObject>"#
                ),
            )
            .unwrap();
            let loaded = load_from_directory(root.path()).unwrap();
            let overlay = loaded.find_common_module("Сервер").unwrap();
            let mut effective = crate::CommonModule::builder()
                .name("Сервер")
                .server(true)
                .global(true)
                .client_managed_application(true)
                .client_ordinary_application(true)
                .external_connection(true)
                .server_call(true)
                .privileged(true)
                .build();
            effective.apply_extension_overlay(overlay);
            let values = [
                effective.is_server(),
                effective.is_global(),
                effective.is_client_managed_application(),
                effective.is_client_ordinary_application(),
                effective.is_external_connection(),
                effective.is_server_call(),
                effective.is_privileged(),
            ];
            for (index, value) in values.into_iter().enumerate() {
                assert_eq!(
                    value,
                    index == omitted,
                    "omitted filesystem bool index {omitted}, checked {index}"
                );
            }
        }
    }

    #[test]
    fn extension_metadata_loader_preserves_every_explicit_false_property() {
        let root = stdx::test_temp::tempdir().unwrap();
        let module_dir = root.path().join("CommonModules/Сервер/Ext");
        std::fs::create_dir_all(&module_dir).unwrap();
        std::fs::write(module_dir.join("Module.bsl"), "").unwrap();
        std::fs::write(
            root.path().join("CommonModules/Сервер.xml"),
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses">
<CommonModule uuid="15500000-0000-0000-0000-000000000500"><Properties>
<Name>Сервер</Name><Server>false</Server><Global>false</Global>
<ClientManagedApplication>false</ClientManagedApplication>
<ClientOrdinaryApplication>false</ClientOrdinaryApplication>
<ExternalConnection>false</ExternalConnection><ServerCall>false</ServerCall>
<Privileged>false</Privileged><ReturnValuesReuse>DontUse</ReturnValuesReuse>
</Properties></CommonModule></MetaDataObject>"#,
        )
        .unwrap();

        let loaded = load_from_directory(root.path()).unwrap();
        let overlay = loaded.find_common_module("Сервер").unwrap();
        let mut effective = crate::CommonModule::builder()
            .name("Сервер")
            .server(true)
            .global(true)
            .client_managed_application(true)
            .client_ordinary_application(true)
            .external_connection(true)
            .server_call(true)
            .privileged(true)
            .return_values_reuse(crate::ReturnValueReuse::DuringRequest)
            .build();
        effective.apply_extension_overlay(overlay);
        assert!(!effective.is_server());
        assert!(!effective.is_global());
        assert!(!effective.is_client_managed_application());
        assert!(!effective.is_client_ordinary_application());
        assert!(!effective.is_external_connection());
        assert!(!effective.is_server_call());
        assert!(!effective.is_privileged());
        assert_eq!(effective.return_values_reuse(), crate::ReturnValueReuse::DontUse);
    }

    #[test]
    fn extension_metadata_loader_preserves_explicit_unknown_return_values_reuse() {
        let root = stdx::test_temp::tempdir().unwrap();
        let module_dir = root.path().join("CommonModules/Сервер/Ext");
        std::fs::create_dir_all(&module_dir).unwrap();
        std::fs::write(module_dir.join("Module.bsl"), "").unwrap();
        std::fs::write(
            root.path().join("CommonModules/Сервер.xml"),
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses">
<CommonModule uuid="15500000-0000-0000-0000-000000000501"><Properties>
<Name>Сервер</Name><ReturnValuesReuse/>
</Properties></CommonModule></MetaDataObject>"#,
        )
        .unwrap();

        let loaded = load_from_directory(root.path()).unwrap();
        let overlay = loaded.find_common_module("Сервер").unwrap();
        assert_eq!(overlay.return_values_reuse(), crate::ReturnValueReuse::Unknown);
        assert!(
            serde_json::to_string(overlay).unwrap().contains("returnValuesReuse"),
            "the loader must preserve explicit Unknown rather than materialize absence"
        );
        let mut effective = crate::CommonModule::builder()
            .name("Сервер")
            .return_values_reuse(crate::ReturnValueReuse::DontUse)
            .build();
        effective.apply_extension_overlay(overlay);
        assert_eq!(effective.return_values_reuse(), crate::ReturnValueReuse::Unknown);
    }

    #[test]
    fn scoped_directory_load_omits_an_excluded_metadata_family() {
        let path = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/designer"));
        let full = load_from_directory(path).unwrap();
        assert!(
            full.find_metadata_object(MdoType::Catalog, "Справочник1").is_some(),
            "fixture sanity: the catalog must exist before applying the exclusion"
        );

        let scoped =
            load_from_directory_scoped(path, &ExcludedPaths::new([path.join("Catalogs")])).unwrap();
        assert!(
            scoped.find_metadata_object(MdoType::Catalog, "Справочник1").is_none(),
            "the public loader read a metadata object through an excluded family directory"
        );
        assert!(
            !scoped.common_modules().is_empty(),
            "positive control: unrelated metadata must still be loaded"
        );
    }

    #[test]
    fn scoped_directory_load_omits_excluded_common_attributes() {
        let path = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/common_attributes"));
        let names = |config: &Configuration| {
            let catalog = config.find_metadata_object(MdoType::Catalog, "Справочник1").unwrap();
            let mut names: Vec<_> =
                catalog.common_attributes.iter().map(|f| f.name.clone()).collect();
            names.sort();
            names
        };
        assert_eq!(
            names(&load_from_directory(path).unwrap()),
            ["ОбластьДанныхОсновныеДанные", "ОбщийКомментарий", "Организация"],
            "fixture sanity: every common attribute reaches the catalog before any exclusion"
        );

        let without_family =
            load_from_directory_scoped(path, &ExcludedPaths::new([path.join("CommonAttributes")]))
                .unwrap();
        assert!(
            names(&without_family).is_empty(),
            "a common attribute was read through an excluded family directory"
        );

        let without_file = load_from_directory_scoped(
            path,
            &ExcludedPaths::new([path.join("CommonAttributes").join("Организация.xml")]),
        )
        .unwrap();
        assert_eq!(
            names(&without_file),
            ["ОбластьДанныхОсновныеДанные", "ОбщийКомментарий"],
            "an excluded common attribute file was read, or its siblings were lost"
        );
    }

    #[test]
    fn parse_metadata_object_from_texts_matches_directory_load() {
        let xml = include_str!("../fixtures/designer/Catalogs/Справочник1.xml");
        let parsed = parse_metadata_object_from_texts(MdoType::Catalog, xml, None)
            .expect("catalog parsed from text");
        assert_eq!(parsed.name, "Справочник1");

        // The per-MDO text parse must equal what the directory loader yields for
        // the same object (this fixture catalog has no Predefined sidecar).
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/designer");
        let config = load_from_directory(path).unwrap();
        let from_dir = config
            .find_metadata_object(MdoType::Catalog, "Справочник1")
            .expect("catalog from directory load");
        assert_eq!(&parsed, from_dir);
    }

    #[test]
    fn unparsable_predefined_sidecar_marks_the_set_unread() {
        let xml = include_str!("../fixtures/designer/Catalogs/Справочник1.xml");
        let broken = parse_metadata_object_from_texts(MdoType::Catalog, xml, Some("<Predefined"))
            .expect("catalog parsed from text");
        assert!(broken.predefined_unread);

        let empty = parse_metadata_object_from_texts(
            MdoType::Catalog,
            xml,
            Some(r#"<PredefinedData xmlns="http://v8.1c.ru/8.3/xcf/predef"/>"#),
        )
        .expect("catalog parsed from text");
        assert!(!empty.predefined_unread, "a readable empty set is a known set");
        assert!(empty.predefined_read);

        let absent = parse_metadata_object_from_texts(MdoType::Catalog, xml, None)
            .expect("catalog parsed from text");
        assert!(!absent.predefined_read, "without the file the set is not known");
    }

    #[test]
    fn discover_metadata_structure_matches_directory_load() {
        use std::collections::BTreeSet;

        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/designer");

        // The structure walk must find exactly the content-parsed MetadataObject
        // family that the full directory load yields — pinning the discovery rules
        // against drift from the loaders they mirror.
        let kinds: BTreeSet<MdoType> =
            METADATA_OBJECT_DIRS.iter().chain(SIMPLE_XML_DIRS.iter()).map(|(_, k)| *k).collect();

        let discovered: BTreeSet<(MdoType, String)> =
            discover_metadata_structure(Path::new(path), &bsl_conventions::RealFs)
                .into_iter()
                .map(|d| (d.mdo_type, d.name))
                .collect();

        let config = load_from_directory(path).unwrap();
        let from_load: BTreeSet<(MdoType, String)> = config
            .metadata_objects()
            .iter()
            .filter(|o| kinds.contains(&o.mdo_type))
            .map(|o| (o.mdo_type, o.name.clone()))
            .collect();

        assert_eq!(discovered, from_load, "discovery must match the directory loader");
        assert!(
            discovered.contains(&(MdoType::Catalog, "Справочник1".to_string())),
            "fixture sanity: Справочник1 catalog is present"
        );
    }

    #[test]
    fn the_designer_fixture_lists_its_journal_and_the_loaded_configuration_agrees() {
        let path = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/designer"));

        assert_eq!(
            discover_document_journal_structure(path, &bsl_conventions::RealFs),
            ["ЖурналДокументов1"]
        );

        let config = load_from_directory(path).unwrap();
        assert_eq!(config.has_document_journal("ЖурналДокументов1"), Some(true));
        assert_eq!(config.has_document_journal("НетТакогоЖурнала"), Some(false));
    }

    #[test]
    fn journal_names_that_lookup_as_different_are_not_deduplicated() {
        let dir = PathBuf::from("root").join("DocumentJournals");
        let files = [dir.join("AΣ.xml"), dir.join("aς.xml")];
        let scan = |paths: [PathBuf; 2]| {
            discover_document_journal_structure(
                Path::new("root"),
                &bsl_conventions::PathSetTree::from_files(paths),
            )
        };

        let names = scan(files.clone());
        assert_eq!(names, ["AΣ", "aς"]);
        assert_eq!(names, scan([files[1].clone(), files[0].clone()]));
    }

    #[test]
    fn a_source_only_root_without_configuration_header_cannot_prove_journal_absence() {
        let root = stdx::test_temp::tempdir().unwrap();
        std::fs::write(root.path().join("Test.bsl"), "Процедура Тест() КонецПроцедуры").unwrap();

        let config = load_from_directory(root.path()).unwrap();
        assert_eq!(config.has_document_journal("Продажи"), None);

        let directory_header = stdx::test_temp::tempdir().unwrap();
        std::fs::create_dir(directory_header.path().join("Configuration.xml")).unwrap();
        let config = load_from_directory(directory_header.path()).unwrap();
        assert_eq!(config.has_document_journal("Продажи"), None);

        let with_journal = stdx::test_temp::tempdir().unwrap();
        let journals = with_journal.path().join("DocumentJournals");
        std::fs::create_dir(&journals).unwrap();
        std::fs::write(journals.join("Sales.xml"), "<x/>").unwrap();
        let config = load_from_directory(with_journal.path()).unwrap();
        assert_eq!(config.has_document_journal("Sales"), Some(true));
        assert_eq!(config.has_document_journal("Other"), None);
    }

    #[test]
    fn journal_discovery_reads_only_loose_xml_of_the_collection_directory() {
        let root = stdx::test_temp::tempdir().unwrap();
        // The directory name is matched case-insensitively, like every other collection.
        let dir = root.path().join("documentjournals");
        std::fs::create_dir_all(dir.join("Бета").join("Forms")).unwrap();
        std::fs::write(dir.join("Бета.xml"), "<x/>").unwrap();
        std::fs::write(dir.join("Альфа.xml"), "<x/>").unwrap();
        std::fs::write(dir.join("Заметка.txt"), "not a journal").unwrap();

        assert_eq!(
            discover_document_journal_structure(root.path(), &bsl_conventions::RealFs),
            ["Альфа", "Бета"]
        );

        let empty = stdx::test_temp::tempdir().unwrap();
        assert!(
            discover_document_journal_structure(empty.path(), &bsl_conventions::RealFs).is_empty()
        );
    }

    #[test]
    fn discover_subsystem_structure_is_deterministic_and_matches_directory_load_set() {
        let root = stdx::test_temp::unique_dir("bsl_discover_subsystems");
        let subsystems_dir = collection_dir(&bsl_conventions::RealFs, &root, "Subsystems");
        let parent_dir = subsystems_dir.join("Группа").join("Subsystems");
        std::fs::create_dir_all(&parent_dir).unwrap();

        let subsystem_xml = |name: &str, child: Option<&str>| {
            let child_block = child
                .map(|child| format!("<ChildObjects><Subsystem>{child}</Subsystem></ChildObjects>"))
                .unwrap_or_default();
            format!(
                concat!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
                    "<MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\" version=\"2.10\">",
                    "  <Subsystem uuid=\"00000000-0000-0000-0000-000000000041\">",
                    "    <Properties><Name>{}</Name></Properties>",
                    "    {}",
                    "  </Subsystem>",
                    "</MetaDataObject>"
                ),
                name, child_block,
            )
        };

        std::fs::write(
            subsystems_dir.join("Группа.xml"),
            subsystem_xml("Группа", Some("Дочерняя")),
        )
        .unwrap();
        std::fs::write(parent_dir.join("Дочерняя.xml"), subsystem_xml("Дочерняя", None)).unwrap();
        std::fs::write(subsystems_dir.join("Бета.xml"), subsystem_xml("Бета", None)).unwrap();
        std::fs::write(subsystems_dir.join("Альфа.xml"), subsystem_xml("Альфа", None)).unwrap();

        let discovered = discover_subsystem_structure(&root, &bsl_conventions::RealFs);
        let discovered_names: Vec<_> =
            discovered.iter().map(|subsystem| subsystem.name.clone()).collect();

        assert_eq!(
            discovered_names,
            ["Альфа", "Бета", "Группа", "Дочерняя"],
            "typed subsystem discovery should be stable across recursive directory walks"
        );

        let config = load_from_directory(&root).unwrap();
        let discovered_set: std::collections::BTreeSet<_> =
            discovered.iter().map(|subsystem| subsystem.name.clone()).collect();
        let loaded_set: std::collections::BTreeSet<_> =
            config.subsystems().iter().map(|subsystem| subsystem.name().to_string()).collect();
        assert_eq!(discovered_set, loaded_set, "typed discovery should keep load parity by set");

        let parent = discovered
            .iter()
            .find(|subsystem| subsystem.name == "Группа")
            .expect("parent subsystem");
        let child = discovered
            .iter()
            .find(|subsystem| subsystem.name == "Дочерняя")
            .expect("child subsystem");
        assert!(parent.main.ends_with("Subsystems/Группа.xml"));
        assert!(child.main.ends_with("Subsystems/Группа/Subsystems/Дочерняя.xml"));

        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn discover_subsystem_structure_ignores_symlink_directory_cycles() {
        let root = stdx::test_temp::unique_dir("bsl_discover_subsystems_symlink");
        let subsystems_dir = collection_dir(&bsl_conventions::RealFs, &root, "Subsystems");
        let child_dir = subsystems_dir.join("Группа").join("Subsystems");
        std::fs::create_dir_all(&child_dir).unwrap();

        let subsystem_xml = |name: &str| {
            format!(
                concat!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
                    "<MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\" version=\"2.10\">",
                    "  <Subsystem uuid=\"00000000-0000-0000-0000-000000000041\">",
                    "    <Properties><Name>{}</Name></Properties>",
                    "  </Subsystem>",
                    "</MetaDataObject>"
                ),
                name,
            )
        };

        std::fs::write(subsystems_dir.join("Альфа.xml"), subsystem_xml("Альфа")).unwrap();
        std::fs::write(child_dir.join("Дочерняя.xml"), subsystem_xml("Дочерняя")).unwrap();
        std::os::unix::fs::symlink(
            &subsystems_dir,
            collection_dir(&bsl_conventions::RealFs, &child_dir, "Subsystems"),
        )
        .unwrap();

        let discovered = discover_subsystem_structure(&root, &bsl_conventions::RealFs);
        let discovered_names: Vec<_> =
            discovered.into_iter().map(|subsystem| subsystem.name).collect();

        assert_eq!(discovered_names, ["Альфа", "Дочерняя"]);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn discover_register_structure_matches_directory_load() {
        use std::collections::BTreeSet;

        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/designer");

        let discovered: BTreeSet<(MdoType, String)> =
            discover_register_structure(Path::new(path), &bsl_conventions::RealFs)
                .into_iter()
                .map(|d| (d.mdo_type, d.name))
                .collect();

        let config = load_from_directory(path).unwrap();
        let from_load: BTreeSet<(MdoType, String)> =
            config.registers().iter().map(|r| (r.mdo_type(), r.name().to_string())).collect();

        assert_eq!(discovered, from_load, "register discovery must match the directory loader");
    }

    #[test]
    fn discover_defined_type_structure_matches_directory_load() {
        use std::collections::BTreeSet;

        let root = stdx::test_temp::unique_dir("bsl_discover_dt");
        let dt_dir = collection_dir(&bsl_conventions::RealFs, &root, "DefinedTypes");
        std::fs::create_dir_all(&dt_dir).unwrap();
        let xml = |name: &str| {
            format!(
                concat!(
                    "<MetaDataObject>",
                    "<DefinedType uuid=\"00000000-0000-0000-0000-000000000001\">",
                    "<Properties><Name>{}</Name>",
                    "<Type><Type>xs:boolean</Type></Type>",
                    "</Properties></DefinedType></MetaDataObject>"
                ),
                name
            )
        };
        std::fs::write(dt_dir.join("ОтметкаВремени.xml"), xml("ОтметкаВремени")).unwrap();
        std::fs::write(dt_dir.join("ДенежнаяСумма.xml"), xml("ДенежнаяСумма")).unwrap();

        let discovered: BTreeSet<String> =
            discover_defined_type_structure(&root, &bsl_conventions::RealFs)
                .into_iter()
                .map(|d| d.name)
                .collect();

        let config = load_from_directory(&root).unwrap();
        let from_load: BTreeSet<String> =
            config.defined_types().iter().map(|d| d.name().to_string()).collect();

        assert_eq!(discovered, from_load, "defined-type discovery must match the directory loader",);
        assert!(discovered.contains("ДенежнаяСумма"), "fixture sanity");

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn discover_event_subscription_structure_finds_loose_xml_stably() {
        use std::collections::BTreeSet;

        let root = stdx::test_temp::unique_dir("bsl_discover_event_subscription");
        let dir = collection_dir(&bsl_conventions::RealFs, &root, "EventSubscriptions");
        std::fs::create_dir_all(&dir).unwrap();

        let xml = |name: &str, event: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <EventSubscription uuid="00000000-0000-0000-0000-000000000041">
        <Properties>
            <Name>{name}</Name>
            <Source><Type>CatalogRef.Номенклатура</Type></Source>
            <Event>{event}</Event>
            <Handler>CommonModule.ПодпискиНаСобытия.Обработать</Handler>
        </Properties>
    </EventSubscription>
</MetaDataObject>"#
            )
        };

        std::fs::write(dir.join("ПослеЗаписи.xml"), xml("ПослеЗаписи", "AfterWrite")).unwrap();
        std::fs::write(dir.join("ПередЗаписью.xml"), xml("ПередЗаписью", "BeforeWrite")).unwrap();

        let first = discover_event_subscription_structure(&root, &bsl_conventions::RealFs);
        let second = discover_event_subscription_structure(&root, &bsl_conventions::RealFs);

        assert_eq!(first, second, "event-subscription discovery order must be stable");
        assert!(
            first.iter().all(|subscription| subscription.main.starts_with(&dir)),
            "discovery must point at loose EventSubscriptions/*.xml files"
        );

        let discovered: BTreeSet<String> = first.into_iter().map(|d| d.name).collect();
        let config = load_from_directory(&root).unwrap();
        let from_load: BTreeSet<String> = config
            .event_subscriptions()
            .iter()
            .map(|subscription| subscription.name().to_string())
            .collect();

        assert_eq!(
            discovered, from_load,
            "event-subscription discovery must match the directory loader"
        );
        assert!(discovered.contains("ПередЗаписью"), "fixture sanity");

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn discover_scheduled_job_structure_finds_loose_xml_stably() {
        use std::collections::BTreeSet;

        let root = stdx::test_temp::unique_dir("bsl_discover_scheduled_job");
        let dir = collection_dir(&bsl_conventions::RealFs, &root, "ScheduledJobs");
        std::fs::create_dir_all(&dir).unwrap();

        let xml = |name: &str, method_name: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <ScheduledJob uuid="00000000-0000-0000-0000-000000000042">
        <Properties>
            <Name>{name}</Name>
            <MethodName>{method_name}</MethodName>
            <Predefined>false</Predefined>
            <Use>true</Use>
        </Properties>
    </ScheduledJob>
</MetaDataObject>"#
            )
        };

        std::fs::write(dir.join("ПослеЗаписи.xml"), xml("ПослеЗаписи", "CommonModule.Job.OnWrite"))
            .unwrap();
        std::fs::write(
            dir.join("ПередЗаписью.xml"),
            xml("ПередЗаписью", "CommonModule.Job.BeforeWrite"),
        )
        .unwrap();

        let first = discover_scheduled_job_structure(&root, &bsl_conventions::RealFs);
        let second = discover_scheduled_job_structure(&root, &bsl_conventions::RealFs);

        assert_eq!(first, second, "scheduled-job discovery order must be stable");
        assert!(
            first.iter().all(|job| job.main.starts_with(&dir)),
            "discovery must point at loose ScheduledJobs/*.xml files"
        );

        let discovered: BTreeSet<String> = first.into_iter().map(|d| d.name).collect();
        let config = load_from_directory(&root).unwrap();
        let from_load: BTreeSet<String> =
            config.scheduled_jobs().iter().map(|job| job.name().to_string()).collect();

        assert_eq!(
            discovered, from_load,
            "scheduled-job discovery must match the directory loader"
        );
        assert!(discovered.contains("ПередЗаписью"), "fixture sanity");

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn parse_scheduled_job_from_text_uses_xml_parser() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <ScheduledJob uuid="00000000-0000-0000-0000-000000000042">
        <Properties>
            <Name>Планировщик</Name>
            <MethodName>CommonModule.Job.Run</MethodName>
            <Predefined>false</Predefined>
            <Use>true</Use>
        </Properties>
    </ScheduledJob>
</MetaDataObject>"#;

        let job = parse_scheduled_job_from_text(xml).expect("scheduled job should parse");

        assert_eq!(job.name(), "Планировщик");
        assert_eq!(job.method_name(), "CommonModule.Job.Run");
    }

    #[test]
    fn discover_role_structure_finds_main_and_optional_rights_stably() {
        use std::collections::BTreeSet;

        let root = stdx::test_temp::unique_dir("bsl_discover_role");
        let roles_dir = collection_dir(&bsl_conventions::RealFs, &root, "Roles");
        std::fs::create_dir_all(roles_dir.join("Alpha/Ext")).unwrap();
        std::fs::create_dir_all(roles_dir.join("Gamma/Ext")).unwrap();
        let case_twin = fs_keeps_case_distinct(&roles_dir);
        if case_twin {
            std::fs::create_dir_all(roles_dir.join("alpha/Ext")).unwrap();
        }

        let role_xml = |name: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Role uuid="00000000-0000-0000-0000-000000000043">
        <Properties>
            <Name>{name}</Name>
            <Synonym/>
            <Comment/>
        </Properties>
    </Role>
</MetaDataObject>"#
            )
        };

        std::fs::write(roles_dir.join("Alpha.xml"), role_xml("Alpha")).unwrap();
        std::fs::write(roles_dir.join("Beta.xml"), role_xml("Beta")).unwrap();
        std::fs::write(roles_dir.join("Gamma.xml"), role_xml("Gamma")).unwrap();
        std::fs::write(roles_dir.join("Alpha/Ext/Rights.xml"), "<Rights/>").unwrap();
        std::fs::write(roles_dir.join("Gamma/Ext/Rights.txt"), "not xml").unwrap();
        if case_twin {
            std::fs::write(roles_dir.join("alpha.xml"), role_xml("alpha")).unwrap();
            std::fs::write(roles_dir.join("alpha/Ext/Rights.txt"), "not xml").unwrap();
        }
        std::fs::write(roles_dir.join("ignored.txt"), "ignored").unwrap();

        let first = discover_role_structure(&root, &bsl_conventions::RealFs);
        let second = discover_role_structure(&root, &bsl_conventions::RealFs);

        assert_eq!(first, second, "role discovery order must be stable");
        assert!(first.iter().all(|role| role.main.starts_with(&roles_dir)));
        assert!(first
            .iter()
            .all(|role| role.main.extension().and_then(|ext| ext.to_str()) == Some("xml")));

        let discovered: BTreeSet<String> = first.iter().map(|d| d.name.clone()).collect();
        assert_eq!(first[0].name, "Alpha");
        assert_eq!(first[0].rights, Some(roles_dir.join("Alpha/Ext/Rights.xml")));
        if case_twin {
            assert_eq!(
                first[1].name, "alpha",
                "roles with the same folded name should sort by main path"
            );
            assert_eq!(first[1].rights, None);
        }
        assert!(discovered.contains("Beta"), "fixture sanity");
        // Gamma is no case twin, so this rides on every volume: an `Ext` child
        // that is not `Rights.xml` is not the rights sidecar.
        let gamma = first.iter().find(|role| role.name == "Gamma").expect("fixture sanity");
        assert_eq!(gamma.rights, None);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn discover_role_structure_matches_directory_load() {
        use std::collections::BTreeSet;

        let root = stdx::test_temp::unique_dir("bsl_discover_role_load");
        let roles_dir = collection_dir(&bsl_conventions::RealFs, &root, "Roles");
        std::fs::create_dir_all(roles_dir.join("Alpha/Ext")).unwrap();

        let role_xml = |name: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Role uuid="00000000-0000-0000-0000-000000000044">
        <Properties>
            <Name>{name}</Name>
            <Synonym/>
            <Comment/>
        </Properties>
    </Role>
</MetaDataObject>"#
            )
        };

        std::fs::write(roles_dir.join("Alpha.xml"), role_xml("Alpha")).unwrap();
        std::fs::write(roles_dir.join("Alpha/Ext/Rights.xml"), "<Rights/>").unwrap();
        std::fs::write(roles_dir.join("Beta.xml"), role_xml("Beta")).unwrap();

        let discovered: BTreeSet<String> = discover_role_structure(&root, &bsl_conventions::RealFs)
            .into_iter()
            .map(|d| d.name)
            .collect();
        let config = load_from_directory(&root).unwrap();
        let from_load: BTreeSet<String> =
            config.roles().iter().map(|role| role.name().to_string()).collect();

        assert_eq!(discovered, from_load, "role discovery must match the directory loader");
        assert!(discovered.contains("Alpha"), "fixture sanity");

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn parse_role_from_texts_combines_main_and_rights() {
        let main_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Role uuid="00000000-0000-0000-0000-000000000045">
        <Properties>
            <Name>Alpha</Name>
            <Synonym/>
            <Comment/>
        </Properties>
    </Role>
</MetaDataObject>"#;
        let rights_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Rights xmlns="http://v8.1c.ru/8.2/roles" version="2.10">
    <setForNewObjects>true</setForNewObjects>
    <setForAttributesByDefault>false</setForAttributesByDefault>
    <independentRightsOfChildObjects>true</independentRightsOfChildObjects>
    <object>
        <name>Catalog.Контрагенты</name>
        <right>
            <name>Read</name>
            <value>true</value>
            <restrictionByCondition>
                <condition>Контрагенты.Организация = &amp;Организация</condition>
            </restrictionByCondition>
            <restrictionByCondition>
                <condition>Контрагенты.Удален = Ложь</condition>
            </restrictionByCondition>
        </right>
    </object>
</Rights>"#;

        let role = parse_role_from_texts(main_xml, Some(rights_xml)).expect("role should parse");

        assert_eq!(role.name(), "Alpha");
        assert!(role.data().set_for_new_objects());
        assert_eq!(role.objects().len(), 1);
        assert_eq!(role.objects()[0].mdo_type, MdoType::Catalog);
        assert_eq!(role.objects()[0].name, "Контрагенты");
        assert_eq!(
            role.objects()[0].restrictions,
            vec![
                "Контрагенты.Организация = &Организация".to_string(),
                "Контрагенты.Удален = Ложь".to_string(),
            ]
        );
    }

    #[test]
    fn parse_role_from_texts_without_rights_preserves_identity() {
        let main_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Role uuid="00000000-0000-0000-0000-000000000046">
        <Properties>
            <Name>Beta</Name>
            <Synonym/>
            <Comment/>
        </Properties>
    </Role>
</MetaDataObject>"#;

        let role = parse_role_from_texts(main_xml, None).expect("role should parse without rights");

        assert_eq!(role.name(), "Beta");
        assert_eq!(role.uuid().to_string(), "00000000-0000-0000-0000-000000000046");
        assert!(!role.data().set_for_new_objects());
        assert!(role.objects().is_empty());
    }

    #[test]
    fn parse_role_from_texts_with_malformed_rights_preserves_main_role() {
        let main_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Role uuid="00000000-0000-0000-0000-000000000047">
        <Properties>
            <Name>Gamma</Name>
            <Synonym/>
            <Comment/>
        </Properties>
    </Role>
</MetaDataObject>"#;

        let role = parse_role_from_texts(main_xml, Some("<Rights>")).expect(
            "malformed optional rights XML must match load_roles_parallel and keep the main role",
        );

        assert_eq!(role.name(), "Gamma");
        assert_eq!(role.uuid().to_string(), "00000000-0000-0000-0000-000000000047");
        assert!(!role.data().set_for_new_objects());
        assert!(role.objects().is_empty());
    }

    #[test]
    fn discover_metadata_structure_order_is_stable() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/designer");
        // Repeated discovery must yield byte-identical Vecs so a structure listing
        // compares equal across watch events on an unchanged filesystem.
        assert_eq!(
            discover_metadata_structure(Path::new(path), &bsl_conventions::RealFs),
            discover_metadata_structure(Path::new(path), &bsl_conventions::RealFs),
        );
    }

    /// Discovery must not inherit the order a listing happens to arrive in:
    /// `read_dir` promises none, so the same universe fed in two orders has to
    /// discover the same list, and objects whose names fold together have to
    /// sort by their main path. An in-memory tree is what pins this down —
    /// it hands out the order it was given, and it holds the `Alpha`/`alpha`
    /// twin that a case-insensitive volume cannot keep apart.
    #[test]
    fn discovery_order_does_not_follow_the_listing_order() {
        use bsl_conventions::PathSetTree;

        let files = [
            "/ws/HTTPServices/alpha.xml",
            "/ws/HTTPServices/alpha/Ext/Module.bsl",
            "/ws/HTTPServices/Beta.xml",
            "/ws/HTTPServices/Alpha.xml",
            "/ws/WebServices/Beta.xml",
            "/ws/WebServices/alpha.xml",
            "/ws/WebServices/Alpha.xml",
            "/ws/IntegrationServices/alpha.xml",
            "/ws/IntegrationServices/Alpha.xml",
            "/ws/IntegrationServices/Beta.xml",
            "/ws/Roles/Beta.xml",
            "/ws/Roles/alpha.xml",
            "/ws/Roles/Alpha.xml",
            "/ws/Roles/Alpha/Ext/Rights.xml",
        ];
        let forward = PathSetTree::from_files(files.iter().map(PathBuf::from));
        let reversed = PathSetTree::from_files(files.iter().rev().map(PathBuf::from));
        let root = Path::new("/ws");

        // Each collection has its own discovery function with its own sort, so
        // each is pinned in turn: a copy losing the rule stays visible.
        macro_rules! assert_folded_names_sort_by_main {
            ($discover:ident, $collection:literal) => {{
                let discovered = $discover(root, &forward);
                assert_eq!(
                    discovered,
                    $discover(root, &reversed),
                    concat!($collection, " discovery follows the listing order")
                );
                assert_eq!(
                    discovered.iter().map(|item| item.name.as_str()).collect::<Vec<_>>(),
                    ["Alpha", "alpha", "Beta"],
                    concat!($collection, ": names that fold together sort by main path")
                );
                discovered
            }};
        }

        let services =
            assert_folded_names_sort_by_main!(discover_http_service_structure, "HTTPServices");
        assert_folded_names_sort_by_main!(discover_web_service_structure, "WebServices");
        assert_folded_names_sort_by_main!(
            discover_integration_service_structure,
            "IntegrationServices"
        );
        let roles = assert_folded_names_sort_by_main!(discover_role_structure, "Roles");

        assert_eq!(services[0].main, PathBuf::from("/ws/HTTPServices/Alpha.xml"));
        assert_eq!(services[0].module_file, None);
        assert_eq!(
            services[1].module_file,
            Some(PathBuf::from("/ws/HTTPServices/alpha/Ext/Module.bsl")),
            "the body belongs to the twin that owns the directory"
        );

        assert_eq!(roles[0].rights, Some(PathBuf::from("/ws/Roles/Alpha/Ext/Rights.xml")));
        assert_eq!(roles[1].rights, None);
    }

    #[test]
    fn discover_metadata_structure_attaches_predefined_sidecar() {
        let root = stdx::test_temp::unique_dir("bsl_discover_predef");
        let cat_dir = collection_dir(&bsl_conventions::RealFs, &root, "Catalogs").join("Товары");
        std::fs::create_dir_all(cat_dir.join("Ext")).unwrap();
        std::fs::write(root.join("Catalogs/Товары.xml"), "<MetaDataObject/>").unwrap();
        std::fs::write(cat_dir.join("Ext/Predefined.xml"), "<Predefined/>").unwrap();

        let discovered = discover_metadata_structure(&root, &bsl_conventions::RealFs);
        let tovary = discovered
            .iter()
            .find(|d| d.name == "Товары")
            .expect("Товары discovered from its dir + sibling xml");
        assert_eq!(tovary.mdo_type, MdoType::Catalog);
        assert_eq!(tovary.main, root.join("Catalogs/Товары.xml"));
        assert_eq!(tovary.predefined, Some(cat_dir.join("Ext/Predefined.xml")));

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn test_load_from_directory() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/designer");
        let config = load_from_directory(path).unwrap();

        assert!(!config.common_modules().is_empty(), "No common modules loaded");
        assert_eq!(config.common_modules().len(), 4, "Expected 4 common modules");

        let global_server = config.find_common_module("ГлобальныйСерверныйМодуль");
        assert!(global_server.is_some(), "ГлобальныйСерверныйМодуль not found");
        let module = global_server.unwrap();
        assert!(module.is_server(), "Should be server module");
        assert!(module.is_global(), "Should be global module");
        assert!(module.uri().is_some(), "Should have URI");
        assert_eq!(module.uri().unwrap(), "CommonModules/ГлобальныйСерверныйМодуль/Ext/Module.bsl");

        assert!(!config.registers().is_empty(), "No registers loaded");

        let register = config.find_register("РегистрСведений1");
        if let Some(reg) = register {
            assert!(reg.is_information_register(), "Should be InformationRegister");
            assert_eq!(reg.dimensions().len(), 1, "Should have 1 dimension");
            assert_eq!(reg.dimensions()[0].name(), "Справочник1", "Dimension name should match");
            assert!(
                !reg.dimensions()[0].is_deny_incomplete_values(),
                "DenyIncompleteValues should be false"
            );
        }

        assert!(!config.metadata_objects().is_empty(), "No metadata objects loaded");

        let catalog = config.metadata_objects().iter().find(|obj| {
            obj.mdo_type == crate::metadata_object::MdoType::Catalog && obj.name == "Справочник1"
        });

        if let Some(cat) = catalog {
            assert!(
                cat.attributes.len() >= 3,
                "Expected at least 3 custom attributes in Справочник1"
            );

            assert!(cat.find_attribute("Реквизит1").is_some(), "Expected Реквизит1");
            assert!(cat.find_attribute("Реквизит2").is_some(), "Expected Реквизит2");
            assert!(cat.find_attribute("Реквизит3").is_some(), "Expected Реквизит3");

            let attr1 = cat.find_attribute("Реквизит1").unwrap();
            assert!(
                matches!(attr1.attr_type, crate::metadata_object::AttributeType::String { .. }),
                "Реквизит1 should be String type"
            );

            assert_eq!(cat.tabular_sections.len(), 1, "Expected 1 tabular section");
            let ts = &cat.tabular_sections[0];
            assert_eq!(ts.name(), "ТабличнаяЧасть1");
        }
    }

    #[test]
    fn loads_integration_service_with_receive_handler() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/designer");
        let config = load_from_directory(path).unwrap();

        let service = config
            .find_integration_service("ОбменСообщениями")
            .expect("ОбменСообщениями integration service not loaded");

        // Two channels in the fixture; only the Receive channel binds a handler.
        assert_eq!(service.channels().len(), 2);
        let handlers: Vec<_> = service.receive_handlers().collect();
        assert_eq!(handlers, vec!["ОбработатьСообщениеОбычныйПриоритет"]);
    }

    #[test]
    fn discover_http_service_structure_finds_dir_xml_and_module_stably() {
        let root = stdx::test_temp::unique_dir("bsl_discover_http_service");
        let services_dir = collection_dir(&bsl_conventions::RealFs, &root, "HTTPServices");
        std::fs::create_dir_all(services_dir.join("Alpha/Ext")).unwrap();
        std::fs::create_dir_all(services_dir.join("Beta/Ext")).unwrap();
        std::fs::create_dir_all(services_dir.join("Gamma/Ext")).unwrap();
        let case_twin = fs_keeps_case_distinct(&services_dir);
        if case_twin {
            std::fs::create_dir_all(services_dir.join("alpha/Ext")).unwrap();
        }

        std::fs::write(services_dir.join("Alpha.xml"), "<MetaDataObject/>").unwrap();
        std::fs::write(services_dir.join("Beta.xml"), "<MetaDataObject/>").unwrap();
        std::fs::write(services_dir.join("Gamma.xml"), "<MetaDataObject/>").unwrap();
        std::fs::write(services_dir.join("Alpha/Ext/Module.bsl"), "// alpha module").unwrap();
        std::fs::write(services_dir.join("Beta/Ext/Module.bsl"), "// beta module").unwrap();
        std::fs::write(services_dir.join("Gamma/Ext/Module.txt"), "not a module").unwrap();
        if case_twin {
            std::fs::write(services_dir.join("alpha.xml"), "<MetaDataObject/>").unwrap();
            std::fs::write(services_dir.join("alpha/Ext/Module.txt"), "ignored").unwrap();
        }
        std::fs::write(services_dir.join("sidecar.json"), "ignored").unwrap();

        let first = discover_http_service_structure(&root, &bsl_conventions::RealFs);
        let second = discover_http_service_structure(&root, &bsl_conventions::RealFs);

        let first_view: Vec<_> = first
            .iter()
            .map(|service| {
                (service.name.clone(), service.main.clone(), service.module_file.clone())
            })
            .collect();
        let second_view: Vec<_> = second
            .iter()
            .map(|service| {
                (service.name.clone(), service.main.clone(), service.module_file.clone())
            })
            .collect();

        assert_eq!(first_view, second_view, "HTTP service discovery order must be stable");
        let mut expected = vec![(
            "Alpha".to_string(),
            services_dir.join("Alpha.xml"),
            Some(services_dir.join("Alpha/Ext/Module.bsl")),
        )];
        if case_twin {
            expected.push(("alpha".to_string(), services_dir.join("alpha.xml"), None));
        }
        expected.push((
            "Beta".to_string(),
            services_dir.join("Beta.xml"),
            Some(services_dir.join("Beta/Ext/Module.bsl")),
        ));
        // Gamma is no case twin, so this rides on every volume: an `Ext` child
        // that is not `Module.bsl` is not a module body.
        expected.push(("Gamma".to_string(), services_dir.join("Gamma.xml"), None));
        assert_eq!(first_view, expected);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn discover_web_service_structure_finds_dir_xml_and_module_stably() {
        let root = stdx::test_temp::unique_dir("bsl_discover_web_service");
        let services_dir = collection_dir(&bsl_conventions::RealFs, &root, "WebServices");
        std::fs::create_dir_all(services_dir.join("Alpha/Ext")).unwrap();
        std::fs::create_dir_all(services_dir.join("Beta/Ext")).unwrap();
        std::fs::create_dir_all(services_dir.join("Gamma/Ext")).unwrap();
        let case_twin = fs_keeps_case_distinct(&services_dir);
        if case_twin {
            std::fs::create_dir_all(services_dir.join("alpha/Ext")).unwrap();
        }

        std::fs::write(services_dir.join("Alpha.xml"), "<MetaDataObject/>").unwrap();
        std::fs::write(services_dir.join("Beta.xml"), "<MetaDataObject/>").unwrap();
        std::fs::write(services_dir.join("Gamma.xml"), "<MetaDataObject/>").unwrap();
        std::fs::write(services_dir.join("Alpha/Ext/Module.bsl"), "// alpha module").unwrap();
        std::fs::write(services_dir.join("Beta/Ext/Module.bsl"), "// beta module").unwrap();
        std::fs::write(services_dir.join("Gamma/Ext/Module.txt"), "not a module").unwrap();
        if case_twin {
            std::fs::write(services_dir.join("alpha.xml"), "<MetaDataObject/>").unwrap();
            std::fs::write(services_dir.join("alpha/Ext/Module.txt"), "ignored").unwrap();
        }
        std::fs::write(services_dir.join("sidecar.json"), "ignored").unwrap();

        let first = discover_web_service_structure(&root, &bsl_conventions::RealFs);
        let second = discover_web_service_structure(&root, &bsl_conventions::RealFs);

        let first_view: Vec<_> = first
            .iter()
            .map(|service| {
                (service.name.clone(), service.main.clone(), service.module_file.clone())
            })
            .collect();
        let second_view: Vec<_> = second
            .iter()
            .map(|service| {
                (service.name.clone(), service.main.clone(), service.module_file.clone())
            })
            .collect();

        assert_eq!(first_view, second_view, "Web service discovery order must be stable");
        let mut expected = vec![(
            "Alpha".to_string(),
            services_dir.join("Alpha.xml"),
            Some(services_dir.join("Alpha/Ext/Module.bsl")),
        )];
        if case_twin {
            expected.push(("alpha".to_string(), services_dir.join("alpha.xml"), None));
        }
        expected.push((
            "Beta".to_string(),
            services_dir.join("Beta.xml"),
            Some(services_dir.join("Beta/Ext/Module.bsl")),
        ));
        // Gamma is no case twin, so this rides on every volume: an `Ext` child
        // that is not `Module.bsl` is not a module body.
        expected.push(("Gamma".to_string(), services_dir.join("Gamma.xml"), None));
        assert_eq!(first_view, expected);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn discover_integration_service_structure_finds_dir_xml_and_module_stably() {
        let root = stdx::test_temp::unique_dir("bsl_discover_integration_service");
        let services_dir = collection_dir(&bsl_conventions::RealFs, &root, "IntegrationServices");
        std::fs::create_dir_all(services_dir.join("Alpha/Ext")).unwrap();
        std::fs::create_dir_all(services_dir.join("Beta/Ext")).unwrap();
        std::fs::create_dir_all(services_dir.join("Gamma/Ext")).unwrap();
        let case_twin = fs_keeps_case_distinct(&services_dir);
        if case_twin {
            std::fs::create_dir_all(services_dir.join("alpha/Ext")).unwrap();
        }

        std::fs::write(services_dir.join("Alpha.xml"), "<MetaDataObject/>").unwrap();
        std::fs::write(services_dir.join("Beta.xml"), "<MetaDataObject/>").unwrap();
        std::fs::write(services_dir.join("Gamma.xml"), "<MetaDataObject/>").unwrap();
        std::fs::write(services_dir.join("Alpha/Ext/Module.bsl"), "// alpha module").unwrap();
        std::fs::write(services_dir.join("Beta/Ext/Module.bsl"), "// beta module").unwrap();
        std::fs::write(services_dir.join("Gamma/Ext/Module.txt"), "not a module").unwrap();
        if case_twin {
            std::fs::write(services_dir.join("alpha.xml"), "<MetaDataObject/>").unwrap();
            std::fs::write(services_dir.join("alpha/Ext/Module.txt"), "ignored").unwrap();
        }
        std::fs::write(services_dir.join("sidecar.json"), "ignored").unwrap();

        let first = discover_integration_service_structure(&root, &bsl_conventions::RealFs);
        let second = discover_integration_service_structure(&root, &bsl_conventions::RealFs);

        let first_view: Vec<_> = first
            .iter()
            .map(|service| {
                (service.name.clone(), service.main.clone(), service.module_file.clone())
            })
            .collect();
        let second_view: Vec<_> = second
            .iter()
            .map(|service| {
                (service.name.clone(), service.main.clone(), service.module_file.clone())
            })
            .collect();

        assert_eq!(first_view, second_view, "integration service discovery order must be stable");
        let mut expected = vec![(
            "Alpha".to_string(),
            services_dir.join("Alpha.xml"),
            Some(services_dir.join("Alpha/Ext/Module.bsl")),
        )];
        if case_twin {
            expected.push(("alpha".to_string(), services_dir.join("alpha.xml"), None));
        }
        expected.push((
            "Beta".to_string(),
            services_dir.join("Beta.xml"),
            Some(services_dir.join("Beta/Ext/Module.bsl")),
        ));
        // Gamma is no case twin, so this rides on every volume: an `Ext` child
        // that is not `Module.bsl` is not a module body.
        expected.push(("Gamma".to_string(), services_dir.join("Gamma.xml"), None));
        assert_eq!(first_view, expected);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn discover_http_service_structure_matches_directory_load() {
        use std::collections::BTreeSet;

        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/designer");

        let discovered: BTreeSet<String> =
            discover_http_service_structure(Path::new(root), &bsl_conventions::RealFs)
                .into_iter()
                .map(|service| service.name)
                .collect();

        let config = load_from_directory(root).unwrap();
        let from_load: BTreeSet<String> =
            config.http_services().iter().map(|service| service.name().to_string()).collect();

        assert_eq!(discovered, from_load, "HTTP service discovery must match the directory loader");
    }

    #[test]
    fn discover_web_service_structure_matches_directory_load() {
        use std::collections::BTreeSet;

        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/designer");

        let discovered: BTreeSet<String> =
            discover_web_service_structure(Path::new(root), &bsl_conventions::RealFs)
                .into_iter()
                .map(|service| service.name)
                .collect();

        let config = load_from_directory(root).unwrap();
        let from_load: BTreeSet<String> =
            config.web_services().iter().map(|service| service.name().to_string()).collect();

        assert_eq!(discovered, from_load, "Web service discovery must match the directory loader");
    }

    #[test]
    fn discover_integration_service_structure_matches_directory_load() {
        use std::collections::BTreeSet;

        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/designer");

        let discovered: BTreeSet<String> =
            discover_integration_service_structure(Path::new(root), &bsl_conventions::RealFs)
                .into_iter()
                .map(|service| service.name)
                .collect();

        let config = load_from_directory(root).unwrap();
        let from_load: BTreeSet<String> = config
            .integration_services()
            .iter()
            .map(|service| service.name().to_string())
            .collect();

        assert_eq!(
            discovered, from_load,
            "integration service discovery must match the directory loader"
        );
    }

    #[test]
    fn parse_http_service_from_text_preserves_nested_url_template_methods() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <HTTPService uuid="4797cd39-952d-4e4d-9685-014e4d5a8e25">
        <Properties>
            <Name>HTTPСервис1</Name>
            <RootURL>http</RootURL>
        </Properties>
        <ChildObjects>
            <URLTemplate uuid="7124b2c7-d38e-40b9-a934-e6eb9de99340">
                <Properties>
                    <Name>URLTemplate1</Name>
                    <Template>/storage/{Storage}/{ID}</Template>
                </Properties>
                <ChildObjects>
                    <Method uuid="605f52a9-e95b-4900-9e41-449d7da01348">
                        <Properties>
                            <Name>GET</Name>
                            <HTTPMethod>GET</HTTPMethod>
                            <Handler>URLTemplate1GET</Handler>
                        </Properties>
                    </Method>
                    <Method uuid="462355c3-a1d9-488b-91ea-979f880f910f">
                        <Properties>
                            <Name>POST</Name>
                            <HTTPMethod>POST</HTTPMethod>
                            <Handler>URLTemplate1POST</Handler>
                        </Properties>
                    </Method>
                </ChildObjects>
            </URLTemplate>
        </ChildObjects>
    </HTTPService>
</MetaDataObject>"#;

        let service =
            parse_http_service_from_text(xml, "HTTPСервис1").expect("HTTP service should parse");

        assert_eq!(service.name(), "HTTPСервис1");
        assert_eq!(service.root_url(), "http");
        assert_eq!(service.url_templates().len(), 1);

        let template = &service.url_templates()[0];
        assert_eq!(template.name(), "URLTemplate1");
        assert_eq!(template.template(), "/storage/{Storage}/{ID}");
        assert_eq!(template.methods().len(), 2);

        assert_eq!(template.methods()[0].name(), "GET");
        assert_eq!(template.methods()[0].handler(), "URLTemplate1GET");
        assert_eq!(template.methods()[1].name(), "POST");
        assert_eq!(template.methods()[1].handler(), "URLTemplate1POST");
    }

    #[test]
    fn parse_web_service_from_text_preserves_operation_handlers() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <WebService uuid="0b4a4c9c-76e9-455c-9471-249051a8301d">
        <Properties>
            <Name>WebСервис1</Name>
            <Namespace>test.com</Namespace>
        </Properties>
        <ChildObjects>
            <Operation uuid="bc99d837-aee6-40ee-8940-3a81dddf477c">
                <Properties>
                    <Name>Операция1</Name>
                    <ProcedureName>Операция1</ProcedureName>
                </Properties>
                <ChildObjects/>
            </Operation>
            <Operation uuid="bc09d837-aee6-40ee-8940-3a81dddf477c">
                <Properties>
                    <Name>ОперацияБезОбработчика</Name>
                    <ProcedureName/>
                </Properties>
                <ChildObjects/>
            </Operation>
        </ChildObjects>
    </WebService>
</MetaDataObject>"#;

        let service =
            parse_web_service_from_text(xml, "WebСервис1").expect("web service should parse");

        assert_eq!(service.name(), "WebСервис1");
        assert_eq!(service.namespace(), "test.com");
        assert_eq!(service.operations().len(), 2);

        let operation = &service.operations()[0];
        assert_eq!(operation.name(), "Операция1");
        assert_eq!(operation.procedure_name(), "Операция1");

        let empty_operation = &service.operations()[1];
        assert_eq!(empty_operation.name(), "ОперацияБезОбработчика");
        assert_eq!(empty_operation.procedure_name(), "");
    }

    #[test]
    fn parse_integration_service_from_text_preserves_channel_handlers() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <IntegrationService uuid="c512a1cd-1240-4e46-8bad-8b7b27c5c25a">
        <Properties>
            <Name>ОбменСообщениями</Name>
        </Properties>
        <ChildObjects>
            <IntegrationServiceChannel uuid="1ef0581c-b1d8-4115-87f1-7856f6c06bb6">
                <Properties>
                    <Name>input_from_SM_normal_priority</Name>
                    <MessageDirection>Receive</MessageDirection>
                    <ReceiveMessageProcessing>ОбработатьСообщениеОбычныйПриоритет</ReceiveMessageProcessing>
                </Properties>
            </IntegrationServiceChannel>
            <IntegrationServiceChannel uuid="b017ac62-a4a2-47bd-b963-50e0764a7d4e">
                <Properties>
                    <Name>output_to_SM_high_priority</Name>
                    <MessageDirection>Send</MessageDirection>
                    <ReceiveMessageProcessing/>
                </Properties>
            </IntegrationServiceChannel>
            <IntegrationServiceChannel uuid="c017ac62-a4a2-47bd-b963-50e0764a7d4e">
                <Properties>
                    <Name>input_from_SM_empty_handler</Name>
                    <MessageDirection>Receive</MessageDirection>
                    <ReceiveMessageProcessing/>
                </Properties>
            </IntegrationServiceChannel>
        </ChildObjects>
    </IntegrationService>
</MetaDataObject>"#;

        let service = parse_integration_service_from_text(xml, "ОбменСообщениями")
            .expect("integration service should parse");

        assert_eq!(service.name(), "ОбменСообщениями");
        assert_eq!(service.channels().len(), 3);

        let handlers: Vec<_> = service.receive_handlers().collect();
        assert_eq!(handlers, vec!["ОбработатьСообщениеОбычныйПриоритет"]);
        assert_eq!(service.channels()[0].name(), "input_from_SM_normal_priority");
        assert_eq!(
            service.channels()[0].receive_message_processing(),
            "ОбработатьСообщениеОбычныйПриоритет"
        );
        assert_eq!(service.channels()[1].name(), "output_to_SM_high_priority");
        assert_eq!(service.channels()[1].receive_message_processing(), "");
        assert_eq!(service.channels()[2].name(), "input_from_SM_empty_handler");
        assert_eq!(service.channels()[2].receive_message_processing(), "");
    }

    #[test]
    fn loads_data_processors_with_attributes() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/designer");
        let config = load_from_directory(path).unwrap();

        let mdo = config
            .find_metadata_object(
                crate::metadata_object::MdoType::DataProcessor,
                "ТестоваяОбработка",
            )
            .expect("ТестоваяОбработка not loaded");
        assert_eq!(
            mdo.attributes.len(),
            2,
            "expected 2 user attributes (no standard for DataProcessor)"
        );
        assert!(mdo.find_attribute("АдресСайта").is_some());
        assert!(mdo.find_attribute("СоздаватьГруппы").is_some());
    }

    #[test]
    fn loads_reports_with_attributes() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/designer");
        let config = load_from_directory(path).unwrap();

        let mdo = config
            .find_metadata_object(crate::metadata_object::MdoType::Report, "ТестовыйОтчёт")
            .expect("ТестовыйОтчёт not loaded");
        assert_eq!(mdo.attributes.len(), 1);
        assert!(mdo.find_attribute("ПериодОтчёта").is_some());
    }

    #[test]
    fn test_load_protected_module() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/designer");
        let config = load_from_directory(path).unwrap();

        let protected_module = config.find_common_module("ЗащищенныйМодуль");
        assert!(protected_module.is_some(), "ЗащищенныйМодуль not found");

        let module = protected_module.unwrap();
        assert!(module.is_protected(), "Module should be protected");
        assert!(module.uri().is_none(), "Protected module should not have URI");
        assert!(module.is_server(), "Should be server module");
        assert!(module.is_server_call(), "Should have server call");
    }

    #[test]
    #[ignore]
    fn test_load_enum_values_from_doc3() {
        let Some(doc3_path) = home_checkout("src/doc3/src/cf") else {
            eprintln!("Skipping test: neither HOME nor USERPROFILE is set");
            return;
        };

        if !doc3_path.exists() {
            eprintln!("Skipping test: doc3 project not found at {}", doc3_path.display());
            return;
        }

        let config = load_from_directory(&doc3_path).expect("Failed to load doc3 configuration");

        let enums: Vec<_> = config
            .metadata_objects()
            .iter()
            .filter(|obj| obj.mdo_type == crate::metadata_object::MdoType::Enum)
            .collect();

        println!("Total Enums loaded: {}", enums.len());
        assert!(!enums.is_empty(), "No enums loaded");

        println!("\nFirst 10 Enums:");
        for (i, enum_obj) in enums.iter().take(10).enumerate() {
            println!("  {}: {} (values: {})", i + 1, enum_obj.name, enum_obj.enum_values.len());
        }

        let target_name = "СпособыУстановкиКурсаВалюты";
        let target_enum_specific = enums.iter().find(|e| e.name == target_name);

        if let Some(enum_obj) = target_enum_specific {
            println!("\n✅ Found target enum: {}", target_name);
            println!("  EnumValues count: {}", enum_obj.enum_values.len());
            for (i, ev) in enum_obj.enum_values.iter().enumerate() {
                println!("    {}: {}", i + 1, ev.name);
            }
        } else {
            println!("\n❌ Target enum '{}' NOT FOUND", target_name);
            println!("\nAll enum names:");
            for (i, e) in enums.iter().enumerate() {
                println!("  {}: {}", i + 1, e.name);
            }
        }

        let target_enum = enums.iter().find(|e| !e.enum_values.is_empty());

        if let Some(enum_obj) = target_enum {
            println!("✅ Found enum: {}", enum_obj.name);
            println!("  EnumValues count: {}", enum_obj.enum_values.len());

            assert!(!enum_obj.enum_values.is_empty(), "EnumValues should not be empty");

            println!("  First 5 EnumValues:");
            for (i, ev) in enum_obj.enum_values.iter().take(5).enumerate() {
                println!("    {}: {} (uuid: {})", i + 1, ev.name, ev.uuid);
            }

            if let Some(first_value) = enum_obj.enum_values.first() {
                let found = enum_obj.find_enum_value(&first_value.name);
                assert!(found.is_some(), "find_enum_value should work");

                let found_lower = enum_obj.find_enum_value(&first_value.name.fold_lower());
                assert!(found_lower.is_some(), "find_enum_value should be case-insensitive");
            }
        } else {
            panic!("❌ Enum 'ЗаданияОчередиОбновленияПрав' not found");
        }
    }

    #[test]
    #[ignore]
    fn test_niagara_field_resolution() {
        let Some(path) = home_checkout("src/niagara_ut/src/cf") else { return };
        if !path.exists() {
            return;
        }
        let config = load_from_directory(path).unwrap();

        let kl = config
            .metadata_objects()
            .iter()
            .find(|o| o.name == "КартыЛояльности" && o.mdo_type == MdoType::Catalog);
        if let Some(kl) = kl {
            println!("КартыЛояльности: {} attrs", kl.attributes.len());
            for a in &kl.attributes {
                println!("  {}", a.name);
            }
            assert!(kl.attributes.iter().any(|a| a.name == "Партнер"), "Партнер not found");
            assert!(kl.attributes.iter().any(|a| a.name == "Статус"), "Статус not found");
        } else {
            println!("КартыЛояльности not found in metadata");
        }

        let reg =
            config.registers().iter().find(|r| r.name() == "СостояниеАдресовЭлектроннойПочты");
        if let Some(reg) = reg {
            println!(
                "Регистр: dims={}, res={}, attrs={}",
                reg.dimensions().len(),
                reg.resources().len(),
                reg.attributes().len()
            );
            for d in reg.dimensions() {
                println!("  dim: {}", d.name());
            }
            for r in reg.resources() {
                println!("  res: {}", r.name());
            }
            for a in reg.attributes() {
                println!("  attr: {}", a.name());
            }
        } else {
            println!("Register not found");
        }

        let p = config
            .metadata_objects()
            .iter()
            .find(|o| o.name == "Партнеры" && o.mdo_type == MdoType::Catalog);
        if let Some(p) = p {
            for ts in &p.tabular_sections {
                if ts.name() == "КонтактнаяИнформация" {
                    println!("ТЧ КонтактнаяИнформация: {} attrs", ts.attributes().len());
                    for a in ts.attributes() {
                        println!("  {}", a.name());
                    }
                }
            }
        } else {
            println!("Партнеры not found");
        }
    }

    #[test]
    #[ignore]
    fn test_load_from_doc3_project() {
        let Some(doc3_path) = home_checkout("src/doc3/src/cf") else {
            eprintln!("Skipping test: neither HOME nor USERPROFILE is set");
            return;
        };

        if !doc3_path.exists() {
            eprintln!("Skipping test: doc3 project not found at {}", doc3_path.display());
            return;
        }

        let config = load_from_directory(&doc3_path).expect("Failed to load doc3 configuration");

        println!("Total registers loaded: {}", config.registers().len());

        let info_registers: Vec<_> =
            config.registers().iter().filter(|r| r.is_information_register()).collect();

        println!("InformationRegisters count: {}", info_registers.len());

        println!("\nFirst 20 InformationRegisters:");
        for (i, reg) in info_registers.iter().take(20).enumerate() {
            println!("  {}: {}", i + 1, reg.name());
        }

        println!("\nRegisters containing 'Значения':");
        for reg in info_registers.iter() {
            if reg.name().contains("Значения") {
                println!("  - {}", reg.name());
            }
        }

        println!("\nRegisters containing 'Действий':");
        for reg in info_registers.iter() {
            if reg.name().contains("Действий") {
                println!("  - {}", reg.name());
            }
        }

        println!("\nRegisters containing 'Писем':");
        for reg in info_registers.iter() {
            if reg.name().contains("Писем") {
                println!("  - {}", reg.name());
            }
        }

        let target_register = config.find_register("ЗначенияДействийПриОбработкеПисем");

        if let Some(register) = target_register {
            println!("✅ Found register: {}", register.name());
            println!("  Type: {:?}", register.mdo_type());
            println!("  Dimensions: {}", register.dimensions().len());
            println!("  Resources: {}", register.resources().len());
            println!("  Attributes: {}", register.attributes().len());

            for dim in register.dimensions() {
                println!("    Dimension: {}", dim.name());
            }

            for res in register.resources() {
                println!("    Resource: {} - Type: {:?}", res.name(), res.attr_type());
            }

            for attr in register.attributes() {
                println!("    Attribute: {} - Type: {:?}", attr.name(), attr.attr_type());
            }

            assert!(register.is_information_register(), "Should be InformationRegister");
        } else {
            panic!(
                "❌ Register 'ЗначенияДействийПриОбработкеПисем' not found in loaded configuration!"
            );
        }
    }

    #[test]
    #[ignore]
    fn test_catalog_xml_only_without_directory() {
        let Some(doc3_path) = home_checkout("src/doc3/src/cf") else {
            eprintln!("Skipping test: neither HOME nor USERPROFILE is set");
            return;
        };

        if !doc3_path.exists() {
            eprintln!("Skipping test: doc3 project not found at {}", doc3_path.display());
            return;
        }

        let config = load_from_directory(&doc3_path).expect("Failed to load doc3 configuration");

        let catalog_name = "ПоставляемыеДополнительныеОтчетыИОбработки";

        let xml_path = doc3_path.join("Catalogs").join(format!("{catalog_name}.xml"));
        let dir_path = doc3_path.join("Catalogs").join(catalog_name);
        assert!(xml_path.exists(), "XML file should exist");
        assert!(!dir_path.exists(), "Directory should NOT exist (this is the test case)");

        let exists =
            config.has_metadata_object(crate::metadata_object::MdoType::Catalog, catalog_name);
        assert!(exists, "Catalog '{}' should be loaded from XML-only file", catalog_name);
    }
}

#[cfg(test)]
mod case_parity_tests {
    //! По контролю на каждую функцию discovery/загрузки: фильтры листингов и
    //! пробы сконструированных имён сидят в независимых функциях, представитель
    //! одной не исполняет остальные.

    use super::*;
    use crate::traits::MdObject;

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let root = stdx::test_temp::unique_dir(&format!("bsl_case_parity_{tag}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn write(path: &std::path::Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    const COMMON_XML: &str = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
        "<MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\">",
        "<CommonModule uuid=\"00000000-0000-0000-0000-000000000001\">",
        "<Properties><Name>X</Name><Server>true</Server></Properties>",
        "</CommonModule></MetaDataObject>"
    );

    #[test]
    fn discovery_of_a_common_module_takes_case_variant_probes() {
        let root = temp_root("cm");
        write(&root.join("CommonModules/X.xml"), COMMON_XML);
        write(&root.join("CommonModules/X/EXT/MODULE.BSL"), "// тело");
        let found = discover_common_module_structure(&root, &bsl_conventions::RealFs);
        assert_eq!(found.len(), 1);
        let expected = "EXT/MODULE.BSL";
        assert!(
            found[0].module_file.as_deref().is_some_and(|p| p.ends_with(expected)),
            "тело найдено и несёт написание {expected}: {:?}",
            found[0].module_file
        );
    }

    #[test]
    fn discovery_of_services_takes_case_variant_probes() {
        let root = temp_root("svc");
        write(&root.join("HTTPServices/S.xml"), "<x/>");
        write(&root.join("HTTPServices/S/EXT/MODULE.BSL"), "//");
        write(&root.join("WebServices/W.xml"), "<x/>");
        write(&root.join("WebServices/W/EXT/MODULE.BSL"), "//");
        write(&root.join("IntegrationServices/I.xml"), "<x/>");
        write(&root.join("IntegrationServices/I/EXT/MODULE.BSL"), "//");
        let expected = "EXT/MODULE.BSL";
        let http = discover_http_service_structure(&root, &bsl_conventions::RealFs);
        assert!(http[0].module_file.as_deref().is_some_and(|p| p.ends_with(expected)));
        let web = discover_web_service_structure(&root, &bsl_conventions::RealFs);
        assert!(web[0].module_file.as_deref().is_some_and(|p| p.ends_with(expected)));
        let integration = discover_integration_service_structure(&root, &bsl_conventions::RealFs);
        assert!(integration[0].module_file.as_deref().is_some_and(|p| p.ends_with(expected)));
    }

    #[test]
    fn discovery_listing_filters_take_case_variant_xml() {
        let root = temp_root("lists");
        write(&root.join("DefinedTypes/Новый.XML"), "<x/>");
        write(&root.join("ScheduledJobs/Job.XML"), "<x/>");
        write(&root.join("EventSubscriptions/Событие.XML"), "<x/>");
        assert_eq!(
            discover_defined_type_structure(&root, &bsl_conventions::RealFs).len(),
            1,
            "DefinedTypes"
        );
        assert_eq!(
            discover_scheduled_job_structure(&root, &bsl_conventions::RealFs).len(),
            1,
            "ScheduledJobs"
        );
        assert_eq!(
            discover_event_subscription_structure(&root, &bsl_conventions::RealFs).len(),
            1,
            "EventSubscriptions"
        );
    }

    #[test]
    fn discovery_of_roles_takes_case_variant_listing_and_rights_probe() {
        let root = temp_root("roles");
        write(&root.join("Roles/Роль.XML"), "<x/>");
        write(&root.join("Roles/Роль/EXT/RIGHTS.XML"), "<x/>");
        let roles = discover_role_structure(&root, &bsl_conventions::RealFs);
        assert_eq!(roles.len(), 1);
        let expected = "EXT/RIGHTS.XML";
        assert!(
            roles[0].rights.as_deref().is_some_and(|p| p.ends_with(expected)),
            "права найдены через регистронезависимую пробу: {:?}",
            roles[0].rights
        );
    }

    #[test]
    fn discovery_of_catalogs_takes_a_case_variant_sibling_and_predefined() {
        let root = temp_root("cat");
        std::fs::create_dir_all(root.join("Catalogs/Товар")).unwrap();
        write(&root.join("Catalogs/Товар.XML"), "<x/>");
        write(&root.join("Catalogs/Товар/EXT/PREDEFINED.XML"), "<x/>");
        let found = discover_metadata_structure(&root, &bsl_conventions::RealFs);
        let catalog = found.iter().find(|m| m.name == "Товар");
        assert!(catalog.is_some(), "каталог с соседним Товар.XML обнаружен");
        let expected = "EXT/PREDEFINED.XML";
        assert!(
            catalog.unwrap().predefined.as_deref().is_some_and(|p| p.ends_with(expected)),
            "predefined найден через пробу"
        );
    }

    #[test]
    fn a_case_variant_collection_directory_is_still_the_collection() {
        let root = temp_root("coll");
        write(&root.join("CATALOGS/Товар.XML"), "<x/>");
        std::fs::create_dir_all(root.join("CATALOGS/Товар")).unwrap();
        let found = discover_metadata_structure(&root, &bsl_conventions::RealFs);
        assert!(
            found.iter().any(|m| m.name == "Товар"),
            "CATALOGS/ — та же коллекция в другом регистре"
        );
    }

    #[test]
    fn full_load_takes_a_case_variant_module_and_keeps_its_spelling_in_uri() {
        let root = temp_root("load");
        write(&root.join("COMMONMODULES/X.xml"), COMMON_XML);
        write(&root.join("COMMONMODULES/X/EXT/MODULE.BSL"), "// тело");
        let config = load_from_directory(&root).unwrap();
        let module = config.common_modules().iter().find(|m| m.name() == "X").unwrap();
        use crate::traits::Module as _;
        let expected = "COMMONMODULES/X/EXT/MODULE.BSL";
        assert_eq!(
            module.uri(),
            Some(expected),
            "URI несёт написание найденного пути, включая сегмент коллекции"
        );
    }
}

#[cfg(test)]
mod tree_source_tests {
    //! Один и тот же обход поверх двух источников: реальной ФС, которую читает
    //! резидент, и набора путей, который уже просканировал драйвер графа.

    use super::*;
    use bsl_conventions::{PathSetTree, RealFs};

    fn temp_root(tag: &str) -> PathBuf {
        let root = stdx::test_temp::unique_dir(&format!("bsl_tree_source_{tag}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn every_file_under(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                every_file_under(&path, out);
            } else {
                out.push(path);
            }
        }
    }

    /// What a scan collects: `.bsl` and `.xml`, by extension alone.
    fn scanned_universe(root: &Path) -> PathSetTree {
        let mut files = Vec::new();
        every_file_under(root, &mut files);
        PathSetTree::from_files(files.into_iter().filter(|path| {
            path.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("bsl") || e.eq_ignore_ascii_case("xml"))
        }))
    }

    fn designer_fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/designer")
    }

    /// The two sources have to discover the same structure, or the map the graph
    /// builds names files the resident's listing never names — and the pair that
    /// should merge stays two rows.
    ///
    /// The input is chosen for the one shape that separates the sources: the
    /// protected module's `Ext/` holds only `Module.bin`, which no scan collects,
    /// so its directory does not exist for the path set at all. On an input
    /// without such a directory this test is green however discovery is keyed.
    #[test]
    fn both_tree_sources_discover_the_same_structure() {
        let root = designer_fixture();
        let set = scanned_universe(&root);

        assert!(
            set.kind_of(&root.join("CommonModules/ЗащищенныйМодуль")).is_none(),
            "the fixture stopped carrying a directory a scan cannot see; without one \
             this test proves nothing",
        );

        assert_eq!(
            discover_metadata_structure(&root, &RealFs),
            discover_metadata_structure(&root, &set),
        );
        assert_eq!(
            discover_register_structure(&root, &RealFs),
            discover_register_structure(&root, &set),
        );
        assert_eq!(
            discover_defined_type_structure(&root, &RealFs),
            discover_defined_type_structure(&root, &set),
        );
        assert_eq!(
            discover_common_module_structure(&root, &RealFs),
            discover_common_module_structure(&root, &set),
        );
        assert_eq!(
            discover_event_subscription_structure(&root, &RealFs),
            discover_event_subscription_structure(&root, &set),
        );
        assert_eq!(
            discover_scheduled_job_structure(&root, &RealFs),
            discover_scheduled_job_structure(&root, &set),
        );
        assert_eq!(
            discover_subsystem_structure(&root, &RealFs),
            discover_subsystem_structure(&root, &set),
        );
        assert_eq!(discover_role_structure(&root, &RealFs), discover_role_structure(&root, &set),);
        assert_eq!(
            discover_http_service_structure(&root, &RealFs),
            discover_http_service_structure(&root, &set),
        );
        assert_eq!(
            discover_web_service_structure(&root, &RealFs),
            discover_web_service_structure(&root, &set),
        );
        assert_eq!(
            discover_integration_service_structure(&root, &RealFs),
            discover_integration_service_structure(&root, &set),
        );
    }

    /// Every conventional part of the path spelled off convention: the
    /// collection directory, the sibling XML's extension, each `Ext/` sidecar,
    /// nested `Subsystems/`. Each `discover_*` gets at least one object.
    fn off_convention_dump(root: &Path) -> Vec<PathBuf> {
        [
            "CATALOGS/Товары.XML",
            "CATALOGS/Товары/Ext/Predefined.XML",
            "Enums/Статусы.XML",
            "InformationRegisters/Цены.XML",
            "DefinedTypes/Тип.XML",
            "CommonModules/Настройки.xml",
            "CommonModules/Настройки/EXT/MODULE.BSL",
            "EventSubscriptions/Событие.XML",
            "ScheduledJobs/Задание.XML",
            "SUBSYSTEMS/Продажи.xml",
            "SUBSYSTEMS/Продажи/SUBSYSTEMS/Опт.xml",
            "Roles/Админ.xml",
            "Roles/Админ/Ext/Rights.XML",
            "HTTPServices/Сервис.xml",
            "HTTPServices/Сервис/EXT/MODULE.BSL",
            "WebServices/Веб.xml",
            "WebServices/Веб/EXT/MODULE.BSL",
            "IntegrationServices/Интеграция.xml",
            "IntegrationServices/Интеграция/EXT/MODULE.BSL",
        ]
        .iter()
        .map(|file| root.join(file))
        .collect()
    }

    /// On a case-insensitive volume a constructed spelling hits, so the resident
    /// could name a file `Ext/Module.bsl` while the graph, reading the scanned
    /// path set, names it `EXT/MODULE.BSL` — and the one object becomes two
    /// candidates. The path set only ever answers with stored paths, so equality
    /// with it is the on-disk spelling.
    #[test]
    fn both_tree_sources_agree_on_a_case_folding_tree() {
        let root = Path::new("/ws");
        let folding =
            bsl_conventions::test_support::CaseFoldingTree::from_files(off_convention_dump(root));
        let set = PathSetTree::from_files(off_convention_dump(root));

        let common = discover_common_module_structure(root, &folding);
        assert_eq!(common, discover_common_module_structure(root, &set));
        assert_eq!(
            common[0].module_file,
            Some(root.join("CommonModules/Настройки/EXT/MODULE.BSL")),
        );

        let objects = discover_metadata_structure(root, &folding);
        assert_eq!(objects, discover_metadata_structure(root, &set));
        let catalog = objects.iter().find(|mdo| mdo.name == "Товары").expect("the catalog");
        assert_eq!(catalog.main, root.join("CATALOGS/Товары.XML"));
        assert_eq!(catalog.predefined, Some(root.join("CATALOGS/Товары/Ext/Predefined.XML")));
        assert_eq!(objects.len(), 2, "{objects:?}");

        let roles = discover_role_structure(root, &folding);
        assert_eq!(roles, discover_role_structure(root, &set));
        assert_eq!(roles[0].rights, Some(root.join("Roles/Админ/Ext/Rights.XML")));

        let subsystems = discover_subsystem_structure(root, &folding);
        assert_eq!(subsystems, discover_subsystem_structure(root, &set));
        assert!(
            subsystems.iter().any(|s| s.main == root.join("SUBSYSTEMS/Продажи/SUBSYSTEMS/Опт.xml")),
            "{subsystems:?}",
        );

        let registers = discover_register_structure(root, &folding);
        assert_eq!(registers, discover_register_structure(root, &set));
        assert_eq!(registers.len(), 1);
        let defined = discover_defined_type_structure(root, &folding);
        assert_eq!(defined, discover_defined_type_structure(root, &set));
        assert_eq!(defined.len(), 1);
        let subscriptions = discover_event_subscription_structure(root, &folding);
        assert_eq!(subscriptions, discover_event_subscription_structure(root, &set));
        assert_eq!(subscriptions.len(), 1);
        let jobs = discover_scheduled_job_structure(root, &folding);
        assert_eq!(jobs, discover_scheduled_job_structure(root, &set));
        assert_eq!(jobs.len(), 1);

        let http = discover_http_service_structure(root, &folding);
        assert_eq!(http, discover_http_service_structure(root, &set));
        assert_eq!(http[0].module_file, Some(root.join("HTTPServices/Сервис/EXT/MODULE.BSL")));
        let web = discover_web_service_structure(root, &folding);
        assert_eq!(web, discover_web_service_structure(root, &set));
        assert!(web[0].module_file.is_some());
        let integration = discover_integration_service_structure(root, &folding);
        assert_eq!(integration, discover_integration_service_structure(root, &set));
        assert!(integration[0].module_file.is_some());
    }

    /// A dump that stores every name the way discovery asks for it, except
    /// where a case variant sits beside it. `Обр` lists the variant of its
    /// extension BEFORE the exact one, `Мод` lists `EXT/MODULE.BSL` before
    /// `Ext/Module.bsl`; `Alpha/` has no `Alpha.xml`, only the other object's
    /// `alpha.xml`; `Сирота/` has no XML at all.
    fn byte_exact_dump() -> [&'static str; 11] {
        [
            "Catalogs/Обр.XML",
            "Catalogs/Обр.xml",
            "Catalogs/Обр/Ext/Predefined.xml",
            "Catalogs/Только.XML",
            "Catalogs/Только/Ext/Predefined.XML",
            "Catalogs/Alpha/Ext/Predefined.xml",
            "Catalogs/alpha.xml",
            "Catalogs/Сирота/Ext/Predefined.xml",
            "CommonModules/Мод.xml",
            "CommonModules/Мод/EXT/MODULE.BSL",
            "CommonModules/Мод/Ext/Module.bsl",
        ]
    }

    /// What discovery answers over [`byte_exact_dump`] rooted at `root`.
    fn assert_byte_exact_answers(root: &Path, tree: &dyn DirTree) {
        let mut found: Vec<_> = discover_metadata_structure(root, tree)
            .into_iter()
            .map(|mdo| (mdo.name, mdo.main, mdo.predefined))
            .collect();
        found.sort();
        assert_eq!(
            found,
            vec![
                ("alpha".to_string(), root.join("Catalogs/alpha.xml"), None,),
                (
                    "Обр".to_string(),
                    root.join("Catalogs/Обр.xml"),
                    Some(root.join("Catalogs/Обр/Ext/Predefined.xml")),
                ),
                (
                    "Только".to_string(),
                    root.join("Catalogs/Только.XML"),
                    Some(root.join("Catalogs/Только/Ext/Predefined.XML")),
                ),
            ],
        );

        // The probe a full load still uses answers the same for every object
        // that has a sibling XML: discovery changed where the name comes from,
        // not which name is chosen.
        for name in ["Обр", "Только", "Alpha"] {
            let collection = root.join("Catalogs");
            let listed = discover_metadata_structure(root, tree)
                .into_iter()
                .find(|mdo| mdo.name == name)
                .map(|mdo| mdo.main);
            assert_eq!(listed, probe_sibling_xml(tree, &collection, name), "{name}");
        }

        let modules = discover_common_module_structure(root, tree);
        assert_eq!(modules.len(), 1, "{modules:?}");
        assert_eq!(modules[0].main, root.join("CommonModules/Мод.xml"));
        assert_eq!(
            modules[0].module_file,
            Some(root.join("CommonModules/Мод/Ext/Module.bsl")),
            "the exact spelling wins over a variant listed before it",
        );
    }

    /// Discovery reads the sibling `<name>.xml` off its own listing since the
    /// case-folding fix, while a full load still probes it. Where every name is
    /// stored the way it is asked for, both a path set and a case-sensitive disk
    /// have to answer as the probe always did: the exact `<name>.xml` first, the
    /// extension's case variant otherwise, and no case variant of the object's
    /// own name.
    #[test]
    fn discovery_on_a_byte_exact_tree_answers_as_the_exact_first_probe_did() {
        let root = Path::new("/ws");
        let files = || byte_exact_dump().map(|file| root.join(file));
        let set = PathSetTree::from_files(files());

        let listed = set.child_names(&root.join("Catalogs"));
        let at = |wanted: &str| listed.iter().position(|name| name == wanted);
        assert!(
            matches!((at("Обр.XML"), at("Обр.xml")), (Some(v), Some(e)) if v < e),
            "the input has to list the variant before the exact name, or it cannot tell an \
             exact-first answer from a first-match one",
        );
        assert_byte_exact_answers(root, &set);

        let dir = temp_root("byte_exact");
        if fs_keeps_case_distinct(&dir) {
            for file in byte_exact_dump() {
                write(&dir.join(file), "<x/>");
            }
            assert_byte_exact_answers(&dir, &RealFs);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// The resident reads through `ScopedFs`. Discovery asks the listing first,
    /// so an excluded entry has to stay absent from it exactly as it was from
    /// the exact probe: an excluded `Ext/` costs its object the sidecar, an
    /// excluded sibling XML costs the directory its object.
    #[test]
    fn an_excluded_entry_stays_absent_from_discovery() {
        let root = temp_root("excluded");
        for name in ["Скрытый", "Видимый", "Безымянный"] {
            write(&root.join(format!("Catalogs/{name}.xml")), "<x/>");
            write(&root.join(format!("Catalogs/{name}/Ext/Predefined.xml")), "<x/>");
        }
        let sidecar_of = |excluded: &ExcludedPaths| {
            let mut found: Vec<_> = discover_metadata_structure(&root, &ScopedFs::new(excluded))
                .into_iter()
                .map(|mdo| (mdo.name, mdo.predefined.is_some()))
                .collect();
            found.sort();
            found
        };

        // Without exclusions all three have a sidecar: the probe sees `Ext/`
        // at all, so an absent one below is the exclusion's doing.
        assert_eq!(
            sidecar_of(&ExcludedPaths::default()),
            [("Безымянный", true), ("Видимый", true), ("Скрытый", true)]
                .map(|(name, sidecar)| (name.to_string(), sidecar)),
        );

        let excluded = ExcludedPaths::new([
            root.join("Catalogs/Скрытый/Ext"),
            root.join("Catalogs/Безымянный.xml"),
        ]);
        assert_eq!(
            sidecar_of(&excluded),
            [("Видимый", true), ("Скрытый", false)]
                .map(|(name, sidecar)| (name.to_string(), sidecar)),
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Counts what a walk asks of the tree beneath it.
    struct CountingTree {
        inner: PathSetTree,
        listings: std::cell::RefCell<Vec<PathBuf>>,
        lookups: std::cell::RefCell<Vec<PathBuf>>,
    }

    impl DirTree for CountingTree {
        fn kind_of(&self, path: &Path) -> Option<bsl_conventions::EntryKind> {
            self.lookups.borrow_mut().push(path.to_path_buf());
            self.inner.kind_of(path)
        }

        fn entries(&self, dir: &Path) -> Vec<bsl_conventions::TreeEntry> {
            self.listings.borrow_mut().push(dir.to_path_buf());
            self.inner.entries(dir)
        }

        fn child_names(&self, dir: &Path) -> Vec<std::ffi::OsString> {
            self.listings.borrow_mut().push(dir.to_path_buf());
            self.inner.child_names(dir)
        }
    }

    /// Discovery already lists a collection to find its objects; the sibling
    /// `<name>.xml` of each object directory comes from that same listing.
    /// Probing it costs a lookup per object, and listing again per object
    /// makes a large collection quadratic.
    #[test]
    fn a_collection_is_listed_once_per_discovery() {
        let root = Path::new("/ws");
        let names = ["Первый", "Второй", "Третий"];
        let tree = CountingTree {
            inner: PathSetTree::from_files(names.iter().flat_map(|name| {
                [
                    root.join(format!("Catalogs/{name}.xml")),
                    root.join(format!("Catalogs/{name}/Ext/Predefined.xml")),
                ]
            })),
            listings: Default::default(),
            lookups: Default::default(),
        };

        let found = discover_metadata_structure(root, &tree);
        assert_eq!(found.len(), names.len(), "{found:?}");

        let collection = root.join("Catalogs");
        let listed = tree.listings.borrow().iter().filter(|dir| **dir == collection).count();
        assert_eq!(listed, 1, "the collection directory is listed once");
        let sibling_lookups: Vec<_> = tree
            .lookups
            .borrow()
            .iter()
            .filter(|path| {
                names.iter().any(|name| **path == collection.join(format!("{name}.xml")))
            })
            .cloned()
            .collect();
        assert_eq!(sibling_lookups, Vec::<PathBuf>::new(), "a sibling XML is read off the listing");
    }

    /// A dump may place an object's directory behind a symlink. The kind has to
    /// be the TARGET's, or the object takes the branch that has no sidecar and
    /// its `Ext/Predefined.xml` is silently dropped — while the loader beside
    /// this one, which follows the link, still parses it.
    #[cfg(unix)]
    #[test]
    fn an_object_behind_a_directory_symlink_keeps_its_predefined_sidecar() {
        let root = temp_root("symlink");
        let target = root.join("общее/Товары");
        write(&target.join("Ext/Predefined.xml"), "<PredefinedItems/>");
        write(&root.join("Catalogs/Товары.xml"), "<MetaDataObject/>");
        std::os::unix::fs::symlink(&target, root.join("Catalogs/Товары")).unwrap();

        let found = discover_metadata_structure(&root, &RealFs);
        let object = found.iter().find(|mdo| mdo.name == "Товары").expect("the catalog is listed");
        assert!(object.predefined.is_some(), "the sidecar behind the link was dropped: {object:?}",);
    }

    /// The protected module is found through this input on the real filesystem
    /// too — the one above cannot say so, because there the directory exists.
    #[test]
    fn a_common_module_without_a_directory_is_still_listed() {
        let root = temp_root("no_dir");
        write(&root.join("CommonModules/Защищенный.xml"), "<MetaDataObject/>");

        let found = discover_common_module_structure(&root, &RealFs);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "Защищенный");
        assert_eq!(found[0].module_file, None, "no body, and none invented");

        let set = scanned_universe(&root);
        assert_eq!(discover_common_module_structure(&root, &set), found);
    }

    #[test]
    fn semantic_loaders_omit_inspection_properties_and_keep_semantic_facts() {
        let catalog_xml = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xs="http://www.w3.org/2001/XMLSchema">
  <Catalog uuid="11111111-1111-1111-1111-111111111111">
    <Properties>
      <Name>Товары</Name>
      <Synonym><v8:item><v8:lang>ru</v8:lang><v8:content>Товары</v8:content></v8:item></Synonym>
      <CodeLength>9</CodeLength>
    </Properties>
    <ChildObjects>
      <Attribute uuid="22222222-2222-2222-2222-222222222222">
        <Properties>
          <Name>Артикул</Name>
          <Type><v8:Type>xs:string</v8:Type></Type>
        </Properties>
      </Attribute>
    </ChildObjects>
  </Catalog>
</MetaDataObject>"#;
        let register_xml = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xs="http://www.w3.org/2001/XMLSchema">
  <InformationRegister uuid="33333333-3333-3333-3333-333333333333">
    <Properties>
      <Name>Цены</Name>
      <WriteMode>RecorderSubordinate</WriteMode>
      <InformationRegisterPeriodicity>Second</InformationRegisterPeriodicity>
    </Properties>
    <ChildObjects>
      <Dimension uuid="44444444-4444-4444-4444-444444444444">
        <Properties>
          <Name>Товар</Name>
          <Type><v8:Type>xs:string</v8:Type></Type>
        </Properties>
      </Dimension>
    </ChildObjects>
  </InformationRegister>
</MetaDataObject>"#;

        let full_cat =
            parse_metadata_object_from_texts(MdoType::Catalog, catalog_xml, None).unwrap();
        let sem_cat =
            parse_metadata_object_from_texts_semantic(MdoType::Catalog, catalog_xml, None).unwrap();
        assert!(!full_cat.read_properties.members.is_empty());
        assert!(sem_cat.read_properties.members.is_empty());
        assert!(sem_cat.read_properties.synonym.is_none());
        let mut stripped_cat = full_cat;
        stripped_cat.read_properties = Default::default();
        assert_eq!(sem_cat, stripped_cat);

        let full_reg =
            parse_register_from_text(MdoType::InformationRegister, register_xml).unwrap();
        let sem_reg =
            parse_register_from_text_semantic(MdoType::InformationRegister, register_xml).unwrap();
        assert!(!full_reg.read_properties().members.is_empty());
        assert!(sem_reg.read_properties().members.is_empty());
        assert_eq!(sem_reg.recorder_subordination(), full_reg.recorder_subordination());
        assert_eq!(sem_reg.dimensions(), full_reg.dimensions());

        let root = temp_root("semantic_dir");
        write(&root.join("Configuration.xml"), "<MetaDataObject><Configuration><Properties><Name>Test</Name></Properties></Configuration></MetaDataObject>");
        write(&root.join("Catalogs/Товары.xml"), catalog_xml);
        write(&root.join("InformationRegisters/Цены.xml"), register_xml);
        write(
            &root.join("FunctionalOptions/Опция.xml"),
            "<MetaDataObject><FunctionalOption><Properties><Name>Опция</Name></Properties></FunctionalOption></MetaDataObject>",
        );
        let full_cfg = load_from_directory(&root).unwrap();
        let sem_cfg = load_from_directory_semantic(&root, &ExcludedPaths::default()).unwrap();
        assert_eq!(full_cfg.read_objects().len(), 1);
        assert!(sem_cfg.read_objects().is_empty());
        assert_eq!(
            sem_cfg.find_register("Цены").unwrap().recorder_subordination(),
            full_cfg.find_register("Цены").unwrap().recorder_subordination(),
        );
        assert!(sem_cfg
            .find_metadata_object(MdoType::Catalog, "Товары")
            .unwrap()
            .read_properties
            .members
            .is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn loads_platform_8_5_queues_and_palette_colors() {
        let queue_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xs="http://www.w3.org/2001/XMLSchema" version="2.22">
  <Queue uuid="27600d4f-f9e3-4d4c-8658-3d594b7b2693">
    <Properties>
      <Name>ТестОчередь</Name>
    </Properties>
    <ChildObjects>
      <Dimension uuid="b73fd54f-9557-42c4-9ca5-807e09d52799">
        <Properties>
          <Name>КлючРаздела</Name>
          <Type><v8:Type>xs:string</v8:Type></Type>
        </Properties>
      </Dimension>
      <Attribute uuid="9cb88086-1528-4213-82eb-64dfb6d1fb26">
        <Properties>
          <Name>ДанныеСообщения</Name>
          <Type><v8:Type>xs:string</v8:Type></Type>
        </Properties>
      </Attribute>
    </ChildObjects>
  </Queue>
</MetaDataObject>"#;
        let palette_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.22">
  <PaletteColor uuid="1695da20-3a84-41c3-b1c0-a4045d39fc6f">
    <Properties>
      <Name>ТестЦвет</Name>
      <Color>#FF0000</Color>
    </Properties>
  </PaletteColor>
</MetaDataObject>"#;

        let root = temp_root("platform_8_5_queue_palette");
        write(
            &root.join("Configuration.xml"),
            "<MetaDataObject><Configuration><Properties><Name>Test85</Name></Properties></Configuration></MetaDataObject>",
        );
        write(&root.join("Queues/ТестОчередь.xml"), queue_xml);
        write(
            &root.join("Queues/ТестОчередь/Ext/ManagerModule.bsl"),
            "Процедура МойМетод() Экспорт\nКонецПроцедуры\n",
        );
        write(&root.join("PaletteColors/ТестЦвет.xml"), palette_xml);

        let cfg = load_from_directory(&root).unwrap();
        let queue = cfg.find_metadata_object(MdoType::Queue, "ТестОчередь").expect("Queue loaded");
        assert!(queue.find_attribute("КлючРаздела").is_some(), "Queue Dimension loaded");
        assert!(queue.find_attribute("ДанныеСообщения").is_some(), "Queue Attribute loaded");
        assert!(queue.find_attribute("Позиция").is_some(), "Queue standard Position loaded");
        assert!(
            queue.find_attribute("КоличествоПопыток").is_some(),
            "Queue standard AttemptCount loaded"
        );

        let palette = cfg
            .find_metadata_object(MdoType::PaletteColor, "ТестЦвет")
            .expect("PaletteColor loaded");
        assert_eq!(palette.mdo_type, MdoType::PaletteColor);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn discovers_edt_metadata_structure() {
        let root = Path::new("/edt/src");
        let tree = bsl_conventions::PathSetTree::from_files([
            root.join("Configuration/Configuration.mdo"),
            root.join("Configuration/CommandInterface.cmi"),
            root.join("Catalogs/Товары/Товары.mdo"),
            root.join("Catalogs/Товары/ObjectModule.bsl"),
            root.join("CommonModules/Общий/Общий.mdo"),
            root.join("CommonModules/Общий/Module.bsl"),
            root.join("InformationRegisters/Цены/Цены.mdo"),
            root.join("Roles/Админ/Админ.mdo"),
            root.join("Roles/Админ/Rights.rights"),
            root.join("Subsystems/Продажи/Продажи.mdo"),
            root.join("Subsystems/Продажи/Subsystems/Опт/Опт.mdo"),
            root.join("Subsystems/Продажи/Subsystems/Опт/CommandInterface.cmi"),
            root.join("DocumentJournals/ОбщийЖурнал/ОбщийЖурнал.mdo"),
        ]);

        let mdos = discover_metadata_structure(root, &tree);
        assert_eq!(mdos.len(), 1);
        assert_eq!(mdos[0].mdo_type, MdoType::Catalog);
        assert_eq!(mdos[0].name, "Товары");
        assert_eq!(mdos[0].main, root.join("Catalogs/Товары/Товары.mdo"));

        let cms = discover_common_module_structure(root, &tree);
        assert_eq!(cms.len(), 1);
        assert_eq!(cms[0].name, "Общий");
        assert_eq!(cms[0].module_file, Some(root.join("CommonModules/Общий/Module.bsl")));

        let regs = discover_register_structure(root, &tree);
        assert_eq!(regs.len(), 1);
        assert_eq!(regs[0].mdo_type, MdoType::InformationRegister);

        let roles = discover_role_structure(root, &tree);
        assert_eq!(roles.len(), 1);
        assert_eq!(roles[0].rights, Some(root.join("Roles/Админ/Rights.rights")));

        let subs = discover_subsystem_structure(root, &tree);
        let sub_names: Vec<&str> = subs.iter().map(|s| s.name.as_str()).collect();
        assert!(sub_names.contains(&"Продажи"));
        assert!(sub_names.contains(&"Опт"));
        assert!(subs.iter().any(|s| {
            s.name == "Опт" && s.main == root.join("Subsystems/Продажи/Subsystems/Опт/Опт.mdo")
        }));

        let journals = discover_document_journal_structure(root, &tree);
        assert_eq!(journals, vec!["ОбщийЖурнал".to_string()]);

        let read_files = discover_read_metadata_files(root, &tree);
        assert!(read_files.contains(&root.join("Configuration/CommandInterface.cmi")));
        assert!(read_files
            .contains(&root.join("Subsystems/Продажи/Subsystems/Опт/CommandInterface.cmi")));
    }

    #[test]
    fn load_from_directory_loads_edt_mdo_objects_and_relative_uris() {
        use crate::traits::MdObject;
        let dir = stdx::test_temp::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(src.join("Configuration")).unwrap();
        fs::create_dir_all(src.join("Catalogs/Items")).unwrap();
        fs::create_dir_all(src.join("CommonModules/Tools")).unwrap();
        fs::write(
            src.join("Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000001"><name>Demo</name></mdclass:Configuration>"#,
        )
        .unwrap();
        fs::write(
            src.join("Catalogs/Items/Items.mdo"),
            r#"<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000002"><name>Items</name></mdclass:Catalog>"#,
        )
        .unwrap();
        fs::write(
            src.join("CommonModules/Tools/Tools.mdo"),
            r#"<mdclass:CommonModule xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000003"><name>Tools</name><server>true</server></mdclass:CommonModule>"#,
        )
        .unwrap();
        fs::write(src.join("CommonModules/Tools/Module.bsl"), "// tools").unwrap();

        let cfg = load_from_directory(&src).unwrap();
        let items = cfg
            .metadata_objects()
            .iter()
            .find(|o| o.mdo_type == MdoType::Catalog && o.name == "Items")
            .expect("EDT Catalog Items loaded");
        assert!(items.attributes.iter().any(|a| a.name == "Ссылка"), "standard Ref attribute");
        let cm = cfg
            .find_common_module_by_uri_lower("commonmodules/tools/module.bsl")
            .expect("EDT common module indexed by relative URI");
        assert_eq!(cm.name(), "Tools");
        assert!(cm.is_server());
        assert_eq!(cm.return_values_reuse(), crate::ReturnValueReuse::DontUse);

        // DefinedType, WebService operations, ReadObject, and extension Configuration.mdo namespace.
        let dt = crate::parse_defined_type_from_text(
            r#"<mdclass:DefinedType xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="11111111-1111-1111-1111-111111111111"><name>T</name><type><types>String</types></type></mdclass:DefinedType>"#,
        )
        .expect("EDT DefinedType parses without panicking");
        assert_eq!(dt.name(), "T");
        let ws = crate::xml_parser::parse_web_service_xml(
            r#"<mdclass:WebService xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="11111111-1111-1111-1111-111111111111"><name>Svc</name><operations><name>Op</name><procedureName>GetJobsCount</procedureName></operations></mdclass:WebService>"#,
            "Svc",
        )
        .unwrap();
        assert_eq!(ws.operations().len(), 1);
        assert_eq!(ws.operations()[0].procedure_name(), "GetJobsCount");
        let ext_cfg = crate::Configuration::from_xml_str(
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass/extension" uuid="12345678-1234-1234-1234-1234567890ab"><name>Расш</name><configurationExtensionPurpose>Customization</configurationExtensionPurpose></mdclass:Configuration>"#,
        )
        .unwrap();
        assert!(ext_cfg.is_extension());

        // EDT read_properties + nested subsystem qualified addresses.
        let cat = crate::xml_parser::parse_catalog_xml(
            r#"<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000001"><name>Items</name><hierarchical>true</hierarchical><codeType>String</codeType><codeLength>9</codeLength><attributes><name>Article</name><type><types>String</types></type></attributes></mdclass:Catalog>"#,
        )
        .unwrap();
        assert_eq!(cat.read_properties.hierarchical, Some(true));
        assert_eq!(cat.read_properties.code_type.as_deref(), Some("String"));
        assert_eq!(cat.read_properties.code_length, Some(9));
        assert_eq!(cat.read_properties.members.len(), 1);

        let mut sub = crate::Subsystem::new("Rules");
        sub.set_source_identity(
            Path::new("/ws"),
            Path::new("/ws/Subsystems/Operations/Subsystems/Rules/Rules.mdo"),
        );
        assert_eq!(sub.address(), "Operations.Subsystem.Rules");
        assert_eq!(sub.parent.as_deref(), Some("Operations"));

        let designer_root = dir.path().join("designer_eds");
        let dim_cmd = designer_root
            .join("ExternalDataSources/Db/Cubes/C1/DimensionTables/T1/Commands/Cmd.xml");
        fs::create_dir_all(dim_cmd.parent().unwrap()).unwrap();
        fs::write(&dim_cmd, "<MetaDataObject/>").unwrap();
        assert!(discover_read_metadata_files(&designer_root, &bsl_conventions::RealFs)
            .contains(&dim_cmd));
        assert!(is_read_metadata_file(&designer_root, &dim_cmd));
    }

    #[test]
    fn designer_and_edt_parity_across_registers_families_and_vendor_support() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let des = dir.path().join("designer");
        let edt = dir.path().join("edt");
        let write = |root: &Path, rel: &str, body: &str| {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        };

        let root_uuid = "11111111-1111-4111-8111-111111111101";
        let reg_uuid = "11111111-1111-4111-8111-111111111102";

        // Configuration + VendorSupport
        write(
            &des,
            "Configuration.xml",
            &format!(
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><Configuration uuid="{root_uuid}"><Properties><Name>App</Name></Properties></Configuration></MetaDataObject>"#
            ),
        );
        write(
            &des,
            "Ext/ParentConfigurations.bin",
            &format!("{{6,0,1,0f6a1c2e-0000-4000-8000-0000000000a1,0,0f6a1c2e-0000-4000-8000-0000000000a2,\"1.0\",\"V\",\"App\",2,1,0,{root_uuid},{root_uuid},2,0,{reg_uuid},{reg_uuid},0}}"),
        );
        write(
            &edt,
            "Configuration/Configuration.mdo",
            &format!(
                r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="{root_uuid}"><name>App</name></mdclass:Configuration>"#
            ),
        );
        write(
            &edt,
            "Configuration/Configuration.distr",
            &format!(
                r#"<distributionSupport:DistributionSupport xmlns:distributionSupport="http://g5.1c.ru/v8/dt/distribution/model" version="6"><parentConfigurationInfos id="0f6a1c2e-0000-4000-8000-0000000000a1" configName="App"><items userId="{root_uuid}" parentId="{root_uuid}" userMode="ChangesAllowed"/><items userId="{reg_uuid}" parentId="{reg_uuid}"/></parentConfigurationInfos></distributionSupport:DistributionSupport>"#
            ),
        );

        // InformationRegister + AccountingRegister + AccumulationRegister + CalculationRegister
        write(
            &des,
            "InformationRegisters/Курсы.xml",
            &format!(
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core"><InformationRegister uuid="{reg_uuid}"><Properties><Name>Курсы</Name><InformationRegisterPeriodicity>Nonperiodical</InformationRegisterPeriodicity><WriteMode>Independent</WriteMode></Properties><ChildObjects><Dimension uuid="22222222-2222-4222-8222-222222222201"><Properties><Name>Валюта</Name><Type><v8:Type>xs:string</v8:Type></Type><Indexing>DontIndex</Indexing></Properties></Dimension><Resource uuid="22222222-2222-4222-8222-222222222202"><Properties><Name>Курс</Name><Type><v8:Type>xs:decimal</v8:Type></Type></Properties></Resource></ChildObjects></InformationRegister></MetaDataObject>"#
            ),
        );
        write(
            &edt,
            "InformationRegisters/Курсы/Курсы.mdo",
            &format!(
                r#"<mdclass:InformationRegister xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="{reg_uuid}"><name>Курсы</name><dimensions uuid="22222222-2222-4222-8222-222222222201"><name>Валюта</name><type><types>String</types></type></dimensions><resources uuid="22222222-2222-4222-8222-222222222202"><name>Курс</name><type><types>Number</types></type></resources></mdclass:InformationRegister>"#
            ),
        );
        write(
            &des,
            "AccumulationRegisters/Остатки.xml",
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><AccumulationRegister uuid="22222222-2222-4222-8222-222222222203"><Properties><Name>Остатки</Name><RegisterType>Balance</RegisterType></Properties></AccumulationRegister></MetaDataObject>"#,
        );
        write(
            &edt,
            "AccumulationRegisters/Остатки/Остатки.mdo",
            r#"<mdclass:AccumulationRegister xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-4222-8222-222222222203"><name>Остатки</name></mdclass:AccumulationRegister>"#,
        );
        write(
            &des,
            "AccountingRegisters/Хозрасчетный.xml",
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><AccountingRegister uuid="22222222-2222-4222-8222-222222222204"><Properties><Name>Хозрасчетный</Name><ChartOfAccounts>ChartOfAccounts.План</ChartOfAccounts><Correspondence>true</Correspondence></Properties></AccountingRegister></MetaDataObject>"#,
        );
        write(
            &edt,
            "AccountingRegisters/Хозрасчетный/Хозрасчетный.mdo",
            r#"<mdclass:AccountingRegister xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-4222-8222-222222222204"><name>Хозрасчетный</name><chartOfAccounts>ChartOfAccounts.План</chartOfAccounts><correspondence>true</correspondence></mdclass:AccountingRegister>"#,
        );
        write(
            &des,
            "CalculationRegisters/Начисления.xml",
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><CalculationRegister uuid="22222222-2222-4222-8222-222222222205"><Properties><Name>Начисления</Name></Properties></CalculationRegister></MetaDataObject>"#,
        );
        write(
            &edt,
            "CalculationRegisters/Начисления/Начисления.mdo",
            r#"<mdclass:CalculationRegister xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-4222-8222-222222222205"><name>Начисления</name></mdclass:CalculationRegister>"#,
        );

        // DefinedType, CommonAttribute, EventSubscription, ScheduledJob, Role+Rights, Subsystem, Services
        write(
            &des,
            "DefinedTypes/Сумма.xml",
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core"><DefinedType uuid="22222222-2222-4222-8222-222222222206"><Properties><Name>Сумма</Name><Type><v8:Type>xs:decimal</v8:Type></Type></Properties></DefinedType></MetaDataObject>"#,
        );
        write(
            &edt,
            "DefinedTypes/Сумма/Сумма.mdo",
            r#"<mdclass:DefinedType xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-4222-8222-222222222206"><name>Сумма</name><type><types>Number</types></type></mdclass:DefinedType>"#,
        );
        write(
            &des,
            "CommonAttributes/Область.xml",
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core"><CommonAttribute uuid="22222222-2222-4222-8222-222222222207"><Properties><Name>Область</Name><Type><v8:Type>xs:decimal</v8:Type></Type><AutoUse>Use</AutoUse><DataSeparation>Separate</DataSeparation><SeparatedDataUse>Independently</SeparatedDataUse><ConfigurationExtensionsSeparation>Separate</ConfigurationExtensionsSeparation></Properties></CommonAttribute></MetaDataObject>"#,
        );
        write(
            &edt,
            "CommonAttributes/Область/Область.mdo",
            r#"<mdclass:CommonAttribute xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-4222-8222-222222222207"><name>Область</name><type><types>Number</types></type></mdclass:CommonAttribute>"#,
        );
        write(
            &des,
            "EventSubscriptions/Подп.xml",
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><EventSubscription uuid="22222222-2222-4222-8222-222222222208"><Properties><Name>Подп</Name><Event>OnWrite</Event><Handler>CommonModule.М.Обработчик</Handler></Properties></EventSubscription></MetaDataObject>"#,
        );
        write(
            &edt,
            "EventSubscriptions/Подп/Подп.mdo",
            r#"<mdclass:EventSubscription xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-4222-8222-222222222208"><name>Подп</name><event>OnWrite</event><handler>CommonModule.М.Обработчик</handler></mdclass:EventSubscription>"#,
        );
        write(
            &des,
            "ScheduledJobs/Регл.xml",
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><ScheduledJob uuid="22222222-2222-4222-8222-222222222209"><Properties><Name>Регл</Name><MethodName>CommonModule.М.Задание</MethodName><Predefined>true</Predefined><Use>false</Use></Properties></ScheduledJob></MetaDataObject>"#,
        );
        write(
            &edt,
            "ScheduledJobs/Регл/Регл.mdo",
            r#"<mdclass:ScheduledJob xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-4222-8222-222222222209"><name>Регл</name><methodName>CommonModule.М.Задание</methodName><predefined>true</predefined></mdclass:ScheduledJob>"#,
        );
        write(
            &des,
            "Roles/Админ.xml",
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><Role uuid="22222222-2222-4222-8222-222222222210"><Properties><Name>Админ</Name></Properties></Role></MetaDataObject>"#,
        );
        let rights_xml = r#"<Rights xmlns="http://v8.1c.ru/8.2/roles"><setForNewObjects>true</setForNewObjects><object><name>Catalog.Товары</name><right><name>Read</name><value>true</value></right></object></Rights>"#;
        write(&des, "Roles/Админ/Ext/Rights.xml", rights_xml);
        write(
            &edt,
            "Roles/Админ/Админ.mdo",
            r#"<mdclass:Role xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-4222-8222-222222222210"><name>Админ</name></mdclass:Role>"#,
        );
        write(&edt, "Roles/Админ/Rights.rights", rights_xml);
        write(
            &des,
            "Subsystems/Верх.xml",
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><Subsystem uuid="22222222-2222-4222-8222-222222222211"><Properties><Name>Верх</Name><Content/></Properties><ChildObjects><Subsystem>Низ</Subsystem></ChildObjects></Subsystem></MetaDataObject>"#,
        );
        write(
            &des,
            "Subsystems/Верх/Subsystems/Низ.xml",
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><Subsystem uuid="22222222-2222-4222-8222-222222222212"><Properties><Name>Низ</Name><Content><Item>Catalog.Товары</Item></Content></Properties></Subsystem></MetaDataObject>"#,
        );
        write(
            &edt,
            "Subsystems/Верх/Верх.mdo",
            r#"<mdclass:Subsystem xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-4222-8222-222222222211"><name>Верх</name><subsystems>Низ</subsystems></mdclass:Subsystem>"#,
        );
        write(
            &edt,
            "Subsystems/Верх/Subsystems/Низ/Низ.mdo",
            r#"<mdclass:Subsystem xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-4222-8222-222222222212"><name>Низ</name><content>Catalog.Товары</content></mdclass:Subsystem>"#,
        );
        write(
            &des,
            "HTTPServices/API.xml",
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><HTTPService uuid="22222222-2222-4222-8222-222222222213"><Properties><Name>API</Name><RootURL>api</RootURL></Properties><ChildObjects><URLTemplate><Properties><Name>T</Name><Template>/ping</Template></Properties><ChildObjects><Method><Properties><Name>Ping</Name><HTTPMethod>GET</HTTPMethod><Handler>PingGet</Handler></Properties></Method></ChildObjects></URLTemplate></ChildObjects></HTTPService></MetaDataObject>"#,
        );
        write(&des, "HTTPServices/API/Ext/Module.bsl", "");
        write(
            &edt,
            "HTTPServices/API/API.mdo",
            r#"<mdclass:HTTPService xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-4222-8222-222222222213"><name>API</name><rootURL>api</rootURL><urlTemplates><name>T</name><template>/ping</template><methods><name>Ping</name><handler>PingGet</handler></methods></urlTemplates></mdclass:HTTPService>"#,
        );
        write(&edt, "HTTPServices/API/Module.bsl", "");
        write(
            &des,
            "WebServices/SOAP.xml",
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><WebService uuid="22222222-2222-4222-8222-222222222214"><Properties><Name>SOAP</Name><Namespace>urn:test</Namespace></Properties><ChildObjects><Operation><Properties><Name>Op</Name><ProcedureName>RunOp</ProcedureName></Properties></Operation></ChildObjects></WebService></MetaDataObject>"#,
        );
        write(&des, "WebServices/SOAP/Ext/Module.bsl", "");
        write(
            &edt,
            "WebServices/SOAP/SOAP.mdo",
            r#"<mdclass:WebService xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-4222-8222-222222222214"><name>SOAP</name><namespace>urn:test</namespace><operations><name>Op</name><procedureName>RunOp</procedureName></operations></mdclass:WebService>"#,
        );
        write(&edt, "WebServices/SOAP/Module.bsl", "");
        write(
            &des,
            "IntegrationServices/Bus.xml",
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><IntegrationService uuid="22222222-2222-4222-8222-222222222215"><Properties><Name>Bus</Name></Properties><ChildObjects><IntegrationServiceChannel><Properties><Name>In</Name><ReceiveMessageProcessing>OnMsg</ReceiveMessageProcessing></Properties></IntegrationServiceChannel></ChildObjects></IntegrationService></MetaDataObject>"#,
        );
        write(&des, "IntegrationServices/Bus/Ext/Module.bsl", "");
        write(
            &edt,
            "IntegrationServices/Bus/Bus.mdo",
            r#"<mdclass:IntegrationService xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-4222-8222-222222222215"><name>Bus</name><integrationServiceChannels><name>In</name><receiveMessageProcessing>OnMsg</receiveMessageProcessing></integrationServiceChannels></mdclass:IntegrationService>"#,
        );
        write(&edt, "IntegrationServices/Bus/Module.bsl", "");

        let d_cfg = load_from_directory(&des).unwrap();
        let e_cfg = load_from_directory(&edt).unwrap();

        assert_eq!(d_cfg.registers().len(), 4);
        assert_eq!(e_cfg.registers().len(), 4);
        for d_reg in d_cfg.registers() {
            let e_reg = e_cfg.find_register(d_reg.name()).expect("matching EDT register");
            assert_eq!(d_reg.mdo_type(), e_reg.mdo_type());
            assert_eq!(d_reg.periodicity(), e_reg.periodicity());
            assert_eq!(d_reg.register_type(), e_reg.register_type());
            assert_eq!(d_reg.is_recorder_subordinate(), e_reg.is_recorder_subordinate());
            assert_eq!(d_reg.correspondence(), e_reg.correspondence());
            assert_eq!(d_reg.chart_of_accounts(), e_reg.chart_of_accounts());
            assert_eq!(d_reg.dimensions().len(), e_reg.dimensions().len());
            for (dd, ed) in d_reg.dimensions().iter().zip(e_reg.dimensions()) {
                assert_eq!(dd.indexing(), ed.indexing());
            }
        }
        assert_eq!(d_cfg.defined_types().len(), 1);
        assert_eq!(e_cfg.defined_types().len(), 1);
        assert_eq!(d_cfg.common_attribute_set().attributes.len(), 1);
        assert_eq!(e_cfg.common_attribute_set().attributes.len(), 1);
        assert_eq!(
            d_cfg.common_attribute_set().attributes[0].auto_use,
            e_cfg.common_attribute_set().attributes[0].auto_use
        );
        assert_eq!(
            d_cfg.common_attribute_set().attributes[0].data_separation,
            e_cfg.common_attribute_set().attributes[0].data_separation
        );
        assert_eq!(
            d_cfg.common_attribute_set().attributes[0].configuration_extensions_separation,
            e_cfg.common_attribute_set().attributes[0].configuration_extensions_separation
        );
        assert_eq!(d_cfg.event_subscriptions(), e_cfg.event_subscriptions());
        assert_eq!(d_cfg.scheduled_jobs(), e_cfg.scheduled_jobs());
        assert_eq!(d_cfg.roles(), e_cfg.roles());
        assert_eq!(d_cfg.subsystems().len(), 2);
        assert_eq!(e_cfg.subsystems().len(), 2);
        let d_child = d_cfg.subsystems().iter().find(|s| s.name() == "Низ").unwrap();
        let e_child = e_cfg.subsystems().iter().find(|s| s.name() == "Низ").unwrap();
        assert_eq!(d_child.address(), e_child.address());
        assert_eq!(d_child.content(), e_child.content());
        assert_eq!(
            d_cfg.http_services()[0].url_templates()[0].methods()[0].http_method(),
            e_cfg.http_services()[0].url_templates()[0].methods()[0].http_method()
        );
        assert_eq!(
            d_cfg.web_services()[0].operations()[0].procedure_name(),
            e_cfg.web_services()[0].operations()[0].procedure_name()
        );
        assert_eq!(
            d_cfg.integration_services()[0].receive_handlers().collect::<Vec<_>>(),
            e_cfg.integration_services()[0].receive_handlers().collect::<Vec<_>>()
        );

        // VendorSupport parity
        let d_vs = crate::VendorSupport::load(&des).unwrap().unwrap();
        let e_vs = crate::VendorSupport::load(&edt).unwrap().unwrap();
        assert_eq!(d_vs, e_vs);
    }

    #[test]
    fn roles_and_russian_roles_dirs_select_same_role_in_loader_and_discovery() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("Configuration.xml"),
            "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><Configuration uuid='10000000-0000-0000-0000-000000000000'><Properties><Name>Cfg</Name></Properties></Configuration></MetaDataObject>",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("Roles")).unwrap();
        std::fs::create_dir_all(root.join("Роли")).unwrap();
        std::fs::write(
            root.join("Roles/Reader.xml"),
            "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><Role uuid='10000000-0000-0000-0000-000000000001'><Properties><Name>Reader</Name></Properties></Role></MetaDataObject>",
        )
        .unwrap();
        std::fs::write(
            root.join("Роли/Reader.xml"),
            "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><Role uuid='10000000-0000-0000-0000-000000000002'><Properties><Name>Reader</Name></Properties></Role></MetaDataObject>",
        )
        .unwrap();
        let cfg = load_from_directory(root).unwrap();
        let discovered = discover_role_structure(root, &bsl_conventions::RealFs);
        assert_eq!(discovered.len(), 1);
        assert!(discovered[0].main.ends_with("Roles/Reader.xml"));
        assert_eq!(
            cfg.find_role("Reader").unwrap().uuid().to_string(),
            "10000000-0000-0000-0000-000000000001"
        );
        // Broken Roles/Reader.xml still shadows Роли/Reader.xml consistently across both loaders.
        std::fs::write(root.join("Roles/Reader.xml"), "<broken").unwrap();
        let cfg_broken = load_from_directory(root).unwrap();
        assert!(cfg_broken.find_role("Reader").is_none());

        // Case-variant roles inside Роли/ alone match discover_role_structure multiplicity.
        std::fs::remove_file(root.join("Roles/Reader.xml")).unwrap();
        std::fs::write(
            root.join("Роли/reader.xml"),
            "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><Role uuid='10000000-0000-0000-0000-000000000003'><Properties><Name>reader</Name></Properties></Role></MetaDataObject>",
        )
        .unwrap();
        assert_eq!(
            load_from_directory(root).unwrap().roles().len(),
            discover_role_structure(root, &bsl_conventions::RealFs).len()
        );

        // Designer CommonModule whose `Ext/Module.bsl` carries V8 container magic is marked protected.
        let cm_dir = root.join("CommonModules/Секрет/Ext");
        std::fs::create_dir_all(&cm_dir).unwrap();
        std::fs::write(
            root.join("CommonModules/Секрет.xml"),
            "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><CommonModule uuid='10000000-0000-0000-0000-000000000009'><Properties><Name>Секрет</Name><Server>true</Server></Properties></CommonModule></MetaDataObject>",
        )
        .unwrap();
        let mut payload = crate::source_layout::V8_CONTAINER_MAGIC.to_vec();
        payload.extend_from_slice(&[1, 0, 0, 0]);
        std::fs::write(cm_dir.join("Module.bsl"), payload).unwrap();
        let cfg_prot = load_from_directory(root).unwrap();
        use crate::traits::Module;
        let cm = cfg_prot.find_common_module("Секрет").unwrap();
        assert!(cm.is_protected());
        assert!(cm.uri().is_none());
    }

    #[test]
    fn name_only_external_data_sources_report_unknown_belonging_in_designer_and_edt() {
        let dir = stdx::test_temp::tempdir().unwrap();

        let designer = dir.path().join("designer");
        std::fs::create_dir_all(designer.join("ExternalDataSources/Склад")).unwrap();
        std::fs::write(
            designer.join("Configuration.xml"),
            "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><Configuration uuid='10000000-0000-0000-0000-000000000000'><Properties><Name>Ext</Name></Properties></Configuration></MetaDataObject>",
        )
        .unwrap();
        std::fs::write(
            designer.join("ExternalDataSources/Склад.xml"),
            "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><ExternalDataSource uuid='10000000-0000-0000-0000-000000000010'><Properties><Name>Склад</Name></Properties></ExternalDataSource></MetaDataObject>",
        )
        .unwrap();
        let d_cfg = load_from_directory(&designer).unwrap();
        let d_eds = d_cfg.find_metadata_object(MdoType::ExternalDataSource, "Склад").unwrap();
        assert_eq!(d_eds.object_belonging(), crate::ObjectBelonging::Unknown);

        let edt = dir.path().join("edt");
        std::fs::create_dir_all(edt.join("Configuration")).unwrap();
        std::fs::create_dir_all(edt.join("ExternalDataSources/Склад")).unwrap();
        std::fs::write(
            edt.join("Configuration/Configuration.mdo"),
            "<mdclass:Configuration xmlns:mdclass='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='20000000-0000-0000-0000-000000000000'><name>ExtEdt</name></mdclass:Configuration>",
        )
        .unwrap();
        std::fs::write(
            edt.join("ExternalDataSources/Склад/Склад.mdo"),
            "<mdclass:ExternalDataSource xmlns:mdclass='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='20000000-0000-0000-0000-000000000010'><name>Склад</name></mdclass:ExternalDataSource>",
        )
        .unwrap();
        let e_cfg = load_from_directory(&edt).unwrap();
        let e_eds = e_cfg.find_metadata_object(MdoType::ExternalDataSource, "Склад").unwrap();
        assert_eq!(e_eds.object_belonging(), crate::ObjectBelonging::Unknown);
    }
}
