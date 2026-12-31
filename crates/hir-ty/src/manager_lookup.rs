use std::sync::Arc;

use bsl_metadata::{MdoType, MetadataObject};
use bsl_types::builders::Builders;
use bsl_types::facet::ManagerFacet;
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::{ConfigId, MetadataKind, TypeId, TypeKind};
use bsl_types::testing::RootConfigCtx;
use hir_def::Name;

use crate::field_enum::{FieldInfo, FieldOrigin};
use crate::object_resolver::ObjectResolver;
use crate::this_object::FixedConfigCtx;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagerMemberInfo {
    pub ty: TypeId,
}

pub fn lookup_manager_field(
    db: &dyn TypeKernelDb,
    resolver: &dyn ObjectResolver,
    receiver: TypeId,
    member: &Name,
) -> Option<ManagerMemberInfo> {
    lookup_manager_field_inner(db, resolver, receiver, member)
}

fn lookup_manager_field_inner(
    db: &dyn TypeKernelDb,
    resolver: &dyn ObjectResolver,
    receiver: TypeId,
    member: &Name,
) -> Option<ManagerMemberInfo> {
    enum Shape {
        Collection(MdoType),
        Manager { mdo: MdoType, name: String, config_id: ConfigId },
        Other,
    }
    let receiver = crate::this_object::coerce_to_metadata_ref_id(db, receiver).unwrap_or(receiver);
    if let TypeKind::Union(arms) = db.lookup_type(receiver) {
        let live: Vec<TypeId> = arms
            .iter()
            .copied()
            .filter(|t| !matches!(db.lookup_type(*t), TypeKind::Undefined | TypeKind::Null))
            .collect();
        if live.is_empty() {
            return None;
        }
        let mut tys = Vec::with_capacity(live.len());
        for arm in live {
            tys.push(lookup_manager_field_inner(db, resolver, arm, member)?.ty);
        }
        let ty = if tys.iter().any(|t| matches!(db.lookup_type(*t), TypeKind::Unknown)) {
            db.unknown()
        } else {
            db.union(tys)
        };
        return Some(ManagerMemberInfo { ty });
    }
    let shape = match db.lookup_type(receiver) {
        TypeKind::ManagerCollection(kind) => Shape::Collection(*kind),
        TypeKind::ObjectManager(facet) => Shape::Manager {
            mdo: facet.mdo,
            name: facet.name.clone(),
            config_id: facet.config_id.clone(),
        },
        _ => Shape::Other,
    };
    match shape {
        Shape::Collection(kind) => promote_collection_member(db, resolver, kind, member),
        Shape::Manager { mdo, name, config_id } => {
            lookup_predefined(db, resolver, mdo, &name, member, &config_id).or_else(|| {
                crate::member_enum::module_variable_field(db, resolver, receiver, member)
                    .map(|field| ManagerMemberInfo { ty: field.ty })
            })
        }
        Shape::Other => None,
    }
}

fn is_builtin_palette_color(name: &str) -> bool {
    const BUILTINS: &[&str] = &[
        "синий",
        "blue",
        "первыйбрендовый",
        "firstbrand",
        "серый",
        "gray",
        "зеленый",
        "зелёный",
        "green",
        "голубой",
        "lightblue",
        "оранжевый",
        "orange",
        "розовый",
        "pink",
        "сиреневый",
        "purple",
        "красный",
        "red",
        "второйбрендовый",
        "secondbrand",
        "фиолетовый",
        "violet",
        "желтый",
        "жёлтый",
        "yellow",
    ];
    let lower = stdx::case::CaseExt::fold_lower(name);
    BUILTINS.contains(&lower.as_str())
        || bsl_platform::PlatformData::instance().get_type_properties("PaletteColors").iter().any(
            |p| {
                stdx::case::eq_ignore_case(&p.name, name)
                    || stdx::case::eq_ignore_case(&p.english_name, name)
            },
        )
}

fn promote_collection_member(
    db: &dyn TypeKernelDb,
    resolver: &dyn ObjectResolver,
    kind: MdoType,
    mdo_name: &Name,
) -> Option<ManagerMemberInfo> {
    if kind == MdoType::PaletteColor {
        let exists = collection_member_exists(resolver, kind, mdo_name.as_str())
            || is_builtin_palette_color(mdo_name.as_str());
        return exists
            .then(|| ManagerMemberInfo { ty: db.platform_object("Цвет".to_string()) });
    }
    collection_member_exists(resolver, kind, mdo_name.as_str()).then(|| ManagerMemberInfo {
        ty: db.object_manager(kind, mdo_name.as_str().to_string(), &RootConfigCtx),
    })
}

/// Whether the configuration holds an object of `kind` named `name` — the one
/// membership test shared by a manager collection (`Справочники.X`) and the
/// metadata collection of the same kind (`Метаданные.Справочники.X`), so the two
/// cannot disagree about what exists.
pub(crate) fn collection_member_exists(
    resolver: &dyn ObjectResolver,
    kind: MdoType,
    name: &str,
) -> bool {
    resolver.resolve_metadata_object(kind, name).is_some()
        || resolver.resolve_register(kind, name).is_some()
        || resolver.manager_module_without_config(kind, name)
}

pub(crate) fn lookup_predefined(
    db: &dyn TypeKernelDb,
    resolver: &dyn ObjectResolver,
    kind: MdoType,
    owner_name: &str,
    member_name: &Name,
    config_id: &ConfigId,
) -> Option<ManagerMemberInfo> {
    let ref_kind = predefined_ref_kind_for(kind)?;
    let mdo = find_mdo(resolver, kind, owner_name)?;
    let hit = match kind {
        MdoType::Enum => mdo.find_enum_value(member_name.as_str()).is_some(),
        MdoType::Catalog
        | MdoType::ChartOfAccounts
        | MdoType::ChartOfCharacteristicTypes
        | MdoType::ChartOfCalculationTypes => {
            mdo.find_predefined_item(member_name.as_str()).is_some()
        }
        _ => false,
    };

    hit.then(|| {
        let cfg = FixedConfigCtx(config_id.clone());
        ManagerMemberInfo { ty: db.metadata_ref(ref_kind, owner_name.to_string(), &cfg) }
    })
}

/// Every member [`lookup_predefined`] answers to on this manager.
pub(crate) fn predefined_fields(
    db: &dyn TypeKernelDb,
    resolver: &dyn ObjectResolver,
    manager: &ManagerFacet,
) -> Vec<FieldInfo> {
    let Some(ref_kind) = predefined_ref_kind_for(manager.mdo) else { return Vec::new() };
    let Some(mdo) = find_mdo(resolver, manager.mdo, &manager.name) else { return Vec::new() };
    let names: Vec<(&String, &Option<String>)> = if manager.mdo == MdoType::Enum {
        mdo.enum_values.iter().map(|value| (&value.name, &value.name_en)).collect()
    } else {
        mdo.predefined_items.iter().map(|item| (&item.name, &item.name_en)).collect()
    };
    let cfg = FixedConfigCtx(manager.config_id.clone());
    let ty = db.metadata_ref(ref_kind, manager.name.clone(), &cfg);
    names
        .into_iter()
        .map(|(name, name_en)| FieldInfo {
            name: Name::new(name),
            name_en: name_en.as_deref().map(Name::new),
            ty,
            value_ty: None,
            is_readonly: true,
            origin: FieldOrigin::PredefinedValue,
        })
        .collect()
}

/// Whether a field read on `receiver` can only name what [`lookup_predefined`]
/// already knows: an enum manager offers exactly its values, a catalog or chart
/// manager exactly its predefined items, beside the manager module's exported
/// variables. A miss there is the platform's «Возможно ошибочное свойство».
pub(crate) fn manager_members_closed(
    db: &dyn TypeKernelDb,
    resolver: &dyn ObjectResolver,
    receiver: TypeId,
) -> bool {
    match db.lookup_type(receiver) {
        TypeKind::ObjectManager(facet) => {
            closed_member_owner(resolver, facet.mdo, &facet.name).is_some()
        }
        _ => false,
    }
}

/// The enum, catalog or chart `name` of `kind` when its values or predefined items
/// are the whole set a member name can be judged against.
///
/// An object whose predefined items were not read (no `Ext/Predefined.xml`, or one
/// that failed to parse, in the base or in any extension layer) leaves the set
/// unknown, as does an object adopted by an extension whose base is not visible:
/// the base may hold the missing item. A file that is read and lists nothing is a
/// known empty set.
pub(crate) fn closed_member_owner(
    resolver: &dyn ObjectResolver,
    kind: MdoType,
    name: &str,
) -> Option<Arc<MetadataObject>> {
    predefined_ref_kind_for(kind)?;
    let mdo = find_mdo(resolver, kind, name)?;
    let closed = mdo.object_belonging() != bsl_metadata::ObjectBelonging::Adopted
        && match kind {
            MdoType::Enum => true,
            _ => mdo.predefined_set_known(),
        };
    closed.then_some(mdo)
}

fn predefined_ref_kind_for(kind: MdoType) -> Option<MetadataKind> {
    match kind {
        MdoType::Enum => Some(MetadataKind::EnumRef),
        MdoType::Catalog => Some(MetadataKind::CatalogRef),
        MdoType::ChartOfAccounts => Some(MetadataKind::ChartOfAccountsRef),
        MdoType::ChartOfCharacteristicTypes => Some(MetadataKind::ChartOfCharacteristicTypesRef),
        MdoType::ChartOfCalculationTypes => Some(MetadataKind::ChartOfCalculationTypesRef),
        _ => None,
    }
}

fn find_mdo(
    resolver: &dyn ObjectResolver,
    kind: MdoType,
    name: &str,
) -> Option<Arc<MetadataObject>> {
    resolver.resolve_metadata_object(kind, name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bsl_config::VisibleConfig;
    use bsl_metadata::metadata_object::{EnumValue, PredefinedItem};
    use bsl_metadata::Configuration;
    use bsl_types::testing::InMemoryDb;

    use crate::object_resolver::ConfigsObjectResolver;

    fn lookup_manager_field(
        db: &InMemoryDb,
        configs: &[VisibleConfig],
        base_ty: TypeId,
        member: &Name,
    ) -> Option<ManagerMemberInfo> {
        super::lookup_manager_field(db, &ConfigsObjectResolver(configs), base_ty, member)
    }
    use std::sync::Arc;

    fn wrap(config: Configuration) -> Vec<VisibleConfig> {
        vec![VisibleConfig { name: None, configuration: Arc::new(config) }]
    }

    fn catalog(name: &str, predefined: Vec<&str>) -> MetadataObject {
        let mut mdo = MetadataObject::new(MdoType::Catalog, name);
        for n in predefined {
            mdo.predefined_items.push(PredefinedItem {
                name: n.to_string(),
                name_en: None,
                uuid: String::new(),
            });
        }
        mdo
    }

    fn enum_mdo(name: &str, values: Vec<&str>) -> MetadataObject {
        let mut mdo = MetadataObject::new(MdoType::Enum, name);
        for v in values {
            mdo.enum_values.push(EnumValue {
                name: v.to_string(),
                name_en: None,
                uuid: String::new(),
            });
        }
        mdo
    }

    fn chart_of_accounts(name: &str, predefined: Vec<&str>) -> MetadataObject {
        let mut mdo = MetadataObject::new(MdoType::ChartOfAccounts, name);
        for n in predefined {
            mdo.predefined_items.push(PredefinedItem {
                name: n.to_string(),
                name_en: None,
                uuid: String::new(),
            });
        }
        mdo
    }

    fn chart_of_characteristic_types(name: &str, predefined: Vec<&str>) -> MetadataObject {
        let mut mdo = MetadataObject::new(MdoType::ChartOfCharacteristicTypes, name);
        for n in predefined {
            mdo.predefined_items.push(PredefinedItem {
                name: n.to_string(),
                name_en: None,
                uuid: String::new(),
            });
        }
        mdo
    }

    #[test]
    fn promotion_manager_collection_to_object_manager_when_mdo_exists() {
        let mut config = Configuration::new("Test");
        config.add_metadata_object(catalog("Валюты", vec![]));
        let configs = wrap(config);
        let db = InMemoryDb::new();

        let info = lookup_manager_field(
            &db,
            &configs,
            db.manager_collection(MdoType::Catalog),
            &Name::new("Валюты"),
        )
        .expect("ManagerCollection(Catalog).Валюты must promote when MDO exists");
        assert_eq!(
            info.ty,
            db.object_manager(MdoType::Catalog, "Валюты".to_string(), &RootConfigCtx)
        );
    }

    #[test]
    fn promotion_returns_none_when_mdo_not_in_config() {
        let configs = wrap(Configuration::new("Test"));
        let db = InMemoryDb::new();
        assert!(lookup_manager_field(
            &db,
            &configs,
            db.manager_collection(MdoType::Catalog),
            &Name::new("НеСуществует"),
        )
        .is_none());
    }

    #[test]
    fn promotion_works_for_registers_via_registers_vec() {
        let mut config = Configuration::new("Test");
        config.add_register(
            bsl_metadata::Register::builder()
                .name("РегистрСведений1")
                .mdo_type(MdoType::InformationRegister)
                .build(),
        );
        let configs = wrap(config);
        let db = InMemoryDb::new();

        let info = lookup_manager_field(
            &db,
            &configs,
            db.manager_collection(MdoType::InformationRegister),
            &Name::new("РегистрСведений1"),
        )
        .expect("register promotion must consult Configuration.registers");
        assert_eq!(
            info.ty,
            db.object_manager(
                MdoType::InformationRegister,
                "РегистрСведений1".to_string(),
                &RootConfigCtx,
            )
        );
    }

    #[test]
    fn lookup_enum_value_resolves_to_enum_ref() {
        let mut config = Configuration::new("Test");
        config.add_metadata_object(enum_mdo("Состояния", vec!["Активен", "Закрыт"]));
        let configs = wrap(config);
        let db = InMemoryDb::new();

        let info = lookup_manager_field(
            &db,
            &configs,
            db.object_manager(MdoType::Enum, "Состояния".to_string(), &RootConfigCtx),
            &Name::new("Активен"),
        )
        .expect("enum value must resolve on ObjectManager<Enum, Состояния>");
        assert_eq!(
            info.ty,
            db.metadata_ref(MetadataKind::EnumRef, "Состояния".to_string(), &RootConfigCtx)
        );
    }

    #[test]
    fn a_manager_lists_the_values_its_lookup_answers_to() {
        let mut config = Configuration::new("Test");
        config.add_metadata_object(enum_mdo("Состояния", vec!["Активен", "Закрыт"]));
        config.add_metadata_object(catalog("Валюты", vec!["Рубль"]));
        let configs = wrap(config);
        let resolver = ConfigsObjectResolver(&configs);
        let db = InMemoryDb::new();

        for (mdo_type, owner, expected) in [
            (MdoType::Enum, "Состояния", vec!["Активен", "Закрыт"]),
            (MdoType::Catalog, "Валюты", vec!["Рубль"]),
            (MdoType::Document, "Заказ", Vec::new()),
        ] {
            let manager = db.object_manager(mdo_type, owner.to_string(), &RootConfigCtx);
            let fields = crate::enumerate_fields(&db, &resolver, manager);
            let names: Vec<&str> = fields.iter().map(|field| field.name.as_str()).collect();
            assert_eq!(names, expected);
            for field in &fields {
                assert_eq!(field.origin, FieldOrigin::PredefinedValue);
                let found = lookup_manager_field(&db, &configs, manager, &field.name);
                assert_eq!(found.map(|info| info.ty), Some(field.ty));
            }
        }

        // A nullable union with one live manager arm lists and resolves the same member.
        let enum_manager =
            db.object_manager(MdoType::Enum, "Состояния".to_string(), &RootConfigCtx);
        let nullable = db.union(vec![enum_manager, db.undefined()]);
        let active = Name::new("Активен");
        assert!(crate::enumerate_fields(&db, &resolver, nullable)
            .iter()
            .any(|field| field.name == active));
        assert_eq!(
            lookup_manager_field(&db, &configs, nullable, &active).map(|info| info.ty),
            Some(db.metadata_ref(MetadataKind::EnumRef, "Состояния".to_string(), &RootConfigCtx)),
        );
    }

    #[test]
    fn union_of_managers_merges_same_name_predefined_fields_case_insensitively() {
        let mut config = Configuration::new("Test");
        config.add_metadata_object(enum_mdo("A", vec!["Активен"]));
        config.add_metadata_object(enum_mdo("B", vec!["АКТИВЕН"]));
        let configs = wrap(config);
        let resolver = ConfigsObjectResolver(&configs);
        let db = InMemoryDb::new();
        let union = db.union(vec![
            db.object_manager(MdoType::Enum, "A".to_string(), &RootConfigCtx),
            db.object_manager(MdoType::Enum, "B".to_string(), &RootConfigCtx),
        ]);
        let expected_ty = db.union(vec![
            db.metadata_ref(MetadataKind::EnumRef, "A".to_string(), &RootConfigCtx),
            db.metadata_ref(MetadataKind::EnumRef, "B".to_string(), &RootConfigCtx),
        ]);

        let fields = crate::enumerate_fields(&db, &resolver, union);
        assert_eq!(fields.len(), 1, "case-insensitive duplicate must collapse: {fields:?}");
        assert_eq!(fields[0].ty, expected_ty);
        assert_eq!(
            lookup_manager_field(&db, &configs, union, &Name::new("Активен")).map(|info| info.ty),
            Some(expected_ty),
        );
    }

    #[test]
    fn union_field_merging_does_not_intern_intermediate_prefixes() {
        let db = InMemoryDb::new();
        let mut config = Configuration::new("Test");
        let mut managers = Vec::new();
        let mut refs = Vec::new();
        for name in ["A", "B", "C", "D", "E", "F", "G", "H"] {
            config.add_metadata_object(enum_mdo(name, vec!["Да"]));
            managers.push(db.object_manager(MdoType::Enum, name.to_string(), &RootConfigCtx));
            refs.push(db.metadata_ref(MetadataKind::EnumRef, name.to_string(), &RootConfigCtx));
        }
        let configs = wrap(config);
        let union = db.union(managers);
        let expected = db.union(refs);
        let before = db.len();

        let fields = crate::enumerate_fields(&db, &ConfigsObjectResolver(&configs), union);
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].ty, expected);
        assert_eq!(db.len(), before, "must not intern intermediate prefix unions");
    }

    #[test]
    fn lookup_catalog_predefined_resolves_to_catalog_ref() {
        let mut config = Configuration::new("Test");
        config.add_metadata_object(catalog("Валюты", vec!["Доллар", "Евро"]));
        let configs = wrap(config);
        let db = InMemoryDb::new();

        let info = lookup_manager_field(
            &db,
            &configs,
            db.object_manager(MdoType::Catalog, "Валюты".to_string(), &RootConfigCtx),
            &Name::new("Доллар"),
        )
        .expect("predefined item must resolve on ObjectManager<Catalog, Валюты>");
        assert_eq!(
            info.ty,
            db.metadata_ref(MetadataKind::CatalogRef, "Валюты".to_string(), &RootConfigCtx)
        );
    }

    #[test]
    fn lookup_chart_of_accounts_predefined_resolves_to_chart_of_accounts_ref() {
        let mut config = Configuration::new("Test");
        config.add_metadata_object(chart_of_accounts("Хозрасчетный", vec!["Касса"]));
        let configs = wrap(config);
        let db = InMemoryDb::new();

        let info = lookup_manager_field(
            &db,
            &configs,
            db.object_manager(MdoType::ChartOfAccounts, "Хозрасчетный".to_string(), &RootConfigCtx),
            &Name::new("Касса"),
        )
        .expect("chart-of-accounts predefined item must resolve");
        assert_eq!(
            info.ty,
            db.metadata_ref(
                MetadataKind::ChartOfAccountsRef,
                "Хозрасчетный".to_string(),
                &RootConfigCtx,
            )
        );
    }

    #[test]
    fn lookup_chart_of_characteristic_types_predefined_resolves_to_ref() {
        let mut config = Configuration::new("Test");
        config.add_metadata_object(chart_of_characteristic_types(
            "СтатьиРасходов",
            vec!["ОсновноеПодразделение"],
        ));
        let configs = wrap(config);
        let db = InMemoryDb::new();

        let info = lookup_manager_field(
            &db,
            &configs,
            db.object_manager(
                MdoType::ChartOfCharacteristicTypes,
                "СтатьиРасходов".to_string(),
                &RootConfigCtx,
            ),
            &Name::new("ОсновноеПодразделение"),
        )
        .expect("chart-of-characteristic-types predefined item must resolve");
        assert_eq!(
            info.ty,
            db.metadata_ref(
                MetadataKind::ChartOfCharacteristicTypesRef,
                "СтатьиРасходов".to_string(),
                &RootConfigCtx,
            )
        );
    }

    #[test]
    fn lookup_unknown_member_returns_none() {
        let mut config = Configuration::new("Test");
        config.add_metadata_object(catalog("Валюты", vec!["Доллар"]));
        let configs = wrap(config);
        let db = InMemoryDb::new();

        assert!(lookup_manager_field(
            &db,
            &configs,
            db.object_manager(MdoType::Catalog, "Валюты".to_string(), &RootConfigCtx),
            &Name::new("Несуществующий"),
        )
        .is_none());
    }

    #[test]
    fn lookup_on_unsupported_owner_kind_returns_none() {
        let mut config = Configuration::new("Test");
        let doc = MetadataObject::new(MdoType::Document, "ПКО");
        config.add_metadata_object(doc);
        let configs = wrap(config);
        let db = InMemoryDb::new();

        assert!(lookup_manager_field(
            &db,
            &configs,
            db.object_manager(MdoType::Document, "ПКО".to_string(), &RootConfigCtx),
            &Name::new("Любой"),
        )
        .is_none());
    }

    #[test]
    fn lookup_on_non_manager_receiver_returns_none() {
        let configs = wrap(Configuration::new("Test"));
        let db = InMemoryDb::new();
        for ty in [
            db.unknown(),
            db.number(None, None),
            db.string(None, false),
            db.array(None),
            db.metadata_ref(MetadataKind::CatalogRef, "X".to_string(), &RootConfigCtx),
            db.union(vec![db.number(None, None), db.string(None, false)]),
        ] {
            assert!(
                lookup_manager_field(&db, &configs, ty, &Name::new("Любой")).is_none(),
                "no manager lookup on {:?}",
                db.lookup_type(ty),
            );
        }
    }

    fn closed(db: &InMemoryDb, configs: &[VisibleConfig], kind: MdoType, name: &str) -> bool {
        manager_members_closed(
            db,
            &ConfigsObjectResolver(configs),
            db.object_manager(kind, name.to_string(), &RootConfigCtx),
        )
    }

    #[test]
    fn manager_members_are_closed_only_where_the_member_set_was_read() {
        let mut config = Configuration::new("Test");
        config.add_metadata_object(enum_mdo("Состояния", vec!["Активен"]));
        config.add_metadata_object(catalog("Валюты", vec!["Доллар"]));
        config.add_metadata_object(catalog("Хранилища", vec![]));
        config.add_metadata_object(chart_of_accounts("Учебный", vec!["Счет01"]));
        config.add_metadata_object(MetadataObject::new(MdoType::Document, "ПКО"));
        let configs = wrap(config);
        let db = InMemoryDb::new();

        assert!(closed(&db, &configs, MdoType::Enum, "Состояния"));
        assert!(closed(&db, &configs, MdoType::Catalog, "Валюты"));
        assert!(closed(&db, &configs, MdoType::ChartOfAccounts, "Учебный"));
        // No predefined items were read: the set is unknown, not empty.
        assert!(!closed(&db, &configs, MdoType::Catalog, "Хранилища"));
        assert!(!closed(&db, &configs, MdoType::Document, "ПКО"));
        assert!(!closed(&db, &configs, MdoType::Catalog, "НетТакого"));
    }

    #[test]
    fn a_read_empty_predefined_set_is_closed() {
        let mut config = Configuration::new("Test");
        let mut empty = catalog("Хранилища", vec![]);
        empty.predefined_read = true;
        config.add_metadata_object(empty);
        let configs = wrap(config);
        let db = InMemoryDb::new();

        assert!(closed(&db, &configs, MdoType::Catalog, "Хранилища"));
    }

    #[test]
    fn extension_items_over_a_read_empty_base_close_the_set() {
        use bsl_metadata::ObjectBelonging;

        let base_uuid = uuid::Uuid::new_v4();
        let mut main = Configuration::new("Main");
        let mut base = catalog("Валюты", vec![]);
        base.predefined_read = true;
        base.set_uuid(base_uuid);
        main.add_metadata_object(base);

        let mut ext = Configuration::new("Ext");
        let mut adopted = catalog("Валюты", vec!["Евро"]);
        adopted.predefined_read = true;
        adopted.set_object_belonging(ObjectBelonging::Adopted);
        adopted.set_extends_uuid(base_uuid);
        ext.add_metadata_object(adopted);

        let configs = vec![
            VisibleConfig { name: None, configuration: Arc::new(main) },
            VisibleConfig { name: Some("Ext".into()), configuration: Arc::new(ext) },
        ];
        let db = InMemoryDb::new();

        assert!(closed(&db, &configs, MdoType::Catalog, "Валюты"));
    }

    #[test]
    fn an_adopted_object_without_its_base_is_not_closed() {
        use bsl_metadata::ObjectBelonging;

        let mut ext = Configuration::new("Ext");
        let mut adopted = enum_mdo("Состояния", vec!["Новое"]);
        adopted.set_object_belonging(ObjectBelonging::Adopted);
        adopted.set_extends_uuid(uuid::Uuid::new_v4());
        ext.add_metadata_object(adopted);
        let configs =
            vec![VisibleConfig { name: Some("Ext".into()), configuration: Arc::new(ext) }];
        let db = InMemoryDb::new();

        assert!(!closed(&db, &configs, MdoType::Enum, "Состояния"));
    }

    #[test]
    fn extension_items_do_not_close_an_unread_base_set() {
        use bsl_metadata::ObjectBelonging;

        let base_uuid = uuid::Uuid::new_v4();
        let mut main = Configuration::new("Main");
        let mut base = catalog("Валюты", vec![]);
        base.set_uuid(base_uuid);
        main.add_metadata_object(base);

        let mut ext = Configuration::new("Ext");
        let mut adopted = catalog("Валюты", vec!["Евро"]);
        adopted.set_object_belonging(ObjectBelonging::Adopted);
        adopted.set_extends_uuid(base_uuid);
        ext.add_metadata_object(adopted);

        let configs = vec![
            VisibleConfig { name: None, configuration: Arc::new(main) },
            VisibleConfig { name: Some("Ext".into()), configuration: Arc::new(ext) },
        ];
        let db = InMemoryDb::new();

        assert!(!closed(&db, &configs, MdoType::Catalog, "Валюты"));
    }

    #[test]
    fn an_unreadable_predefined_layer_keeps_the_set_open() {
        let mut config = Configuration::new("Test");
        let mut broken = catalog("Валюты", vec!["Доллар"]);
        broken.predefined_unread = true;
        config.add_metadata_object(broken);
        let configs = wrap(config);
        let db = InMemoryDb::new();

        assert!(!closed(&db, &configs, MdoType::Catalog, "Валюты"));
    }

    #[test]
    fn promotion_merges_base_and_extension_predefined_items() {
        use bsl_metadata::ObjectBelonging;

        let mut main = Configuration::new("Main");
        let base_uuid = uuid::Uuid::new_v4();
        let mut base_catalog = catalog("Валюты", vec!["Доллар"]);
        base_catalog.set_uuid(base_uuid);
        main.add_metadata_object(base_catalog);

        let mut ext = Configuration::new("Ext");
        let mut adopted_catalog = catalog("Валюты", vec!["Евро"]);
        adopted_catalog.set_object_belonging(ObjectBelonging::Adopted);
        adopted_catalog.set_extends_uuid(base_uuid);
        ext.add_metadata_object(adopted_catalog);
        let configs = vec![
            VisibleConfig { name: None, configuration: Arc::new(main) },
            VisibleConfig { name: Some("Ext".into()), configuration: Arc::new(ext) },
        ];
        let db = InMemoryDb::new();

        // An extension that borrows Валюты and adds the predefined Евро does not
        // hide the base's Доллар — both predefined items resolve on the merged MDO.
        for item in ["Евро", "Доллар"] {
            let info = lookup_manager_field(
                &db,
                &configs,
                db.object_manager(MdoType::Catalog, "Валюты".to_string(), &RootConfigCtx),
                &Name::new(item),
            )
            .unwrap_or_else(|| panic!("predefined item {item} must resolve on the merged catalog"));
            assert_eq!(
                info.ty,
                db.metadata_ref(MetadataKind::CatalogRef, "Валюты".to_string(), &RootConfigCtx)
            );
        }
    }
}
