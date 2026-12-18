use hir_def::call_graph::{CallerId, NotifyReg, NotifyTarget};
use hir_def::effective_module::EffectiveModuleId;
use hir_def::execution_env::{self, EnvFlags, EnvOptions};
use hir_def::resolver::{QualifiedMethodError, Resolver};
use hir_def::weaving::WeavingModuleId;
use hir_def::{normalize_match_name, MethodId, ModuleId, Name};
use intern::NormName;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::db::HirDatabase;
use crate::notify_targets::NotifyCandidate;

/// Runtime models considered by notify projection, independent of which build a project editor
/// currently selects. A registration is checked against source-supported environments; narrower
/// constructor and preprocessor facts still restrict each site.
pub(crate) fn notify_env_options() -> EnvOptions {
    EnvOptions {
        client_environments: EnvFlags::ALL_CLIENTS | EnvFlags::MOBILE_CLIENT,
        ordinary_app_support: true,
        checked_environments: EnvFlags::ALL,
        ordinary_forms_in_managed_app: None,
        managed_run_mode: true,
    }
}

/// Environments a method body runs in: its module's, narrowed by its own
/// directive and by the module-level `#Если` regions around it. Read off the
/// position-free interface so a per-method query stays valid across edits.
pub(crate) fn effective_method_env(
    db: &dyn HirDatabase,
    method: MethodId,
    options: &EnvOptions,
) -> EnvFlags {
    let metadata = db.module_metadata(method.module);
    let Some(decl) = db.interface_method(method) else {
        return db.file_compilation_context(method.module.file_id).map_or_else(
            || execution_env::body_env(&metadata, &[], options),
            |context| context.body_environment(&metadata, &[]),
        );
    };
    let environment = db.file_compilation_context(method.module.file_id).map_or_else(
        || execution_env::body_env(&metadata, &decl.directives, options),
        |context| context.body_environment(&metadata, &decl.directives),
    );
    if environment.is_empty() {
        return environment;
    }
    environment & decl.preproc_env
}

/// Environments that may compile a method body: its module's, narrowed by its
/// directive and by the module-level `#Если` regions around it, keeping those
/// the regions could not decide. `None` — the environment is unknown; an empty
/// set — the regions rule out every environment and the platform drops the
/// whole method.
pub(crate) fn possible_method_env(
    db: &dyn HirDatabase,
    method: MethodId,
    options: &EnvOptions,
) -> Option<EnvFlags> {
    let metadata = db.module_metadata(method.module);
    possible_method_env_with_metadata(db, method, &metadata, options)
}

pub(crate) fn possible_method_env_with_metadata(
    db: &dyn HirDatabase,
    method: MethodId,
    metadata: &hir_def::ModuleMetadata,
    options: &EnvOptions,
) -> Option<EnvFlags> {
    let decl = db.interface_method(method)?;
    possible_declaration_env(db, method.module.file_id, metadata, Some(&decl), options)
}

/// The physical and spliced bodies use the same selected configuration.
/// No declaration denotes module code, not a missing method.
pub(crate) fn possible_declaration_env(
    db: &dyn HirDatabase,
    file_id: vfs::FileId,
    metadata: &hir_def::ModuleMetadata,
    declaration: Option<&hir_def::MethodDecl>,
    options: &EnvOptions,
) -> Option<EnvFlags> {
    let context = db.file_compilation_context(file_id);
    let Some(decl) = declaration else {
        let env = context.map_or_else(
            || execution_env::possible_module_code_env(metadata, options),
            |context| context.possible_module_environment(metadata),
        );
        return (!env.is_empty()).then_some(env);
    };
    if decl.preproc_contradiction {
        return Some(EnvFlags::EMPTY);
    }
    let environment = context.as_ref().map_or_else(
        || execution_env::possible_body_env(metadata, &decl.directives, options),
        |context| context.possible_body_environment(metadata, &decl.directives),
    );
    if environment.is_empty() {
        return None;
    }
    Some(environment & (decl.preproc_env | decl.preproc_undecided))
}

/// Local declarations that may satisfy a callback on the current module object,
/// including paired base declarations for effective and weaving routes.
pub fn notify_handler_methods(
    db: &dyn HirDatabase,
    file_id: vfs::FileId,
    name: &Name,
    effective: Option<EffectiveModuleId<'_>>,
    weaving: Option<WeavingModuleId<'_>>,
) -> Vec<MethodId> {
    let mut methods: Vec<MethodId> = match effective {
        Some(eid) => hir_def::effective_module::symbol_tree_effective(db, eid)
            .find_methods(name)
            .into_iter()
            .map(|method| method.id)
            .collect(),
        None => db
            .symbol_tree(ModuleId::new(file_id))
            .find_methods(name)
            .into_iter()
            .map(|method| method.id)
            .collect(),
    };

    if effective.is_some() {
        // The splice omits extension additions outside change-and-validate methods. Those
        // declarations remain visible on the combined object, except interceptors: their name
        // identifies the wrapper rather than a callable callback handler.
        methods.extend(
            db.symbol_tree(ModuleId::new(file_id))
                .find_methods(name)
                .into_iter()
                .filter(|method| {
                    db.interface_method(method.id).is_none_or(|declaration| {
                        !declaration.directives.iter().any(|directive| directive.is_interception())
                    })
                })
                .map(|method| method.id),
        );
    }
    if let Some(wid) = weaving {
        methods.extend(
            db.symbol_tree(ModuleId::new(wid.base_file(db)))
                .find_methods(name)
                .into_iter()
                .map(|method| method.id),
        );
    }

    let mut seen = FxHashSet::default();
    methods.retain(|method| seen.insert(*method));
    methods
}

/// Outcome of checking declarations provide an exported handler in every proven
/// environment of a particular registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifyHandlerAvailability {
    Exported,
    NotExported,
    NotFound,
    Unknown,
}

/// A checkable registration, retaining the spelling and location of this particular site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyHandlerVerdict {
    pub range: syntax::TextRange,
    pub callback_name: Name,
    pub module: Option<Name>,
    pub availability: NotifyHandlerAvailability,
}

/// Resolve callback availability in candidate order, reporting identical failing slots once.
pub fn notify_handler_verdicts<'db>(
    db: &'db dyn HirDatabase,
    file_id: vfs::FileId,
    candidates: &[NotifyCandidate],
    effective: Option<EffectiveModuleId<'db>>,
    weaving: Option<WeavingModuleId<'db>>,
) -> Vec<NotifyHandlerVerdict> {
    use NotifyHandlerAvailability::{NotExported, NotFound, Unknown};

    let module = ModuleId::new(file_id);
    let mut suppressed = FxHashMap::default();
    let mut cache = FxHashMap::default();
    let mut reported = FxHashSet::default();
    let mut verdicts = Vec::new();
    for (index, candidate) in candidates.iter().enumerate() {
        if index & 0xff == 0 {
            db.unwind_if_revision_cancelled();
        }
        let Some(reg) = &candidate.registration else { continue };
        // Signature protection may treat the current module by name as self. A qualified
        // callback still needs resolver priority, even when it names the current module.
        let qualifier = match &reg.target {
            NotifyTarget::ThisObject => None,
            NotifyTarget::Module(name) => Some(name),
            NotifyTarget::LocalBinding
            | NotifyTarget::NotCompiled { .. }
            | NotifyTarget::Unsupported => continue,
        };
        // A missing edge could hide a shadowing write. This uncertainty belongs to the
        // caller, not to the declaration shared by other registrations.
        let incomplete = qualifier.is_some()
            && *suppressed.entry(reg.caller).or_insert_with(|| {
                let merged;
                let bodies = if let Some(eid) = effective {
                    merged = hir_def::effective_module::module_bodies_effective(db, eid);
                    &merged
                } else {
                    db.module_bodies_ref(module)
                };
                let body = match reg.caller {
                    CallerId::Method(key) => bodies.body(key),
                    CallerId::ModuleCode => bodies.module_code(),
                };
                body.is_none_or(hir_def::body::events::hir_suppressed)
            });
        let target =
            (qualifier.map(normalize_match_name), normalize_match_name(&reg.callback_name));
        let availability = if incomplete {
            Unknown
        } else {
            *cache.entry((target.clone(), reg.environments)).or_insert_with(|| match qualifier {
                Some(name) => qualified_notify_availability(db, module, name, reg),
                None => {
                    let methods =
                        notify_handler_methods(db, file_id, &reg.callback_name, effective, weaving);
                    let base = effective
                        .map(|id| id.base_file(db))
                        .or_else(|| weaving.map(|id| id.base_file(db)));
                    local_notify_availability(db, module, reg, methods, base)
                }
            })
        };
        if matches!(availability, NotExported | NotFound) && !reported.insert((reg.range, target)) {
            continue;
        }
        verdicts.push(NotifyHandlerVerdict {
            range: reg.range,
            callback_name: reg.callback_name.clone(),
            module: qualifier.cloned(),
            availability,
        });
    }
    verdicts
}

fn qualified_notify_availability(
    db: &dyn HirDatabase,
    module: ModuleId,
    qualifier: &Name,
    reg: &NotifyReg,
) -> NotifyHandlerAvailability {
    if db.resolve_common_module(module.file_id, qualifier.as_str()).is_none() {
        return NotifyHandlerAvailability::Unknown;
    }
    let (bodies, incomplete_tail) = match Resolver::with_workspace_scope(module)
        .resolve_qualified_method_declarations(db, qualifier, &reg.callback_name)
    {
        Ok(declarations) => (declarations.bodies, declarations.incomplete_tail),
        Err(QualifiedMethodError::NotFound) => (Vec::new(), false),
        Err(QualifiedMethodError::BodyUnread | QualifiedMethodError::NotVisibleInConfigs) => {
            return NotifyHandlerAvailability::Unknown;
        }
    };
    notify_handler_availability_for_method_bodies_in_registration(
        db,
        module,
        reg,
        &bodies,
        incomplete_tail,
    )
}

/// Checks same-module callback declarations against one registration, accounting for
/// form surfaces that are not represented by the supplied declarations.
pub fn notify_handler_availability_in_registration(
    db: &dyn HirDatabase,
    module: hir_def::ModuleId,
    registration: &NotifyReg,
    methods: &[MethodId],
) -> NotifyHandlerAvailability {
    local_notify_availability(db, module, registration, methods.to_vec(), None)
}

fn local_notify_availability(
    db: &dyn HirDatabase,
    module: ModuleId,
    registration: &NotifyReg,
    mut methods: Vec<MethodId>,
    base_file: Option<vfs::FileId>,
) -> NotifyHandlerAvailability {
    use NotifyHandlerAvailability::{Exported, Unknown};

    let metadata = db.module_metadata(module);
    if !notify_form_is_eligible(&metadata) {
        return Unknown;
    }
    if !metadata.form.as_deref().is_some_and(|form| form.has_base_form()) {
        return notify_handler_availability_for_bodies(db, registration, &[methods], false);
    }

    // BaseForm does not guarantee a complete surface. Only an export proven on the
    // paired managed form itself can refine the otherwise unknown result.
    let Some(base) = base_file.filter(|&file| !db.file_is_unread(file)).map(ModuleId::new) else {
        return Unknown;
    };
    let base_metadata = db.module_metadata(base);
    if base_metadata.module_type != bsl_metadata::ModuleType::FormModule
        || !notify_form_is_eligible(&base_metadata)
    {
        return Unknown;
    }
    methods.retain(|method| method.module == base);
    match notify_handler_availability_for_bodies(db, registration, &[methods], false) {
        Exported => Exported,
        _ => Unknown,
    }
}

fn notify_form_is_eligible(metadata: &hir_def::ModuleMetadata) -> bool {
    // Ordinary and unreadable forms cannot be judged by the managed-form contract.
    metadata.module_type != bsl_metadata::ModuleType::FormModule
        || metadata.form.as_deref().is_some_and(|form| form.is_managed())
}

/// Whether this exported declaration participates in a registration.
///
/// This is deliberately separate from checking whether the registration's complete local
/// surface is exported: another conditional declaration may provide a non-exported alternative.
pub fn notify_method_is_exported_in_registration(
    db: &dyn HirDatabase,
    registration: &NotifyReg,
    method: MethodId,
    methods: &[MethodId],
) -> bool {
    methods.contains(&method)
        && db.interface_method(method).is_some_and(|declaration| declaration.is_export)
        && possible_method_env(db, method, &notify_env_options())
            .is_some_and(|environment| environment.intersects(registration.environments.possible))
}

/// The methods that provide exported handlers in any supplied registration environment.
///
/// The HIR identifiers and declaration environments are evaluated once per method; registrations
/// sharing a callback name are combined through their possible environments.
pub fn notify_methods_exported_in_registrations(
    db: &dyn HirDatabase,
    methods: &[MethodId],
    registrations: &[&NotifyReg],
) -> FxHashSet<MethodId> {
    let mut environments = EnvFlags::EMPTY;
    for (index, registration) in registrations.iter().enumerate() {
        if index & 0xff == 0 {
            db.unwind_if_revision_cancelled();
        }
        environments = environments.union(registration.environments.possible);
    }
    let options = notify_env_options();
    let mut exported = FxHashSet::default();
    for (index, &method) in methods.iter().enumerate() {
        if index & 0xff == 0 {
            db.unwind_if_revision_cancelled();
        }
        if db.interface_method(method).is_some_and(|declaration| declaration.is_export)
            && possible_method_env(db, method, &options)
                .is_some_and(|environment| environment.intersects(environments))
        {
            exported.insert(method);
        }
    }
    exported
}

/// Exported procedures a proven common-module notification registration may call in
/// another module. Registrations of the file are grouped by the pair of project
/// identities `(module, callback)` with their possible environments unioned; each group
/// resolves the common module's readable declaration bodies in resolver priority order.
/// A body covers the environments of every same-name declaration it contains, so a
/// lower-priority body is considered only where the higher one has no declaration at all.
pub fn notify_foreign_module_methods<'a>(
    db: &dyn HirDatabase,
    caller_file: vfs::FileId,
    candidates: impl IntoIterator<Item = &'a NotifyCandidate>,
) -> Vec<MethodId> {
    struct Group {
        module_name: Name,
        callback_name: Name,
        possible: EnvFlags,
    }

    let mut groups: FxHashMap<(NormName, NormName), Group> = FxHashMap::default();
    for (index, candidate) in candidates.into_iter().enumerate() {
        if index & 0xff == 0 {
            db.unwind_if_revision_cancelled();
        }
        let Some(registration) = candidate.foreign_module_registration() else { continue };
        let key = (
            NormName::intern(registration.module_name.as_str()),
            NormName::intern(registration.callback_name.as_str()),
        );
        groups
            .entry(key)
            .and_modify(|group| {
                group.possible = group.possible | registration.possible_environments;
            })
            .or_insert_with(|| Group {
                module_name: registration.module_name,
                callback_name: registration.callback_name,
                possible: registration.possible_environments,
            });
    }

    let options = notify_env_options();
    let resolver = Resolver::with_workspace_scope(ModuleId::new(caller_file));
    let mut methods: Vec<MethodId> = Vec::new();
    for group in groups.into_values() {
        db.unwind_if_revision_cancelled();
        if group.possible.is_empty() {
            continue;
        }
        if db.resolve_common_module(caller_file, group.module_name.as_str()).is_none() {
            continue;
        }
        let Ok(declarations) = resolver.resolve_qualified_method_declarations(
            db,
            &group.module_name,
            &group.callback_name,
        ) else {
            continue;
        };
        let mut remaining = group.possible;
        for body in &declarations.bodies {
            if remaining.is_empty() {
                break;
            }
            let mut body_environments = EnvFlags::EMPTY;
            let mut unknown_in_body = false;
            for &method in body {
                let Some(declaration) = db.interface_method(method) else {
                    unknown_in_body = true;
                    continue;
                };
                let Some(possible) = possible_method_env(db, method, &options) else {
                    unknown_in_body = true;
                    continue;
                };
                body_environments = body_environments | possible;
                let is_exported_procedure = declaration.is_export && !declaration.is_function;
                let is_interception =
                    declaration.directives.iter().any(|directive| directive.is_interception());
                if is_exported_procedure
                    && !is_interception
                    && method.module.file_id != caller_file
                    && possible.intersects(remaining)
                {
                    methods.push(method);
                }
            }
            remaining = remaining.without(body_environments);
            if unknown_in_body {
                break;
            }
        }
    }
    methods.sort_by(|left, right| {
        (left.module.file_id.0, left.local_id.name.as_str(), left.local_id.ordinal).cmp(&(
            right.module.file_id.0,
            right.local_id.name.as_str(),
            right.local_id.ordinal,
        ))
    });
    methods.dedup();
    methods
}

/// Checks conditional declarations in common-module bodies against the registration's
/// environments. Each inner slice is one body, in resolver priority order. Within a body,
/// declarations are combined because conditional declarations may provide complementary
/// runtime surfaces. A later body is considered only in environments where earlier bodies
/// have no possible declaration. `incomplete_tail` keeps unread or unmapped expected bodies
/// from being mistaken for a definitive absence. Form eligibility is determined from the
/// module containing the registration; a base form does not affect a foreign module's surface.
pub fn notify_handler_availability_for_method_bodies_in_registration(
    db: &dyn HirDatabase,
    module: hir_def::ModuleId,
    registration: &NotifyReg,
    method_bodies: &[Vec<MethodId>],
    incomplete_tail: bool,
) -> NotifyHandlerAvailability {
    if !notify_form_is_eligible(&db.module_metadata(module)) {
        return NotifyHandlerAvailability::Unknown;
    }
    notify_handler_availability_for_bodies(db, registration, method_bodies, incomplete_tail)
}

fn notify_handler_availability_for_bodies(
    db: &dyn HirDatabase,
    registration: &NotifyReg,
    method_bodies: &[Vec<MethodId>],
    incomplete_tail: bool,
) -> NotifyHandlerAvailability {
    use NotifyHandlerAvailability as Availability;

    let registration_definite = registration.environments.definite;
    let registration_possible = registration.environments.possible;
    if registration_definite.is_empty() {
        return Availability::Unknown;
    }
    if method_bodies.iter().all(Vec::is_empty) && !incomplete_tail {
        return Availability::NotFound;
    }

    let options = notify_env_options();

    let mut body_environments = Vec::with_capacity(method_bodies.len());
    for methods in method_bodies {
        let mut exported_definite = EnvFlags::EMPTY;
        let mut exported_possible = EnvFlags::EMPTY;
        let mut other_definite = EnvFlags::EMPTY;
        let mut other_possible = EnvFlags::EMPTY;
        for &method in methods {
            let Some(declaration) = db.interface_method(method) else {
                return Availability::Unknown;
            };
            let definite = effective_method_env(db, method, &options);
            let Some(possible) = possible_method_env(db, method, &options) else {
                return Availability::Unknown;
            };
            let (definite_env, possible_env) = if declaration.is_export {
                (&mut exported_definite, &mut exported_possible)
            } else {
                (&mut other_definite, &mut other_possible)
            };
            *definite_env = *definite_env | definite;
            *possible_env = *possible_env | possible;
        }
        body_environments.push((
            exported_definite,
            exported_possible,
            other_definite,
            other_possible,
        ));
    }

    enum EnvironmentVerdict {
        Exported,
        NotExported,
        Unknown,
    }

    let mut has_unexported_registration_env = false;
    let mut has_missing_registration_env = false;
    let mut has_undecided_registration_env = false;

    for environment in registration_definite.iter() {
        let mut environment_verdict = None;
        for &(exported_definite, exported_possible, other_definite, other_possible) in
            &body_environments
        {
            environment_verdict = if exported_definite.contains(environment) {
                Some(EnvironmentVerdict::Exported)
            } else if exported_possible.contains(environment) {
                Some(EnvironmentVerdict::Unknown)
            } else if other_definite.contains(environment) {
                Some(EnvironmentVerdict::NotExported)
            } else if other_possible.contains(environment) {
                Some(EnvironmentVerdict::Unknown)
            } else {
                None
            };
            if environment_verdict.is_some() {
                break;
            }
        }

        match environment_verdict {
            Some(EnvironmentVerdict::Exported) => {}
            Some(EnvironmentVerdict::NotExported) => has_unexported_registration_env = true,
            Some(EnvironmentVerdict::Unknown) => has_undecided_registration_env = true,
            None if incomplete_tail => has_undecided_registration_env = true,
            None => has_missing_registration_env = true,
        }
    }

    if has_unexported_registration_env {
        Availability::NotExported
    } else if has_missing_registration_env {
        Availability::NotFound
    } else if has_undecided_registration_env
        || !registration_possible.without(registration_definite).is_empty()
    {
        Availability::Unknown
    } else {
        Availability::Exported
    }
}

/// Whether a declared method can access the implicit context of its form.
/// An unavailable declaration is treated as potentially having context.
pub fn method_has_form_context(method: Option<&hir_def::MethodDecl>) -> bool {
    !method.is_some_and(|method| {
        method.directives.iter().any(|directive| {
            matches!(
                directive,
                hir_def::item_tree::AnnotationKind::AtServerNoContext
                    | hir_def::item_tree::AnnotationKind::AtClientAtServerNoContext
            )
        })
    })
}

/// Whether a body can access the implicit context of its form.
pub fn owner_has_form_context(
    db: &dyn HirDatabase,
    file_id: vfs::FileId,
    owner: hir_def::DefWithBodyId,
) -> bool {
    let hir_def::DefWithBodyId::Method(local_id) = owner else { return true };
    let module = hir_def::ModuleId::new(file_id);
    method_has_form_context(db.interface_method(MethodId { module, local_id }).as_deref())
}

/// [`effective_method_env`] or the module-code environment, by body owner —
/// the one answer position-based IDE queries share with inference.
pub fn owner_body_env(
    db: &dyn HirDatabase,
    file_id: vfs::FileId,
    owner: hir_def::DefWithBodyId,
) -> EnvFlags {
    let options = db.env_options();
    match owner {
        hir_def::DefWithBodyId::Method(local_id) => effective_method_env(
            db,
            MethodId { module: hir_def::ModuleId { file_id }, local_id },
            &options,
        ),
        hir_def::DefWithBodyId::ModuleCode => {
            let metadata = db.module_metadata(hir_def::ModuleId { file_id });
            execution_env::module_code_env(&metadata, &options)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::method_has_form_context;
    use hir_def::{
        execution_env::EnvFlags, item_tree::AnnotationKind, MethodDecl, MethodId, MethodKey,
        ModuleId, Name,
    };

    fn method_with_directives(directives: &[AnnotationKind]) -> MethodDecl {
        MethodDecl {
            id: MethodId {
                module: ModuleId::new(vfs::FileId(0)),
                local_id: MethodKey::first("Тест"),
            },
            name: Name::new("Тест"),
            is_function: false,
            is_export: false,
            params: Vec::new(),
            directives: directives.to_vec().into_boxed_slice(),
            preproc_env: EnvFlags::ALL,
            preproc_undecided: EnvFlags::EMPTY,
            preproc_contradiction: false,
            preproc_server_true: hir_def::execution_env::initial_server_mode_envs(EnvFlags::ALL).0,
            preproc_server_false: hir_def::execution_env::initial_server_mode_envs(EnvFlags::ALL).1,
            preproc_modes: hir_def::execution_env::ModeEnvs::ALL,
            docs: None,
            return_type_ref: None,
        }
    }

    #[test]
    fn missing_method_declaration_may_have_form_context() {
        assert!(method_has_form_context(None));
    }

    #[test]
    fn no_context_directives_remove_form_context() {
        for directive in
            [AnnotationKind::AtServerNoContext, AnnotationKind::AtClientAtServerNoContext]
        {
            assert!(!method_has_form_context(Some(&method_with_directives(&[directive]))));
        }
    }

    #[test]
    fn contextual_method_has_form_context() {
        assert!(method_has_form_context(Some(&method_with_directives(&[
            AnnotationKind::AtServer,
        ]))));
    }
}
