#![deny(rust_2018_idioms)]

pub mod diagnostics_baseline;
pub mod extension_qualifiers;
pub mod external_owner;
pub mod features;

use std::sync::Arc;

use bsl_metadata::{Configuration, Name};

pub use diagnostics_baseline::{
    BaselineFileReader, DiagnosticsBaselineDependencyScope, DiagnosticsBaselinePartition,
    DiagnosticsBaselinePartitionIdentity, DiagnosticsBaselinePartitionPlan,
    DiagnosticsBaselinePartitionPolicy, DiagnosticsBaselineProjectExtension,
    DiagnosticsBaselineProjectExternal, DiagnosticsBaselineProjectScope,
    DiagnosticsBaselineRootOwner, DiagnosticsBaselineSelection,
};
pub use extension_qualifiers::extension_graph_qualifiers;
pub use external_owner::{ExternalConfigurationOwner, OwnerConfigurationRoot};
pub use features::{FeaturesConfig, WorkspaceDiagnosticsScope, ORDINARY_APP_SUPPORT_KEY};

#[derive(Clone, Debug)]
pub struct VisibleConfig {
    pub name: Option<String>,
    pub configuration: Arc<Configuration>,
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum ConfigId {
    Root,
    Resolved(u32),
    Unknown(Name),
}

#[cfg(test)]
mod tests {
    use super::*;
    use bsl_metadata::Configuration;

    #[test]
    fn config_id_round_trip() {
        let root = ConfigId::Root;
        let res = ConfigId::Resolved(7);
        let unk = ConfigId::Unknown("Контрагенты".to_string());

        assert_eq!(root, ConfigId::Root);
        assert_eq!(res, ConfigId::Resolved(7));
        assert_ne!(res, ConfigId::Resolved(8));
        assert_eq!(unk, ConfigId::Unknown("Контрагенты".to_string()));
        assert_ne!(unk, ConfigId::Unknown("Номенклатура".to_string()));
    }

    #[test]
    fn visible_config_round_trip() {
        let cfg = Arc::new(Configuration::new("test"));
        let main = VisibleConfig { name: None, configuration: cfg.clone() };
        let ext = VisibleConfig { name: Some("ExtA".into()), configuration: cfg };

        assert!(main.name.is_none());
        assert_eq!(ext.name.as_deref(), Some("ExtA"));
        assert!(Arc::ptr_eq(&main.configuration, &ext.configuration));
    }
}
