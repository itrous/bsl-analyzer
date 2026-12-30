//! Types a slot documented as `см. Модуль.Метод` by reading the documentation it points at.
//!
//! The 1C convention writes a structure once and refers to it everywhere else:
//!
//! ```text
//! // Параметры:
//! //   Параметры - см. ОбщегоНазначенияКлиентСервер.ПараметрыЗаписи
//! ```
//!
//! Answering what such a slot holds needs the target module, so it cannot happen where the
//! signature is lowered — that path is pure, cheap and shared by every call site. It happens here
//! instead, memoised per referring method, and only IDE consumers read it.
//!
//! Two properties this module exists to keep:
//!
//! **Acyclic in salsa.** The query never calls itself. A chain `см. → см. → …` is walked by
//! [`Driver`] with its own visited set, exactly as [`crate::structure_param_keys`] does, so a
//! caller that is itself a fixpoint (inference) reads a settled value.
//!
//! **Documentation only.** The recursion runs on `&dyn SeeTargets` and `&dyn TypeKernelDb`.
//! Neither offers inference, so a target's body cannot be read from here — not by convention, but
//! because the call does not compile. Keys a body proves are out of scope by that same boundary.

use std::cell::RefCell;
use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

use bsl_metadata::MdoType;
use bsl_types::builders::Builders;
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::TypeId;
use hir_def::body::ManagerType;
use hir_def::docs::{parse_hyperlink_target, parse_type_expr, DocTypeExpr, MethodDocs, TypeDoc};
use hir_def::effective_module::{module_interface_effective, EffectiveModuleId};
use hir_def::execution_env::CompilationModes;
use hir_def::module_interface::{MethodDecl, ModuleInterface};
use hir_def::resolver::{QualifiedMethodDeclarations, QualifiedMethodError, Resolver};
use hir_def::weaving::WeavingModuleId;
use hir_def::{MethodId, MethodIdInput, ModuleId, Name, QualifiedName};
use stdx::case::CaseExt;

use crate::db::HirDatabase;
use crate::lower::doc_structure::{self, SeePolicy};

/// Bounds a chain of references. The visited set is what makes the walk terminate; this only keeps
/// a pathological configuration from spending the whole budget in one slot.
const MAX_SEE_DEPTH: usize = 32;

/// Bounds the total work of one query. Unlike the depth this counts references followed across all
/// slots of the method, so a signature with a thousand referring parameters cannot walk a thousand
/// deep chains.
const MAX_SEE_EXPANSIONS: usize = 1024;

/// Which slot of a method a reference names: two segments mean its returned value, three name one
/// of its parameters. Both are separate nodes of the walk — `А.М` and `А.М.П` are different
/// answers and must not share a visited entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Slot {
    Ret,
    Param(u32),
}

/// The types resolving references gave a method's slots. An absent entry means the slot keeps the
/// type the signature already has.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DocSeeSignature {
    pub ret: Option<TypeId>,

    pub params: FxHashMap<u32, TypeId>,
}

impl DocSeeSignature {
    pub fn is_empty(&self) -> bool {
        self.ret.is_none() && self.params.is_empty()
    }

    pub fn param(&self, index: usize) -> Option<TypeId> {
        u32::try_from(index).ok().and_then(|index| self.params.get(&index).copied())
    }
}

/// Approximate live heap of a memoised result, for salsa's `heap_size` hook: the boxed struct and
/// the parameter table. The types themselves are interned and shared, so they are not counted.
pub(crate) fn doc_see_signature_heap(value: &Arc<DocSeeSignature>) -> usize {
    use std::mem::size_of;

    size_of::<DocSeeSignature>()
        + crate::infer::heap_estimate::map_table_bytes::<u32, TypeId>(value.params.len())
}

/// Finding the method a reference names. The whole capability the walk is given over the
/// workspace: enough to follow a reference, not enough to read a body.
trait SeeTargets {
    fn method(
        &self,
        from: ModuleId,
        module: &Name,
        method: &Name,
    ) -> Option<(MethodId, Arc<MethodDecl>)>;
}

struct WorkspaceTargets<'db> {
    db: &'db dyn HirDatabase,
}

impl SeeTargets for WorkspaceTargets<'_> {
    fn method(
        &self,
        from: ModuleId,
        module: &Name,
        method: &Name,
    ) -> Option<(MethodId, Arc<MethodDecl>)> {
        let resolver = Resolver::with_workspace_scope(from);
        let resolution = resolver.resolve_qualified_method(self.db, module, method).ok()?;
        // Documentation on a method its own module cannot see is not documentation this slot may
        // rely on: the reference names something the referring module has no access to.
        if !resolution.is_export {
            return None;
        }
        let symbol = self.db.interface_method(resolution.method_id)?;
        Some((resolution.method_id, symbol))
    }
}

/// Maximum number of `См.` / `See` inheritance hops followed when checking method docs
/// (matches v8-code-style `ParametersSectionCheck`).
pub const MAX_DOC_INHERIT_DEPTH: usize = 10;

/// Whether a `См.` / `See` target must produce a value (function or method parameter) or
/// may also refer to a procedure (method-level / prose comment reference).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocSeeTargetKind {
    /// Type slot (`Параметр - см. ...`, `Массив из см. ...`): needs a function or parameter.
    Value,
    /// General comment or method reference (`// См. Модуль.Процедура`): procedure, function, or parameter.
    CallableOrValue,
}

/// Three-state resolution of a `См.` / `See` documentation reference target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocSeeTargetResolution {
    /// Confirmed to name an existing callable/value in the workspace.
    Resolved,
    /// Confirmed not to resolve in the known workspace.
    Unresolved,
    /// Target module/body is unread or workspace metadata is incomplete, so absence is not proven.
    Incomplete,
}

/// Outcome of following a method's `// См. ...` / `// See ...` doc-comment inheritance chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InheritedMethodDocs {
    /// Resolved through 1..=10 hops to concrete (non-hyperlink) documentation.
    Resolved(Arc<MethodDocs>),
    /// Target module/body is unread or workspace lacks cross-module context.
    Incomplete,
    /// Target is missing, malformed, cyclic, or deeper than [`MAX_DOC_INHERIT_DEPTH`].
    Unresolved,
}

enum SeeTargetShape<'a> {
    Local(&'a Name),
    CommonModule { module: &'a Name, method: &'a Name, param: Option<&'a Name> },
    Manager { mdo_kind: &'a Name, object: &'a Name, method: &'a Name, param: Option<&'a Name> },
}

fn classify_see_target(target: &QualifiedName) -> Option<SeeTargetShape<'_>> {
    if target.is_empty()
        || !target
            .segments()
            .iter()
            .all(|segment| crate::lower::type_string::is_identifier_shaped(segment.as_str()))
    {
        return None;
    }
    match target.segments() {
        [method] => Some(SeeTargetShape::Local(method)),
        [module, method] => Some(SeeTargetShape::CommonModule { module, method, param: None }),
        [mdo_kind, object, method] if MdoType::from_plural(mdo_kind.as_str()).is_some() => {
            Some(SeeTargetShape::Manager { mdo_kind, object, method, param: None })
        }
        [module, method, param] => {
            Some(SeeTargetShape::CommonModule { module, method, param: Some(param) })
        }
        [mdo_kind, object, method, param] if MdoType::from_plural(mdo_kind.as_str()).is_some() => {
            Some(SeeTargetShape::Manager { mdo_kind, object, method, param: Some(param) })
        }
        _ => None,
    }
}

fn method_accepts_kind(symbol: &MethodDecl, kind: DocSeeTargetKind) -> bool {
    match kind {
        DocSeeTargetKind::Value => symbol.is_function,
        DocSeeTargetKind::CallableOrValue => true,
    }
}

/// Resolves a `См.` / `See` reference using only the current module's interface (for providers
/// without workspace context). Impossible shapes still return `Unresolved`; valid cross-module
/// shapes return `Incomplete`.
pub fn resolve_reference_local(
    iface: &ModuleInterface,
    target: &QualifiedName,
    kind: DocSeeTargetKind,
) -> DocSeeTargetResolution {
    match classify_see_target(target) {
        None => DocSeeTargetResolution::Unresolved,
        Some(SeeTargetShape::Local(method)) => {
            if iface.find_methods(method).into_iter().any(|m| method_accepts_kind(m, kind)) {
                DocSeeTargetResolution::Resolved
            } else {
                DocSeeTargetResolution::Unresolved
            }
        }
        Some(SeeTargetShape::CommonModule { .. } | SeeTargetShape::Manager { .. }) => {
            DocSeeTargetResolution::Incomplete
        }
    }
}

/// Resolves whether a `См.` / `See` reference standing in `from` names a target of `kind`,
/// preserving `Incomplete` when target declarations could not be read or workspace data is
/// incomplete.
pub fn resolve_reference<'db>(
    db: &'db dyn HirDatabase,
    from: ModuleId,
    target: &QualifiedName,
    kind: DocSeeTargetKind,
    effective: Option<EffectiveModuleId<'db>>,
    weaving: Option<WeavingModuleId<'db>>,
) -> DocSeeTargetResolution {
    let Some(shape) = classify_see_target(target) else {
        return DocSeeTargetResolution::Unresolved;
    };
    let resolver = Resolver::with_workspace_scope(from);
    let (resolution, param) = match shape {
        SeeTargetShape::Local(method) => {
            let has_match = |module| {
                db.module_interface_ref(module)
                    .find_methods(method)
                    .into_iter()
                    .any(|m| method_accepts_kind(m, kind))
            };
            if has_match(from) {
                return DocSeeTargetResolution::Resolved;
            }
            if let Some(eid) = effective {
                if module_interface_effective(db, eid)
                    .find_methods(method)
                    .into_iter()
                    .any(|m| method_accepts_kind(m, kind))
                {
                    return DocSeeTargetResolution::Resolved;
                }
            }
            if let Some(wid) = weaving {
                if has_match(ModuleId::new(wid.base_file(db))) {
                    return DocSeeTargetResolution::Resolved;
                }
            }
            return DocSeeTargetResolution::Unresolved;
        }
        SeeTargetShape::CommonModule { module, method, param } => {
            (resolver.resolve_qualified_method_declarations(db, module, method), param)
        }
        SeeTargetShape::Manager { mdo_kind, object, method, param } => {
            (resolver.resolve_three_level_method_declarations(db, mdo_kind, object, method), param)
        }
    };
    declarations_resolution(db, from.file_id, target, resolution, param, kind)
}

/// Resolves whether a reference standing in `from` names a value in the project, preserving
/// `Incomplete` when target declarations could not be read.
pub fn resolve_reference_value<'db>(
    db: &'db dyn HirDatabase,
    from: ModuleId,
    target: &QualifiedName,
    effective: Option<EffectiveModuleId<'db>>,
    weaving: Option<WeavingModuleId<'db>>,
) -> DocSeeTargetResolution {
    resolve_reference(db, from, target, DocSeeTargetKind::Value, effective, weaving)
}

/// Whether a reference standing in `from` names a value the project has: the result of a function
/// in this module (`Функция`), a common module (`Модуль.Функция`) or an object's manager module
/// (`Справочники.Валюты.Функция`), or a parameter of a common module's method
/// (`Модуль.Метод.Параметр`). A procedure alone returns nothing, so there is no type to name.
/// The method need not be exported: the reference points a reader at it, not a call. A module
/// nobody could read may hold the method, so it counts as named.
pub fn reference_names_a_value<'db>(
    db: &'db dyn HirDatabase,
    from: ModuleId,
    target: &QualifiedName,
    effective: Option<EffectiveModuleId<'db>>,
    weaving: Option<WeavingModuleId<'db>>,
) -> bool {
    !matches!(
        resolve_reference_value(db, from, target, effective, weaving),
        DocSeeTargetResolution::Unresolved
    )
}

/// Follows a method's `// См. ...` / `// See ...` documentation hyperlink chain within a single
/// module interface (for providers without workspace context).
pub fn resolve_inherited_method_docs_local(
    iface: &ModuleInterface,
    method_id: MethodId,
    initial_link: &str,
) -> InheritedMethodDocs {
    let initial_modes = iface
        .find_method_by_id(method_id)
        .map(|decl| decl.preproc_modes.possible_modes())
        .unwrap_or(CompilationModes::ALL);
    walk_inherited_method_docs(method_id, initial_modes, initial_link, |_module, target, modes| {
        match classify_see_target(target) {
            Some(SeeTargetShape::Local(method)) => {
                let cands: Vec<Arc<MethodDecl>> = iface
                    .find_methods(method)
                    .into_iter()
                    .filter_map(|m| iface.find_method_by_id_shared(m.id).cloned())
                    .collect();
                select_compatible_declaration(&cands, modes, false)
            }
            Some(
                SeeTargetShape::CommonModule { param: None, .. }
                | SeeTargetShape::Manager { param: None, .. },
            ) => TargetMethodLookup::Incomplete,
            _ => TargetMethodLookup::Unresolved,
        }
    })
}

/// Follows a method's `// См. ...` / `// See ...` documentation hyperlink chain up to
/// [`MAX_DOC_INHERIT_DEPTH`] levels (with cycle detection and `#Если` branch awareness) to
/// obtain the effective concrete [`MethodDocs`] for parameter and return-value checks.
pub fn resolve_inherited_method_docs<'db>(
    db: &'db dyn HirDatabase,
    from: ModuleId,
    method_id: MethodId,
    initial_link: &str,
    effective: Option<EffectiveModuleId<'db>>,
    weaving: Option<WeavingModuleId<'db>>,
) -> InheritedMethodDocs {
    let initial_modes = db
        .interface_method(method_id)
        .map(|decl| decl.preproc_modes.possible_modes())
        .unwrap_or(CompilationModes::ALL);
    walk_inherited_method_docs(
        method_id,
        initial_modes,
        initial_link,
        |current_module, target, modes| {
            resolve_hyperlink_target_method(
                db,
                current_module,
                target,
                modes,
                if current_module == from { effective } else { None },
                if current_module == from { weaving } else { None },
            )
        },
    )
}

fn docs_has_params(docs: &MethodDocs) -> bool {
    docs.has_parameters_section || !docs.parameters.is_empty()
}

fn docs_has_returns(docs: &MethodDocs) -> bool {
    docs.has_returns_section || !docs.returned_value.is_empty()
}

fn merge_missing_sections(acc: &mut MethodDocs, from: &MethodDocs) {
    if !docs_has_params(acc) && docs_has_params(from) {
        acc.parameters = from.parameters.clone();
        acc.has_parameters_section = from.has_parameters_section;
    }
    if !docs_has_returns(acc) && docs_has_returns(from) {
        acc.returned_value = from.returned_value.clone();
        acc.has_returns_section = from.has_returns_section;
    }
    if acc.purpose.is_none() && from.purpose.is_some() {
        acc.purpose = from.purpose.clone();
    }
}

fn walk_inherited_method_docs<F>(
    method_id: MethodId,
    initial_modes: CompilationModes,
    initial_link: &str,
    lookup: F,
) -> InheritedMethodDocs
where
    F: Fn(ModuleId, &QualifiedName, CompilationModes) -> TargetMethodLookup,
{
    let mut visited = FxHashSet::default();
    visited.insert(method_id);
    let mut current_module = method_id.module;
    let mut current_modes = initial_modes;
    let mut current_link = initial_link.to_string();
    let mut accumulated: Option<MethodDocs> = None;

    let finish_partial = |acc: Option<MethodDocs>, fallback: InheritedMethodDocs| match acc {
        Some(partial) => InheritedMethodDocs::Resolved(Arc::new(partial)),
        None => fallback,
    };

    for _ in 0..MAX_DOC_INHERIT_DEPTH {
        let Some(target) = parse_hyperlink_target(&current_link) else {
            return finish_partial(accumulated, InheritedMethodDocs::Unresolved);
        };
        let (next_id, next_modes, next_docs) = match lookup(current_module, &target, current_modes)
        {
            TargetMethodLookup::Found(id, modes, docs) => (id, modes, docs),
            TargetMethodLookup::Incomplete => {
                return finish_partial(accumulated, InheritedMethodDocs::Incomplete);
            }
            TargetMethodLookup::Unresolved => {
                return finish_partial(accumulated, InheritedMethodDocs::Unresolved);
            }
        };
        if !visited.insert(next_id) {
            return finish_partial(accumulated, InheritedMethodDocs::Unresolved);
        }
        current_modes = current_modes.intersection(next_modes);
        match next_docs {
            Some(docs) => {
                let has_params = docs_has_params(&docs);
                let has_returns = docs_has_returns(&docs);
                let Some(next_link) = docs.link.clone() else {
                    return match accumulated {
                        Some(mut acc) => {
                            merge_missing_sections(&mut acc, &docs);
                            acc.link = None;
                            InheritedMethodDocs::Resolved(Arc::new(acc))
                        }
                        None => InheritedMethodDocs::Resolved(docs),
                    };
                };
                if has_params || has_returns {
                    match accumulated.as_mut() {
                        Some(acc) => merge_missing_sections(acc, &docs),
                        None => accumulated = Some((*docs).clone()),
                    }
                    if accumulated
                        .as_ref()
                        .is_some_and(|acc| docs_has_params(acc) && docs_has_returns(acc))
                    {
                        let mut complete = accumulated.unwrap();
                        complete.link = None;
                        return InheritedMethodDocs::Resolved(Arc::new(complete));
                    }
                }
                current_module = next_id.module;
                current_link = next_link;
            }
            None => {
                return match accumulated {
                    Some(mut acc) => {
                        acc.link = None;
                        InheritedMethodDocs::Resolved(Arc::new(acc))
                    }
                    None => InheritedMethodDocs::Resolved(Arc::new(MethodDocs::empty())),
                };
            }
        }
    }

    finish_partial(accumulated, InheritedMethodDocs::Unresolved)
}

enum TargetMethodLookup {
    Found(MethodId, CompilationModes, Option<Arc<MethodDocs>>),
    Incomplete,
    Unresolved,
}

fn select_compatible_declaration(
    candidates: &[Arc<MethodDecl>],
    caller_modes: CompilationModes,
    incomplete_tail: bool,
) -> TargetMethodLookup {
    let compatible: Vec<&Arc<MethodDecl>> = candidates
        .iter()
        .filter(|decl| decl.preproc_modes.possible_modes().intersects(caller_modes))
        .collect();
    match compatible.as_slice() {
        [] => {
            if incomplete_tail {
                TargetMethodLookup::Incomplete
            } else {
                TargetMethodLookup::Unresolved
            }
        }
        [only] => TargetMethodLookup::Found(
            only.id,
            only.preproc_modes.possible_modes(),
            only.docs.clone(),
        ),
        [first, rest @ ..] => {
            if rest.iter().all(|other| other.docs == first.docs) {
                let combined_modes = compatible.iter().fold(CompilationModes::EMPTY, |acc, d| {
                    acc.union(d.preproc_modes.possible_modes())
                });
                TargetMethodLookup::Found(first.id, combined_modes, first.docs.clone())
            } else {
                TargetMethodLookup::Incomplete
            }
        }
    }
}

fn resolve_hyperlink_target_method<'db>(
    db: &'db dyn HirDatabase,
    from: ModuleId,
    target: &QualifiedName,
    caller_modes: CompilationModes,
    effective: Option<EffectiveModuleId<'db>>,
    weaving: Option<WeavingModuleId<'db>>,
) -> TargetMethodLookup {
    let Some(shape) = classify_see_target(target) else {
        return TargetMethodLookup::Unresolved;
    };
    if let SeeTargetShape::Local(method) = shape {
        let mut candidates: Vec<Arc<MethodDecl>> = db
            .module_interface_ref(from)
            .find_methods(method)
            .into_iter()
            .filter_map(|m| db.interface_method(m.id))
            .collect();
        if candidates.is_empty() {
            if let Some(eid) = effective {
                let eff_iface = module_interface_effective(db, eid);
                candidates = eff_iface
                    .find_methods(method)
                    .into_iter()
                    .filter_map(|m| eff_iface.find_method_by_id_shared(m.id).cloned())
                    .collect();
            }
        }
        if candidates.is_empty() {
            if let Some(wid) = weaving {
                let base = ModuleId::new(wid.base_file(db));
                candidates = db
                    .module_interface_ref(base)
                    .find_methods(method)
                    .into_iter()
                    .filter_map(|m| db.interface_method(m.id))
                    .collect();
            }
        }
        return select_compatible_declaration(&candidates, caller_modes, false);
    }

    let resolver = Resolver::with_workspace_scope(from);
    let resolution = match shape {
        SeeTargetShape::CommonModule { module, method, param: None } => {
            resolver.resolve_qualified_method_declarations(db, module, method)
        }
        SeeTargetShape::Manager { mdo_kind, object, method, param: None } => {
            resolver.resolve_three_level_method_declarations(db, mdo_kind, object, method)
        }
        _ => return TargetMethodLookup::Unresolved,
    };

    match resolution {
        Ok(found) => {
            let candidates: Vec<Arc<MethodDecl>> = found
                .bodies
                .into_iter()
                .flatten()
                .filter_map(|method_id| db.interface_method(method_id))
                .collect();
            select_compatible_declaration(
                &candidates,
                caller_modes,
                found.incomplete_tail || !db.workspace_load_complete(),
            )
        }
        Err(QualifiedMethodError::BodyUnread) => TargetMethodLookup::Incomplete,
        Err(_) if !cross_module_miss_is_authoritative(db, from.file_id, target) => {
            TargetMethodLookup::Incomplete
        }
        Err(_) => TargetMethodLookup::Unresolved,
    }
}

/// Whether a cross-module miss (`NotFound` / `NotVisibleInConfigs`) is authoritative rather
/// than a symptom of an incomplete dump or still-loading workspace.
fn cross_module_miss_is_authoritative(
    db: &dyn HirDatabase,
    file_id: vfs::FileId,
    target: &QualifiedName,
) -> bool {
    if !db.workspace_load_complete() {
        return false;
    }
    if db.has_config_root(file_id) {
        return true;
    }
    // Without a loaded configuration, a missing module in a partial file tree proves nothing;
    // absence is only proven when the target module itself is loaded and readable in the index.
    let source_root_id = db.file_source_root_input(file_id).source_root_id(db);
    let index = db.module_index(source_root_id);
    let target_file = match classify_see_target(target) {
        Some(SeeTargetShape::CommonModule { module, .. }) => index.resolve_common_module(module),
        Some(SeeTargetShape::Manager { mdo_kind, object, .. }) => {
            MdoType::from_plural(mdo_kind.as_str())
                .and_then(ManagerType::from_mdo_type)
                .and_then(|mt| index.resolve_manager(mt, object))
        }
        _ => None,
    };
    target_file.is_some_and(|fid| !db.file_is_unread(fid))
}

fn declarations_resolution(
    db: &dyn HirDatabase,
    file_id: vfs::FileId,
    target: &QualifiedName,
    resolution: Result<QualifiedMethodDeclarations, QualifiedMethodError>,
    param: Option<&Name>,
    kind: DocSeeTargetKind,
) -> DocSeeTargetResolution {
    match resolution {
        Ok(found) => {
            let matched = found.bodies.into_iter().flatten().any(|method_id| {
                db.interface_method(method_id).is_some_and(|symbol| match param {
                    Some(param) => param_index(&symbol, param).is_some(),
                    None => method_accepts_kind(&symbol, kind),
                })
            });
            if matched {
                DocSeeTargetResolution::Resolved
            } else if found.incomplete_tail || !db.workspace_load_complete() {
                DocSeeTargetResolution::Incomplete
            } else {
                DocSeeTargetResolution::Unresolved
            }
        }
        Err(QualifiedMethodError::BodyUnread) => DocSeeTargetResolution::Incomplete,
        Err(_) if !cross_module_miss_is_authoritative(db, file_id, target) => {
            DocSeeTargetResolution::Incomplete
        }
        Err(_) => DocSeeTargetResolution::Unresolved,
    }
}

#[derive(Default)]
struct State {
    /// Nodes on the current path. Re-entering one is a cycle, and the walk stops there.
    visited: FxHashSet<(MethodId, Slot)>,

    /// Nodes whose type is settled. Only results computed without any truncation land here — a
    /// value degraded because someone else's descent ran out of budget must not be handed to the
    /// next reference as if it were the answer.
    completed: FxHashMap<(MethodId, Slot), TypeId>,

    /// References followed so far, against [`MAX_SEE_EXPANSIONS`].
    expansions: usize,

    /// How often the walk stopped short. Bracketing a subtree's computation with this counter
    /// tells whether that subtree saw the whole chain or a cut one.
    truncations: usize,

    /// How often a resolved type was accepted. A slot whose lowering accepted nothing keeps the
    /// signature's own type, so re-lowering can never disturb a slot the references did not reach.
    accepted: usize,
}

struct Driver<'a> {
    targets: &'a dyn SeeTargets,
    state: RefCell<State>,
    /// The `mapKeyTypes` profile, so a slot reached through a reference reads its key items the
    /// same way the signature does.
    map_keys: bool,
}

impl Driver<'_> {
    /// The type a reference standing in `from` resolves to, or `None` to leave it permissive.
    fn resolve(
        &self,
        db: &dyn TypeKernelDb,
        from: ModuleId,
        name: &QualifiedName,
    ) -> Option<TypeId> {
        let (method_id, symbol, slot) = self.target(from, name)?;
        let key = (method_id, slot);

        // Bound before the branch on purpose: an `if let` would hold the borrow across the body,
        // and everything below it takes the state mutably.
        let settled = self.state.borrow().completed.get(&key).copied();
        if let Some(settled) = settled {
            return self.accept(db, settled);
        }

        {
            let mut state = self.state.borrow_mut();
            let out_of_budget =
                state.visited.len() >= MAX_SEE_DEPTH || state.expansions >= MAX_SEE_EXPANSIONS;
            if out_of_budget || !state.visited.insert(key) {
                state.truncations += 1;
                return None;
            }
            state.expansions += 1;
        }

        let truncations_before = self.state.borrow().truncations;
        let lowered = self.lower_slot(db, method_id.module, &symbol, slot);
        let complete = self.state.borrow().truncations == truncations_before;

        {
            let mut state = self.state.borrow_mut();
            state.visited.remove(&key);
            match lowered {
                Some(ty) if complete => {
                    state.completed.insert(key, ty);
                }
                _ => {}
            }
        }

        lowered.and_then(|ty| self.accept(db, ty))
    }

    /// A resolved type replaces the permissive one only when it documents fields — that is the
    /// entire benefit, and anything else is a narrowing bought for nothing.
    ///
    /// The decision belongs to the reference, not to the slot that contains it. A slot such as
    /// `Структура: * Ключ - см. Цель` is a documented structure whatever its field holds, so a
    /// slot-level check would accept a target resolving to `Строка` and narrow the field.
    fn accept(&self, db: &dyn TypeKernelDb, ty: TypeId) -> Option<TypeId> {
        if !doc_structure::is_doc_structure(db, ty) {
            return None;
        }
        self.state.borrow_mut().accepted += 1;
        Some(ty)
    }

    fn target(
        &self,
        from: ModuleId,
        name: &QualifiedName,
    ) -> Option<(MethodId, Arc<MethodDecl>, Slot)> {
        let segments = name.segments();
        let (module, method) = match segments {
            [module, method] | [module, method, _] => (module, method),
            _ => return None,
        };
        let (method_id, symbol) = self.targets.method(from, module, method)?;
        let slot = match segments {
            [_, _] => Slot::Ret,
            [_, _, param] => Slot::Param(param_index(&symbol, param)?),
            _ => return None,
        };
        Some((method_id, symbol, slot))
    }

    fn lower_slot(
        &self,
        db: &dyn TypeKernelDb,
        module: ModuleId,
        symbol: &MethodDecl,
        slot: Slot,
    ) -> Option<TypeId> {
        let alternatives = slot_alternatives(symbol, slot)?;
        // A fresh closure per module: a reference inside the target's documentation resolves from
        // the target's module, not from wherever the walk started.
        let resolve = |name: &QualifiedName| self.resolve(db, module, name);
        lower_alternatives(db, alternatives, &SeePolicy::Resolve(&resolve), self.map_keys)
    }
}

/// The alternatives documented for one slot, in declaration order.
fn slot_alternatives(symbol: &MethodDecl, slot: Slot) -> Option<&[TypeDoc]> {
    let docs = symbol.docs.as_deref()?;
    match slot {
        Slot::Ret => Some(docs.returned_value.as_slice()),
        Slot::Param(index) => {
            let name = symbol.params.get(index as usize)?.name.as_str().fold_lower();
            docs.parameters
                .iter()
                .find(|param| param.name.fold_lower() == name)
                .map(|param| param.types.as_slice())
        }
    }
}

/// Matched without regard to case, the same way parameter documentation is matched everywhere.
fn param_index(symbol: &MethodDecl, name: &Name) -> Option<u32> {
    let needle = name.as_str().fold_lower();
    symbol
        .params
        .iter()
        .position(|param| param.name.as_str().fold_lower() == needle)
        .and_then(|index| u32::try_from(index).ok())
}

/// Builds the slot's type from its alternatives, so an arm documented beside a reference survives.
/// Collapsing the alternatives first and patching the result afterwards cannot work: a slot
/// `Неопределено, см. X.Y` has already become the single permissive type by then, and its
/// `Неопределено` arm is gone.
fn lower_alternatives(
    db: &dyn TypeKernelDb,
    docs: &[TypeDoc],
    policy: &SeePolicy<'_>,
    map_keys: bool,
) -> Option<TypeId> {
    // An alternative this parser cannot read becomes the top type, never nothing. Dropping it
    // would narrow the slot to whatever else happened to parse — the kernel discards `Unknown`
    // from a union, so only `Any` keeps the declaration as permissive as it was written. The
    // other doc-type parser makes the same choice for the same reason (`ty/doc_types.rs`).
    let exprs: Vec<DocTypeExpr> = docs
        .iter()
        .map(|doc| parse_type_expr(doc).unwrap_or(DocTypeExpr::TypeRef(hir_def::TypeRef::Any)))
        .map(|expr| if map_keys { expr } else { expr.without_map_keys() })
        .collect();
    (!exprs.is_empty()).then(|| doc_structure::field_ty(db, &exprs, policy))
}

/// Memoised per referring method. Keyed by the method that holds the reference rather than by the
/// target: a query keyed by target would have to call itself, and a pair of methods referring to
/// each other would become a salsa cycle instead of a walk that stops.
#[salsa::tracked(eviction(policy = sieve, capacity = 262144), heap_size = doc_see_signature_heap, returns(ref))]
pub fn doc_see_signature_query<'db>(
    db: &'db dyn HirDatabase,
    method: MethodIdInput<'db>,
) -> Arc<DocSeeSignature> {
    let mid = method.method_id(db);
    let _span = tracing::info_span!(
        "doc_see_signature",
        file_id = mid.module.file_id.0,
        local_id = ?mid.local_id,
    )
    .entered();

    let Some(symbol) = db.interface_method(mid) else {
        return Arc::new(DocSeeSignature::default());
    };

    let map_keys = db.map_key_types_enabled();
    let signature = crate::method_resolution::materialise_signature(db, &symbol, map_keys);
    // Nothing in this method's documentation names a target, so there is nothing to resolve. This
    // is the answer for the overwhelming majority of methods, and it costs one bit to reach.
    if signature.doc_see.is_empty() {
        return Arc::new(DocSeeSignature::default());
    }

    let targets = WorkspaceTargets { db };
    let driver = Driver { targets: &targets, state: RefCell::new(State::default()), map_keys };

    let mut resolved = DocSeeSignature::default();
    if signature.doc_see.ret {
        resolved.ret = resolve_own_slot(db, &driver, mid.module, &symbol, Slot::Ret, signature.ret);
    }
    for (index, &lowered) in signature.params.iter().enumerate() {
        if !signature.doc_see.param(index) {
            continue;
        }
        let slot = Slot::Param(index as u32);
        if let Some(ty) = resolve_own_slot(db, &driver, mid.module, &symbol, slot, lowered) {
            resolved.params.insert(index as u32, ty);
        }
    }

    Arc::new(resolved)
}

/// Lowers one slot of the referring method itself. Unlike a target's slot this one is not a node
/// of the walk — nothing refers to it — so it neither enters the visited set nor is memoised.
///
/// Two conditions guard the substitution, and neither implies the other.
///
/// **The rebuild has to agree with the signature.** Re-lowering reads only one of the two
/// doc-parsers the signature is built from, and the other reads forms this one does not:
/// `Соответствие из X` has a space in its name, becomes the top type here, and then dominates
/// everything documented beside it. Lowering the slot once more with references left permissive
/// answers whether the two pipelines agree on this slot at all. When they disagree the signature's
/// own type stands — the difference has nothing to do with references, and substituting it would
/// take away what the caller already had.
///
/// One disagreement is the same form read differently, not a lost arm: a marker in the slot's
/// description (`Структура - см. Модуль.Метод`) puts the reference where the hint parser does
/// not look, so the signature holds an untyped structure while the rebuild holds the top type.
/// Such a slot carries no keys and no nominal identity to take away — it is the placeholder the
/// reference fills; a slot holding anything else beside the placeholder is still rejected.
///
/// **A reference has to have been accepted.** Without that a slot whose references all failed to
/// resolve would still be replaced by a rebuild that carries nothing new.
fn resolve_own_slot(
    db: &dyn HirDatabase,
    driver: &Driver<'_>,
    module: ModuleId,
    symbol: &MethodDecl,
    slot: Slot,
    lowered_by_the_signature: TypeId,
) -> Option<TypeId> {
    let alternatives = slot_alternatives(symbol, slot)?;
    let rebuilt = lower_alternatives(db, alternatives, &SeePolicy::Permissive, driver.map_keys)?;
    if rebuilt != lowered_by_the_signature
        && !(rebuilt == db.any() && is_only_placeholder_structures(db, lowered_by_the_signature))
    {
        return None;
    }

    let accepted_before = driver.state.borrow().accepted;
    let lowered = driver.lower_slot(db, module, symbol, slot)?;
    (driver.state.borrow().accepted > accepted_before).then_some(lowered)
}

/// Whether the slot's declared type is nothing but untyped structures: one, or a union of them.
/// Such a slot has no keys and no nominal identity — it is the placeholder a documented
/// structure fills. Both halves are checked: a structure with keys carries the identity a
/// reference must not overwrite.
fn is_only_placeholder_structures(db: &dyn TypeKernelDb, ty: TypeId) -> bool {
    use bsl_types::kind::TypeKind;
    match db.lookup_type(ty) {
        TypeKind::Structure(facet) => facet.fields.is_none() && facet.keys.is_none(),
        TypeKind::Union(members) => {
            !members.is_empty()
                && members.iter().all(|member| is_only_placeholder_structures(db, *member))
        }
        _ => false,
    }
}
