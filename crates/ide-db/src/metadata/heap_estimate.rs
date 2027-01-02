//! Heap-size estimators for Salsa's `memory_usage` introspection, wrapping each
//! metadata substrate's own `estimated_heap_size` so it reads `None` (a query
//! that found nothing) as zero.

use std::sync::Arc;

pub(crate) fn mdo_heap(v: &Option<Arc<bsl_metadata::MetadataObject>>) -> usize {
    v.as_ref().map_or(0, |m| m.estimated_heap_size())
}

pub(crate) fn register_heap(v: &Option<Arc<bsl_metadata::Register>>) -> usize {
    v.as_ref().map_or(0, |r| r.estimated_heap_size())
}

pub(crate) fn defined_type_heap(v: &Option<Arc<bsl_metadata::DefinedType>>) -> usize {
    v.as_ref().map_or(0, |dt| dt.estimated_heap_size())
}

pub(crate) fn common_module_heap(v: &Option<Arc<bsl_metadata::CommonModule>>) -> usize {
    v.as_ref().map_or(0, |m| m.estimated_heap_size())
}

pub(crate) fn http_service_heap(v: &Option<Arc<bsl_metadata::HTTPService>>) -> usize {
    v.as_ref().map_or(0, |s| s.estimated_heap_size())
}

pub(crate) fn web_service_heap(v: &Option<Arc<bsl_metadata::WebService>>) -> usize {
    v.as_ref().map_or(0, |s| s.estimated_heap_size())
}

pub(crate) fn integration_service_heap(v: &Option<Arc<bsl_metadata::IntegrationService>>) -> usize {
    v.as_ref().map_or(0, |s| s.estimated_heap_size())
}

pub(crate) fn event_subscription_heap(v: &Option<Arc<bsl_metadata::EventSubscription>>) -> usize {
    v.as_ref().map_or(0, |s| s.estimated_heap_size())
}

pub(crate) fn scheduled_job_heap(v: &Option<Arc<bsl_metadata::ScheduledJob>>) -> usize {
    v.as_ref().map_or(0, |j| j.estimated_heap_size())
}

pub(crate) fn role_heap(v: &Option<Arc<bsl_metadata::Role>>) -> usize {
    v.as_ref().map_or(0, |r| r.estimated_heap_size())
}

pub(crate) fn subsystem_heap(v: &Option<Arc<bsl_metadata::Subsystem>>) -> usize {
    v.as_ref().map_or(0, |s| s.estimated_heap_size())
}

pub(crate) fn read_object_heap(v: &Option<Arc<bsl_metadata::read_object::ReadObject>>) -> usize {
    v.as_ref().map_or(0, |object| object.estimated_heap_size())
}

pub(crate) fn edt_owner_children_heap(
    v: &Option<Arc<bsl_metadata::xml_parser::EdtOwnerChildren>>,
) -> usize {
    v.as_ref().map_or(0, |children| children.estimated_heap_size())
}

pub(crate) fn snapshot_dir_index_heap(v: &Arc<super::SnapshotDirIndex>) -> usize {
    v.estimated_heap_size()
}

pub(crate) fn configuration_heap(v: &Arc<bsl_metadata::Configuration>) -> usize {
    v.estimated_heap_size()
}

/// Heap of a [`super::ConfigurationPathInput`]: the `path` string's own bytes
/// (`root_revision` is `Copy`). The estimator receives the tuple of ALL
/// declared fields in order, per the fork's `heap_size = path` convention for
/// interned structs.
pub(crate) fn configuration_path_input_heap((path, _root_revision): &(String, u32)) -> usize {
    path.capacity()
}

/// Heap of a [`super::WorkspaceConfigsInput`]: the snapshot's path vecs
/// (declared + canonical) with their owned labels and roots, the closure
/// index vecs, and the optional fingerprint string.
pub(crate) fn workspace_configs_input_heap(
    (snapshot,): &(std::sync::Arc<super::WorkspaceConfigsSnapshot>,),
) -> usize {
    let paths = &snapshot.paths;
    stdx::heap::vec_bytes::<(Option<String>, std::path::PathBuf)>(paths.len())
        + paths
            .iter()
            .map(|(label, root)| label.as_ref().map_or(0, String::capacity) + root.capacity())
            .sum::<usize>()
        + stdx::heap::vec_bytes::<std::path::PathBuf>(snapshot.canonical_paths.len())
        + stdx::heap::vec_bytes::<std::path::PathBuf>(snapshot.walked_paths.len())
        + snapshot.canonical_paths.iter().map(|p| p.capacity()).sum::<usize>()
        + stdx::heap::vec_bytes::<super::RootKind>(snapshot.kinds.len())
        + stdx::heap::vec_bytes::<Option<bsl_metadata::ExtensionScope>>(
            snapshot.extension_scopes.len(),
        )
        + stdx::heap::vec_bytes::<Vec<usize>>(snapshot.closures.len())
        + snapshot.closures.iter().map(|c| stdx::heap::vec_bytes::<usize>(c.len())).sum::<usize>()
        + snapshot.fingerprint.as_ref().map_or(0, String::capacity)
        + snapshot.compilation_overrides.compatibility_mode.as_ref().map_or(0, String::capacity)
        + snapshot
            .external_owners
            .iter()
            .map(|(_, owner)| {
                owner
                    .compilation_root()
                    .map_or(0, |root| root.path.capacity() + root.canonical_path.capacity())
            })
            .sum::<usize>()
        + stdx::heap::vec_bytes::<(usize, bsl_config::ExternalConfigurationOwner)>(
            snapshot.external_owners.len(),
        )
        + snapshot.source_exclusions.heap_bytes()
}

/// Heap of a [`super::MetadataListingInput`]: the per-family `Arc<Vec<_>>`
/// entry lists plus each entry's owned name string (the other entry fields —
/// `FileId`s, the MDO kind — are `Copy`). New heap-owning listing families
/// must be added here too.
#[allow(
    clippy::type_complexity,
    reason = "mirrors the field tuple of `MetadataListingInput` exactly"
)]
pub(crate) fn metadata_listing_input_heap(
    fields: &(
        Arc<Vec<super::MdoEntry>>,
        Arc<Vec<super::DefinedTypeEntry>>,
        Arc<Vec<super::CommonModuleEntry>>,
        Arc<Vec<super::EventSubscriptionEntry>>,
        Arc<Vec<super::ScheduledJobEntry>>,
        Arc<Vec<super::RoleEntry>>,
        Arc<Vec<super::HTTPServiceEntry>>,
        Arc<Vec<super::WebServiceEntry>>,
        Arc<Vec<super::IntegrationServiceEntry>>,
        Arc<Vec<super::SubsystemEntry>>,
        Arc<Vec<super::CommonAttributeEntry>>,
        Arc<Vec<super::DocumentJournalEntry>>,
        bool,
    ),
) -> usize {
    let (
        entries,
        defined_types,
        common_modules,
        event_subscriptions,
        scheduled_jobs,
        roles,
        http_services,
        web_services,
        integration_services,
        subsystems,
        common_attributes,
        document_journals,
        _document_journals_incomplete,
    ) = fields;

    stdx::heap::vec_bytes::<super::MdoEntry>(entries.len())
        + entries.iter().map(|e| e.name.capacity()).sum::<usize>()
        + stdx::heap::vec_bytes::<super::DefinedTypeEntry>(defined_types.len())
        + defined_types.iter().map(|e| e.name.capacity()).sum::<usize>()
        + stdx::heap::vec_bytes::<super::CommonModuleEntry>(common_modules.len())
        + common_modules.iter().map(|e| e.name.capacity()).sum::<usize>()
        + stdx::heap::vec_bytes::<super::EventSubscriptionEntry>(event_subscriptions.len())
        + event_subscriptions.iter().map(|e| e.name.capacity()).sum::<usize>()
        + stdx::heap::vec_bytes::<super::ScheduledJobEntry>(scheduled_jobs.len())
        + scheduled_jobs.iter().map(|e| e.name.capacity()).sum::<usize>()
        + stdx::heap::vec_bytes::<super::RoleEntry>(roles.len())
        + roles.iter().map(|e| e.name.capacity()).sum::<usize>()
        + stdx::heap::vec_bytes::<super::HTTPServiceEntry>(http_services.len())
        + http_services.iter().map(|e| e.name.capacity()).sum::<usize>()
        + stdx::heap::vec_bytes::<super::WebServiceEntry>(web_services.len())
        + web_services.iter().map(|e| e.name.capacity()).sum::<usize>()
        + stdx::heap::vec_bytes::<super::IntegrationServiceEntry>(integration_services.len())
        + integration_services.iter().map(|e| e.name.capacity()).sum::<usize>()
        + stdx::heap::vec_bytes::<super::SubsystemEntry>(subsystems.len())
        + subsystems.iter().map(|e| e.name.capacity()).sum::<usize>()
        + stdx::heap::vec_bytes::<super::CommonAttributeEntry>(common_attributes.len())
        + common_attributes.iter().map(|e| e.name.capacity()).sum::<usize>()
        + stdx::heap::vec_bytes::<super::DocumentJournalEntry>(document_journals.len())
        + document_journals.iter().map(|e| e.name.capacity()).sum::<usize>()
}

/// A `resolve_metadata_object` result is a clone of an `Arc` owned by
/// `parse_mdo_query`; the payload is counted there once.
pub(crate) fn shared_mdo_heap(_v: &Option<Arc<bsl_metadata::MetadataObject>>) -> usize {
    0
}

/// A `resolve_register`/`resolve_register_by_name` result is a clone of an
/// `Arc` owned by `parse_register_query`; the payload is counted there once.
pub(crate) fn shared_register_heap(_v: &Option<Arc<bsl_metadata::Register>>) -> usize {
    0
}

pub(crate) fn common_attribute_set_heap(v: &Arc<bsl_metadata::CommonAttributeSet>) -> usize {
    stdx::heap::vec_bytes::<bsl_metadata::CommonAttribute>(v.attributes.len())
        + v.attributes
            .iter()
            .map(|a| {
                a.name.capacity()
                    + a.attr_type.estimated_heap_size()
                    + stdx::heap::map_table_bytes::<
                        (bsl_metadata::MdoType, String),
                        bsl_metadata::CommonAttributeUse,
                    >(a.content.len())
                    + a.content.keys().map(|(_, name)| name.capacity()).sum::<usize>()
            })
            .sum::<usize>()
}

/// A `resolve_common_module`/`resolve_common_module_by_file` result is a
/// clone of an `Arc` owned by `parse_common_module_query`; the payload is
/// counted there once.
pub(crate) fn shared_common_module_heap(_v: &Option<Arc<bsl_metadata::CommonModule>>) -> usize {
    0
}

/// A `resolve_http_service`/`resolve_http_service_by_file` result is a clone
/// of an `Arc` owned by `parse_http_service_query`; the payload is counted
/// there once.
pub(crate) fn shared_http_service_heap(_v: &Option<Arc<bsl_metadata::HTTPService>>) -> usize {
    0
}

/// A `resolve_web_service`/`resolve_web_service_by_file` result is a clone of
/// an `Arc` owned by `parse_web_service_query`; the payload is counted there
/// once.
pub(crate) fn shared_web_service_heap(_v: &Option<Arc<bsl_metadata::WebService>>) -> usize {
    0
}

/// A `resolve_integration_service`/`resolve_integration_service_by_file`
/// result is a clone of an `Arc` owned by `parse_integration_service_query`;
/// the payload is counted there once.
pub(crate) fn shared_integration_service_heap(
    _v: &Option<Arc<bsl_metadata::IntegrationService>>,
) -> usize {
    0
}

/// A `resolve_event_subscription` result is a clone of an `Arc` owned by
/// `parse_event_subscription_query`; the payload is counted there once.
pub(crate) fn shared_event_subscription_heap(
    _v: &Option<Arc<bsl_metadata::EventSubscription>>,
) -> usize {
    0
}

/// A `resolve_scheduled_job` result is a clone of an `Arc` owned by
/// `parse_scheduled_job_query`; the payload is counted there once.
pub(crate) fn shared_scheduled_job_heap(_v: &Option<Arc<bsl_metadata::ScheduledJob>>) -> usize {
    0
}

/// A `resolve_role` result is a clone of an `Arc` owned by `parse_role_query`;
/// the payload is counted there once.
pub(crate) fn shared_role_heap(_v: &Option<Arc<bsl_metadata::Role>>) -> usize {
    0
}

/// A `resolve_subsystem` result is a clone of an `Arc` owned by
/// `parse_subsystem_query`; the payload is counted there once.
pub(crate) fn shared_subsystem_heap(_v: &Option<Arc<bsl_metadata::Subsystem>>) -> usize {
    0
}

/// Unlike the other `resolve_*` accessors, `resolve_defined_type` projects to
/// the defined type's *underlying* type via a fresh `Arc::new(...)` — it does
/// NOT alias `parse_defined_type_query`'s memo — so its payload must be
/// counted here for real.
pub(crate) fn defined_type_projection_heap(v: &Option<Arc<bsl_metadata::AttributeType>>) -> usize {
    v.as_ref().map_or(0, |t| t.estimated_heap_size())
}

pub(crate) fn defined_type_entry_projection_heap(
    v: &Option<(Arc<bsl_metadata::AttributeType>, bool)>,
) -> usize {
    v.as_ref().map_or(0, |(t, _)| t.estimated_heap_size())
}

/// Heap of a `HashMap<String, V>` name index: the table plus each key's owned
/// string bytes.
fn string_key_map_heap<V>(map: &std::collections::HashMap<String, V>) -> usize {
    stdx::heap::map_table_bytes::<String, V>(map.len())
        + map.keys().map(String::capacity).sum::<usize>()
}

/// Heap of the `by_name` / `by_module_file` / `module_file_by_name` triple
/// shared by [`super::CommonModuleIndex`], [`super::HTTPServiceIndex`],
/// [`super::WebServiceIndex`], and [`super::IntegrationServiceIndex`]: each
/// table plus the name strings each of the three separately owns (a fresh
/// `fold_lower()` allocation per table, not shared across them).
fn triple_name_index_heap(
    by_name: &std::collections::HashMap<String, vfs::FileId>,
    by_module_file: &std::collections::HashMap<vfs::FileId, String>,
    module_file_by_name: &std::collections::HashMap<String, vfs::FileId>,
) -> usize {
    string_key_map_heap(by_name)
        + stdx::heap::map_table_bytes::<vfs::FileId, String>(by_module_file.len())
        + by_module_file.values().map(String::capacity).sum::<usize>()
        + string_key_map_heap(module_file_by_name)
}

// `NormName` keys are `Copy` ids into the global intern pool: the table
// itself is the whole cost, unlike the `String`-keyed indexes below whose
// key bytes are each table's own allocation.
pub(crate) fn config_index_heap(v: &Arc<super::ConfigIndex>) -> usize {
    let by_name_bytes = stdx::heap::map_table_bytes::<
        (bsl_metadata::MdoType, intern::NormName),
        super::MdoFileIds,
    >(v.by_name.len());
    let register_bytes = stdx::heap::map_table_bytes::<
        intern::NormName,
        (bsl_metadata::MdoType, super::MdoFileIds),
    >(v.register_by_name.len());
    by_name_bytes + register_bytes
}

pub(crate) fn defined_type_index_heap(v: &Arc<super::DefinedTypeIndex>) -> usize {
    stdx::heap::map_table_bytes::<intern::NormName, vfs::FileId>(v.by_name.len())
}

/// The shared triple plus the fourth table this index alone carries. The
/// compiler does not ask for this summand when a field is added, so a new table
/// silently under-reports the index's weight unless it is added by hand.
pub(crate) fn common_module_index_heap(v: &Arc<super::CommonModuleIndex>) -> usize {
    triple_name_index_heap(&v.by_name, &v.by_module_file, &v.module_file_by_name)
        + string_key_map_heap(&v.unread_module_file_by_name)
}

pub(crate) fn event_subscription_index_heap(v: &Arc<super::EventSubscriptionIndex>) -> usize {
    string_key_map_heap(&v.by_name)
}

pub(crate) fn scheduled_job_index_heap(v: &Arc<super::ScheduledJobIndex>) -> usize {
    string_key_map_heap(&v.by_name)
}

pub(crate) fn role_index_heap(v: &Arc<super::RoleIndex>) -> usize {
    string_key_map_heap(&v.by_name)
}

pub(crate) fn http_service_index_heap(v: &Arc<super::HTTPServiceIndex>) -> usize {
    triple_name_index_heap(&v.by_name, &v.by_module_file, &v.module_file_by_name)
}

pub(crate) fn web_service_index_heap(v: &Arc<super::WebServiceIndex>) -> usize {
    triple_name_index_heap(&v.by_name, &v.by_module_file, &v.module_file_by_name)
}

pub(crate) fn integration_service_index_heap(v: &Arc<super::IntegrationServiceIndex>) -> usize {
    triple_name_index_heap(&v.by_name, &v.by_module_file, &v.module_file_by_name)
}

pub(crate) fn subsystem_index_heap(v: &Arc<super::SubsystemIndex>) -> usize {
    string_key_map_heap(&v.by_name)
}
