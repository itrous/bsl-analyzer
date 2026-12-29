use std::collections::hash_map::Entry;
use std::sync::Arc;

use base_db::SourceRootId;
use bsl_metadata::MdoType;
use hir::{
    extract_change_and_validate, interception_effective, interceptor_target, InterceptionKind,
    ManagerType, MethodId, MethodSymbol, ModuleId, Name, SymbolTree, VariableSymbol,
};
use intern::NormName;
use rustc_hash::FxHashMap;
use vfs::FileId;

use crate::{effective_target, weaving_target, RootDatabase};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EffectiveModuleRole {
    Object,
    Manager,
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
    target_id: MethodId,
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

fn replace_effective(methods: &mut Vec<EffectiveMethodExport>, candidate: EffectiveMethodExport) {
    methods.retain(|existing| {
        !(existing.replaces_effective && existing.target_id == candidate.target_id)
    });
    methods.push(candidate);
}

fn find_exported_target(
    symbols: &SymbolTree,
    target: &Name,
    kind: InterceptionKind,
    interceptor: &MethodSymbol,
) -> Option<MethodId> {
    symbols
        .methods()
        .find(|symbol| {
            symbol.is_export
                && symbol.name.eq_ignore_case(target)
                && interception_effective(kind, interceptor, symbol)
        })
        .map(|symbol| symbol.id)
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
        EffectiveModuleRole::ManagedForm => {
            form_name.map(|form| index.form_module_candidates(owner, form))
        }
    };
    candidates.unwrap_or_default().to_vec()
}

/// Exported object/manager/managed-form surface composed from direct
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
    let mut added: Vec<(usize, Vec<MethodSymbol>)> = Vec::new();
    let mut variable_slots: Vec<Option<EffectiveVariableExport>> = Vec::new();
    let mut variable_index: FxHashMap<NormName, (usize, FileId)> = FxHashMap::default();
    let mut push_variable = |file: FileId, export: EffectiveVariableExport| {
        let key = NormName::intern(export.variable.name.as_str());
        match variable_index.entry(key) {
            Entry::Occupied(mut occupied) => {
                let (prev_slot, prev_file) = *occupied.get();
                if prev_file == file {
                    // Within one module HIR resolves the first declaration.
                    return;
                }
                variable_slots[prev_slot] = None;
                occupied.insert((variable_slots.len(), file));
                variable_slots.push(Some(export));
            }
            Entry::Vacant(vacant) => {
                vacant.insert((variable_slots.len(), file));
                variable_slots.push(Some(export));
            }
        }
    };

    for file in files {
        if db.file_is_unread(file) {
            continue;
        }
        let (rank, source_extension) =
            db.config_root_rank_and_label(file).unwrap_or((usize::MAX, None));
        let tree = db.symbol_tree(ModuleId::new(file));

        if source_extension.is_none() {
            result.methods.extend(tree.exported_methods().cloned().map(|method| {
                EffectiveMethodExport {
                    name: method.name.clone(),
                    target_id: method.id,
                    method,
                    source_extension: None,
                    composition: ExportComposition::Base,
                    replaces_effective: true,
                }
            }));
            for variable in tree.exported_variables().cloned() {
                push_variable(file, EffectiveVariableExport { variable, source_extension: None });
            }
            continue;
        }

        let effective_tree =
            effective_target(db, file).map(|id| hir::symbol_tree_effective(db, id));
        let base_tree =
            weaving_target(db, file).map(|id| db.symbol_tree(ModuleId::new(id.base_file(db))));
        let parse = db.parse_ref(file);
        // A method the base does not declare may come from an extension this one builds on.
        let visible_ranks = db.visible_config_root_ranks(file);
        let added_before = |target: &Name, kind: InterceptionKind, interceptor: &MethodSymbol| {
            added
                .iter()
                .rev()
                .filter(|(earlier_rank, _)| {
                    visible_ranks.as_ref().is_none_or(|ranks| ranks.contains(earlier_rank))
                })
                .flat_map(|(_, methods)| methods.iter())
                .find(|earlier| {
                    earlier.name.eq_ignore_case(target)
                        && interception_effective(kind, interceptor, earlier)
                })
                .map(|earlier| earlier.id)
        };
        let mut added_here = Vec::new();

        for method in tree.methods() {
            let node = method.syntax_node(parse);
            if let Some(change) = node.as_ref().and_then(extract_change_and_validate) {
                let target = Name::new(&change.target);
                let target_id = effective_tree
                    .as_ref()
                    .and_then(|symbols| {
                        find_exported_target(symbols, &target, InterceptionKind::Around, method)
                    })
                    .or_else(|| added_before(&target, InterceptionKind::Around, method));
                if let Some(target_id) = target_id {
                    replace_effective(
                        &mut result.methods,
                        EffectiveMethodExport {
                            name: target,
                            method: method.clone(),
                            source_extension: source_extension.clone(),
                            composition: ExportComposition::ChangeAndValidate,
                            replaces_effective: true,
                            target_id,
                        },
                    );
                }
                continue;
            }

            if let Some(interception) = node.as_ref().and_then(interceptor_target) {
                let target = Name::new(&interception.target);
                let target_id = base_tree
                    .as_ref()
                    .and_then(|symbols| {
                        find_exported_target(symbols, &target, interception.kind, method)
                    })
                    .or_else(|| added_before(&target, interception.kind, method));
                if let Some(target_id) = target_id {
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
                        target_id,
                    };
                    if replaces_effective {
                        replace_effective(&mut result.methods, candidate);
                    } else {
                        result.methods.push(candidate);
                    }
                }
                continue;
            }

            if method.is_export {
                result.methods.push(EffectiveMethodExport {
                    name: method.name.clone(),
                    target_id: method.id,
                    method: method.clone(),
                    source_extension: source_extension.clone(),
                    composition: ExportComposition::Added,
                    replaces_effective: true,
                });
                added_here.push(method.clone());
            }
        }
        if !added_here.is_empty() {
            added.push((rank, added_here));
        }
        for variable in tree.exported_variables().cloned() {
            push_variable(
                file,
                EffectiveVariableExport { variable, source_extension: source_extension.clone() },
            );
        }
    }

    result.variables = variable_slots.into_iter().flatten().collect();
    Arc::new(result)
}
