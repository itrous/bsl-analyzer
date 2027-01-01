use bsl_metadata::{MdoType, MetadataObject, ObjectBelonging};
use bsl_types::builders::{Builders, FixedConfigCtx};
use bsl_types::kind::TypeId;
use hir_def::resolver::Resolver;
use hir_def::Name;

use crate::db::HirDatabase;
use crate::field_enum::{FieldInfo, FieldOrigin};
use crate::object_resolver::ObjectResolver;

/// Borrowing an object exposes only its explicitly borrowed or added lexical members.
/// Qualified access keeps the complete effective object's field surface.
pub(crate) fn lexical_object_field(owner: &MetadataObject, field: &FieldInfo) -> bool {
    if owner.object_belonging() != ObjectBelonging::Adopted {
        return true;
    }
    match field.origin {
        FieldOrigin::UserAttribute => {
            owner.find_attribute(field.name.as_str()).is_some()
                || owner.common_attributes.iter().any(|attribute| {
                    stdx::case::eq_ignore_case(&attribute.name, field.name.as_str())
                })
        }
        FieldOrigin::TabularSection => owner.find_tabular_section(field.name.as_str()).is_some(),
        // The extension's own variables are names of its module, found before its object's
        // fields; what is left here is exported by another root.
        FieldOrigin::ModuleVariable => false,
        _ => true,
    }
}

fn resolve_this_object_member_info(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    name: &Name,
) -> Option<(TypeId, bool)> {
    let (mdo_type, kind, mdo_name) =
        match crate::this_object::resolve_this_object_owner(db, resolver) {
            Some((mdo_type, mdo_name)) => {
                (mdo_type, hir_def::ty::MetadataKind::object_kind_for(mdo_type)?, mdo_name)
            }
            None => (
                MdoType::Constant,
                hir_def::ty::MetadataKind::ConstantValueManager,
                crate::this_object::resolve_this_value_manager_owner(db, resolver)?,
            ),
        };
    let module_id = resolver.module_id()?;
    let obj_resolver = crate::object_resolver::DbObjectResolver::new(db, module_id.file_id);
    let receiver_id = db.metadata_ref(kind, mdo_name.as_str().to_string(), &FixedConfigCtx::ROOT);
    let metadata = db.module_metadata(module_id);
    if let Some(field) = crate::field_lookup::lookup_field(db, &obj_resolver, receiver_id, name) {
        if metadata.mdo.as_ref().is_some_and(|owner| !lexical_object_field(owner, &field)) {
            return None;
        }
        return Some((field.ty, field.is_readonly));
    }
    // A data separator with `SeparatedDataUse::Independently` is hidden from separated
    // application sessions (so `lookup_field` omits it), yet compiles and evaluates as a
    // bare member of the object's own module in unseparated/privileged sessions.
    let effective = obj_resolver.resolve_metadata_object(mdo_type, mdo_name.as_str())?;
    let sep = effective
        .independent_separators
        .iter()
        .find(|sep| stdx::case::eq_ignore_case(&sep.name, name.as_str()))?;
    if metadata.mdo.as_ref().is_some_and(|owner| {
        owner.object_belonging() == ObjectBelonging::Adopted
            && !owner
                .independent_separators
                .iter()
                .any(|local| stdx::case::eq_ignore_case(&local.name, name.as_str()))
    }) {
        return None;
    }
    Some((crate::field_enum::attribute_type_to_typeid(db, &sep.attr_type, &obj_resolver), false))
}

/// A member of the module's own object: of `ЭтотОбъект` in an object module, and of
/// the value manager in a constant's value-manager module. There `ДополнительныеСвойства`,
/// `Значение`, `ОбменДанными` and a separator the constant belongs to compile as bare names
/// on 8.3.17 and 8.3.27, while a name the value manager lacks is "Переменная не определена".
pub(crate) fn resolve_this_object_member(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    name: &Name,
) -> Option<TypeId> {
    resolve_this_object_member_info(db, resolver, name).map(|(ty, _)| ty)
}

/// Whether `name` is a writable member of the module's own object (excluding read-only platform
/// properties such as `Движения` or `Ссылка`, which cannot be assigned as object members).
pub(crate) fn is_writable_this_object_member(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    name: &Name,
) -> bool {
    resolve_this_object_member_info(db, resolver, name).is_some_and(|(_, readonly)| !readonly)
}

fn resolve_this_record_set_member_info(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    name: &Name,
) -> Option<(TypeId, bool)> {
    let (mdo_type, mdo_name) = crate::this_object::resolve_this_record_set_owner(db, resolver)?;
    let kind = hir_def::ty::MetadataKind::record_set_kind_for(mdo_type)?;
    let module_id = resolver.module_id()?;
    let obj_resolver = crate::object_resolver::DbObjectResolver::new(db, module_id.file_id);
    let receiver_id = db.metadata_ref(kind, mdo_name.as_str().to_string(), &FixedConfigCtx::ROOT);
    crate::field_lookup::lookup_field(db, &obj_resolver, receiver_id, name)
        .map(|info| (info.ty, info.is_readonly))
}

pub(crate) fn resolve_this_record_set_member(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    name: &Name,
) -> Option<TypeId> {
    resolve_this_record_set_member_info(db, resolver, name).map(|(ty, _)| ty)
}

pub(crate) fn is_writable_this_record_set_member(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    name: &Name,
) -> bool {
    resolve_this_record_set_member_info(db, resolver, name).is_some_and(|(_, readonly)| !readonly)
}

/// Whether `name` is a field of the module's own object that the borrowing rule keeps
/// out of the lexical surface (see [`lexical_object_field`]). The field is found on the
/// effective object and the extension's own metadata does not borrow it, so the absence
/// is decided by configuration metadata alone: it is not a platform member that a missing
/// attestation could still add, and no member-surface attestation is required to prove it.
/// Only reads are judged by it; calls and assignments keep the conservative channels they
/// already have.
pub(crate) fn this_object_member_known_unborrowed(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    name: &Name,
) -> bool {
    let Some((mdo_type, mdo_name)) = crate::this_object::resolve_this_object_owner(db, resolver)
    else {
        return false;
    };
    let Some(kind) = hir_def::ty::MetadataKind::object_kind_for(mdo_type) else { return false };
    let Some(module_id) = resolver.module_id() else { return false };
    let obj_resolver = crate::object_resolver::DbObjectResolver::new(db, module_id.file_id);
    let receiver_id = db.metadata_ref(kind, mdo_name.as_str().to_string(), &FixedConfigCtx::ROOT);
    let Some(field) = crate::field_lookup::lookup_field(db, &obj_resolver, receiver_id, name)
    else {
        return false;
    };
    let metadata = db.module_metadata(module_id);
    metadata.mdo.as_ref().is_some_and(|owner| !lexical_object_field(owner, &field))
}

/// Whether the object module's own object declares `name` as a conditional standard
/// attribute and the object's own properties refute its presence (`ЭтоГруппа` of a
/// non-hierarchical catalog, `Код` of a zero-length code). The proof comes from the
/// configuration's own metadata, not from the platform member surface, so it may
/// conclude a bare-name miss without the surface attestation an unknown name still
/// requires. Only reads are judged by it; calls and assignments keep the conservative
/// channels they already have.
pub(crate) fn standard_member_known_absent(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    name: &Name,
) -> bool {
    let Some((mdo_type, mdo_name)) = crate::this_object::resolve_this_object_owner(db, resolver)
    else {
        return false;
    };
    let Some(module_id) = resolver.module_id() else { return false };
    let obj_resolver = crate::object_resolver::DbObjectResolver::new(db, module_id.file_id);
    let Some(mdo) = obj_resolver.resolve_metadata_object(mdo_type, mdo_name.as_str()) else {
        return false;
    };
    mdo.absent_conditional_standard_attribute(name.as_str())
}

/// Whether `name` is a conditional standard attribute of this object module's owner whose
/// presence was neither established nor refuted by the object's XML metadata (e.g. partial
/// XML omitting `<Hierarchical>` / `<CodeLength>` or a hierarchical catalog omitting
/// `<HierarchyType>`). Such a name must stay indeterminate rather than being judged absent
/// or reclassified as a local variable by the platform fields attestation.
pub(crate) fn standard_member_presence_unknown(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    name: &Name,
) -> bool {
    let Some((mdo_type, mdo_name)) = crate::this_object::resolve_this_object_owner(db, resolver)
    else {
        return false;
    };
    let Some(module_id) = resolver.module_id() else {
        return false;
    };
    let obj_resolver = crate::object_resolver::DbObjectResolver::new(db, module_id.file_id);
    let Some(mdo) = obj_resolver.resolve_metadata_object(mdo_type, mdo_name.as_str()) else {
        return false;
    };
    mdo.unknown_conditional_standard_attribute(name.as_str())
}
