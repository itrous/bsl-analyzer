pub mod borrowed_declarations;
pub mod command;
pub mod common_attribute;
pub mod common_module;
pub mod configuration;
pub mod declaration_identity;
pub mod defined_type;
pub mod dimension;
pub mod enums;
pub mod error;
pub mod event_subscription;
pub mod external_object;
pub mod form;
pub mod http_service;
pub mod inspection_sources;
pub mod integration_service;
pub mod loader;
pub mod lock_control;
pub mod mdo_collections;
pub mod metadata_object;
pub mod metadata_resolver;
pub mod module_path;
pub mod read_object;
pub mod read_properties;
pub mod register;
pub mod register_records_writing;
pub mod rename_xml;
pub mod role;
pub mod scheduled_job;
pub mod scoped_fs;
pub mod source_content;
pub mod source_layout;
pub mod subsystem;
pub mod tabular_section;
pub mod traits;
pub mod vendor_support;
pub mod web_service;
pub mod xml_parser;

pub use command::Command;
pub use common_attribute::{
    kind_takes_common_attributes, CommonAttribute, CommonAttributeField, CommonAttributeSet,
    CommonAttributeUse, ObjectCommonAttributes,
};
pub use common_module::{
    CommonModule, CommonModuleBuilder, ComposedCommonModule, DeclaredModuleFlags,
};
pub use configuration::Configuration;
pub use defined_type::{DefinedType, DefinedTypeBuilder};
pub use dimension::{Dimension, DimensionBuilder};
pub use enums::{
    CodeSeries, ExtensionScope, FormType, ModuleType, ObjectBelonging, ReturnValueReuse,
};
pub use error::{MetadataError, Result};
pub use event_subscription::{EventSubscription, EventSubscriptionHandler};
pub use external_object::{
    classify_external_root_in, discover_external_object_structure, external_collection_kind,
    external_object_module_candidates, external_object_module_path_from_descriptor,
    external_object_owner_name_candidates, external_object_xml, is_edt_external_descriptor_path,
    load_external_object, resolve_external_object_descriptor_in, ExternalObjectKind,
    ExternalRootProblem,
};
pub use form::{
    Form, FormAdditionalColumns, FormAttribute, FormAttributeColumn, FormCommand, FormElement,
    FormElementKind, FormEventHandler, OrdinaryDialogRejection,
};
pub use http_service::{
    HTTPService, HTTPServiceBuilder, HTTPServiceMethod, HTTPServiceMethodBuilder,
    HTTPServiceURLTemplate, HTTPServiceURLTemplateBuilder,
};
pub use integration_service::{
    IntegrationService, IntegrationServiceBuilder, IntegrationServiceChannel,
    IntegrationServiceChannelBuilder,
};
pub use loader::{
    discover_common_attribute_structure, discover_common_module_structure,
    discover_defined_type_structure, discover_document_journal_structure,
    discover_event_subscription_structure, discover_http_service_structure,
    discover_integration_service_structure, discover_metadata_structure,
    discover_register_structure, discover_role_structure, discover_scheduled_job_structure,
    discover_subsystem_structure, discover_web_service_structure, load_from_directory,
    load_from_directory_scoped, load_from_directory_scoped_with_origins,
    load_from_directory_semantic, parse_common_attribute_from_text, parse_common_module_from_text,
    parse_defined_type_from_text, parse_event_subscription_from_text, parse_http_service_from_text,
    parse_integration_service_from_text, parse_metadata_object_from_texts,
    parse_metadata_object_from_texts_semantic, parse_register_from_text,
    parse_register_from_text_semantic, parse_role_from_texts, parse_scheduled_job_from_text,
    parse_subsystem_from_text, parse_web_service_from_text, DiscoveredCommonAttribute,
    DiscoveredCommonModule, DiscoveredDefinedType, DiscoveredEventSubscription,
    DiscoveredHTTPService, DiscoveredIntegrationService, DiscoveredMdo, DiscoveredRole,
    DiscoveredScheduledJob, DiscoveredSubsystem, DiscoveredWebService,
};
pub use lock_control::DataLockControlMode;
pub use metadata_object::{
    is_document_standard_attribute_name, is_standard_attribute_for, is_standard_attribute_name,
    Attribute, AttributeType, MdoType, MetadataObject, Name, PlatformValueType,
};
pub use metadata_resolver::{
    resolve_defined_type_terminal, MetadataResolver, QueryMetadataResolver,
};
pub use register::{
    AccumulationRegisterType, Register, RegisterAttribute, RegisterBuilder, RegisterPeriodicity,
    RegisterResource,
};
pub use register_records_writing::{DocumentPosting, RegisterRecordsWriting};
pub use role::{Role, RoleData, RoleObjectRef};
pub use roxmltree;
pub use scheduled_job::{ScheduledJob, ScheduledJobHandler};
pub use scoped_fs::ScopedFs;
pub use source_layout::{RootDescriptor, SourceFormat};
pub use subsystem::{subsystem_address_from_path, Subsystem};
pub use tabular_section::{
    is_calculation_type_dependency_section, TabularSection, TabularSectionAttribute,
    CALCULATION_TYPE_DEPENDENCY_SECTIONS,
};
pub use traits::{MdObject, Module};
pub use uuid::Uuid;
pub use vendor_support::{SupportMode, VendorSupport, VendorSupportError};
pub use web_service::{
    WebService, WebServiceBuilder, WebServiceOperation, WebServiceOperationBuilder,
    WebServiceParameter,
};
pub use xml_parser::descriptor_declared_name_matches_path;
