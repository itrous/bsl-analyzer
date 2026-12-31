use bsl_metadata::{AttributeType, Form, MdoType, ModuleType, PlatformValueType};
use bsl_platform::PlatformDataInner;
use bsl_types::builders::{Builders, FixedConfigCtx};
use hir_def::resolver::Resolver;
use hir_def::Name;

use crate::db::HirDatabase;
use crate::field_enum::{FieldInfo, FieldOrigin};
use crate::platform_property_lookup::{
    lookup_platform_property_by_type, PlatformPropertyResolution,
};

pub const FORM_TYPE_NAME: &str = "ФормаКлиентскогоПриложения";

pub fn managed_form_platform_type_names(form: &Form) -> impl Iterator<Item = &'static str> {
    std::iter::once(FORM_TYPE_NAME).chain(
        form.main_attribute()
            .and_then(|attribute| managed_form_extension_type_name(&attribute.attr_type)),
    )
}

/// Every extension the platform can mix into a managed form through its main
/// attribute. A form whose main attribute type was not read may carry any one of
/// them, so their union is the honest upper bound of what it adds.
const MANAGED_FORM_EXTENSION_TYPE_NAMES: &[&str] = &[
    "Расширение формы клиентского приложения для справочника",
    "Расширение формы клиентского приложения для документа",
    "Расширение формы клиентского приложения для плана видов характеристик",
    "Расширение формы клиентского приложения для бизнес-процесса",
    "Расширение формы клиентского приложения для задачи",
    "Расширение формы клиентского приложения для обработки",
    "Расширение формы клиентского приложения для отчета",
    "Расширение формы клиентского приложения для констант",
    "Расширение формы клиентского приложения для набора записей",
    "Расширение формы клиентского приложения для записи регистра сведений",
    "Расширение формы клиентского приложения для объектов",
    "Расширение формы клиентского приложения для динамического списка",
    "Расширение формы клиентского приложения для компоновщика настроек",
];

/// The platform types whose methods and properties a managed form module
/// reaches without a receiver: the form itself plus the extension its main
/// attribute mixes in. The extension of another kind of form is not among them.
///
/// A main attribute of a type that was not read (a defined type, a composite)
/// cannot name its extension, so every extension is included: a bare name that
/// misses even that union is absent on any reading of the attribute.
pub(crate) fn managed_form_self_types(form: &Form) -> Vec<&'static str> {
    let mut types = vec![FORM_TYPE_NAME];
    let Some(attribute) = form.main_attribute() else { return types };
    match managed_form_extension_type_name(&attribute.attr_type) {
        Some(extension) => types.push(extension),
        None if main_attribute_type_is_opaque(&attribute.attr_type) => {
            types.extend_from_slice(MANAGED_FORM_EXTENSION_TYPE_NAMES)
        }
        None => {}
    }
    types
}

/// The catalog name of the ordinary (thick-client) form type, `Form` in English.
pub const ORDINARY_FORM_TYPE_NAME: &str = "Форма";

/// Every extension the platform can mix into an ORDINARY form. The form's kind
/// (item, list, choice) lives in the unread `Form.bin` dialog, so the extension
/// cannot be named and their union is the honest upper bound of what a form adds.
const ORDINARY_FORM_EXTENSION_TYPE_NAMES: &[&str] = &[
    "Расширение формы элемента справочника",
    "Расширение формы списка справочника",
    "Расширение формы списка перечисления",
    "Расширение формы констант",
    "Расширение формы обработки",
    "Расширение формы документа",
    "Расширение формы списка документов",
    "Расширение формы журнала документов",
    "Расширение формы записи регистра сведений",
    "Расширение формы списка записей регистра сведений",
    "Расширение формы набора записей регистра сведений",
    "Расширение формы критерия отбора",
    "Расширение формы списка записей регистра накопления",
    "Расширение формы набора записей регистра накопления",
    "Расширение формы отчета",
    "Расширение формы элемента вида характеристик",
    "Расширение формы списка видов характеристик",
    "Расширение формы элемента плана счетов",
    "Расширение формы списка плана счетов",
    "Расширение формы списка записей регистра бухгалтерии",
    "Расширение формы набора записей регистра бухгалтерии",
    "Расширение формы вида расчета",
    "Расширение формы списка видов расчета",
    "Расширение формы списка записей регистра расчета",
    "Расширение формы набора записей регистра расчета",
    "Расширение формы узла",
    "Расширение формы списка узлов",
    "Расширение формы списка бизнес-процессов",
    "Расширение формы объекта бизнес-процесс",
    "Расширение формы задачи",
    "Расширение формы списка задач",
];

/// The platform types whose methods an ordinary form module reaches without a
/// receiver: the form itself plus the union of the extensions a form can carry.
/// Controls, form attributes and the exports of the owner's object module are
/// other surfaces and are not listed here.
pub(crate) fn ordinary_form_self_types() -> Vec<&'static str> {
    let mut types = vec![ORDINARY_FORM_TYPE_NAME];
    types.extend_from_slice(ORDINARY_FORM_EXTENSION_TYPE_NAMES);
    types
}

/// Scalars and the platform collections never carry a form extension; anything
/// else may stand for an object the parser did not classify.
fn main_attribute_type_is_opaque(attr_type: &AttributeType) -> bool {
    !matches!(
        attr_type,
        AttributeType::String { .. }
            | AttributeType::Number { .. }
            | AttributeType::Boolean
            | AttributeType::Date
            | AttributeType::DateTime
            | AttributeType::Uuid
            | AttributeType::ValueStorage
            | AttributeType::Platform(_)
    )
}

fn managed_form_extension_type_name(attr_type: &AttributeType) -> Option<&'static str> {
    let object_target = match attr_type {
        AttributeType::AnyObjectRef { mdo_type } => Some(*mdo_type),
        other => other.as_reference_target().map(|(mdo_type, _)| mdo_type),
    };
    if let Some(mdo_type) = object_target {
        return Some(match mdo_type {
            MdoType::Catalog => "Расширение формы клиентского приложения для справочника",
            MdoType::Document => "Расширение формы клиентского приложения для документа",
            MdoType::ChartOfCharacteristicTypes => {
                "Расширение формы клиентского приложения для плана видов характеристик"
            }
            MdoType::BusinessProcess => {
                "Расширение формы клиентского приложения для бизнес-процесса"
            }
            MdoType::Task => "Расширение формы клиентского приложения для задачи",
            // An external data processor's or report's form is extended exactly as
            // the configuration's own: the platform lists no separate extension.
            MdoType::DataProcessor | MdoType::ExternalDataProcessor => {
                "Расширение формы клиентского приложения для обработки"
            }
            MdoType::Report | MdoType::ExternalReport => {
                "Расширение формы клиентского приложения для отчета"
            }
            MdoType::Constant => "Расширение формы клиентского приложения для констант",
            mdo_type if mdo_type.is_register() => {
                "Расширение формы клиентского приложения для набора записей"
            }
            _ => "Расширение формы клиентского приложения для объектов",
        });
    }
    match attr_type {
        AttributeType::InformationRegisterRecordManager { .. } => {
            Some("Расширение формы клиентского приложения для записи регистра сведений")
        }
        AttributeType::Platform(PlatformValueType::ConstantsSet) => {
            Some("Расширение формы клиентского приложения для констант")
        }
        AttributeType::Platform(PlatformValueType::DynamicList) => {
            Some("Расширение формы клиентского приложения для динамического списка")
        }
        AttributeType::Platform(PlatformValueType::SettingsComposer) => {
            Some("Расширение формы клиентского приложения для компоновщика настроек")
        }
        _ => None,
    }
}

/// A property of the managed form the module belongs to, read without a receiver.
pub(crate) fn resolve_form_self_property(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    name: &Name,
) -> Option<PlatformPropertyResolution> {
    let form = own_managed_form(db, resolver)?;
    managed_form_self_types(&form)
        .into_iter()
        .find_map(|type_name| lookup_platform_property_by_type(db, type_name, name))
}

/// A property the main attribute's extension adds to the module's managed form. The form's
/// own properties belong to the platform type of `ЭтотОбъект` and are looked up on it.
///
/// Only the extension proven by the main attribute is consulted: an opaque main attribute
/// widens to every extension only to prove a bare name absent, never to assign a concrete
/// type or read-only verdict to `ЭтотОбъект.<Поле>`.
pub(crate) fn form_extension_property(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    name: &Name,
) -> Option<FieldInfo> {
    if is_form_self_property_name(name.as_str()) {
        return None;
    }
    let form = own_managed_form(db, resolver)?;
    let extension = managed_form_extension_type_name(&form.main_attribute()?.attr_type)?;
    let property = lookup_platform_property_by_type(db, extension, name)?;
    Some(FieldInfo {
        name: name.clone(),
        name_en: None,
        ty: property.return_ty,
        value_ty: None,
        is_readonly: property.is_readonly,
        origin: FieldOrigin::PlatformProperty { env: property.env },
    })
}

fn own_managed_form(db: &dyn HirDatabase, resolver: &Resolver) -> Option<std::sync::Arc<Form>> {
    let metadata = db.module_metadata(resolver.module_id()?);
    if metadata.module_type != ModuleType::FormModule {
        return None;
    }
    metadata.form.clone().filter(|form| form.is_managed())
}

pub fn is_form_self_property_name(name: &str) -> bool {
    PlatformDataInner::instance().get_property(FORM_TYPE_NAME, name).is_some()
}

/// The object `(mdo_type, name)` held by an ordinary form's typed main attribute, when
/// known. Without a typed main attribute of an object-bearing metadata kind, nothing is
/// guessed from the form's path.
pub(crate) fn ordinary_form_owner(form: &Form) -> Option<(MdoType, Name)> {
    if !form.is_ordinary() {
        return None;
    }
    match form.main_attribute() {
        Some(bsl_metadata::FormAttribute {
            attr_type: AttributeType::Ref { mdo_type, name },
            ..
        }) if hir_def::ty::MetadataKind::object_kind_for(*mdo_type).is_some() => {
            Some((*mdo_type, Name::new(name)))
        }
        _ => None,
    }
}

/// What an ordinary form's read-only implicit surface holds when it is not an object:
/// a platform list (`<Вид>Список.<Имя>`), a register's record set / record manager, or
/// only the form's own sidecar surface (`OwnOnly`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OrdinaryFormReadMain {
    /// A platform list (`СправочникСписок.<Имя>`): the properties the catalog files
    /// under the list type's English head (`CatalogList`). The attributes of the
    /// listed object are NOT in the surface: a list is not an object.
    List { english_head: &'static str },
    /// A register's record set or record manager: its fields come from the same
    /// field lookup an object module uses.
    Register { kind: hir_def::ty::MetadataKind, name: Name },
    /// The sidecar was read, but its main attribute adds no object/list/register
    /// surface here (no main attribute, a scalar value, or an unread/unclassified main
    /// type). Own attributes and ordinary form platform properties still resolve;
    /// `main_surface_complete` is `true` only when the sidecar proves the main attribute
    /// cannot contribute additional bare fields.
    OwnOnly { main_surface_complete: bool },
}

/// Scalar main-attribute types expose no implicit properties onto an ordinary form's
/// bare-name surface.
fn ordinary_main_attribute_has_no_bare_properties(attr_type: &AttributeType) -> bool {
    matches!(
        attr_type,
        AttributeType::String { .. }
            | AttributeType::Number { .. }
            | AttributeType::Boolean
            | AttributeType::Date
            | AttributeType::DateTime
            | AttributeType::Uuid
            | AttributeType::ValueStorage
    )
}

/// The non-object read surface of an ordinary form (platform list, register record set
/// or record manager, or sidecar-only own surface), when its sidecar was read.
pub(crate) fn ordinary_form_read_main(form: &Form) -> Option<OrdinaryFormReadMain> {
    if !form.is_ordinary() || ordinary_form_owner(form).is_some() {
        return None;
    }
    match form.main_attribute() {
        Some(bsl_metadata::FormAttribute {
            attr_type: AttributeType::Ref { mdo_type, name },
            ..
        }) => {
            if let Some(kind) = hir_def::ty::MetadataKind::record_set_kind_for(*mdo_type) {
                return Some(OrdinaryFormReadMain::Register { kind, name: Name::new(name) });
            }
        }
        Some(bsl_metadata::FormAttribute {
            attr_type: AttributeType::InformationRegisterRecordManager { name },
            ..
        }) => {
            return Some(OrdinaryFormReadMain::Register {
                kind: hir_def::ty::MetadataKind::InformationRegisterRecordManager,
                name: Name::new(name),
            });
        }
        Some(bsl_metadata::FormAttribute {
            attr_type: AttributeType::PlatformNamed(named),
            ..
        }) => {
            if let Some((_, english_head)) = named
                .split_once('.')
                .and_then(|(head, _)| PlatformDataInner::instance().platform_list_heads(head))
            {
                return Some(OrdinaryFormReadMain::List { english_head });
            }
        }
        _ => {}
    }
    if !form.ordinary_dialog_known() {
        return None;
    }
    let main_surface_complete = form.ordinary_main_attribute_known()
        && form
            .main_attribute()
            .is_none_or(|attr| ordinary_main_attribute_has_no_bare_properties(&attr.attr_type));
    Some(OrdinaryFormReadMain::OwnOnly { main_surface_complete })
}

/// Whether `name` is a property the platform catalog lists for any of the ordinary
/// form's self types (`Форма` and its extensions).
pub(crate) fn is_ordinary_form_platform_property(name: &str) -> bool {
    let data = PlatformDataInner::instance();
    std::iter::once(ORDINARY_FORM_TYPE_NAME)
        .chain(ORDINARY_FORM_EXTENSION_TYPE_NAMES.iter().copied())
        .any(|ty| data.get_property(ty, name).is_some())
}

/// Whether a bare value name in an ordinary form module belongs to the owner/platform
/// surface beyond the form's own attributes (handled by `form_attr::resolve_form_attribute`):
/// - for an object main attribute: an attribute, tabular section, standard attribute,
///   platform property, or exported variable of the object (via `field_lookup::lookup_field`),
///   or a platform property of the ordinary form types;
/// - for a platform list main attribute: a platform property of the ordinary form types
///   or of the list type itself (never the listed object's attributes);
/// - for a register record-set or record-manager main attribute: a platform property of
///   the ordinary form types or a field of the register (via `field_lookup::lookup_field`);
/// - for any other ordinary form whose sidecar was read (`OwnOnly`): a platform property
///   of the ordinary form types.
pub(crate) fn ordinary_form_surface_owns_name(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    name: &Name,
) -> bool {
    let Some(module_id) = resolver.module_id() else { return false };
    let metadata = db.module_metadata(module_id);
    if metadata.module_type != ModuleType::FormModule {
        return false;
    }
    let Some(form) = metadata.form.as_deref() else { return false };
    if let Some((mdo_type, owner_name)) = ordinary_form_owner(form) {
        if let Some(kind) = hir_def::ty::MetadataKind::object_kind_for(mdo_type) {
            let obj_resolver = crate::object_resolver::DbObjectResolver::new(db, module_id.file_id);
            let receiver =
                db.metadata_ref(kind, owner_name.as_str().to_string(), &FixedConfigCtx::ROOT);
            if crate::field_lookup::lookup_field(db, &obj_resolver, receiver, name).is_some() {
                return true;
            }
        }
        return is_ordinary_form_platform_property(name.as_str());
    }
    let Some(main) = ordinary_form_read_main(form) else { return false };
    if is_ordinary_form_platform_property(name.as_str()) {
        return true;
    }
    match main {
        OrdinaryFormReadMain::OwnOnly { .. } => false,
        OrdinaryFormReadMain::List { english_head } => PlatformDataInner::instance()
            .find_prefixed_property(english_head, name.as_str())
            .is_some(),
        OrdinaryFormReadMain::Register { kind, name: register } => {
            let obj_resolver = crate::object_resolver::DbObjectResolver::new(db, module_id.file_id);
            let receiver =
                db.metadata_ref(kind, register.as_str().to_string(), &FixedConfigCtx::ROOT);
            crate::field_lookup::lookup_field(db, &obj_resolver, receiver, name).is_some()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bsl_metadata::{FormAttribute, FormType};
    use uuid::Uuid;

    fn form_with_main_type(attr_type: AttributeType) -> Form {
        let mut form = Form::new("Форма".to_string(), FormType::Managed, Uuid::nil());
        form.attributes.push(FormAttribute {
            name: "Объект".to_string(),
            attr_type,
            is_main: true,
            is_object: true,
            columns: vec![],
            additional_columns: vec![],
        });
        form
    }

    #[test]
    fn managed_form_platform_types_follow_main_attribute() {
        let document =
            form_with_main_type(AttributeType::AnyObjectRef { mdo_type: MdoType::Document });
        assert_eq!(
            managed_form_platform_type_names(&document).collect::<Vec<_>>(),
            [FORM_TYPE_NAME, "Расширение формы клиентского приложения для документа"]
        );

        let report = form_with_main_type(AttributeType::AnyObjectRef { mdo_type: MdoType::Report });
        assert_eq!(
            managed_form_platform_type_names(&report).collect::<Vec<_>>(),
            [FORM_TYPE_NAME, "Расширение формы клиентского приложения для отчета"]
        );

        let list = form_with_main_type(AttributeType::Platform(PlatformValueType::DynamicList));
        assert_eq!(
            managed_form_platform_type_names(&list).collect::<Vec<_>>(),
            [FORM_TYPE_NAME, "Расширение формы клиентского приложения для динамического списка"]
        );
    }

    /// The union stands in for an unread main attribute only while it holds every
    /// extension the catalog knows; a new platform extension must join it.
    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn the_extension_union_is_the_catalog_extension_set() {
        let data = PlatformDataInner::instance();
        let mut catalog: Vec<String> = data
            .all_types()
            .iter()
            .map(|ty| ty.name.to_string())
            .filter(|name| name.starts_with("Расширение формы клиентского приложения"))
            .collect();
        catalog.sort();
        let mut listed: Vec<String> =
            MANAGED_FORM_EXTENSION_TYPE_NAMES.iter().map(|name| name.to_string()).collect();
        listed.sort();
        assert_eq!(listed, catalog);
    }

    /// The ordinary-form list must stay equal to what the catalog carries: the form
    /// type itself, and every `Расширение формы ...` that is not a managed
    /// (`клиентского приложения`) or a form-item extension.
    #[test]
    fn the_ordinary_form_types_are_the_catalog_ones() {
        let data = PlatformDataInner::instance();
        let names: Vec<String> = data.all_types().iter().map(|ty| ty.name.to_string()).collect();
        assert!(
            names.iter().any(|name| name == ORDINARY_FORM_TYPE_NAME),
            "the catalog has no ordinary form type {ORDINARY_FORM_TYPE_NAME:?}"
        );
        let mut catalog: Vec<String> = names
            .into_iter()
            .filter(|name| {
                name.starts_with("Расширение формы ")
                    && !name.contains("клиентского приложения")
                    && !name.contains("тестируем")
            })
            .collect();
        catalog.sort();
        let mut listed: Vec<String> =
            ORDINARY_FORM_EXTENSION_TYPE_NAMES.iter().map(|name| name.to_string()).collect();
        listed.sort();
        assert_eq!(listed, catalog);
        assert!(data.get_method(ORDINARY_FORM_TYPE_NAME, "Закрыть").is_some());
        assert_eq!(ordinary_form_self_types().len(), 1 + ORDINARY_FORM_EXTENSION_TYPE_NAMES.len());
    }

    #[test]
    fn an_unread_main_attribute_widens_to_every_extension() {
        let record = form_with_main_type(AttributeType::UnknownNamed(
            "cfg:InformationRegisterRecordManager.Курсы".to_string(),
        ));
        let types = managed_form_self_types(&record);
        assert!(
            types.contains(&"Расширение формы клиентского приложения для записи регистра сведений")
        );
        assert_eq!(types.len(), 1 + MANAGED_FORM_EXTENSION_TYPE_NAMES.len());

        let scalar = form_with_main_type(AttributeType::String { length: None });
        assert_eq!(managed_form_self_types(&scalar), [FORM_TYPE_NAME]);

        let external =
            form_with_main_type(AttributeType::AnyObjectRef { mdo_type: MdoType::ExternalReport });
        assert_eq!(
            managed_form_self_types(&external),
            [FORM_TYPE_NAME, "Расширение формы клиентского приложения для отчета"]
        );
    }

    #[test]
    fn a_record_form_gets_the_record_extension_alone() {
        let record = form_with_main_type(AttributeType::InformationRegisterRecordManager {
            name: "Курсы".to_string(),
        });
        assert_eq!(
            managed_form_self_types(&record),
            [
                FORM_TYPE_NAME,
                "Расширение формы клиентского приложения для записи регистра сведений"
            ]
        );

        let record_set = form_with_main_type(AttributeType::Ref {
            mdo_type: MdoType::InformationRegister,
            name: "Курсы".to_string(),
        });
        assert_eq!(
            managed_form_self_types(&record_set),
            [FORM_TYPE_NAME, "Расширение формы клиентского приложения для набора записей"]
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn is_form_self_property_name_recognizes_known_russian_props() {
        for name in &["Элементы", "Команды", "Параметры", "ТекущийЭлемент", "Заголовок"]
        {
            assert!(
                is_form_self_property_name(name),
                "expected {name:?} to be a form-self property"
            );
        }
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn is_form_self_property_name_is_bilingual() {
        for name in &["Items", "Commands", "Title"] {
            assert!(is_form_self_property_name(name), "expected English alias {name:?} to resolve");
        }
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn is_form_self_property_name_is_case_insensitive() {
        assert!(is_form_self_property_name("элементы"));
        assert!(is_form_self_property_name("ЭЛЕМЕНТЫ"));
    }

    #[test]
    fn is_form_self_property_name_rejects_non_members() {
        assert!(!is_form_self_property_name("ЭтоТочноНеСвойствоФормы12345"));
    }

    #[test]
    fn no_form_property_collides_with_mdo_plural() {
        let data = PlatformDataInner::instance();
        for prop in data.get_type_properties(FORM_TYPE_NAME) {
            assert!(
                bsl_metadata::MdoType::from_plural(&prop.name).is_none(),
                "form property {:?} collides with an MdoType plural — cascade order \
                 in infer_path_name must be revisited",
                prop.name
            );
            assert!(
                bsl_metadata::MdoType::from_plural(&prop.english_name).is_none(),
                "English form property {:?} collides with an MdoType plural — cascade \
                 order in infer_path_name must be revisited",
                prop.english_name
            );
        }
    }

    #[test]
    fn a_characteristic_value_main_attribute_gets_the_chart_extension_like_a_chart_reference() {
        let by_reference = form_with_main_type(AttributeType::Ref {
            mdo_type: MdoType::ChartOfCharacteristicTypes,
            name: "Виды".to_string(),
        });
        let by_value = form_with_main_type(AttributeType::CharacteristicValue {
            name: "Виды".to_string(),
        });
        let expected = [
            FORM_TYPE_NAME,
            "Расширение формы клиентского приложения для плана видов характеристик",
        ];
        assert_eq!(managed_form_self_types(&by_reference), expected);
        assert_eq!(managed_form_self_types(&by_value), expected);
    }
}
