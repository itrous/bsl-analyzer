use std::path::Path;
use std::sync::Arc;

use stdx::case::CaseExt;

use super::{heap_estimate, MetadataListingInput};

pub(super) fn service_relative_uri(
    db: &dyn crate::RootDatabase,
    root: &Path,
    module_file: vfs::FileId,
) -> Option<String> {
    let body_path = crate::vfs_helpers::get_file_path(db, module_file)?;
    let rel = body_path.strip_prefix(root).ok()?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

pub(super) fn service_name_from_main_file(
    db: &dyn crate::RootDatabase,
    main: vfs::FileId,
) -> String {
    let Some(path) = crate::vfs_helpers::get_file_path(db, main) else {
        return String::new();
    };
    if bsl_conventions::has_extension(&path, bsl_conventions::MDO_EXTENSION) {
        if let Some(dir_name) =
            path.parent().and_then(Path::file_name).map(|s| s.to_string_lossy().into_owned())
        {
            return dir_name;
        }
    }
    path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default()
}

#[salsa::interned(debug, heap_size = stdx::heap::zero)]
pub struct HTTPServiceFile<'db> {
    #[returns(copy)]
    pub main: vfs::FileId,
}

#[salsa::tracked(eviction(policy = sieve, capacity = 8192), heap_size = heap_estimate::http_service_heap, returns(clone))]
pub fn parse_http_service_query(
    db: &dyn crate::RootDatabase,
    file: HTTPServiceFile<'_>,
) -> Option<Arc<bsl_metadata::HTTPService>> {
    let _span = tracing::info_span!("parse_http_service").entered();

    let main = file.main(db);
    let main_text = db.file_text_ref(main);
    let name = service_name_from_main_file(db, main);
    bsl_metadata::parse_http_service_from_text(main_text, &name).map(Arc::new)
}

#[derive(Default, PartialEq, Eq, Debug)]
pub struct HTTPServiceIndex {
    pub(super) by_name: std::collections::HashMap<String, vfs::FileId>,
    pub(super) by_module_file: std::collections::HashMap<vfs::FileId, String>,
    pub(super) module_file_by_name: std::collections::HashMap<String, vfs::FileId>,
}

impl HTTPServiceIndex {
    pub fn lookup(&self, name: &str) -> Option<vfs::FileId> {
        self.by_name.get(&name.fold_lower()).copied()
    }

    pub fn lookup_module_file(&self, name: &str) -> Option<vfs::FileId> {
        self.module_file_by_name.get(&name.fold_lower()).copied()
    }

    pub fn name_for_module_file(&self, module_file: vfs::FileId) -> Option<&str> {
        self.by_module_file.get(&module_file).map(String::as_str)
    }
}

#[salsa::tracked(heap_size = heap_estimate::http_service_index_heap, returns(ref))]
pub fn http_service_index(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
) -> Arc<HTTPServiceIndex> {
    let _span = tracing::info_span!("http_service_index").entered();

    let entries = listing.http_services(db);
    let mut by_name = std::collections::HashMap::with_capacity(entries.len());
    let mut by_module_file = std::collections::HashMap::new();
    let mut module_file_by_name = std::collections::HashMap::new();
    for entry in entries.iter() {
        by_name.insert(entry.name.fold_lower(), entry.main);
        if let Some(module_file) = entry.module_file {
            by_module_file.insert(module_file, entry.name.fold_lower());
            module_file_by_name.insert(entry.name.fold_lower(), module_file);
        }
    }
    Arc::new(HTTPServiceIndex { by_name, by_module_file, module_file_by_name })
}

fn service_relative_uri_from_main(
    db: &dyn crate::RootDatabase,
    main: vfs::FileId,
    module_file: vfs::FileId,
) -> Option<String> {
    let main_path = crate::vfs_helpers::get_file_path(db, main)?;
    let root = if bsl_conventions::has_extension(&main_path, bsl_conventions::MDO_EXTENSION) {
        main_path.parent()?.parent()?.parent()?
    } else {
        main_path.parent()?.parent()?
    };
    service_relative_uri(db, root, module_file)
}

fn with_http_service_uri(
    db: &dyn crate::RootDatabase,
    main: vfs::FileId,
    module_file: Option<vfs::FileId>,
    service: Arc<bsl_metadata::HTTPService>,
) -> Arc<bsl_metadata::HTTPService> {
    if let Some(uri) = module_file.and_then(|body| service_relative_uri_from_main(db, main, body)) {
        if service.uri() != Some(uri.as_str()) {
            let mut updated = (*service).clone();
            updated.set_uri(uri);
            return Arc::new(updated);
        }
    }
    service
}

fn with_web_service_uri(
    db: &dyn crate::RootDatabase,
    main: vfs::FileId,
    module_file: Option<vfs::FileId>,
    service: Arc<bsl_metadata::WebService>,
) -> Arc<bsl_metadata::WebService> {
    if let Some(uri) = module_file.and_then(|body| service_relative_uri_from_main(db, main, body)) {
        if service.uri() != Some(uri.as_str()) {
            let mut updated = (*service).clone();
            updated.set_uri(uri);
            return Arc::new(updated);
        }
    }
    service
}

#[salsa::tracked(heap_size = heap_estimate::shared_http_service_heap, returns(clone))]
pub fn resolve_http_service(
    db: &dyn crate::RootDatabase,
    listing: MetadataListingInput,
    name: String,
) -> Option<Arc<bsl_metadata::HTTPService>> {
    let _span = tracing::info_span!("resolve_http_service").entered();

    let index = http_service_index(db, listing);
    let main = index.lookup(&name)?;
    let file = HTTPServiceFile::new(db, main);
    let service = parse_http_service_query(db, file)?;
    Some(with_http_service_uri(db, main, index.lookup_module_file(&name), service))
}

#[salsa::tracked(heap_size = heap_estimate::shared_http_service_heap, returns(clone))]
pub fn resolve_http_service_by_file(
    db: &dyn crate::RootDatabase,
    listing: MetadataListingInput,
    module_file: vfs::FileId,
) -> Option<Arc<bsl_metadata::HTTPService>> {
    let _span = tracing::info_span!("resolve_http_service_by_file").entered();

    let index = http_service_index(db, listing);
    let name = index.name_for_module_file(module_file)?;
    let main = index.lookup(name)?;
    let file = HTTPServiceFile::new(db, main);
    let service = parse_http_service_query(db, file)?;
    Some(with_http_service_uri(db, main, Some(module_file), service))
}

#[salsa::interned(debug, heap_size = stdx::heap::zero)]
pub struct WebServiceFile<'db> {
    #[returns(copy)]
    pub main: vfs::FileId,
}

#[salsa::tracked(eviction(policy = sieve, capacity = 8192), heap_size = heap_estimate::web_service_heap, returns(clone))]
pub fn parse_web_service_query(
    db: &dyn crate::RootDatabase,
    file: WebServiceFile<'_>,
) -> Option<Arc<bsl_metadata::WebService>> {
    let _span = tracing::info_span!("parse_web_service").entered();

    let main = file.main(db);
    let main_text = db.file_text_ref(main);
    let name = service_name_from_main_file(db, main);
    bsl_metadata::parse_web_service_from_text(main_text, &name).map(Arc::new)
}

#[derive(Default, PartialEq, Eq, Debug)]
pub struct WebServiceIndex {
    pub(super) by_name: std::collections::HashMap<String, vfs::FileId>,
    pub(super) by_module_file: std::collections::HashMap<vfs::FileId, String>,
    pub(super) module_file_by_name: std::collections::HashMap<String, vfs::FileId>,
}

impl WebServiceIndex {
    pub fn lookup(&self, name: &str) -> Option<vfs::FileId> {
        self.by_name.get(&name.fold_lower()).copied()
    }

    pub fn lookup_module_file(&self, name: &str) -> Option<vfs::FileId> {
        self.module_file_by_name.get(&name.fold_lower()).copied()
    }

    pub fn name_for_module_file(&self, module_file: vfs::FileId) -> Option<&str> {
        self.by_module_file.get(&module_file).map(String::as_str)
    }
}

#[salsa::tracked(heap_size = heap_estimate::web_service_index_heap, returns(ref))]
pub fn web_service_index(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
) -> Arc<WebServiceIndex> {
    let _span = tracing::info_span!("web_service_index").entered();

    let entries = listing.web_services(db);
    let mut by_name = std::collections::HashMap::with_capacity(entries.len());
    let mut by_module_file = std::collections::HashMap::new();
    let mut module_file_by_name = std::collections::HashMap::new();
    for entry in entries.iter() {
        by_name.insert(entry.name.fold_lower(), entry.main);
        if let Some(module_file) = entry.module_file {
            by_module_file.insert(module_file, entry.name.fold_lower());
            module_file_by_name.insert(entry.name.fold_lower(), module_file);
        }
    }
    Arc::new(WebServiceIndex { by_name, by_module_file, module_file_by_name })
}

#[salsa::tracked(heap_size = heap_estimate::shared_web_service_heap, returns(clone))]
pub fn resolve_web_service(
    db: &dyn crate::RootDatabase,
    listing: MetadataListingInput,
    name: String,
) -> Option<Arc<bsl_metadata::WebService>> {
    let _span = tracing::info_span!("resolve_web_service").entered();

    let index = web_service_index(db, listing);
    let main = index.lookup(&name)?;
    let file = WebServiceFile::new(db, main);
    let service = parse_web_service_query(db, file)?;
    Some(with_web_service_uri(db, main, index.lookup_module_file(&name), service))
}

#[salsa::tracked(heap_size = heap_estimate::shared_web_service_heap, returns(clone))]
pub fn resolve_web_service_by_file(
    db: &dyn crate::RootDatabase,
    listing: MetadataListingInput,
    module_file: vfs::FileId,
) -> Option<Arc<bsl_metadata::WebService>> {
    let _span = tracing::info_span!("resolve_web_service_by_file").entered();

    let index = web_service_index(db, listing);
    let name = index.name_for_module_file(module_file)?;
    let main = index.lookup(name)?;
    let file = WebServiceFile::new(db, main);
    let service = parse_web_service_query(db, file)?;
    Some(with_web_service_uri(db, main, Some(module_file), service))
}

#[salsa::interned(debug, heap_size = stdx::heap::zero)]
pub struct IntegrationServiceFile<'db> {
    #[returns(copy)]
    pub main: vfs::FileId,
}

#[salsa::tracked(eviction(policy = sieve, capacity = 8192), heap_size = heap_estimate::integration_service_heap, returns(clone))]
pub fn parse_integration_service_query(
    db: &dyn crate::RootDatabase,
    file: IntegrationServiceFile<'_>,
) -> Option<Arc<bsl_metadata::IntegrationService>> {
    let _span = tracing::info_span!("parse_integration_service").entered();

    let main = file.main(db);
    let main_text = db.file_text_ref(main);
    let name = service_name_from_main_file(db, main);
    bsl_metadata::parse_integration_service_from_text(main_text, &name).map(Arc::new)
}

#[derive(Default, PartialEq, Eq, Debug)]
pub struct IntegrationServiceIndex {
    pub(super) by_name: std::collections::HashMap<String, vfs::FileId>,
    pub(super) by_module_file: std::collections::HashMap<vfs::FileId, String>,
    pub(super) module_file_by_name: std::collections::HashMap<String, vfs::FileId>,
}

impl IntegrationServiceIndex {
    pub fn lookup(&self, name: &str) -> Option<vfs::FileId> {
        self.by_name.get(&name.fold_lower()).copied()
    }

    pub fn lookup_module_file(&self, name: &str) -> Option<vfs::FileId> {
        self.module_file_by_name.get(&name.fold_lower()).copied()
    }

    pub fn name_for_module_file(&self, module_file: vfs::FileId) -> Option<&str> {
        self.by_module_file.get(&module_file).map(String::as_str)
    }
}

#[salsa::tracked(heap_size = heap_estimate::integration_service_index_heap, returns(ref))]
pub fn integration_service_index(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
) -> Arc<IntegrationServiceIndex> {
    let _span = tracing::info_span!("integration_service_index").entered();

    let entries = listing.integration_services(db);
    let mut by_name = std::collections::HashMap::with_capacity(entries.len());
    let mut by_module_file = std::collections::HashMap::new();
    let mut module_file_by_name = std::collections::HashMap::new();
    for entry in entries.iter() {
        by_name.insert(entry.name.fold_lower(), entry.main);
        if let Some(module_file) = entry.module_file {
            by_module_file.insert(module_file, entry.name.fold_lower());
            module_file_by_name.insert(entry.name.fold_lower(), module_file);
        }
    }
    Arc::new(IntegrationServiceIndex { by_name, by_module_file, module_file_by_name })
}

#[salsa::tracked(heap_size = heap_estimate::shared_integration_service_heap, returns(clone))]
pub fn resolve_integration_service(
    db: &dyn crate::RootDatabase,
    listing: MetadataListingInput,
    name: String,
) -> Option<Arc<bsl_metadata::IntegrationService>> {
    let _span = tracing::info_span!("resolve_integration_service").entered();

    let index = integration_service_index(db, listing);
    let main = index.lookup(&name)?;
    let file = IntegrationServiceFile::new(db, main);
    parse_integration_service_query(db, file)
}

#[salsa::tracked(heap_size = heap_estimate::shared_integration_service_heap, returns(clone))]
pub fn resolve_integration_service_by_file(
    db: &dyn crate::RootDatabase,
    listing: MetadataListingInput,
    module_file: vfs::FileId,
) -> Option<Arc<bsl_metadata::IntegrationService>> {
    let _span = tracing::info_span!("resolve_integration_service_by_file").entered();

    let index = integration_service_index(db, listing);
    let name = index.name_for_module_file(module_file)?;
    let main = index.lookup(name)?;
    let file = IntegrationServiceFile::new(db, main);
    parse_integration_service_query(db, file)
}
