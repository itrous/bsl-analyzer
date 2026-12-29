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
    targets: Vec<MethodId>,
    active_modes: CompilationModes,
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

struct VariableSlot {
    file: FileId,
    export: EffectiveVariableExport,
    active_modes: CompilationModes,
    definite_modes: CompilationModes,
}

fn replace_effective(
    methods: &mut Vec<EffectiveMethodExport>,
    candidate: EffectiveMethodExport,
    covered_modes: CompilationModes,
) {
    methods.retain_mut(|existing| {
        if !(existing.replaces_effective
            && existing.targets.iter().any(|id| candidate.targets.contains(id)))
        {
            return true;
        }
        existing.active_modes = existing.active_modes.without(covered_modes);
        !existing.active_modes.is_empty()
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

    let mut result = EffectiveModuleExports::default();
    let mut added: FxHashMap<NormName, Vec<(usize, MethodSymbol, CompilationModes)>> =
        FxHashMap::default();
    let mut variable_slots: Vec<Option<VariableSlot>> = Vec::new();
    let mut variable_index: FxHashMap<NormName, Vec<usize>> = FxHashMap::default();
    let mut push_variable =
        |file: FileId, meta: &ModuleMetadata, export: EffectiveVariableExport| {
            let (definite_modes, mut active_modes) =
                export.variable.preproc_modes.variable_modes(meta, &export.variable.directives);
            let key = NormName::intern(export.variable.name.as_str());
            let slots = variable_index.entry(key).or_default();
            slots.retain(|&slot_idx| {
                let Some(prev) = variable_slots[slot_idx].as_mut() else {
                    return false;
                };
                if prev.file == file {
                    // Within one module HIR resolves the first declaration per compilation mode.
                    active_modes = active_modes.without(prev.definite_modes);
                    return true;
                }
                prev.active_modes = prev.active_modes.without(definite_modes);
                if prev.active_modes.is_empty() {
                    variable_slots[slot_idx] = None;
                    return false;
                }
                true
            });
            if active_modes.is_empty() {
                return;
            }
            let slot_idx = variable_slots.len();
            variable_slots.push(Some(VariableSlot { file, export, active_modes, definite_modes }));
            slots.push(slot_idx);
        };

    for file in files {
        if db.file_is_unread(file) {
            continue;
        }
        let (rank, source_extension) =
            db.config_root_rank_and_label(file).unwrap_or((usize::MAX, None));
        let module_id = ModuleId::new(file);
        let tree = db.symbol_tree(module_id);
        let meta = db.module_metadata(module_id);

        if source_extension.is_none() {
            result.methods.extend(tree.exported_methods().cloned().map(|method| {
                let (_, active_modes) =
                    method.preproc_modes.method_modes(&meta, &method.directives);
                EffectiveMethodExport {
                    name: method.name.clone(),
                    targets: vec![method.id],
                    active_modes,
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
                push_variable(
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
                let mut matched = effective_base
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
                matched.extend(added_targets(
                    &target,
                    InterceptionKind::Around,
                    method,
                    interceptor_modes,
                ));
                if !matched.is_empty() {
                    let active_modes = matched
                        .iter()
                        .fold(CompilationModes::EMPTY, |acc, (_, modes)| acc.union(*modes));
                    let targets = matched.into_iter().map(|(id, _)| id).collect();
                    replace_effective(
                        &mut result.methods,
                        EffectiveMethodExport {
                            name: target,
                            active_modes,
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
                let mut matched = weaving_base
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
                matched.extend(added_targets(
                    &target,
                    interception.kind,
                    method,
                    interceptor_modes,
                ));
                if !matched.is_empty() {
                    let (composition, replaces_effective) = match interception.kind {
                        InterceptionKind::Around => (ExportComposition::Instead, true),
                        InterceptionKind::Before => (ExportComposition::Before, false),
                        InterceptionKind::After => (ExportComposition::After, false),
                    };
                    let active_modes = matched
                        .iter()
                        .fold(CompilationModes::EMPTY, |acc, (_, modes)| acc.union(*modes));
                    let targets = matched.into_iter().map(|(id, _)| id).collect();
                    let candidate = EffectiveMethodExport {
                        name: target,
                        active_modes,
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
                    targets: vec![method.id],
                    active_modes,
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
            push_variable(
                file,
                &meta,
                EffectiveVariableExport { variable, source_extension: source_extension.clone() },
            );
        }
    }

    result.variables = variable_slots.into_iter().flatten().map(|slot| slot.export).collect();
    Arc::new(result)
}
