use std::path::Path;

use bsl_conventions::DirTree;
use rayon::prelude::*;

use crate::metadata_object::{MdoType, MetadataObject};
use crate::scoped_fs::ScopedFs;

use super::{
    collection_dir, discover_common_attribute_structure, discover_common_module_structure,
    discover_defined_type_structure, discover_document_journal_structure,
    discover_event_subscription_structure, discover_http_service_structure,
    discover_integration_service_structure, discover_metadata_structure,
    discover_register_structure, discover_role_structure, discover_scheduled_job_structure,
    discover_subsystem_structure, discover_web_service_structure, edt_mdo_children,
    parse_common_attribute_from_text, parse_common_module_from_text, parse_defined_type_from_text,
    parse_event_subscription_from_text, parse_http_service_from_text,
    parse_integration_service_from_text, parse_metadata_object_from_texts,
    parse_metadata_object_from_texts_semantic, parse_register_from_text,
    parse_register_from_text_semantic, parse_role_from_texts, parse_scheduled_job_from_text,
    parse_subsystem_from_text, parse_web_service_from_text, relative_module_uri, LoadedMetadata,
};

/// O(1) companion-directory resolver for one collection directory.
/// Matches byte-exact names first, then Unicode NFC-equivalent stored names,
/// and falls back to the caller's raw stem so excluded directories keep their
/// original on-disk path for `is_excluded` checks.
pub(super) struct ChildDirIndex {
    exact: rustc_hash::FxHashSet<std::ffi::OsString>,
    nfc: rustc_hash::FxHashMap<String, std::ffi::OsString>,
}

impl ChildDirIndex {
    pub(super) fn from_dir(tree: &dyn DirTree, dir: &Path) -> Self {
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

    pub(super) fn resolve(&self, dir: &Path, raw_name: &str) -> std::path::PathBuf {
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

pub(super) fn load_all_edt_metadata_parallel(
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
