//! The complete key set of the structure a function returns.
//!
//! A caller may be told that a key is missing only when every `Возврат` of the callee hands over a
//! structure with the same literal keys. The proof is syntactic and never reads the proof of
//! another function, so [`returned_structure_query`] is acyclic in salsa and the inference
//! fixpoint can read it, exactly as it reads [`crate::structure_param_keys`].
//!
//! The query proves key names only. The types of the values stay those of the call itself, because
//! the function may have written another value under a key after constructing the structure.

use std::sync::Arc;

use stdx::case::{eq_ignore_case, CaseExt};

use bsl_types::builders::Builders;
use bsl_types::kind::{
    Projection, ProjectionField, ProjectionFieldSource, ProjectionOrigin, TypeId, TypeKind,
    TypeOrigin,
};
use cfg_types::{ExprId, IdConversion};
use hir_def::body::Body;
use hir_def::hir::{Expr, ExprIdx, Stmt};
use hir_def::module_interface::MethodDecl;
use hir_def::resolver::{GlobalExportDefinition, Resolver};
use hir_def::{MethodId, MethodIdInput, MethodKey, ModuleId, Name};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::db::HirDatabase;
use crate::structure_keys::{
    body_constructs_structure, collect_structure_shapes, constructor_shape_of, loop_variables,
    SeedRoots, StructureShape,
};
use crate::structure_param_keys::{projection_heap, structure_param_keys_query, Forwarder};

fn returned_structure_heap(v: &Option<Arc<Projection>>) -> usize {
    v.as_deref().map_or(0, projection_heap)
}

/// The keys of the structure `method` returns, or `None` when the set is not proven complete.
#[salsa::tracked(eviction(policy = sieve, capacity = 262144), heap_size = returned_structure_heap, returns(ref))]
pub fn returned_structure_query<'db>(
    db: &'db dyn HirDatabase,
    method: MethodIdInput<'db>,
) -> Option<Arc<Projection>> {
    let mid = method.method_id(db);
    let _span = tracing::info_span!(
        "returned_structure",
        file_id = mid.module.file_id.0,
        local_id = ?mid.local_id,
    )
    .entered();

    let body = db.method_body_ref(method);
    if !body_constructs_structure(body) {
        return None;
    }
    let returned = returned_values(body)?;
    if hir_def::body::events::hir_suppressed(body) || body.has_extension_insert() {
        return None;
    }
    let decl = db.interface_method(mid)?;
    // Which of the namesakes under different `#Если` answers a call depends on the compilation.
    let namesake = MethodKey { name: mid.local_id.name, ordinal: 1 };
    if mid.local_id.ordinal != 0
        || db.interface_method(MethodId { module: mid.module, local_id: namesake }).is_some()
    {
        return None;
    }

    let mut local_check = None;
    let mut keys: Option<Vec<String>> = None;
    for value in returned {
        let names: Vec<String> = match body.expr_idx(value) {
            Expr::Path(name) => {
                let check = local_check.get_or_insert_with(|| LocalReturnCheck::new(db, mid, body));
                let shape = check.shapes.get(&name.as_str().fold_lower())?;
                if !shape.is_closed() || !check.is_body_local(db, &decl, name) {
                    return None;
                }
                shape.key_names().map(str::to_string).collect()
            }
            _ => {
                let shape = constructor_shape_of(body, ExprId::from_idx(value), 0)?;
                if !shape.is_closed() {
                    return None;
                }
                shape.key_names().map(str::to_string).collect()
            }
        };
        match &keys {
            None => keys = Some(names),
            Some(known) if same_names(known, &names) => {}
            Some(_) => return None,
        }
    }

    let fields: Vec<ProjectionField> = keys?
        .into_iter()
        .map(|name| {
            ProjectionField::new(name, db.unknown(), ProjectionFieldSource::StructureLiteral)
        })
        .collect();
    Some(Arc::new(Projection::new(fields.into(), ProjectionOrigin::StructureLiteral, None)))
}

/// Keys inside one shape are already distinct, so equal counts make the inclusion an equality.
fn same_names(left: &[String], right: &[String]) -> bool {
    left.len() == right.len()
        && left.iter().all(|name| right.iter().any(|other| eq_ignore_case(name, other)))
}

/// The value of every `Возврат`, when each one is a constructor or a bare name.
fn returned_values(body: &Body) -> Option<Vec<ExprIdx>> {
    let mut values = Vec::new();
    for (_, stmt) in body.stmts_iter() {
        let Stmt::Return { value } = stmt else { continue };
        let value = (*value)?;
        if !matches!(body.expr_idx(value), Expr::Path(_) | Expr::New { .. }) {
            return None;
        }
        values.push(value);
    }
    (!values.is_empty()).then_some(values)
}

struct LocalReturnCheck {
    resolver: Resolver,
    body_env: hir_def::execution_env::EnvFlags,
    shapes: FxHashMap<String, StructureShape>,
    loop_vars: FxHashSet<String>,
    app_export_vars: FxHashSet<String>,
}

impl LocalReturnCheck {
    fn new(db: &dyn HirDatabase, mid: MethodId, body: &Body) -> Self {
        let resolver = Resolver::with_builtins_and_workspace(mid.module);
        let body_env = crate::method_environment::effective_method_env(db, mid, &db.env_options());
        let summarize = |callee: MethodId| {
            structure_param_keys_query(db, MethodIdInput::new(db, callee)).clone()
        };
        let forwarder = Forwarder::new(db, &resolver, mid.module, body, body_env, &summarize);
        let shapes = collect_structure_shapes(body, SeedRoots::ReturnedLiterals, Some(&forwarder));
        let loop_vars = loop_variables(body);
        // Exported variables live in application/external-connection modules, not common modules.
        let app_export_vars = resolver
            .application_module_exports(db)
            .entries
            .into_iter()
            .filter_map(|entry| {
                matches!(entry.definition, GlobalExportDefinition::Variable(_))
                    .then(|| entry.name.as_str().fold_lower())
            })
            .collect();
        Self { resolver, body_env, shapes, loop_vars, app_export_vars }
    }

    /// Whether the structure under `name` is reachable only through the returned value. The
    /// caller's argument, a module/application variable or a form member keeps a second name for
    /// it.
    fn is_body_local(&self, db: &dyn HirDatabase, decl: &MethodDecl, name: &Name) -> bool {
        let lower = name.as_str().fold_lower();
        if decl.params.iter().any(|p| !p.is_val && eq_ignore_case(p.name.as_str(), name.as_str()))
            || self.loop_vars.contains(&lower)
            || crate::infer::is_self_name(&lower)
            || self.app_export_vars.contains(&lower)
        {
            return false;
        }
        crate::platform_global_lookup::bare_global_name_claim(
            db,
            &self.resolver,
            None,
            name,
            self.body_env,
        )
        .is_none()
    }
}

/// The proven keys of the function a bare call of `name` reaches in `module`.
pub(crate) fn returned_structure_named<'db>(
    db: &'db dyn HirDatabase,
    module: ModuleId,
    name: &Name,
) -> Option<(MethodId, &'db Arc<Projection>)> {
    let method = db.interface_method_named(module, name)?;
    let keys = returned_structure_query(db, MethodIdInput::new(db, method.id)).as_ref()?;
    Some((method.id, keys))
}

/// Whether the body reads a member of a local that takes a proven structure from a function of
/// this module. Cheap gate for bodies that construct no structure themselves.
pub(crate) fn body_reads_returned_structure(
    db: &dyn HirDatabase,
    module: ModuleId,
    body: &Body,
) -> bool {
    let assigned: Vec<(String, &Name)> = body
        .stmts_iter()
        .filter_map(|(_, stmt)| {
            let Stmt::Assign { target, value } = stmt else { return None };
            let Expr::Path(local) = body.expr_idx(*target) else { return None };
            let Expr::Call { callee, .. } = body.expr_idx(*value) else { return None };
            let Expr::Path(function) = body.expr_idx(*callee) else { return None };
            Some((local.as_str().fold_lower(), function))
        })
        .collect();
    if assigned.is_empty() {
        return false;
    }
    let read: FxHashSet<String> = body
        .exprs_iter()
        .filter_map(|(_, expr)| {
            let Expr::Field { base, .. } = expr else { return None };
            let Expr::Path(name) = body.expr_idx(*base) else { return None };
            Some(name.as_str().fold_lower())
        })
        .collect();
    assigned.into_iter().any(|(local, function)| {
        read.contains(&local) && returned_structure_named(db, module, function).is_some()
    })
}

/// Whether `ty` is a `Structure` or a non-empty union whose arms are all `Structure`.
pub(crate) fn is_structure_or_structure_union(db: &dyn HirDatabase, ty: TypeId) -> bool {
    match db.lookup_type(ty) {
        TypeKind::Structure(_) => true,
        TypeKind::Union(arms) => {
            !arms.is_empty()
                && arms.iter().all(|arm| matches!(db.lookup_type(*arm), TypeKind::Structure(_)))
        }
        _ => false,
    }
}

/// Whether `ty` is a closed `Structure`, or a non-empty union of closed `Structure` arms, where
/// every arm lacks `field`. Checking every arm avoids flagging `?(Условие, С1, С2).А` when `С1`
/// has `А` and `С2` does not.
pub(crate) fn is_closed_structure_without_field(
    db: &dyn HirDatabase,
    ty: TypeId,
    field: &str,
) -> bool {
    let arm_lacks = |arm: TypeId| {
        matches!(
            db.lookup_type(arm),
            TypeKind::Structure(facet)
                if facet.closed
                    && crate::structure_keys::structure_projection_field(facet, field).is_none()
        )
    };
    match db.lookup_type(ty) {
        TypeKind::Structure(_) => arm_lacks(ty),
        TypeKind::Union(arms) => !arms.is_empty() && arms.iter().copied().all(arm_lacks),
        _ => false,
    }
}

/// A single closed `Structure` carrying the key names of `ty` for diagnostic display, when `ty` is
/// a union of closed structures that all share the same key set (avoiding duplicate
/// `Структура(К) | Структура(К)`). Unions with distinct key sets stay unchanged.
pub(crate) fn closed_structure_display_ty(db: &dyn HirDatabase, ty: TypeId) -> TypeId {
    let TypeKind::Union(arms) = db.lookup_type(ty) else { return ty };
    let Some((&first, rest)) = arms.split_first() else { return ty };
    let TypeKind::Structure(first_facet) = db.lookup_type(first) else { return ty };
    if !first_facet.closed {
        return ty;
    }
    let Some(first_proj) = first_facet.fields.as_ref() else { return ty };
    let first_names: Vec<String> = first_proj.fields.iter().map(|f| f.name.clone()).collect();
    let all_same_keys = rest.iter().all(|&arm| {
        let TypeKind::Structure(facet) = db.lookup_type(arm) else { return false };
        if !facet.closed {
            return false;
        }
        let Some(proj) = facet.fields.as_ref() else { return false };
        let names: Vec<String> = proj.fields.iter().map(|f| f.name.clone()).collect();
        same_names(&first_names, &names)
    });
    if !all_same_keys {
        return ty;
    }
    let unknown = db.unknown();
    let fields: Vec<ProjectionField> = first_names
        .into_iter()
        .map(|name| ProjectionField::new(name, unknown, ProjectionFieldSource::StructureLiteral))
        .collect();
    db.structure_typed_closed(
        Arc::new(Projection::new(fields.into(), ProjectionOrigin::StructureLiteral, None)),
        first_facet.origin.unwrap_or(TypeOrigin::BslLiteral),
    )
}

/// `known`, the type a call's result already has, closed over the proven `keys`. Each `Structure`
/// arm is closed individually so union field lookups keep per-arm nested structure types; keys
/// added from the proof carry `Unknown` so flow-insensitive writes later in the body never
/// overwrite earlier nested field types. A key `known` has and the proof lacks leaves the set open.
pub(crate) fn close_over_key_names<'a>(
    db: &dyn HirDatabase,
    known: TypeId,
    keys: impl IntoIterator<Item = &'a str>,
) -> Option<TypeId> {
    let key_list: Vec<&'a str> = keys.into_iter().collect();
    if key_list.is_empty() {
        return None;
    }

    match db.lookup_type(known) {
        TypeKind::Structure(facet) => close_structure_facet(db, facet, &key_list),
        TypeKind::Union(arms) if !arms.is_empty() => {
            let mut closed_arms = Vec::with_capacity(arms.len());
            for &arm in arms.iter() {
                let TypeKind::Structure(facet) = db.lookup_type(arm) else { return None };
                closed_arms.push(close_structure_facet(db, facet, &key_list)?);
            }
            Some(db.union(closed_arms))
        }
        _ => None,
    }
}

fn close_structure_facet(
    db: &dyn HirDatabase,
    facet: &bsl_types::facet::StructureFacet,
    key_list: &[&str],
) -> Option<TypeId> {
    let proven = |name: &str| key_list.iter().any(|key| eq_ignore_case(key, name));
    let fields_ok = facet
        .fields
        .as_ref()
        .is_none_or(|projection| projection.fields.iter().all(|field| proven(&field.name)));
    let keys_ok = facet.keys.iter().flat_map(|names| names.iter()).all(|name| proven(name));
    if !fields_ok || !keys_ok {
        return None;
    }
    let unknown = db.unknown();
    let mut fields: Vec<ProjectionField> =
        facet.fields.as_ref().map_or_else(Vec::new, |projection| projection.fields.to_vec());
    for &key in key_list {
        if !fields.iter().any(|field| eq_ignore_case(&field.name, key)) {
            fields.push(ProjectionField::new(
                key.to_string(),
                unknown,
                ProjectionFieldSource::StructureLiteral,
            ));
        }
    }
    let origin =
        facet.fields.as_ref().map_or(ProjectionOrigin::StructureLiteral, |known| known.origin);
    let projection = Arc::new(Projection::new(fields.into(), origin, None));
    Some(db.structure_typed_closed(projection, facet.origin.unwrap_or(TypeOrigin::BslLiteral)))
}
