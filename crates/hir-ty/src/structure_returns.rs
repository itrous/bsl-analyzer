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
    body_constructs_structure, collect_structure_shapes, constructor_shape_of, is_loop_variable,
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

    let mut locals = None;
    let mut keys: Option<Vec<String>> = None;
    for value in returned {
        let names: Vec<String> = match body.expr_idx(value) {
            Expr::Path(name) => {
                let shapes = locals.get_or_insert_with(|| returned_shapes(db, mid, body));
                let shape = shapes.get(&name.as_str().fold_lower())?;
                if !shape.is_closed() || !is_body_local(db, mid, &decl, body, name) {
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

fn returned_shapes(
    db: &dyn HirDatabase,
    mid: MethodId,
    body: &Body,
) -> FxHashMap<String, StructureShape> {
    let resolver = Resolver::with_builtins_and_workspace(mid.module);
    let summarize =
        |callee: MethodId| structure_param_keys_query(db, MethodIdInput::new(db, callee)).clone();
    let body_env = crate::method_environment::effective_method_env(db, mid, &db.env_options());
    let forwarder = Forwarder::new(db, &resolver, mid.module, body, body_env, &summarize);
    collect_structure_shapes(body, SeedRoots::ReturnedLiterals, Some(&forwarder))
}

/// Whether the structure under `name` is reachable only through the returned value. The caller's
/// argument, a module variable or a form member keeps a second name for it.
fn is_body_local(
    db: &dyn HirDatabase,
    mid: MethodId,
    decl: &MethodDecl,
    body: &Body,
    name: &Name,
) -> bool {
    if decl.params.iter().any(|p| !p.is_val && eq_ignore_case(p.name.as_str(), name.as_str()))
        || is_loop_variable(body, &name.as_str().fold_lower())
        || crate::infer::is_self_name(&name.as_str().fold_lower())
    {
        return false;
    }
    let resolver = Resolver::with_builtins_and_workspace(mid.module);
    let body_env = crate::method_environment::effective_method_env(db, mid, &db.env_options());
    crate::platform_global_lookup::bare_global_name_claim(db, &resolver, None, name, body_env)
        .is_none()
        && !resolver.global_common_module_exports(db).entries.iter().any(|entry| {
            matches!(entry.definition, GlobalExportDefinition::Variable(_))
                && eq_ignore_case(entry.name.as_str(), name.as_str())
        })
}

/// The proven keys of the function a bare call of `name` reaches in `module`.
pub(crate) fn returned_structure_named<'db>(
    db: &'db dyn HirDatabase,
    module: ModuleId,
    name: &Name,
) -> Option<&'db Arc<Projection>> {
    let method = db.interface_method_named(module, name)?;
    returned_structure_query(db, MethodIdInput::new(db, method.id)).as_ref()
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

/// `known`, the type a call's result already has, closed over the proven `keys`. Everything known
/// of the fields stays as it is; a key `known` has and the proof lacks leaves the set open.
pub(crate) fn close_over_keys(
    db: &dyn HirDatabase,
    known: TypeId,
    keys: &Projection,
) -> Option<TypeId> {
    let TypeKind::Structure(facet) = db.lookup_type(known) else { return None };
    let proven = |name: &str| keys.fields.iter().any(|key| eq_ignore_case(&key.name, name));
    let mut fields: Vec<ProjectionField> =
        facet.fields.as_ref().map_or_else(Vec::new, |projection| projection.fields.to_vec());
    if !fields.iter().all(|field| proven(&field.name))
        || !facet.keys.iter().flat_map(|names| names.iter()).all(|name| proven(name))
    {
        return None;
    }
    for key in keys.fields.iter() {
        if !fields.iter().any(|field| eq_ignore_case(&field.name, &key.name)) {
            fields.push(key.clone());
        }
    }
    let origin =
        facet.fields.as_ref().map_or(ProjectionOrigin::StructureLiteral, |known| known.origin);
    let projection = Arc::new(Projection::new(fields.into(), origin, None));
    Some(db.structure_typed_closed(projection, facet.origin.unwrap_or(TypeOrigin::BslLiteral)))
}
