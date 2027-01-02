use std::path::Path;
use std::sync::Arc;

use stdx::case::CaseExt;

use super::{ConfigurationPathInput, MetadataDb};

pub fn get_module_type_from_uri(file_uri: &str) -> Option<bsl_metadata::ModuleType> {
    // On Windows the LSP feeds native paths (`C:\…\Forms\F\Ext\Form\Module.bsl`);
    // segment matching below keys on `/`, so a backslash path would collapse into
    // one segment and misclassify every module as Unknown — e.g. a form module
    // would lose its metadata and form-self members (`Команды`, `Элементы`) would
    // fail to resolve. Normalize separators the same way the `find_*_by_path`
    // helpers do.
    let normalized = file_uri.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();

    if parts.is_empty() {
        return None;
    }

    use bsl_conventions::{conventional_of, ConventionalName as Conv};
    if let Some(config_module) = bsl_metadata::module_path::config_module_type(&normalized) {
        return Some(config_module);
    }

    if bsl_metadata::module_path::parse_form_module_path(&normalized).is_some() {
        return Some(bsl_metadata::ModuleType::FormModule);
    }

    if bsl_metadata::module_path::parse_command_module_path(&normalized).is_some() {
        return Some(bsl_metadata::ModuleType::CommandModule);
    }

    let last_kind = conventional_of(parts[parts.len() - 1]);

    // Everything else lives in a collection, and the shape of that path has exactly
    // one specification. Deciding by "does some ancestor look like a collection"
    // let a directory far up the path take the type, and deciding by segment count
    // alone gave an ordinary file a module type it has no claim to.
    if let Some(split) =
        bsl_metadata::module_path::split_module_path_with_edt_ext(&normalized, |segment| {
            module_collection(segment).is_some()
        })
    {
        if let Some(collection) = module_collection(split.collection) {
            return collection_module_type(collection, split.module_file);
        }
    }

    // A dump also holds collections this crate has no `MdoType` for — settings
    // storages, filter criteria, document journals. Their object/manager modules are
    // still object/manager modules, and the file name says so; what the unknown
    // collection costs is the shape evidence, so the SERVICE level has to supply it.
    // Without either the path is just a file that happens to be named `ObjectModule.bsl`.
    let has_service_level =
        parts.len() >= 2 && conventional_of(parts[parts.len() - 2]) == Some(Conv::Ext);
    if has_service_level && parts.len() >= 4 {
        return match last_kind {
            Some(Conv::ObjectModule) => Some(bsl_metadata::ModuleType::ObjectModule),
            Some(Conv::ManagerModule) => Some(bsl_metadata::ModuleType::ManagerModule),
            // A record set too: four of its eight owners — sequences,
            // recalculations, an external data source's tables and cubes — are not
            // in `MdoType`, and this branch is where their paths land.
            Some(Conv::RecordSetModule) => Some(bsl_metadata::ModuleType::RecordSetModule),
            _ => None,
        };
    }

    // EDT counterparts for collections without an `MdoType` (or nested ExternalDataSources
    // tables/cubes and ChartsOfCalculationTypes recalculations), matched strictly by
    // collection structure so arbitrary files named `ObjectModule.bsl` or
    // `tools/Tables/Fixture/RecordSetModule.bsl` stay `None`.
    if parts.len() >= 3 {
        let collection = parts[parts.len() - 3];
        let folded = collection.fold_lower();
        let is_nested_eds_child =
            matches!(folded.as_str(), "tables" | "таблицы" | "cubes" | "кубы")
                && parts.len() >= 5
                && bsl_metadata::module_path::collection_directory(parts[parts.len() - 5])
                    == Some(bsl_metadata::MdoType::ExternalDataSource);
        let is_extra_collection = bsl_metadata::module_path::is_known_collection_dir(collection)
            || is_nested_eds_child
            || bsl_metadata::module_path::collection_directory(collection)
                == Some(bsl_metadata::MdoType::ExternalDataSource);
        if is_extra_collection {
            return match last_kind {
                Some(Conv::ObjectModule) => Some(bsl_metadata::ModuleType::ObjectModule),
                Some(Conv::ManagerModule) => Some(bsl_metadata::ModuleType::ManagerModule),
                Some(Conv::RecordSetModule) => Some(bsl_metadata::ModuleType::RecordSetModule),
                _ => None,
            };
        }
    }

    None
}

/// A dump directory that holds modules of one kind. The module type follows from
/// the collection and the file name TOGETHER — `Module.bsl` means a common module
/// under `CommonModules` and an HTTP service under `HTTPServices`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModuleCollection {
    Mdo(bsl_metadata::MdoType),
    CommonModules,
    HttpServices,
    WebServices,
    IntegrationServices,
    CommonCommands,
    Commands,
}

fn module_collection(segment: &str) -> Option<ModuleCollection> {
    use bsl_conventions::{conventional_of, ConventionalName as Conv};
    use bsl_metadata::mdo_collections::{by_plural_name, by_xml_dir, CollectionKind};

    if conventional_of(segment) == Some(Conv::Commands) {
        return Some(ModuleCollection::Commands);
    }
    match by_xml_dir(segment).map(|i| i.kind) {
        Some(CollectionKind::HttpService) => Some(ModuleCollection::HttpServices),
        Some(CollectionKind::WebService) => Some(ModuleCollection::WebServices),
        Some(CollectionKind::IntegrationService) => Some(ModuleCollection::IntegrationServices),
        Some(CollectionKind::CommonCommand) => Some(ModuleCollection::CommonCommands),
        _ if by_plural_name(segment).is_some_and(|i| i.kind == CollectionKind::CommonCommand) => {
            Some(ModuleCollection::CommonCommands)
        }
        _ => match bsl_metadata::module_path::collection_directory(segment) {
            Some(bsl_metadata::MdoType::CommonModule) => Some(ModuleCollection::CommonModules),
            Some(mdo) if mdo.manager_type_prefix().is_some() => Some(ModuleCollection::Mdo(mdo)),
            _ => None,
        },
    }
}

fn collection_module_type(
    collection: ModuleCollection,
    module_file: &str,
) -> Option<bsl_metadata::ModuleType> {
    use bsl_metadata::ModuleType;
    // A collection holds one kind of object, but not one FILE: the dump puts a
    // command module next to an object module. The file name has to be named
    // explicitly everywhere, or a sibling `.bsl` inherits a type it has no claim to.
    use bsl_conventions::{conventional_of, ConventionalName as Conv};
    let file_kind = conventional_of(module_file);
    match collection {
        ModuleCollection::CommonModules if file_kind == Some(Conv::Module) => {
            Some(ModuleType::CommonModule)
        }
        ModuleCollection::HttpServices if file_kind == Some(Conv::Module) => {
            Some(ModuleType::HTTPServiceModule)
        }
        ModuleCollection::WebServices if file_kind == Some(Conv::Module) => {
            Some(ModuleType::WebServiceModule)
        }
        ModuleCollection::IntegrationServices if file_kind == Some(Conv::Module) => {
            Some(ModuleType::IntegrationServiceModule)
        }
        ModuleCollection::CommonCommands if file_kind == Some(Conv::CommandModule) => {
            Some(ModuleType::CommandModule)
        }
        ModuleCollection::Commands if file_kind == Some(Conv::CommandModule) => {
            Some(ModuleType::CommandModule)
        }
        // A constant owns a module no other collection has.
        ModuleCollection::Mdo(bsl_metadata::MdoType::Constant)
            if file_kind == Some(Conv::ValueManagerModule) =>
        {
            Some(ModuleType::ValueManagerModule)
        }
        ModuleCollection::Mdo(mdo) => match file_kind {
            Some(Conv::ObjectModule) => Some(ModuleType::ObjectModule),
            Some(Conv::ManagerModule) => Some(ModuleType::ManagerModule),
            // A record set belongs to a register and to nothing else — the same
            // list `build_module_metadata` uses to load a register owner.
            Some(Conv::RecordSetModule) if mdo.is_register() => Some(ModuleType::RecordSetModule),
            _ => None,
        },
        ModuleCollection::CommonModules
        | ModuleCollection::HttpServices
        | ModuleCollection::WebServices
        | ModuleCollection::IntegrationServices
        | ModuleCollection::CommonCommands
        | ModuleCollection::Commands => None,
    }
}

#[derive(Debug, Clone)]
pub struct ModulePathInfo {
    pub mdo_type: Option<bsl_metadata::MdoType>,
    pub name: Option<String>,
    pub module_type: bsl_metadata::ModuleType,
}

pub fn parse_module_path(file_uri: &str) -> Option<ModulePathInfo> {
    // Normalize Windows separators before `/`-keyed segment matching (see
    // `get_module_type_from_uri`).
    let normalized = file_uri.replace('\\', "/");

    // Only the collections this function promises an owner for: an mdo object, or a
    // common module. The service collections (`HTTPServices`, …) have an owner of
    // their own kind and their callers resolve it elsewhere.
    let split =
        bsl_metadata::module_path::split_module_path_with_edt_ext(&normalized, |segment| {
            matches!(
                module_collection(segment),
                Some(ModuleCollection::Mdo(_) | ModuleCollection::CommonModules)
            )
        })?;
    let collection = module_collection(split.collection)?;

    let mdo_type = match collection {
        ModuleCollection::Mdo(mdo) => Some(mdo),
        _ => None,
    };
    // The module type comes from the same table `get_module_type_from_uri` reads, so
    // the two answers about one path cannot drift apart.
    let module_type = collection_module_type(collection, split.module_file)
        .unwrap_or(bsl_metadata::ModuleType::Unknown);

    Some(ModulePathInfo {
        mdo_type,
        name: Some(stdx::unicode::normalize_nfc(split.object_name).into_owned()),
        module_type,
    })
}

pub fn find_metadata_object<DB: MetadataDb>(
    db: &DB,
    path_input: ConfigurationPathInput,
    mdo_type: bsl_metadata::MdoType,
    name: &str,
) -> Option<bsl_metadata::MetadataObject> {
    let config = db.load_configuration(path_input);

    if let Some(mdo) =
        config.metadata_objects().iter().find(|mdo| mdo.mdo_type == mdo_type && mdo.name == name)
    {
        return Some(mdo.clone());
    }

    use bsl_metadata::MdoType;
    if matches!(
        mdo_type,
        MdoType::InformationRegister
            | MdoType::AccumulationRegister
            | MdoType::AccountingRegister
            | MdoType::CalculationRegister
    ) {
        config
            .registers()
            .iter()
            .find(|reg| reg.mdo_type() == mdo_type && reg.name() == name)
            .map(|reg| bsl_metadata::MetadataObject::new(mdo_type, reg.name()))
    } else {
        None
    }
}

pub(crate) fn find_common_module_by_path(
    configuration: &bsl_metadata::Configuration,
    file_path: &Path,
) -> Option<bsl_metadata::CommonModule> {
    // The configuration stores each common module's `uri` relative to the config root
    // (`CommonModules/<Имя>/Ext/Module.bsl`), while the analyzed `file_path` is absolute
    // (or scan-relative). Matching the two by full-string equality never holds, so the
    // module's metadata stayed `None` and every metadata diagnostic over it was silent.
    // Resolve by the name segment instead, the way the service matchers above already do.
    //
    // The object segment is the module's directory name, which 1C keeps identical to
    // the metadata `<Name>` (the designer enforces it) — so `find_common_module`
    // (keyed on the parsed name) resolves it. The segment comes from the shared path
    // specification and nowhere else: a scan of its own would have to repeat both the
    // accepted spellings of the directory and the rule that keeps an ancestor
    // directory from passing for the collection.
    let file_str = file_path.to_string_lossy().replace('\\', "/");
    let split = bsl_metadata::module_path::split_module_path_with_edt_ext(&file_str, |segment| {
        matches!(module_collection(segment), Some(ModuleCollection::CommonModules))
    })?;

    configuration.find_common_module(&stdx::unicode::normalize_nfc(split.object_name)).cloned()
}

/// The object segment of a service module path, taken from the shared
/// specification — the same one the module type comes from. A scan of its own put
/// the owner and the type on different rules, and the first ancestor directory
/// that happened to be named like the collection took the lookup with it.
pub(super) fn service_object_name(file_str: &str, collection: ModuleCollection) -> Option<&str> {
    let split = bsl_metadata::module_path::split_module_path_with_edt_ext(file_str, |segment| {
        module_collection(segment) == Some(collection)
    })?;
    Some(split.object_name)
}

pub(crate) fn find_http_service_by_path(
    configuration: &bsl_metadata::Configuration,
    file_path: &Path,
) -> Option<Arc<bsl_metadata::HTTPService>> {
    let file_str = file_path.to_string_lossy().replace('\\', "/");
    let name = service_object_name(&file_str, ModuleCollection::HttpServices)?;

    configuration
        .find_http_service(&stdx::unicode::normalize_nfc(name))
        .map(|hs| Arc::new(hs.clone()))
}

pub(crate) fn find_web_service_by_path(
    configuration: &bsl_metadata::Configuration,
    file_path: &Path,
) -> Option<Arc<bsl_metadata::WebService>> {
    let file_str = file_path.to_string_lossy().replace('\\', "/");
    let name = service_object_name(&file_str, ModuleCollection::WebServices)?;

    configuration
        .find_web_service(&stdx::unicode::normalize_nfc(name))
        .map(|ws| Arc::new(ws.clone()))
}

pub(crate) fn find_integration_service_by_path(
    configuration: &bsl_metadata::Configuration,
    file_path: &Path,
) -> Option<Arc<bsl_metadata::IntegrationService>> {
    let file_str = file_path.to_string_lossy().replace('\\', "/");
    let name = service_object_name(&file_str, ModuleCollection::IntegrationServices)?;

    configuration
        .find_integration_service(&stdx::unicode::normalize_nfc(name))
        .map(|svc| Arc::new(svc.clone()))
}
