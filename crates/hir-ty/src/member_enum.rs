//! The members a receiver answers to, listed. The lookups (`field_lookup`, `manager_lookup`)
//! read the same sources one name at a time.

use std::collections::HashMap;

use bsl_metadata::ModuleType;
use bsl_types::builders::Builders;
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::{TypeId, TypeKind};
use hir_def::Name;
use stdx::case::CaseExt;

use crate::field_enum::{enumerate_fields_inner, FieldInfo, FieldOrigin};
use crate::method_resolution::{object_kind_to_mdo, record_set_kind_to_mdo};
use crate::object_resolver::{MetadataResolution, ObjectResolver};

pub fn enumerate_fields(
    db: &dyn TypeKernelDb,
    resolver: &dyn MetadataResolution,
    receiver: TypeId,
) -> Vec<FieldInfo> {
    let receiver = crate::this_object::coerce_to_metadata_ref_id(db, receiver).unwrap_or(receiver);
    let mut fields = match db.lookup_type(receiver) {
        TypeKind::Union(arms) => {
            let mut out: Vec<FieldInfo> = Vec::new();
            let mut index_by_key: HashMap<String, usize> = HashMap::new();
            for &arm in arms.iter() {
                if matches!(db.lookup_type(arm), TypeKind::Undefined | TypeKind::Null) {
                    continue;
                }
                for info in enumerate_fields(db, resolver, arm) {
                    merge_union_field(db, &mut out, &mut index_by_key, info);
                }
            }
            return out;
        }
        TypeKind::ObjectManager(facet) => {
            crate::manager_lookup::predefined_fields(db, resolver, facet)
        }
        _ => enumerate_fields_inner(db, resolver, receiver),
    };
    for variable in module_variable_fields(db, resolver, receiver) {
        let taken = fields.iter().any(|field| {
            field.name.eq_ignore_case(&variable.name)
                || field.name_en.as_ref().is_some_and(|en| en.eq_ignore_case(&variable.name))
        });
        if !taken {
            fields.push(variable);
        }
    }
    fields
}

fn merge_union_field(
    db: &dyn TypeKernelDb,
    out: &mut Vec<FieldInfo>,
    index_by_key: &mut HashMap<String, usize>,
    info: FieldInfo,
) {
    let name_key = info.name.as_str().fold_lower();
    let en_key = info.name_en.as_ref().map(|en| en.as_str().fold_lower());
    let existing_idx = index_by_key
        .get(&name_key)
        .copied()
        .or_else(|| en_key.as_ref().and_then(|key| index_by_key.get(key).copied()));
    let Some(idx) = existing_idx else {
        let idx = out.len();
        index_by_key.insert(name_key, idx);
        if let Some(en_key) = en_key {
            index_by_key.insert(en_key, idx);
        }
        out.push(info);
        return;
    };

    let existing = &mut out[idx];
    existing.ty = if matches!(db.lookup_type(existing.ty), TypeKind::Unknown)
        || matches!(db.lookup_type(info.ty), TypeKind::Unknown)
    {
        db.unknown()
    } else {
        db.union(vec![existing.ty, info.ty])
    };
    existing.value_ty = None;
    existing.is_readonly |= info.is_readonly;
    existing.origin = match (existing.origin, info.origin) {
        (FieldOrigin::PlatformProperty { env: a }, FieldOrigin::PlatformProperty { env: b }) => {
            FieldOrigin::PlatformProperty { env: a | b }
        }
        (FieldOrigin::PlatformProperty { .. }, other) => other,
        (other, _) => other,
    };
    if existing.name_en.is_none() {
        existing.name_en = info.name_en;
    }
    index_by_key.entry(name_key).or_insert(idx);
    if let Some(en_key) = en_key {
        index_by_key.entry(en_key).or_insert(idx);
    }
}

/// The exported variables of the module that gives `receiver` its members.
///
/// Kept apart from [`enumerate_fields_inner`]: a lookup asks for them only once the metadata
/// has no such name, so that reading an attribute does not depend on the text of a module.
pub(crate) fn module_variable_fields(
    db: &dyn TypeKernelDb,
    resolver: &dyn ObjectResolver,
    receiver: TypeId,
) -> Vec<FieldInfo> {
    let module_of = |kind| {
        object_kind_to_mdo(kind).map(|mdo_type| (ModuleType::ObjectModule, mdo_type)).or_else(
            || record_set_kind_to_mdo(kind).map(|mdo_type| (ModuleType::RecordSetModule, mdo_type)),
        )
    };
    let (module, name) = match db.lookup_type(receiver) {
        TypeKind::MetadataRef(facet) => (module_of(facet.kind), facet.name.as_str()),
        TypeKind::MetadataObject(facet) => (module_of(facet.kind), facet.name.as_str()),
        TypeKind::ObjectManager(facet) => {
            (Some((ModuleType::ManagerModule, facet.mdo)), facet.name.as_str())
        }
        _ => return Vec::new(),
    };
    let Some((module_type, mdo_type)) = module else { return Vec::new() };
    resolver
        .effective_module_variables(module_type, mdo_type, name)
        .into_iter()
        .map(|name| FieldInfo {
            name,
            name_en: None,
            ty: db.unknown(),
            value_ty: None,
            is_readonly: false,
            origin: FieldOrigin::ModuleVariable,
        })
        .collect()
}

pub(crate) fn module_variable_field(
    db: &dyn TypeKernelDb,
    resolver: &dyn ObjectResolver,
    receiver: TypeId,
    name: &Name,
) -> Option<FieldInfo> {
    module_variable_fields(db, resolver, receiver)
        .into_iter()
        .find(|field| stdx::case::eq_ignore_case(field.name.as_str(), name.as_str()))
}
