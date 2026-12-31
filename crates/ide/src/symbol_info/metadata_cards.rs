//! Metadata object, register, and attribute cards for `symbol_info`, plus locale-aware
//! platform/metadata type formatting.

use bsl_metadata::{AttributeType, MdoType};
use hir::{kernel_type_label, root_metadata_ref_type, HirDatabase};
use ide_db::base_db::Locale;
use ide_db::RootDatabaseImpl;

use super::{
    name_eq, SymbolContainer, SymbolInfoCard, SymbolInfoRequest, SymbolMember, SymbolTypeVariant,
};

fn format_attr_type(db: &dyn HirDatabase, attr_type: &AttributeType, locale: Locale) -> String {
    match attr_type {
        AttributeType::Composite { types } if !types.is_empty() => {
            types.iter().map(|ty| format_attr_type(db, ty, locale)).collect::<Vec<_>>().join(" | ")
        }
        AttributeType::PlatformNamed(name) if locale == Locale::En => {
            translate_type_name_to_en(db, name)
        }
        other => other.format_for_locale(locale == Locale::En),
    }
}

pub(super) fn static_metadata_member(
    db: &RootDatabaseImpl,
    name: impl Into<String>,
    kind: impl Into<String>,
    member_kind: &'static str,
    attr_type: &AttributeType,
    locale: Locale,
) -> SymbolMember {
    let mut member = SymbolMember::metadata(
        name,
        kind,
        member_kind,
        Some(format_attr_type(db, attr_type, locale)),
    );
    member.type_variants = static_type_variants(db, attr_type, locale);
    member
}

pub(super) fn static_type_variants(
    db: &RootDatabaseImpl,
    attr_type: &AttributeType,
    locale: Locale,
) -> Vec<SymbolTypeVariant> {
    if let AttributeType::Composite { types } = attr_type {
        return types.iter().flat_map(|ty| static_type_variants(db, ty, locale)).collect();
    }

    let technical_name = match attr_type {
        AttributeType::String { .. } => Some("Строка".to_string()),
        AttributeType::Number { .. } => Some("Число".to_string()),
        AttributeType::Boolean => Some("Булево".to_string()),
        AttributeType::Date | AttributeType::DateTime => Some("Дата".to_string()),
        AttributeType::Ref { mdo_type, name } => root_metadata_ref_type(db, *mdo_type, name)
            .map(|type_id| kernel_type_label(db, type_id, Locale::Ru, false)),
        AttributeType::CharacteristicValue { name } => {
            root_metadata_ref_type(db, MdoType::ChartOfCharacteristicTypes, name)
                .map(|type_id| kernel_type_label(db, type_id, Locale::Ru, false))
        }
        AttributeType::InformationRegisterRecordManager { .. } => Some(attr_type.to_string()),
        AttributeType::AnyRef => Some("ЛюбаяСсылка".to_string()),
        AttributeType::Uuid => Some("УникальныйИдентификатор".to_string()),
        AttributeType::ValueStorage => Some("ХранилищеЗначения".to_string()),
        AttributeType::DefinedType { name } => Some(format!("ОпределяемыйТип.{name}")),
        AttributeType::Platform(kind) => Some(kind.russian_name().to_string()),
        AttributeType::PlatformNamed(name) if !name.is_empty() => Some(name.clone()),
        AttributeType::AnyObjectRef { .. }
        | AttributeType::PlatformNamed(_)
        | AttributeType::UnknownNamed(_)
        | AttributeType::Unknown
        | AttributeType::Composite { .. } => None,
    };
    let resolution = if technical_name.is_some() { "static" } else { "unresolved" };
    vec![SymbolTypeVariant {
        presentation: format_attr_type(db, attr_type, locale),
        technical_name,
        resolution,
        reason: (resolution == "unresolved").then(|| "static_type_unresolved".to_string()),
    }]
}

pub(super) fn object_card(
    db: &RootDatabaseImpl,
    symbol: &str,
    mdo_type: MdoType,
    name: &str,
    req: &SymbolInfoRequest,
) -> Option<SymbolInfoCard> {
    if mdo_type.is_register() {
        return register_card(db, symbol, mdo_type, name, req.locale);
    }
    let obj = db.resolve_metadata_object_across_roots(mdo_type, name)?;
    let mut card = SymbolInfoCard::empty(symbol.to_string(), "metadata object");
    card.container = Some(SymbolContainer {
        kind: mdo_type.russian_name().to_string(),
        name: obj.name.clone(),
        context: None,
    });
    let mut members = Vec::new();
    for attr in &obj.attributes {
        members.push(static_metadata_member(
            db,
            attr.name.clone(),
            "Реквизит",
            "attribute",
            &attr.attr_type,
            req.locale,
        ));
    }
    for ts in &obj.tabular_sections {
        members.push(SymbolMember::metadata(ts.name(), "ТабличнаяЧасть", "tabular_section", None));
    }
    if mdo_type == MdoType::Constant {
        let constant_ty = register_member_type(db, obj.constant_type.as_ref(), "", req.locale);
        card.return_type = constant_ty.clone();
        card.signature = Some(match constant_ty {
            Some(ty) => format!("{}.{}: {ty}", mdo_type.russian_name(), obj.name),
            None => format!("{}.{}", mdo_type.russian_name(), obj.name),
        });
    } else {
        card.signature = Some(format!(
            "{}.{} — {} реквизит(ов), {} табличн. част(и)",
            mdo_type.russian_name(),
            obj.name,
            obj.attributes.len(),
            obj.tabular_sections.len()
        ));
    }
    card.members = members;
    Some(card)
}

fn register_card(
    db: &RootDatabaseImpl,
    symbol: &str,
    mdo_type: MdoType,
    name: &str,
    locale: Locale,
) -> Option<SymbolInfoCard> {
    let reg = db.resolve_register_across_roots(mdo_type, name)?;
    let mut card = SymbolInfoCard::empty(symbol.to_string(), "metadata object");
    card.container = Some(SymbolContainer {
        kind: mdo_type.russian_name().to_string(),
        name: reg.name().to_string(),
        context: None,
    });
    let mut members = Vec::new();
    for d in reg.dimensions() {
        members.push(register_symbol_member(
            db,
            d.name(),
            "Измерение",
            d.attr_type(),
            d.type_str(),
            locale,
        ));
    }
    for r in reg.resources() {
        members.push(register_symbol_member(
            db,
            r.name(),
            "Ресурс",
            r.attr_type(),
            r.type_str(),
            locale,
        ));
    }
    for a in reg.attributes() {
        members.push(register_symbol_member(
            db,
            a.name(),
            "Реквизит",
            a.attr_type(),
            a.type_str(),
            locale,
        ));
    }
    card.signature = Some(format!(
        "{}.{} — {} измерен., {} ресурс., {} реквизит.",
        mdo_type.russian_name(),
        reg.name(),
        reg.dimensions().len(),
        reg.resources().len(),
        reg.attributes().len()
    ));
    card.members = members;
    Some(card)
}

fn register_member_card(
    db: &RootDatabaseImpl,
    symbol: &str,
    mdo_type: MdoType,
    object: &str,
    member: &str,
    locale: Locale,
) -> Option<SymbolInfoCard> {
    let reg = db.resolve_register_across_roots(mdo_type, object)?;
    let found =
        reg.dimensions()
            .iter()
            .find(|d| name_eq(d.name(), member))
            .map(|d| ("Измерение", register_member_type(db, d.attr_type(), d.type_str(), locale)))
            .or_else(|| {
                reg.resources().iter().find(|r| name_eq(r.name(), member)).map(|r| {
                    ("Ресурс", register_member_type(db, r.attr_type(), r.type_str(), locale))
                })
            })
            .or_else(|| {
                reg.attributes().iter().find(|a| name_eq(a.name(), member)).map(|a| {
                    ("Реквизит", register_member_type(db, a.attr_type(), a.type_str(), locale))
                })
            })?;
    let mut card = SymbolInfoCard::empty(symbol.to_string(), "attribute");
    card.return_type = found.1;
    card.container = Some(SymbolContainer {
        kind: format!("{} ({})", mdo_type.russian_name(), found.0),
        name: reg.name().to_string(),
        context: None,
    });
    Some(card)
}

pub(super) fn register_member_type(
    db: &dyn HirDatabase,
    attr_type: Option<&bsl_metadata::AttributeType>,
    type_str: &str,
    locale: Locale,
) -> Option<String> {
    match attr_type {
        Some(ty) => Some(format_attr_type(db, ty, locale)),
        None => (!type_str.is_empty()).then(|| type_str.to_string()),
    }
}

fn register_symbol_member(
    db: &RootDatabaseImpl,
    name: &str,
    kind: &str,
    attr_type: Option<&AttributeType>,
    type_str: &str,
    locale: Locale,
) -> SymbolMember {
    attr_type.map_or_else(
        || {
            SymbolMember::metadata(
                name,
                kind,
                "attribute",
                register_member_type(db, None, type_str, locale),
            )
        },
        |attr_type| static_metadata_member(db, name, kind, "attribute", attr_type, locale),
    )
}

pub(super) fn attribute_card(
    db: &RootDatabaseImpl,
    symbol: &str,
    mdo_type: MdoType,
    object: &str,
    member: &str,
    locale: Locale,
) -> Option<SymbolInfoCard> {
    if mdo_type.is_register() {
        return register_member_card(db, symbol, mdo_type, object, member, locale);
    }
    let obj = db.resolve_metadata_object_across_roots(mdo_type, object)?;

    if let Some(attr) = obj.attributes.iter().find(|a| name_eq(&a.name, member)) {
        let mut card = SymbolInfoCard::empty(symbol.to_string(), "attribute");
        card.return_type = Some(format_attr_type(db, &attr.attr_type, locale));
        card.container = Some(SymbolContainer {
            kind: mdo_type.russian_name().to_string(),
            name: obj.name.clone(),
            context: None,
        });
        return Some(card);
    }

    for ts in &obj.tabular_sections {
        if name_eq(ts.name(), member) {
            let mut card = SymbolInfoCard::empty(symbol.to_string(), "tabular section");
            card.container = Some(SymbolContainer {
                kind: mdo_type.russian_name().to_string(),
                name: obj.name.clone(),
                context: None,
            });
            card.members = ts
                .attributes()
                .iter()
                .map(|a| {
                    static_metadata_member(
                        db,
                        a.name(),
                        "Реквизит",
                        "attribute",
                        a.attr_type(),
                        locale,
                    )
                })
                .collect();
            return Some(card);
        }
    }

    None
}

fn translate_type_name_to_en(db: &dyn HirDatabase, raw: &str) -> String {
    let translate_part = |part: &str| -> String {
        let trimmed = part.trim();
        match trimmed.to_lowercase().as_str() {
            "число" => "Number".to_string(),
            "строка" => "String".to_string(),
            "булево" => "Boolean".to_string(),
            "дата" => "Date".to_string(),
            "неопределено" => "Undefined".to_string(),
            "произвольный" => "Arbitrary".to_string(),
            "null" => "Null".to_string(),
            "тип" => "Type".to_string(),
            "двоичныеданные" => "BinaryData".to_string(),
            "уникальныйидентификатор" => "UUID".to_string(),
            _ => db
                .platform_data()
                .get_type(trimmed)
                .filter(|pt| !pt.english_name.is_empty())
                .map(|pt| pt.english_name.to_string())
                .unwrap_or_else(|| trimmed.to_string()),
        }
    };
    raw.split(',').map(translate_part).collect::<Vec<_>>().join(", ")
}

pub(super) fn join_type_refs(
    db: &dyn HirDatabase,
    returns: &[symbol_info::TypeRef],
    locale: Locale,
) -> String {
    returns
        .iter()
        .map(|t| match locale {
            Locale::Ru => t.russian.to_string(),
            Locale::En => t
                .english
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| translate_type_name_to_en(db, t.russian.as_str())),
        })
        .collect::<Vec<_>>()
        .join(" | ")
}
