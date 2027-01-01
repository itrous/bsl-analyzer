use bsl_metadata::MdoType;
use rustc_hash::FxHashSet;
use vfs::FileId;

use crate::call_graph::{CallSite, EdgeKind, EdgeProvenance, GraphNode, WorkspaceCallEdge};
use crate::configs::ConfigsDatabase;
use crate::{MethodId, ModuleId};

use super::{GraphBuildState, GraphIndex};

/// An unresolved metadata handler (`EventSubscription` or `ScheduledJob`) whose target
/// common-module method is missing, non-exported, or behind an unread body. Recorded in
/// `unresolved_calls` so adding `Экспорт` to that method triggers a rebuild.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedMetadataHandler {
    pub mdo_type: MdoType,
    pub owner_name: String,
    pub target_scope: String,
    pub method_lower: String,
}

/// Project `ПодпискаНаСобытие` metadata objects to their exported common-module handler
/// methods (`event_subscription` edges).
pub fn project_workspace_subscription_edges<DB: ConfigsDatabase>(
    db: &DB,
    representative: FileId,
    index: &GraphIndex,
    state: &mut GraphBuildState,
) -> Vec<WorkspaceCallEdge> {
    project_workspace_subscription_edges_with_unresolved(db, representative, index, state).0
}

pub fn project_workspace_subscription_edges_with_unresolved<DB: ConfigsDatabase>(
    db: &DB,
    representative: FileId,
    index: &GraphIndex,
    state: &mut GraphBuildState,
) -> (Vec<WorkspaceCallEdge>, Vec<UnresolvedMetadataHandler>) {
    let handlers = db
        .enumerate_event_subscriptions_with_root(representative)
        .into_iter()
        .filter_map(|(root_index, sub)| {
            if sub.handler_string().split('.').count() != 3 {
                return None;
            }
            let h = sub.parse_handler()?;
            (!h.method_name.is_empty()).then(|| {
                (
                    root_index,
                    sub.name().to_string(),
                    crate::name::Name::new(&h.module_name),
                    crate::name::Name::new(&h.method_name),
                )
            })
        });
    project_handler_edges(
        db,
        representative,
        index,
        state,
        MdoType::EventSubscription,
        EdgeKind::EventSubscriptionRef,
        handlers,
    )
}

/// Project `РегламентноеЗадание` metadata objects to their exported common-module handler
/// methods (`scheduled_job` edges), mirroring [`project_workspace_subscription_edges`].
pub fn project_workspace_scheduled_job_edges<DB: ConfigsDatabase>(
    db: &DB,
    representative: FileId,
    index: &GraphIndex,
    state: &mut GraphBuildState,
) -> Vec<WorkspaceCallEdge> {
    project_workspace_scheduled_job_edges_with_unresolved(db, representative, index, state).0
}

pub fn project_workspace_scheduled_job_edges_with_unresolved<DB: ConfigsDatabase>(
    db: &DB,
    representative: FileId,
    index: &GraphIndex,
    state: &mut GraphBuildState,
) -> (Vec<WorkspaceCallEdge>, Vec<UnresolvedMetadataHandler>) {
    let handlers = db.enumerate_scheduled_jobs_with_root(representative).into_iter().filter_map(
        |(root_index, job)| {
            // Reject malformed handlers with extra/trailing segments (e.g. `CommonModule.M.F.Extra`):
            // `ScheduledJob::parse_handler` intentionally keeps prefixes for diagnostics.
            if job.method_name().split('.').count() != 3 {
                return None;
            }
            let h = job.parse_handler()?;
            (!h.method_name.is_empty()).then(|| {
                (
                    root_index,
                    job.name().to_string(),
                    crate::name::Name::new(&h.module_name),
                    crate::name::Name::new(&h.method_name),
                )
            })
        },
    );
    project_handler_edges(
        db,
        representative,
        index,
        state,
        MdoType::ScheduledJob,
        EdgeKind::ScheduledJobRef,
        handlers,
    )
}

fn project_handler_edges<DB: ConfigsDatabase>(
    db: &DB,
    representative: FileId,
    index: &GraphIndex,
    state: &mut GraphBuildState,
    mdo_type: MdoType,
    kind: EdgeKind,
    handlers: impl IntoIterator<Item = (Option<usize>, String, crate::name::Name, crate::name::Name)>,
) -> (Vec<WorkspaceCallEdge>, Vec<UnresolvedMetadataHandler>) {
    let source_root_id = db.file_source_root_input(representative).source_root_id(db);
    let module_index = db.module_index(source_root_id);

    let mut entries: Vec<(Option<usize>, String, crate::name::Name, crate::name::Name)> =
        handlers.into_iter().collect();
    entries.sort_by(|a, b| (&a.1, &a.2, &a.3, &a.0).cmp(&(&b.1, &b.2, &b.3, &b.0)));
    entries.dedup();

    // Only degrade to the topology-blind `module_index` when there is at most one config
    // root and it declares no common modules at all (synthetic single-root test fixtures).
    // Multi-root workspaces must never leak an invisible extension's module into another root.
    let inventory = db.configurations_inventory();
    let allow_index_fallback = !db.has_config_root(representative)
        || (inventory.len() <= 1
            && if inventory.is_empty() {
                db.configurations(representative)
                    .iter()
                    .all(|c| c.configuration.common_modules().is_empty())
            } else {
                inventory.iter().all(|c| c.configuration.common_modules().is_empty())
            });

    let mut edges = Vec::new();
    let mut unresolved = Vec::new();
    let mut seen: FxHashSet<(GraphNode, GraphNode)> = FxHashSet::default();
    for (root_index, owner_name, module_name, method_name) in &entries {
        let candidates: Vec<(FileId, bool)> = match db
            .resolve_common_module_file_candidates_for_root(
                representative,
                *root_index,
                module_name.as_str(),
            ) {
            Some(bodies) if !bodies.is_empty() => {
                bodies.iter().map(|b| (b.file, b.unread)).collect()
            }
            Some(bodies) if bodies.has_missing_expected_body() => Vec::new(),
            _ if allow_index_fallback => module_index
                .resolve_common_module(module_name)
                .into_iter()
                .map(|f| (f, false))
                .collect(),
            _ => Vec::new(),
        };

        let mut resolved = None;
        for (handler_file, meta_unread) in candidates {
            let module_id = ModuleId::new(handler_file);
            if meta_unread || index.is_unread(module_id).unwrap_or(false) {
                break;
            }
            if let Some(m) = index.find_method(module_id, method_name) {
                if m.is_export {
                    resolved = Some((module_id, m.local_id));
                    break;
                }
            }
        }

        let Some((module_id, local_id)) = resolved else {
            let target_scope = super::encode_folded_scope(&crate::ModuleKey::Common {
                name: module_name.as_str().to_owned(),
            })
            .expect("common module always has a folded scope");
            unresolved.push(UnresolvedMetadataHandler {
                mdo_type,
                owner_name: owner_name.clone(),
                target_scope,
                method_lower: stdx::case::fold_lower_per_char(method_name.as_str()),
            });
            continue;
        };
        let object_name = state.mdo_canonical.canonical(mdo_type, owner_name);
        let from = GraphNode::Mdo { mdo_type, object_name };
        let to = GraphNode::Method(MethodId { module: module_id, local_id });
        if seen.insert((from.clone(), to.clone())) {
            edges.push(WorkspaceCallEdge {
                from,
                to,
                kind,
                provenance: EdgeProvenance::StringResolved,
                call_site: CallSite::Structural,
                crosses_client_to_server: false,
            });
        }
    }
    (edges, unresolved)
}
