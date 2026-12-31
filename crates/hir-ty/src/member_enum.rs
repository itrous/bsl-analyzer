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
            let mut merged: Vec<MergedUnionField> = Vec::new();
            let mut index_by_name: HashMap<String, usize> = HashMap::new();
            for &arm in arms.iter() {
                if matches!(db.lookup_type(arm), TypeKind::Undefined | TypeKind::Null) {
                    continue;
                }
                for info in enumerate_fields(db, resolver, arm) {
                    push_union_field(&mut merged, &mut index_by_name, info);
                }
            }
            return merged.into_iter().map(|slot| slot.finish(db)).collect();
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

struct MergedUnionField {
    info: FieldInfo,
    tys: Vec<TypeId>,
    value_tys: Option<Vec<TypeId>>,
}

impl MergedUnionField {
    fn from_first(info: FieldInfo) -> Self {
        let tys = vec![info.ty];
        let value_tys = info.value_ty.map(|ty| vec![ty]);
        Self { info, tys, value_tys }
    }

    fn merge(&mut self, other: FieldInfo) {
        self.tys.push(other.ty);
        match (&mut self.value_tys, other.value_ty) {
            (Some(tys), Some(ty)) => tys.push(ty),
            _ => self.value_tys = None,
        }
        self.info.is_readonly |= other.is_readonly;
        self.info.origin = match (self.info.origin, other.origin) {
            (
                FieldOrigin::PlatformProperty { env: a },
                FieldOrigin::PlatformProperty { env: b },
            ) => FieldOrigin::PlatformProperty { env: a | b },
            (FieldOrigin::PlatformProperty { .. }, other_origin) => other_origin,
            (existing_origin, _) => existing_origin,
        };
        if self.info.name_en.is_none() {
            self.info.name_en = other.name_en;
        }
    }

    fn finish(mut self, db: &dyn TypeKernelDb) -> FieldInfo {
        self.info.ty = finalize_union_tys(db, self.tys);
        self.info.value_ty = self.value_tys.map(|tys| finalize_union_tys(db, tys));
        self.info
    }
}

fn finalize_union_tys(db: &dyn TypeKernelDb, mut tys: Vec<TypeId>) -> TypeId {
    if tys.iter().any(|&ty| matches!(db.lookup_type(ty), TypeKind::Unknown)) {
        return db.unknown();
    }
    if tys.len() > 1 {
        let mut seen = std::collections::HashSet::with_capacity(tys.len());
        tys.retain(|&ty| seen.insert(ty));
    }
    if tys.len() == 1 {
        tys[0]
    } else {
        db.union(tys)
    }
}

fn push_union_field(
    merged: &mut Vec<MergedUnionField>,
    index_by_name: &mut HashMap<String, usize>,
    info: FieldInfo,
) {
    // Key strictly by each field's own name: a standard English alias on one arm must not
    // absorb a distinct user attribute of that English name on another arm.
    let key = info.name.as_str().fold_lower();
    if let Some(&idx) = index_by_name.get(&key) {
        merged[idx].merge(info);
    } else {
        let idx = merged.len();
        index_by_name.insert(key, idx);
        merged.push(MergedUnionField::from_first(info));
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
