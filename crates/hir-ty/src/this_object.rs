use bsl_metadata::{MdObject, MdoType, ModuleType};
use bsl_platform::{PlatformDataInner, PlatformMethod, PlatformVersion};
use bsl_types::builders::{Builders, ConfigCtx};
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::{ConfigId, TypeId, TypeKind};
use hir_def::compilation_context::FileCompilationContext;
use hir_def::execution_env::{self, EnvFlags, EnvOptions};
use hir_def::resolver::Resolver;
use hir_def::ty::MetadataKind;
use hir_def::{ConfigsDatabase, DefDatabase, MethodDecl, ModuleMetadata, Name};

use crate::form_self::FORM_TYPE_NAME;
use crate::method_environment::method_has_form_context;

pub(crate) struct FixedConfigCtx(pub(crate) ConfigId);

impl ConfigCtx for FixedConfigCtx {
    fn resolve_config_id(&self, _kind: MetadataKind, _name: &bsl_metadata::Name) -> ConfigId {
        self.0.clone()
    }

    fn resolve_manager_config_id(&self, _mdo: MdoType, _name: &bsl_metadata::Name) -> ConfigId {
        self.0.clone()
    }
}

pub fn coerce_to_metadata_ref_id(db: &dyn TypeKernelDb, receiver: TypeId) -> Option<TypeId> {
    match db.lookup_type(receiver) {
        TypeKind::ThisObject { config_id, owner } => {
            let kind = MetadataKind::object_kind_for(owner.mdo_type)?;
            let cfg = FixedConfigCtx(config_id.clone());
            Some(db.metadata_ref(kind, owner.name.clone(), &cfg))
        }
        TypeKind::ThisManager { config_id, owner } => {
            owner.mdo_type.manager_type_prefix()?;
            let cfg = FixedConfigCtx(config_id.clone());
            Some(db.object_manager(owner.mdo_type, owner.name.clone(), &cfg))
        }
        _ => None,
    }
}

pub fn resolve_this_object_owner(
    db: &dyn DefDatabase,
    resolver: &Resolver,
) -> Option<(MdoType, Name)> {
    let module_id = resolver.module_id()?;
    let metadata = db.module_metadata(module_id);
    let mdo = metadata.mdo.as_ref()?;

    if metadata.module_type != ModuleType::ObjectModule {
        return None;
    }

    MetadataKind::object_kind_for(mdo.mdo_type)?;

    Some((mdo.mdo_type, Name::new(&mdo.name)))
}

/// The constant whose value-manager module is being analyzed.
pub fn resolve_this_value_manager_owner(db: &dyn DefDatabase, resolver: &Resolver) -> Option<Name> {
    let module_id = resolver.module_id()?;
    let metadata = db.module_metadata(module_id);
    if metadata.module_type != ModuleType::ValueManagerModule {
        return None;
    }
    let mdo = metadata.mdo.as_ref()?;
    (mdo.mdo_type == MdoType::Constant).then(|| Name::new(&mdo.name))
}

pub fn resolve_this_manager_owner(
    db: &dyn DefDatabase,
    resolver: &Resolver,
) -> Option<(MdoType, Name)> {
    let module_id = resolver.module_id()?;
    let metadata = db.module_metadata(module_id);

    if metadata.module_type != ModuleType::ManagerModule {
        return None;
    }

    let (mdo_type, name) = match (metadata.mdo.as_ref(), metadata.register.as_ref()) {
        (Some(mdo), _) => (mdo.mdo_type, Name::new(&mdo.name)),
        (None, Some(reg)) => (reg.mdo_type(), Name::new(reg.name())),
        (None, None) => return None,
    };

    mdo_type.manager_type_prefix()?;

    Some((mdo_type, name))
}

pub fn resolve_this_record_set_owner(
    db: &dyn DefDatabase,
    resolver: &Resolver,
) -> Option<(MdoType, Name)> {
    let module_id = resolver.module_id()?;
    let metadata = db.module_metadata(module_id);

    if metadata.module_type != ModuleType::RecordSetModule {
        return None;
    }

    let (mdo_type, name) = match (metadata.mdo.as_ref(), metadata.register.as_ref()) {
        (Some(mdo), _) => (mdo.mdo_type, Name::new(&mdo.name)),
        (None, Some(reg)) => (reg.mdo_type(), Name::new(reg.name())),
        (None, None) => return None,
    };

    MetadataKind::record_set_kind_for(mdo_type)?;

    Some((mdo_type, name))
}

const COMMON_MODULE_THIS_OBJECT_MIN_MODE: PlatformVersion =
    PlatformVersion { major: 8, minor: 3, patch: 3, build: None };

/// Execution environments where `CommonModule.ЭтотОбъект` exists in the platform
/// (`thick_client`, `thin_client`, `web_client`; absent on `server`, `mobile_client`,
/// `external_connection`).
pub const COMMON_MODULE_THIS_OBJECT_ENV: EnvFlags = EnvFlags::THIN_CLIENT
    .union(EnvFlags::WEB_CLIENT)
    .union(EnvFlags::THICK_CLIENT_MANAGED)
    .union(EnvFlags::THICK_CLIENT_ORDINARY);

/// The common module that `ЭтотОбъект` denotes inside it: the platform gives the property to
/// a non-global managed-client module from compatibility mode 8.3.3 on. A common module
/// declared under the very name of the property keeps it.
///
/// shortcut: ordinary-application-only common modules (`ClientOrdinaryApplication` without
/// `ClientManagedApplication`) stay out of scope until explicitly requested.
pub fn resolve_this_common_module(
    db: &dyn ConfigsDatabase,
    resolver: &Resolver,
    written: &Name,
    compatibility_mode: Option<PlatformVersion>,
) -> Option<(Name, EnvFlags)> {
    if compatibility_mode
        .is_some_and(|mode| COMMON_MODULE_THIS_OBJECT_MIN_MODE.release_newer_than(mode))
    {
        return None;
    }
    let metadata = db.module_metadata(resolver.module_id()?);
    let module = metadata.common_module.as_ref()?;
    if module.is_global() || module.is_server_call() || !module.is_client_managed_application() {
        return None;
    }
    if resolver.user_common_module_exists(db, written) {
        return None;
    }

    Some((Name::new(module.name()), COMMON_MODULE_THIS_OBJECT_ENV))
}

pub fn form_module_metadata_missing(db: &dyn DefDatabase, resolver: &Resolver) -> bool {
    resolver.module_id().is_some_and(|module_id| {
        let metadata = db.module_metadata(module_id);
        metadata.module_type == ModuleType::FormModule && metadata.form.is_none()
    })
}

pub fn is_managed_form_module(db: &dyn DefDatabase, resolver: &Resolver) -> bool {
    let Some(module_id) = resolver.module_id() else { return false };
    let metadata = db.module_metadata(module_id);

    metadata.module_type == ModuleType::FormModule
        && metadata.form.as_ref().is_some_and(|form| form.is_managed())
}

const REFUSES_FULL_DESCRIPTION: PlatformVersion =
    PlatformVersion { major: 8, minor: 3, patch: 17, build: None };

/// Execution environments in which the platform type belonging to `metadata` defines a
/// built-in method `name` (Russian or English, case-insensitive). Returns `None` when the
/// module has no checked own type, the type has no such method, or the method is absent
/// under `compatibility_mode` / `target_platform_version`.
///
/// Compatibility modes hide no type method in general (see `compat_mode.rs`), with one
/// measured exception: `ChartOfCharacteristicTypesObject.ПолноеНаименование` is accepted
/// below 8.3.17 and rejected from 8.3.17 on.
///
/// When `target_platform_version` is specified, methods removed in that target or added
/// strictly after both the target and their owner type's own baseline are excluded (so a
/// type rename such as `ClientApplicationForm` at 8.3.14 never suppresses older form
/// methods like `Открыть`).
pub fn own_type_method_env(
    metadata: &ModuleMetadata,
    name: &str,
    compatibility_mode: Option<PlatformVersion>,
    target_platform_version: Option<&str>,
) -> Option<EnvFlags> {
    let type_name = own_platform_type(metadata)?;
    let data = PlatformDataInner::instance();
    let method = type_method(data, type_name, name)?;
    if method.is_removed_in(target_platform_version) {
        return None;
    }
    if let Some(target) = target_platform_version.and_then(PlatformVersion::parse_release) {
        if let Some(method_min) =
            method.min_version.as_deref().and_then(PlatformVersion::parse_catalog)
        {
            let owner_min = data
                .get_type(method.type_name.as_str())
                .and_then(|ty| ty.min_version.as_deref())
                .and_then(PlatformVersion::parse_catalog);
            if method_min.release_newer_than(target)
                && owner_min.is_none_or(|owner| method_min.release_newer_than(owner))
            {
                return None;
            }
        }
    }
    // The platform accepts a declaration of this name in mode 8.3.10 and refuses it from
    // 8.3.17 on.
    if type_name == "ChartOfCharacteristicTypesObject"
        && stdx::case::eq_ignore_case(&method.name, "ПолноеНаименование")
        && compatibility_mode.is_some_and(|mode| REFUSES_FULL_DESCRIPTION.release_newer_than(mode))
    {
        return None;
    }
    Some(EnvFlags::from_platform_context(method.context.as_ref()))
}

/// Whether declaring a method `name` with `decl` in `metadata` conflicts with a built-in
/// method of the module's own platform type in any environment where `decl` is compiled
/// with that type's context.
pub fn conflicts_with_own_type_method(
    metadata: &ModuleMetadata,
    name: &str,
    decl: &MethodDecl,
    compilation_context: Option<&FileCompilationContext>,
    env_options: &EnvOptions,
    compatibility_mode: Option<PlatformVersion>,
    target_platform_version: Option<&str>,
) -> bool {
    if decl.preproc_contradiction {
        return false;
    }
    if metadata.module_type == ModuleType::FormModule && !method_has_form_context(Some(decl)) {
        return false;
    }
    // A bare extension interceptor (`&Перед("…")`, `&Вместо("…")`, etc. without its own
    // compilation directive) inherits the intercepted method's directive (and form-context
    // status in forms), which is unknown from this physical declaration alone; `body_env`
    // widens such declarations to the whole module base, so they must not trigger a conflict.
    let has_compilation_directive =
        decl.directives.iter().any(execution_env::is_compilation_directive);
    if !has_compilation_directive && !decl.directives.is_empty() {
        return false;
    }
    let Some(method_env) =
        own_type_method_env(metadata, name, compatibility_mode, target_platform_version)
    else {
        return false;
    };
    // When a file's external owner is unknown, `module_environment` is EMPTY; fall back to
    // `body_env` under `env_options` so unconditional conflicts stay live. When the owner is
    // known, keep `body_environment` even when the directive narrows it to EMPTY (e.g.
    // `&НаСервере` in an `OrdinaryApplication` external object).
    let base_env = match compilation_context {
        Some(context) if !context.module_environment(metadata).is_empty() => {
            context.body_environment(metadata, &decl.directives)
        }
        _ => execution_env::body_env(metadata, &decl.directives, env_options),
    };
    let decl_env = base_env & decl.preproc_env;
    decl_env.intersects(method_env)
}

// shortcut: checks only the base platform type of managed forms (`ФормаКлиентскогоПриложения`),
// object/manager/constant-value-manager modules, and register record sets modeled in `MdoType`;
// managed form extensions (`Записать`/`Прочитать` of object forms), ordinary forms, and record
// sets without an `MdoType` (sequences, recalculations, external data sources) are excluded
// until live-attested / modeled so this Blocker rule does not emit speculative false positives.
fn own_platform_type(metadata: &ModuleMetadata) -> Option<&'static str> {
    let owner = || -> Option<MdoType> {
        let register = || metadata.register.as_ref().map(|register| register.mdo_type());
        metadata.mdo.as_ref().map(|mdo| mdo.mdo_type).or_else(register)
    };
    let kind = match metadata.module_type {
        ModuleType::FormModule => {
            return metadata.form.as_ref()?.is_managed().then_some(FORM_TYPE_NAME);
        }
        ModuleType::ManagerModule => return owner()?.manager_type_prefix(),
        ModuleType::ObjectModule => MetadataKind::object_kind_for(owner()?)?,
        ModuleType::RecordSetModule => MetadataKind::record_set_kind_for(owner()?)?,
        ModuleType::ValueManagerModule => {
            return (owner()? == MdoType::Constant)
                .then(|| {
                    MetadataKind::ConstantValueManager
                        .platform_prefix()
                        .or_else(|| MetadataKind::ConstantValueManager.bare_platform_type())
                })
                .flatten();
        }
        _ => return None,
    };
    kind.platform_prefix().or_else(|| kind.bare_platform_type())
}

fn type_method(
    data: &'static PlatformDataInner,
    type_name: &str,
    name: &str,
) -> Option<&'static PlatformMethod> {
    data.get_method(type_name, name).or_else(|| data.find_prefixed_method(type_name, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bsl_metadata::MdoType;
    use bsl_types::facet::MdoRefFacet;
    use bsl_types::kind::ConfigId;
    use bsl_types::testing::{InMemoryDb, RootConfigCtx};

    fn this_object(db: &InMemoryDb, mdo_type: MdoType, name: &str) -> TypeId {
        db.mk_this_object(ConfigId::Root, MdoRefFacet::new(mdo_type, name.to_string()))
    }

    fn this_manager(db: &InMemoryDb, mdo_type: MdoType, name: &str) -> TypeId {
        db.mk_this_manager(ConfigId::Root, MdoRefFacet::new(mdo_type, name.to_string()))
    }

    #[test]
    fn coerces_catalog_this_object_to_catalog_object() {
        let db = InMemoryDb::new();
        let coerced =
            coerce_to_metadata_ref_id(&db, this_object(&db, MdoType::Catalog, "Номенклатура"))
                .expect("catalog coerces");
        assert_eq!(
            coerced,
            db.metadata_ref(
                MetadataKind::CatalogObject,
                "Номенклатура".to_string(),
                &RootConfigCtx
            )
        );
    }

    #[test]
    fn coerces_document_this_object_to_document_object() {
        let db = InMemoryDb::new();
        let coerced = coerce_to_metadata_ref_id(&db, this_object(&db, MdoType::Document, "ПКО"))
            .expect("document coerces");
        assert_eq!(
            coerced,
            db.metadata_ref(MetadataKind::DocumentObject, "ПКО".to_string(), &RootConfigCtx)
        );
    }

    #[test]
    fn coerces_exchange_plan_this_object_to_exchange_plan_object() {
        let db = InMemoryDb::new();
        let coerced =
            coerce_to_metadata_ref_id(&db, this_object(&db, MdoType::ExchangePlan, "Обмен"))
                .expect("exchange plan");
        assert_eq!(
            coerced,
            db.metadata_ref(MetadataKind::ExchangePlanObject, "Обмен".to_string(), &RootConfigCtx)
        );
    }

    #[test]
    fn coerces_chart_of_accounts_this_object_to_chart_of_accounts_object() {
        let db = InMemoryDb::new();
        let coerced =
            coerce_to_metadata_ref_id(&db, this_object(&db, MdoType::ChartOfAccounts, "Основной"))
                .expect("chart of accounts");
        assert_eq!(
            coerced,
            db.metadata_ref(
                MetadataKind::ChartOfAccountsObject,
                "Основной".to_string(),
                &RootConfigCtx
            )
        );
    }

    #[test]
    fn no_coercion_for_non_object_kinds() {
        let db = InMemoryDb::new();
        for mdo in [
            MdoType::InformationRegister,
            MdoType::AccumulationRegister,
            MdoType::AccountingRegister,
            MdoType::CalculationRegister,
            MdoType::Enum,
        ] {
            assert!(
                coerce_to_metadata_ref_id(&db, this_object(&db, mdo, "X")).is_none(),
                "expected no coercion for {mdo:?}"
            );
        }
    }

    #[test]
    fn coerces_business_process_and_task_and_data_processor_and_report_this_object() {
        let db = InMemoryDb::new();
        for (mdo, expected_kind) in [
            (MdoType::BusinessProcess, MetadataKind::BusinessProcessObject),
            (MdoType::Task, MetadataKind::TaskObject),
            (MdoType::DataProcessor, MetadataKind::DataProcessorObject),
            (MdoType::Report, MetadataKind::ReportObject),
        ] {
            let coerced = coerce_to_metadata_ref_id(&db, this_object(&db, mdo, "X"))
                .unwrap_or_else(|| panic!("must coerce {mdo:?}"));
            assert_eq!(
                coerced,
                db.metadata_ref(expected_kind, "X".to_string(), &RootConfigCtx),
                "{mdo:?} must coerce to {expected_kind:?}"
            );
        }
    }

    #[test]
    fn no_coercion_for_non_this_object_receivers() {
        let db = InMemoryDb::new();
        assert!(coerce_to_metadata_ref_id(&db, db.number(None, None)).is_none());
        assert!(coerce_to_metadata_ref_id(&db, db.unknown()).is_none());
        assert!(coerce_to_metadata_ref_id(
            &db,
            db.metadata_ref(MetadataKind::CatalogRef, "X".to_string(), &RootConfigCtx)
        )
        .is_none());
        assert!(coerce_to_metadata_ref_id(
            &db,
            db.object_manager(MdoType::Catalog, "X".to_string(), &RootConfigCtx)
        )
        .is_none());
    }

    #[test]
    fn coerces_catalog_this_manager_to_object_manager() {
        let db = InMemoryDb::new();
        let coerced =
            coerce_to_metadata_ref_id(&db, this_manager(&db, MdoType::Catalog, "Номенклатура"))
                .expect("catalog manager coerces");
        assert_eq!(
            coerced,
            db.object_manager(MdoType::Catalog, "Номенклатура".to_string(), &RootConfigCtx)
        );
    }

    #[test]
    fn coerces_document_this_manager_to_object_manager() {
        let db = InMemoryDb::new();
        let coerced = coerce_to_metadata_ref_id(&db, this_manager(&db, MdoType::Document, "ПКО"))
            .expect("document manager coerces");
        assert_eq!(
            coerced,
            db.object_manager(MdoType::Document, "ПКО".to_string(), &RootConfigCtx)
        );
    }

    #[test]
    fn coerces_register_this_manager_to_object_manager() {
        let db = InMemoryDb::new();
        let coerced =
            coerce_to_metadata_ref_id(&db, this_manager(&db, MdoType::InformationRegister, "Курс"))
                .expect("register manager coerces");
        assert_eq!(
            coerced,
            db.object_manager(MdoType::InformationRegister, "Курс".to_string(), &RootConfigCtx)
        );
        assert!(
            coerce_to_metadata_ref_id(&db, this_object(&db, MdoType::InformationRegister, "Курс"))
                .is_none(),
            "register kind has no `*Object` companion"
        );
    }

    #[test]
    fn coerces_business_process_and_task_and_data_processor_and_report_this_manager() {
        let db = InMemoryDb::new();
        for mdo in
            [MdoType::BusinessProcess, MdoType::Task, MdoType::DataProcessor, MdoType::Report]
        {
            let coerced = coerce_to_metadata_ref_id(&db, this_manager(&db, mdo, "X"))
                .unwrap_or_else(|| panic!("must coerce manager for {mdo:?}"));
            assert_eq!(
                coerced,
                db.object_manager(mdo, "X".to_string(), &RootConfigCtx),
                "{mdo:?} ThisManager must coerce to its own ObjectManager"
            );
        }
    }

    #[test]
    fn no_coercion_for_this_manager_on_kinds_without_manager_surface() {
        let db = InMemoryDb::new();
        assert!(
            coerce_to_metadata_ref_id(&db, this_manager(&db, MdoType::CommonModule, "X")).is_none(),
            "kinds without a manager surface must not coerce"
        );
    }

    fn built_in_facts_are_served() -> bool {
        !cfg!(corpus_contract) && std::env::var_os(bsl_platform::CORPUS_ENV).is_none()
    }

    fn owned(module_type: ModuleType, mdo_type: MdoType) -> ModuleMetadata {
        ModuleMetadata {
            module_type,
            execution_context: None,
            common_module: None,
            mdo: Some(std::sync::Arc::new(bsl_metadata::MetadataObject::new(mdo_type, "Проба"))),
            register: None,
            command: None,
            http_service: None,
            web_service: None,
            integration_service: None,
            form: None,
        }
    }

    fn register_owned(module_type: ModuleType, mdo_type: MdoType) -> ModuleMetadata {
        ModuleMetadata {
            module_type,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: Some(std::sync::Arc::new(
                bsl_metadata::Register::builder().name("Проба").mdo_type(mdo_type).build(),
            )),
            command: None,
            http_service: None,
            web_service: None,
            integration_service: None,
            form: None,
        }
    }

    #[test]
    fn a_module_knows_the_methods_of_its_own_platform_type() {
        if !built_in_facts_are_served() {
            return;
        }
        for (module_type, mdo_type, own, foreign) in [
            (ModuleType::ObjectModule, MdoType::Catalog, "записать", "СоздатьЭлемент"),
            (ModuleType::ObjectModule, MdoType::Document, "Write", "НайтиПоНомеру"),
            (ModuleType::ObjectModule, MdoType::DataProcessor, "ПолучитьМакет", "Записать"),
            (ModuleType::ObjectModule, MdoType::ExternalDataProcessor, "GetForm", "Записать"),
            (ModuleType::ObjectModule, MdoType::ExternalReport, "СкомпоноватьРезультат", "Создать"),
            (ModuleType::ManagerModule, MdoType::Catalog, "СоздатьЭлемент", "Записать"),
            (ModuleType::ManagerModule, MdoType::InformationRegister, "SliceLast", "Записать"),
            (ModuleType::RecordSetModule, MdoType::InformationRegister, "Прочитать", "Открыть"),
            (ModuleType::ValueManagerModule, MdoType::Constant, "Записать", "Закрыть"),
        ] {
            let metadata = owned(module_type, mdo_type);
            let case = format!("{module_type:?} {mdo_type:?}");
            assert!(own_type_method_env(&metadata, own, None, None).is_some(), "{case}: {own}");
            assert_eq!(
                own_type_method_env(&metadata, foreign, None, None),
                None,
                "{case}: {foreign}"
            );
        }
        // Register metadata carried in `metadata.register` without `metadata.mdo`.
        let reg_rs = register_owned(ModuleType::RecordSetModule, MdoType::InformationRegister);
        assert!(own_type_method_env(&reg_rs, "Записать", None, None).is_some());
        let reg_mgr = register_owned(ModuleType::ManagerModule, MdoType::InformationRegister);
        assert!(own_type_method_env(&reg_mgr, "СрезПоследних", None, None).is_some());

        // ValueManagerModule requires a Constant owner.
        let wrong_vm = owned(ModuleType::ValueManagerModule, MdoType::Catalog);
        assert_eq!(own_type_method_env(&wrong_vm, "Записать", None, None), None);

        let common = owned(ModuleType::CommonModule, MdoType::CommonModule);
        assert_eq!(own_type_method_env(&common, "Записать", None, None), None);

        // Mobile-only form method exposes only MOBILE_CLIENT, not THIN_CLIENT.
        let mut form = owned(ModuleType::FormModule, MdoType::Catalog);
        form.form = Some(std::sync::Arc::new(bsl_metadata::Form::new(
            "Форма".to_string(),
            bsl_metadata::FormType::Managed,
            Default::default(),
        )));
        let mobile_env = own_type_method_env(&form, "НачатьРедактированиеЭлемента", None, None)
            .expect("mobile form method exists");
        assert!(mobile_env.contains(EnvFlags::MOBILE_CLIENT));
        assert!(!mobile_env.contains(EnvFlags::THIN_CLIENT));
    }

    #[test]
    fn compatibility_mode_and_target_platform_filter_own_type_methods() {
        if !built_in_facts_are_served() {
            return;
        }
        let mode = PlatformVersion::parse_release;
        let mut form = owned(ModuleType::FormModule, MdoType::Catalog);
        form.form = Some(std::sync::Arc::new(bsl_metadata::Form::new(
            "Форма".to_string(),
            bsl_metadata::FormType::Managed,
            Default::default(),
        )));
        assert!(own_type_method_env(&form, "Открыть", mode("8.3.10"), None).is_some());
        // Renamed type baseline (8.3.14 == owner 8.3.14) does not hide `Открыть` on 8.3.10.
        assert!(own_type_method_env(&form, "Открыть", None, Some("8.3.10")).is_some());

        let chart = owned(ModuleType::ObjectModule, MdoType::ChartOfCharacteristicTypes);
        assert_eq!(own_type_method_env(&chart, "FullDescr", mode("8.3.10"), None), None);
        assert!(own_type_method_env(&chart, "ПолноеНаименование", mode("8.3.17"), None).is_some());
        assert!(own_type_method_env(&chart, "Записать", mode("8.3.10"), None).is_some());

        // `ВыбратьПоСсылкам` (8.3.26 > owner 8.3.8) is absent on target 8.3.20, present on 8.3.26.
        let mgr = owned(ModuleType::ManagerModule, MdoType::Catalog);
        assert_eq!(own_type_method_env(&mgr, "ВыбратьПоСсылкам", None, Some("8.3.20")), None);
        assert!(own_type_method_env(&mgr, "ВыбратьПоСсылкам", None, Some("8.3.26")).is_some());
        assert!(own_type_method_env(&mgr, "ВыбратьПоСсылкам", None, None).is_some());
    }

    #[test]
    fn common_module_this_object_env_matches_platform_facts() {
        if !built_in_facts_are_served() {
            return;
        }
        let prop = PlatformDataInner::instance()
            .get_property("CommonModule", "ЭтотОбъект")
            .expect("CommonModule.ЭтотОбъект must exist in bundled platform facts");
        assert_eq!(
            COMMON_MODULE_THIS_OBJECT_ENV,
            EnvFlags::from_platform_context(prop.context.as_ref()),
        );
    }

    #[test]
    fn bare_interceptors_outside_forms_and_unknown_compilation_context_are_handled() {
        if !built_in_facts_are_served() {
            return;
        }
        use hir_def::compilation_context::CompilationContextOrigin;
        use hir_def::item_tree::AnnotationKind;
        use hir_def::{MethodId, MethodKey, ModuleId};

        let make_decl = |name: &str, directives: &[AnnotationKind]| MethodDecl {
            id: MethodId {
                module: ModuleId::new(vfs::FileId(0)),
                local_id: MethodKey::first(name),
            },
            name: Name::new(name),
            is_function: false,
            is_export: false,
            params: Vec::new(),
            directives: directives.to_vec().into_boxed_slice(),
            preproc_env: EnvFlags::ALL,
            preproc_undecided: EnvFlags::EMPTY,
            preproc_contradiction: false,
            preproc_server_true: execution_env::initial_server_mode_envs(EnvFlags::ALL).0,
            preproc_server_false: execution_env::initial_server_mode_envs(EnvFlags::ALL).1,
            preproc_modes: execution_env::ModeEnvs::ALL,
            docs: None,
            return_type_ref: None,
        };

        // Bare interceptor in an object module inherits the base method's directive (`&НаСервере`
        // excludes `THICK_CLIENT_MANAGED`, the only environment of `CatalogObject.GetForm`).
        let catalog = owned(ModuleType::ObjectModule, MdoType::Catalog);
        let managed_opts = EnvOptions { managed_run_mode: true, ..EnvOptions::default() };
        assert!(!conflicts_with_own_type_method(
            &catalog,
            "ПолучитьФорму",
            &make_decl("ПолучитьФорму", &[AnnotationKind::AtServer, AnnotationKind::Before]),
            None,
            &managed_opts,
            None,
            None,
        ));
        assert!(!conflicts_with_own_type_method(
            &catalog,
            "ПолучитьФорму",
            &make_decl("ПолучитьФорму", &[AnnotationKind::Before]),
            None,
            &managed_opts,
            None,
            None,
        ));

        // An unknown external compilation context (`module_environment == EMPTY`) falls back
        // to `body_env` under `env_options` instead of silencing own-type conflicts.
        let unknown_ctx = FileCompilationContext {
            origin: CompilationContextOrigin::Unknown,
            configuration_root: None,
            compatibility_mode: None,
            default_run_mode: None,
            environment: EnvOptions::default(),
        };
        let ext_dp = owned(ModuleType::ObjectModule, MdoType::ExternalDataProcessor);
        assert!(conflicts_with_own_type_method(
            &ext_dp,
            "ПолучитьМакет",
            &make_decl("ПолучитьМакет", &[]),
            Some(&unknown_ctx),
            &EnvOptions::default(),
            None,
            None,
        ));
        let mut form = owned(ModuleType::FormModule, MdoType::ExternalDataProcessor);
        form.form = Some(std::sync::Arc::new(bsl_metadata::Form::new(
            "Форма".to_string(),
            bsl_metadata::FormType::Managed,
            Default::default(),
        )));
        assert!(conflicts_with_own_type_method(
            &form,
            "Открыть",
            &make_decl("Открыть", &[AnnotationKind::AtClient]),
            Some(&unknown_ctx),
            &EnvOptions::default(),
            None,
            None,
        ));

        // Known `OrdinaryApplication` owner (`THICK_CLIENT_ORDINARY`) narrowed to EMPTY by
        // `&НаСервере` must NOT fall back to server environments.
        let ordinary_opts = EnvOptions { ordinary_app_support: true, ..EnvOptions::default() };
        let ordinary_ctx = FileCompilationContext {
            origin: CompilationContextOrigin::ExplicitExternalOwner,
            configuration_root: Some("legacy".into()),
            compatibility_mode: None,
            default_run_mode: Some("OrdinaryApplication".into()),
            environment: ordinary_opts,
        };
        let server_decl = make_decl("ПолучитьМакет", &[AnnotationKind::AtServer]);
        assert_eq!(ordinary_ctx.module_environment(&ext_dp), EnvFlags::THICK_CLIENT_ORDINARY);
        assert!(ordinary_ctx.body_environment(&ext_dp, &server_decl.directives).is_empty());
        assert!(!conflicts_with_own_type_method(
            &ext_dp,
            "ПолучитьМакет",
            &server_decl,
            Some(&ordinary_ctx),
            &ordinary_opts,
            None,
            None,
        ));
    }
}
