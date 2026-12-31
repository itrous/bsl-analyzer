//! Compilation configuration ownership for external object exports.

use std::path::PathBuf;

/// A configuration path in the same configured/canonical address spaces as source roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerConfigurationRoot {
    pub path: PathBuf,
    pub canonical_path: PathBuf,
}

/// How an external object obtained the configuration used to analyse its host-dependent code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalConfigurationOwner {
    /// The old project-wide analysis context. This does not prove the runtime owner.
    LegacyProjectDefault(OwnerConfigurationRoot),
    /// A declared and validated main configuration, separate from the designer topology.
    Selected(OwnerConfigurationRoot),
    /// No configuration was selected by the project or the external declaration.
    Unknown,
}

impl ExternalConfigurationOwner {
    pub fn compilation_root(&self) -> Option<&OwnerConfigurationRoot> {
        match self {
            Self::LegacyProjectDefault(root) | Self::Selected(root) => Some(root),
            Self::Unknown => None,
        }
    }

    /// Host metadata identities require an explicit declaration, not the legacy analysis default.
    pub fn proven_root(&self) -> Option<&OwnerConfigurationRoot> {
        match self {
            Self::Selected(root) => Some(root),
            Self::LegacyProjectDefault(_) | Self::Unknown => None,
        }
    }
}
