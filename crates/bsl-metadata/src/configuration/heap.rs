//! Heap-size estimation for [`Configuration`] and its lookup tables.

use std::collections::HashMap;

use rustc_hash::FxHashMap;

use super::{
    CommonModule, Configuration, DefinedType, EventSubscription, HTTPService, MdoType,
    MetadataObject, Name, NormName, Register, Role, ScheduledJob, WebService,
};

impl Configuration {
    /// Heap bytes owned by this configuration, memoised by `ide-db`'s
    /// `load_configuration`/`merged_configuration` for Salsa's `heap_size` hook:
    /// its name, every owned metadata-family vec (recursing into each entry's own
    /// owned payload), and every `name -> index` lookup table `build_caches`
    /// maintains alongside them. New heap-owning fields must be added here too.
    pub fn estimated_heap_size(&self) -> usize {
        let mut bytes = self.name.capacity() + self.common_attribute_set.estimated_heap_size();
        bytes += self.default_run_mode.as_ref().map_or(0, String::capacity)
            + self.extension_purpose.as_ref().map_or(0, String::capacity)
            + self.name_prefix.as_ref().map_or(0, String::capacity)
            + self.extension_compatibility_mode.as_ref().map_or(0, String::capacity)
            + self.compatibility_mode.as_ref().map_or(0, String::capacity)
            + self.modality_use_mode.as_ref().map_or(0, String::capacity)
            + self.version.as_ref().map_or(0, String::capacity)
            + self.vendor.as_ref().map_or(0, String::capacity)
            + self.script_variant.as_ref().map_or(0, String::capacity)
            + self
                .declared_child_objects
                .iter()
                .map(|(k, v)| {
                    k.capacity()
                        + stdx::heap::vec_bytes::<String>(v.len())
                        + v.iter().map(String::capacity).sum::<usize>()
                })
                .sum::<usize>()
            + stdx::heap::vec_bytes::<crate::read_object::ReadObject>(self.read_objects.len())
            + self
                .read_objects
                .iter()
                .map(crate::read_object::ReadObject::estimated_heap_size)
                .sum::<usize>();
        bytes += self.document_journals.as_ref().map_or(0, |names| {
            stdx::heap::vec_bytes::<String>(names.len())
                + names.iter().map(String::capacity).sum::<usize>()
        });

        bytes += stdx::heap::vec_bytes::<CommonModule>(self.common_modules.len())
            + self.common_modules.iter().map(CommonModule::estimated_heap_size).sum::<usize>();
        bytes += stdx::heap::vec_bytes::<MetadataObject>(self.metadata_objects.len())
            + self.metadata_objects.iter().map(MetadataObject::estimated_heap_size).sum::<usize>();
        bytes += stdx::heap::vec_bytes::<Register>(self.registers.len())
            + self.registers.iter().map(Register::estimated_heap_size).sum::<usize>();
        bytes += stdx::heap::vec_bytes::<EventSubscription>(self.event_subscriptions.len())
            + self
                .event_subscriptions
                .iter()
                .map(EventSubscription::estimated_heap_size)
                .sum::<usize>();
        bytes += stdx::heap::vec_bytes::<DefinedType>(self.defined_types.len())
            + self.defined_types.iter().map(DefinedType::estimated_heap_size).sum::<usize>();
        bytes += stdx::heap::vec_bytes::<ScheduledJob>(self.scheduled_jobs.len())
            + self.scheduled_jobs.iter().map(ScheduledJob::estimated_heap_size).sum::<usize>();
        bytes += stdx::heap::vec_bytes::<Role>(self.roles.len())
            + self.roles.iter().map(Role::estimated_heap_size).sum::<usize>();
        bytes += stdx::heap::vec_bytes::<crate::subsystem::Subsystem>(self.subsystems.len())
            + self
                .subsystems
                .iter()
                .map(crate::subsystem::Subsystem::estimated_heap_size)
                .sum::<usize>();
        bytes += stdx::heap::vec_bytes::<HTTPService>(self.http_services.len())
            + self.http_services.iter().map(HTTPService::estimated_heap_size).sum::<usize>();
        bytes += stdx::heap::vec_bytes::<WebService>(self.web_services.len())
            + self.web_services.iter().map(WebService::estimated_heap_size).sum::<usize>();
        bytes += stdx::heap::vec_bytes::<crate::integration_service::IntegrationService>(
            self.integration_services.len(),
        ) + self
            .integration_services
            .iter()
            .map(crate::integration_service::IntegrationService::estimated_heap_size)
            .sum::<usize>();

        bytes += name_index_heap(&self.uri_to_module);
        bytes += name_index_heap(&self.uri_lower_to_common_module);
        bytes += norm_index_heap(&self.name_to_common_module);
        bytes += norm_index_heap(&self.name_to_register);
        bytes += norm_index_heap(&self.name_to_event_subscription);
        bytes += norm_index_heap(&self.name_to_defined_type);
        bytes += norm_index_heap(&self.name_to_scheduled_job);
        bytes += norm_index_heap(&self.name_to_role);
        bytes += norm_index_heap(&self.name_to_http_service);
        bytes += norm_index_heap(&self.name_to_web_service);
        bytes += norm_index_heap(&self.name_to_integration_service);

        bytes += stdx::heap::map_table_bytes::<(MdoType, NormName), usize>(
            self.metadata_objects_by_key.len(),
        );

        bytes += stdx::heap::map_table_bytes::<(MdoType, Name), Vec<Name>>(
            self.recorders_by_register.len(),
        ) + self
            .recorders_by_register
            .iter()
            .map(|((_, key_name), recorders)| {
                key_name.capacity()
                    + stdx::heap::vec_bytes::<Name>(recorders.len())
                    + recorders.iter().map(String::capacity).sum::<usize>()
            })
            .sum::<usize>();

        bytes
    }
}

/// Heap of a `NormName -> index` lookup table: just the table itself — the
/// interned key strings are owned by the global pool and counted once there.
fn norm_index_heap(map: &FxHashMap<NormName, usize>) -> usize {
    stdx::heap::map_table_bytes::<NormName, usize>(map.len())
}

fn name_index_heap(map: &HashMap<String, usize>) -> usize {
    stdx::heap::map_table_bytes::<String, usize>(map.len())
        + map.keys().map(String::capacity).sum::<usize>()
}
