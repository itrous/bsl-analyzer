//! Pure value types and file-reading port for diagnostics baseline plans.

use std::io;

use serde::{Deserialize, Serialize};

/// Read-only port for opening files inside a managed baseline directory.
/// Implemented by `project_model::ManagedBaselineDirectory` so `ide` can load
/// partitioned baselines without depending on `project-model`.
pub trait BaselineFileReader {
    type File: io::Read;

    fn open_file(&self, path: &str) -> io::Result<Self::File>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticsBaselineProjectScope {
    /// The base configuration root, relative to the project. `None` for an
    /// extension-only project, which has no base at all — as opposed to a base
    /// that happens to sit at the project root. Serialization is unchanged for a
    /// project that has one, so published baselines keep their fingerprints.
    pub source_root: Option<String>,
    pub extensions: Vec<DiagnosticsBaselineProjectExtension>,
    /// External data processors and reports. Absent from the serialized form when
    /// empty, so every baseline published before externals existed keeps its
    /// scope fingerprint.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub externals: Vec<DiagnosticsBaselineProjectExternal>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticsBaselineProjectExtension {
    pub name: String,
    pub path: String,
    /// Missing in old baselines and set to `None` in a fresh legacy identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<bsl_metadata::ExtensionScope>,
    /// Marks a newly written legacy identity; absence distinguishes old baselines.
    #[serde(rename = "legacyScope", default, skip_serializing_if = "Option::is_none")]
    pub legacy_scope: Option<bool>,
    /// Effective scopes of every transitive extension dependency. A name-only
    /// `depends_on` edge is not enough to identify the analysis composition.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependency_scopes: Vec<DiagnosticsBaselineDependencyScope>,
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticsBaselineDependencyScope {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<bsl_metadata::ExtensionScope>,
    /// Marks a newly written legacy dependency; absence distinguishes old baselines.
    #[serde(rename = "legacyScope", default, skip_serializing_if = "Option::is_none")]
    pub legacy_scope: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticsBaselineProjectExternal {
    pub name: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configuration_root: Option<String>,
    /// The extensions the object narrowed its view to; `None` when it sees
    /// every extension. Absent from the serialized form then, so a baseline
    /// published before the key existed keeps its scope fingerprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DiagnosticsBaselinePartitionIdentity {
    Main {
        path: String,
    },
    Extension {
        name: String,
        path: String,
        /// Missing in old baselines; fresh legacy identities add `legacyScope`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<bsl_metadata::ExtensionScope>,
        #[serde(rename = "legacyScope", default, skip_serializing_if = "Option::is_none")]
        legacy_scope: Option<bool>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        dependency_scopes: Vec<DiagnosticsBaselineDependencyScope>,
        depends_on: Vec<String>,
    },
    Group {
        name: String,
        members: Vec<DiagnosticsBaselineProjectExtension>,
    },
    External {
        name: String,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        configuration_root: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        depends_on: Option<Vec<String>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticsBaselinePartition {
    pub id: String,
    pub key: String,
    pub identity: DiagnosticsBaselinePartitionIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticsBaselineRootOwner {
    pub root: String,
    pub partition_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticsBaselinePartitionPolicy {
    Baseline,
    Unsuppressed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticsBaselineSelection {
    All,
    Selective,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticsBaselinePartitionPlan {
    pub project_scope: DiagnosticsBaselineProjectScope,
    pub project_scope_fingerprint: String,
    pub selection_fingerprint: String,
    pub partitions: Vec<DiagnosticsBaselinePartition>,
    pub enabled_partition_ids: Vec<String>,
    pub selection: DiagnosticsBaselineSelection,
    pub roots: Vec<DiagnosticsBaselineRootOwner>,
}

impl DiagnosticsBaselinePartitionPlan {
    pub fn owner_for_project_path(&self, path: &str) -> Option<&str> {
        self.roots
            .iter()
            .find(|owner| {
                owner.root.is_empty()
                    || path == owner.root
                    || path.strip_prefix(&owner.root).is_some_and(|suffix| suffix.starts_with('/'))
            })
            .map(|owner| owner.partition_id.as_str())
    }

    pub fn policy_for_partition(&self, id: &str) -> Option<DiagnosticsBaselinePartitionPolicy> {
        self.partitions.iter().any(|partition| partition.id == id).then(|| {
            if self.enabled_partition_ids.iter().any(|enabled| enabled == id) {
                DiagnosticsBaselinePartitionPolicy::Baseline
            } else {
                DiagnosticsBaselinePartitionPolicy::Unsuppressed
            }
        })
    }
}

impl DiagnosticsBaselinePartitionIdentity {
    /// Marker false is invalid, and true cannot accompany a platform scope.
    pub fn legacy_scope_marker_is_valid(&self) -> bool {
        let valid = |scope: Option<bsl_metadata::ExtensionScope>, marker: Option<bool>| {
            marker != Some(false) && !(scope.is_some() && marker == Some(true))
        };
        match self {
            Self::Extension { scope, legacy_scope, dependency_scopes, .. } => {
                valid(*scope, *legacy_scope)
                    && dependency_scopes
                        .iter()
                        .all(|dependency| valid(dependency.scope, dependency.legacy_scope))
            }
            Self::Group { members, .. } => members.iter().all(|member| {
                valid(member.scope, member.legacy_scope)
                    && member
                        .dependency_scopes
                        .iter()
                        .all(|dependency| valid(dependency.scope, dependency.legacy_scope))
            }),
            Self::Main { .. } | Self::External { .. } => true,
        }
    }
}
