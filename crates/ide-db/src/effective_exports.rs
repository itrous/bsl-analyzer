use std::sync::Arc;

use base_db::SourceRootId;
use bsl_metadata::MdoType;
use hir::execution_env::CompilationModes;
use hir::{
    extract_change_and_validate, interception_effective, interceptor_target, InterceptionKind,
    ManagerType, MethodId, MethodSymbol, ModuleId, ModuleMetadata, Name, SymbolTree,
    VariableSymbol,
};
use intern::NormName;
use rustc_hash::FxHashMap;
use vfs::FileId;

use crate::{effective_target, weaving_target, RootDatabase};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EffectiveModuleRole {
    Object,
    Manager,
    RecordSet,
    ManagedForm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportComposition {
    Base,
    Added,
    ChangeAndValidate,
    Instead,
    Before,
    After,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveMethodExport {
    /// Public target name. For extension interceptors this is the target named
    /// by the annotation, never the handler's internal source name.
    pub name: Name,
    pub method: MethodSymbol,
    pub source_extension: Option<String>,
    pub composition: ExportComposition,
    replaces_effective: bool,
    targets: Vec<(MethodId, CompilationModes)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveVariableExport {
    pub variable: VariableSymbol,
    pub source_extension: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveModuleExports {
    pub methods: Vec<EffectiveMethodExport>,
    pub variables: Vec<EffectiveVariableExport>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodInterceptionSite {
    pub file_id: FileId,
    pub method: MethodSymbol,
    pub kind: InterceptionKind,
    pub source_extension: Option<String>,
}

struct VariableSlot {
    file: FileId,
    export: EffectiveVariableExport,
    active_modes: CompilationModes,
    definite_modes: CompilationModes,
}

#[derive(Default)]
struct VariableAccumulator {
    slots: Vec<Option<VariableSlot>>,
    index: FxHashMap<NormName, Vec<usize>>,
}

impl VariableAccumulator {
    fn push(&mut self, file: FileId, meta: &ModuleMetadata, export: EffectiveVariableExport) {
        let (definite_modes, mut active_modes) =
            export.variable.preproc_modes.variable_modes(meta, &export.variable.directives);
        let key = NormName::intern(export.variable.name.as_str());
        let bucket = self.index.entry(key).or_default();
        bucket.retain(|&slot_idx| {
            let Some(prev) = self.slots[slot_idx].as_mut() else {
                return false;
            };
            if prev.file == file {
                // Within one module HIR resolves the first declaration per compilation mode.
                active_modes = active_modes.without(prev.definite_modes);
                return true;
            }
            prev.active_modes = prev.active_modes.without(definite_modes);
            if prev.active_modes.is_empty() {
                self.slots[slot_idx] = None;
                return false;
            }
            true
        });
        if active_modes.is_empty() {
            return;
        }
        let slot_idx = self.slots.len();
        self.slots.push(Some(VariableSlot { file, export, active_modes, definite_modes }));
        bucket.push(slot_idx);
    }

    fn finish(self) -> Vec<EffectiveVariableExport> {
        self.slots.into_iter().flatten().map(|slot| slot.export).collect()
    }
}

fn replace_effective(
    methods: &mut Vec<EffectiveMethodExport>,
    candidate: EffectiveMethodExport,
    covered_modes: CompilationModes,
) {
    methods.retain_mut(|existing| {
        if !existing.replaces_effective {
            return true;
        }
        existing.targets.retain_mut(|(id, modes)| {
            if let Some((_, cand_modes)) = candidate.targets.iter().find(|(cid, _)| cid == id) {
                *modes = modes.without(covered_modes.intersection(*cand_modes));
                !modes.is_empty()
            } else {
                true
            }
        });
        !existing.targets.is_empty()
    });
    methods.push(candidate);
}

fn matches_interception_target(
    interceptor_modes: CompilationModes,
    target_modes: CompilationModes,
    kind: InterceptionKind,
    interceptor: &MethodSymbol,
    target: &MethodSymbol,
) -> Option<CompilationModes> {
    let overlap = interceptor_modes.intersection(target_modes);
    (!overlap.is_empty() && interception_effective(kind, interceptor, target)).then_some(overlap)
}

fn find_exported_targets(
    symbols: &SymbolTree,
    target_meta: &ModuleMetadata,
    target: &Name,
    kind: InterceptionKind,
    interceptor: &MethodSymbol,
    interceptor_modes: CompilationModes,
) -> Vec<(MethodId, CompilationModes)> {
    symbols
        .find_methods(target)
        .into_iter()
        .filter_map(|symbol| {
            let (_, target_modes) =
                symbol.preproc_modes.method_modes(target_meta, &symbol.directives);
            let overlap = matches_interception_target(
                interceptor_modes,
                target_modes,
                kind,
                interceptor,
                symbol,
            )?;
            Some((symbol.id, overlap))
        })
        .collect()
}

fn candidate_files(
    db: &dyn RootDatabase,
    source_root_id: SourceRootId,
    role: EffectiveModuleRole,
    owner: Option<(MdoType, &Name)>,
    form_name: Option<&Name>,
) -> Vec<FileId> {
    let index = db.module_index(source_root_id);
    let candidates = match role {
        EffectiveModuleRole::Object => {
            owner.map(|(mdo_type, object)| index.object_module_candidates(mdo_type, object))
        }
        EffectiveModuleRole::Manager => owner.and_then(|(mdo_type, object)| {
            Some(index.manager_candidates(ManagerType::from_mdo_type(mdo_type)?, object))
        }),
        EffectiveModuleRole::RecordSet => {
            owner.map(|(mdo_type, object)| index.record_set_candidates(mdo_type, object))
        }
        EffectiveModuleRole::ManagedForm => {
            form_name.map(|form| index.form_module_candidates(owner, form))
        }
    };
    candidates.unwrap_or_default().to_vec()
}

/// Exported surface of one isolated module file (e.g. an extension common form
/// with its own dialog). Interception handlers are never published under their
/// internal source names, and variables follow the same compilation-mode
/// deduplication as multi-root composition.
pub fn standalone_module_exports(db: &dyn RootDatabase, file_id: FileId) -> EffectiveModuleExports {
    if db.file_is_unread(file_id) {
        return EffectiveModuleExports::default();
    }
    let source_extension = db.config_root_rank_and_label(file_id).and_then(|(_, label)| label);
    let module_id = ModuleId::new(file_id);
    let tree = db.symbol_tree(module_id);
    let meta = db.module_metadata(module_id);
    let parse = db.parse_ref(file_id);
    let composition =
        if source_extension.is_some() { ExportComposition::Added } else { ExportComposition::Base };

    let mut result = EffectiveModuleExports::default();
    for method in tree.exported_methods() {
        let node = method.syntax_node(parse);
        if node.as_ref().is_some_and(|n| {
            extract_change_and_validate(n).is_some() || interceptor_target(n).is_some()
        }) {
            continue;
        }
        let (_, active_modes) = method.preproc_modes.method_modes(&meta, &method.directives);
        result.methods.push(EffectiveMethodExport {
            name: method.name.clone(),
            targets: vec![(method.id, active_modes)],
            method: method.clone(),
            source_extension: source_extension.clone(),
            composition,
            replaces_effective: true,
        });
    }

    let mut variables = VariableAccumulator::default();
    for variable in
        tree.exported_variables().filter(|variable| !variable.preproc_contradiction).cloned()
    {
        variables.push(
            file_id,
            &meta,
            EffectiveVariableExport { variable, source_extension: source_extension.clone() },
        );
    }
    result.variables = variables.finish();
    result
}

/// Exported object/manager/record-set/managed-form surface composed from direct
/// `ModuleIndex` candidates in workspace topology order. All parsing and merge
/// semantics route through the existing symbol-tree, effective and weaving
/// queries; this query never scans the workspace or rereads XML.
///
/// `owner` is the metadata object the module belongs to; a common form has none.
#[salsa::tracked(returns(clone))]
pub fn effective_module_exports_query(
    db: &dyn RootDatabase,
    source_root_id: SourceRootId,
    visibility_file: Option<FileId>,
    role: EffectiveModuleRole,
    owner: Option<(MdoType, String)>,
    form_name: Option<String>,
) -> Arc<EffectiveModuleExports> {
    let owner = owner.map(|(mdo_type, object)| (mdo_type, Name::new(&object)));
    let owner = owner.as_ref().map(|(mdo_type, object)| (*mdo_type, object));
    let form_name = form_name.as_deref().map(Name::new);
    let mut files = candidate_files(db, source_root_id, role, owner, form_name.as_ref());
    if let Some(visible_ranks) = visibility_file.and_then(|file| db.visible_config_root_ranks(file))
    {
        files.retain(|&file| {
            db.config_root_rank_and_label(file)
                .is_some_and(|(rank, _)| visible_ranks.contains(&rank))
        });
    }
    files.sort_by_key(|&file| {
        db.config_root_rank_and_label(file).map(|(rank, _)| rank).unwrap_or(usize::MAX)
    });

    // When a later root declares its own independent metadata object of the same name
    // (replacing rather than adopting an earlier one), exports from the replaced owner must
    // not leak into the winning object's surface.
    let winning_mdo = match (visibility_file, owner) {
        (Some(vis_file), Some((mdo_type, object_name))) => {
            db.resolve_metadata_object(vis_file, mdo_type, object_name.as_str())
        }
        _ => None,
    };
    let winning_register = match (visibility_file, owner) {
        (Some(vis_file), Some((mdo_type, object_name))) if winning_mdo.is_none() => {
            db.resolve_register(vis_file, mdo_type, object_name.as_str())
        }
        _ => None,
    };

    let mut result = EffectiveModuleExports::default();
    let mut added: FxHashMap<NormName, Vec<(usize, MethodSymbol, CompilationModes)>> =
        FxHashMap::default();
    let mut variables = VariableAccumulator::default();

    for file in files {
        if db.file_is_unread(file) {
            continue;
        }
        let (rank, source_extension) =
            db.config_root_rank_and_label(file).unwrap_or((usize::MAX, None));
        let module_id = ModuleId::new(file);
        if let Some((mdo_type, object_name)) = owner {
            if !candidate_matches_winning_owner(
                db,
                file,
                mdo_type,
                object_name.as_str(),
                winning_mdo.as_deref(),
                winning_register.as_deref(),
            ) {
                continue;
            }
        }
        let tree = db.symbol_tree(module_id);
        let meta = db.module_metadata(module_id);

        if source_extension.is_none() {
            result.methods.extend(tree.exported_methods().cloned().map(|method| {
                let (_, active_modes) =
                    method.preproc_modes.method_modes(&meta, &method.directives);
                EffectiveMethodExport {
                    name: method.name.clone(),
                    targets: vec![(method.id, active_modes)],
                    method,
                    source_extension: None,
                    composition: ExportComposition::Base,
                    replaces_effective: true,
                }
            }));
            for variable in tree
                .exported_variables()
                .filter(|variable| !variable.preproc_contradiction)
                .cloned()
            {
                variables.push(
                    file,
                    &meta,
                    EffectiveVariableExport { variable, source_extension: None },
                );
            }
            continue;
        }

        let effective_base = effective_target(db, file).map(|id| {
            let base_module = ModuleId::new(id.base_file(db));
            (hir::symbol_tree_effective(db, id), db.module_metadata(base_module))
        });
        let weaving_base = weaving_target(db, file).map(|id| {
            let base_module = ModuleId::new(id.base_file(db));
            (db.symbol_tree(base_module), db.module_metadata(base_module))
        });
        let parse = db.parse_ref(file);
        // A method the base does not declare may come from an extension this one builds on.
        let visible_ranks = db.visible_config_root_ranks(file);
        let added_targets = |target: &Name,
                             kind: InterceptionKind,
                             interceptor: &MethodSymbol,
                             interceptor_modes: CompilationModes| {
            added
                .get(&NormName::intern(target.as_str()))
                .into_iter()
                .flatten()
                .filter_map(|(earlier_rank, earlier, earlier_modes)| {
                    if !visible_ranks.as_ref().is_none_or(|ranks| ranks.contains(earlier_rank)) {
                        return None;
                    }
                    let overlap = matches_interception_target(
                        interceptor_modes,
                        *earlier_modes,
                        kind,
                        interceptor,
                        earlier,
                    )?;
                    Some((earlier.id, overlap))
                })
                .collect::<Vec<_>>()
        };
        let mut added_here = Vec::new();

        for method in tree.methods() {
            let node = method.syntax_node(parse);
            if let Some(change) = node.as_ref().and_then(extract_change_and_validate) {
                let target = Name::new(&change.target);
                let (covered, interceptor_modes) =
                    method.preproc_modes.method_modes(&meta, &method.directives);
                let mut targets = effective_base
                    .as_ref()
                    .map(|(symbols, base_meta)| {
                        find_exported_targets(
                            symbols,
                            base_meta,
                            &target,
                            InterceptionKind::Around,
                            method,
                            interceptor_modes,
                        )
                    })
                    .unwrap_or_default();
                targets.extend(added_targets(
                    &target,
                    InterceptionKind::Around,
                    method,
                    interceptor_modes,
                ));
                if !targets.is_empty() {
                    replace_effective(
                        &mut result.methods,
                        EffectiveMethodExport {
                            name: target,
                            method: method.clone(),
                            source_extension: source_extension.clone(),
                            composition: ExportComposition::ChangeAndValidate,
                            replaces_effective: true,
                            targets,
                        },
                        covered,
                    );
                }
                continue;
            }

            if let Some(interception) = node.as_ref().and_then(interceptor_target) {
                let target = Name::new(&interception.target);
                let (covered, interceptor_modes) =
                    method.preproc_modes.method_modes(&meta, &method.directives);
                let mut targets = weaving_base
                    .as_ref()
                    .map(|(symbols, base_meta)| {
                        find_exported_targets(
                            symbols,
                            base_meta,
                            &target,
                            interception.kind,
                            method,
                            interceptor_modes,
                        )
                    })
                    .unwrap_or_default();
                targets.extend(added_targets(
                    &target,
                    interception.kind,
                    method,
                    interceptor_modes,
                ));
                if !targets.is_empty() {
                    let (composition, replaces_effective) = match interception.kind {
                        InterceptionKind::Around => (ExportComposition::Instead, true),
                        InterceptionKind::Before => (ExportComposition::Before, false),
                        InterceptionKind::After => (ExportComposition::After, false),
                    };
                    let candidate = EffectiveMethodExport {
                        name: target,
                        method: method.clone(),
                        source_extension: source_extension.clone(),
                        composition,
                        replaces_effective,
                        targets,
                    };
                    if replaces_effective {
                        replace_effective(&mut result.methods, candidate, covered);
                    } else {
                        result.methods.push(candidate);
                    }
                }
                continue;
            }

            if method.is_export {
                let (_, active_modes) =
                    method.preproc_modes.method_modes(&meta, &method.directives);
                result.methods.push(EffectiveMethodExport {
                    name: method.name.clone(),
                    targets: vec![(method.id, active_modes)],
                    method: method.clone(),
                    source_extension: source_extension.clone(),
                    composition: ExportComposition::Added,
                    replaces_effective: true,
                });
                added_here.push((method.clone(), active_modes));
            }
        }
        for (method, active_modes) in added_here {
            added.entry(NormName::intern(method.name.as_str())).or_default().push((
                rank,
                method,
                active_modes,
            ));
        }
        for variable in
            tree.exported_variables().filter(|variable| !variable.preproc_contradiction).cloned()
        {
            variables.push(
                file,
                &meta,
                EffectiveVariableExport { variable, source_extension: source_extension.clone() },
            );
        }
    }

    result.variables = variables.finish();
    Arc::new(result)
}

/// Extension interceptor methods that actually apply to `method` declared in
/// `base_file`, ordered by config-root rank.
///
/// When `target_method` is `Some(id)` (positional resolution to a specific
/// declaration), applicability is checked against that exact `MethodId` rather
/// than any same-named conditional overload in `base_file`.
///
/// Mirrors [`effective_module_exports_query`] so symbol cards and effective
/// export composition agree on pairing (`effective_target` / `weaving_target`),
/// extension-dependency visibility (`visible_config_root_ranks`), multiple
/// conditional declarations (`find_methods`), and compilation-mode + signature
/// applicability (`matches_interception_target`).
pub fn method_interception_sites(
    db: &dyn RootDatabase,
    base_file: FileId,
    method: &Name,
    target_method: Option<MethodId>,
) -> Vec<MethodInterceptionSite> {
    if db.file_is_unread(base_file) {
        return Vec::new();
    }
    let Some((base_rank, base_extension)) = db.config_root_rank_and_label(base_file) else {
        return Vec::new();
    };
    let base_module = ModuleId::new(base_file);
    let base_meta = db.module_metadata(base_module);
    let added_base_targets: Vec<(MethodSymbol, CompilationModes)> = if base_extension.is_some() {
        let base_tree = db.symbol_tree(base_module);
        let base_parse = db.parse_ref(base_file);
        let targets: Vec<_> = base_tree
            .find_methods(method)
            .into_iter()
            .filter(|symbol| {
                target_method.is_none_or(|id| symbol.id == id)
                    && symbol.is_export
                    && !symbol.syntax_node(base_parse).as_ref().is_some_and(|node| {
                        extract_change_and_validate(node).is_some()
                            || interceptor_target(node).is_some()
                    })
            })
            .map(|symbol| {
                let (_, active_modes) =
                    symbol.preproc_modes.method_modes(&base_meta, &symbol.directives);
                (symbol.clone(), active_modes)
            })
            .collect();
        if targets.is_empty() {
            return Vec::new();
        }
        targets
    } else {
        Vec::new()
    };

    let source_root = db.file_source_root_input(base_file).source_root_id(db);
    let mut bodies = db.module_index(source_root).sibling_bodies(base_file);
    bodies.sort_by_key(|&file| {
        db.config_root_rank_and_label(file).map(|(rank, _)| rank).unwrap_or(usize::MAX)
    });

    let mut sites = Vec::new();
    for file in bodies {
        if db.file_is_unread(file) {
            continue;
        }
        let Some((rank, Some(source_extension))) = db.config_root_rank_and_label(file) else {
            continue;
        };
        if base_extension.is_some() {
            if rank <= base_rank {
                continue;
            }
            if !db
                .visible_config_root_ranks(file)
                .as_ref()
                .is_none_or(|ranks| ranks.contains(&base_rank))
            {
                continue;
            }
        }

        let effective_base = if base_extension.is_none() {
            effective_target(db, file)
                .filter(|id| id.base_file(db) == base_file)
                .map(|id| hir::symbol_tree_effective(db, id))
        } else {
            None
        };
        let weaving_base = if base_extension.is_none() {
            weaving_target(db, file)
                .filter(|id| id.base_file(db) == base_file)
                .map(|_| db.symbol_tree(base_module))
        } else {
            None
        };

        let module_id = ModuleId::new(file);
        let tree = db.symbol_tree(module_id);
        let meta = db.module_metadata(module_id);
        let parse = db.parse_ref(file);

        for candidate in tree.methods() {
            let Some(node) = candidate.syntax_node(parse) else {
                continue;
            };
            let (kind, target, base_symbols) =
                if let Some(change) = extract_change_and_validate(&node) {
                    (InterceptionKind::Around, change.target, effective_base.as_ref())
                } else if let Some(interception) = interceptor_target(&node) {
                    (interception.kind, interception.target, weaving_base.as_ref())
                } else {
                    continue;
                };
            if !stdx::case::eq_ignore_case(&target, method.as_str()) {
                continue;
            }
            let (_, interceptor_modes) =
                candidate.preproc_modes.method_modes(&meta, &candidate.directives);
            let applicable = if base_extension.is_none() {
                base_symbols.is_some_and(|symbols| {
                    find_exported_targets(
                        symbols,
                        &base_meta,
                        method,
                        kind,
                        candidate,
                        interceptor_modes,
                    )
                    .into_iter()
                    .any(|(id, _)| target_method.is_none_or(|target_id| id == target_id))
                })
            } else {
                added_base_targets.iter().any(|(earlier, earlier_modes)| {
                    matches_interception_target(
                        interceptor_modes,
                        *earlier_modes,
                        kind,
                        candidate,
                        earlier,
                    )
                    .is_some()
                })
            };
            if !applicable {
                continue;
            }
            sites.push(MethodInterceptionSite {
                file_id: file,
                method: candidate.clone(),
                kind,
                source_extension: Some(source_extension.clone()),
            });
        }
    }
    sites
}

fn candidate_matches_winning_owner(
    db: &dyn RootDatabase,
    file: FileId,
    mdo_type: MdoType,
    object_name: &str,
    winning_mdo: Option<&bsl_metadata::MetadataObject>,
    winning_register: Option<&bsl_metadata::Register>,
) -> bool {
    if let Some(winning) = winning_mdo {
        if let Some(winning_uuid) = winning.uuid() {
            if let Some(candidate) = db.resolve_metadata_object(file, mdo_type, object_name) {
                if let Some(cand_uuid) = candidate.uuid() {
                    return cand_uuid == winning_uuid;
                }
            }
        }
    }
    if let Some(winning) = winning_register {
        if !winning.uuid().is_nil() {
            if let Some(candidate) = db.resolve_register(file, mdo_type, object_name) {
                if !candidate.uuid().is_nil() {
                    return candidate.uuid() == winning.uuid();
                }
            }
        }
    }
    true
}
