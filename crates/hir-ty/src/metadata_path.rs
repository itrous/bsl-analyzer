//! Metadata named by a string argument of a platform function.
//!
//! `Тип("СправочникСсылка.Товары")`, `ПредопределенноеЗначение("Перечисление.Цвета.Красный")`
//! and `ОткрытьФорму("Справочник.Товары.ФормаСписка")` name metadata by value. The
//! platform's extended module check resolves such a literal against the configuration
//! and reports a miss as «Возможно ошибочный параметр»; the call itself fails at run
//! time. The spelling written as code (`Справочники.Товары`, `Перечисления.Цвета.Красный`)
//! is judged by the manager lookup — this module asks the same questions of the string.
//!
//! Only what the configuration model answers exhaustively is judged: the object (for
//! every path), and the predefined value of an enum, a catalog or a chart. A form name
//! is never judged — the model does not list an object's forms, and the standard ones
//! (`ФормаСписка`, `ФормаВыбора`, …) exist without being declared.
//!
//! A type name is judged the same way where the constructor `Новый ОписаниеТипов` takes
//! it: a comma-separated list, each name checked on its own. One more miss is common to
//! `Тип` and `ОписаниеТипов`: the bare kind prefix (`ДокументСсылка`, `ЛюбаяСсылка`) —
//! a type set of the form XML (`cfg:DocumentRef`), but not a type. `Тип("ДокументСсылка")`
//! fails with «Тип не определен», `Новый ОписаниеТипов("ДокументСсылка")` with
//! «Недопустимое значение параметра» (8.3.17 and 8.3.27, server and thin client).

use std::str::FromStr;

use bsl_metadata::MdoType;
use stdx::case::CaseExt;

use crate::object_resolver::ObjectResolver;

/// A platform function whose string argument carries a deterministic metadata path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataPathFunction {
    /// `Тип` / `Type`: a type name, `<Вид><Фасет>.<Имя>`.
    Type,
    /// `ПредопределенноеЗначение` / `PredefinedValue`: `<Вид>.<Имя>.<Значение>`.
    PredefinedValue,
    /// `ОткрытьФорму`, `ОткрытьФормуМодально`, `ПолучитьФорму`: `<Вид>.<Имя>.<Форма…>`.
    Form,
    /// A string argument of the constructor `Новый ОписаниеТипов`: type names separated
    /// by commas. Not a global function, so [`Self::of`] never yields it.
    TypeDescription,
    /// `ПерейтиПоНавигационнойСсылке` / `GotoURL`: `e1cib/<section>/<Вид>.<Имя>…`.
    NavigationLink,
}

impl MetadataPathFunction {
    pub fn of(name: &str) -> Option<Self> {
        match name.fold_lower().as_str() {
            "тип" | "type" => Some(Self::Type),
            "предопределенноезначение" | "predefinedvalue" => {
                Some(Self::PredefinedValue)
            }
            "открытьформу"
            | "openform"
            | "открытьформумодально"
            | "openformmodal"
            | "получитьформу"
            | "getform" => Some(Self::Form),
            "перейтипонавигационнойссылке" | "gotourl" => {
                Some(Self::NavigationLink)
            }
            _ => None,
        }
    }
}

/// The part of a metadata path the configuration does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MissingMetadata {
    /// No object of this kind and name.
    Object { kind: MdoType, name: String },
    /// The object exists and lists its predefined values, but not this one.
    PredefinedValue { kind: MdoType, owner: String, value: String },
    /// A type name that is only a kind prefix (`ДокументСсылка`, `CatalogRef`) or
    /// `ЛюбаяСсылка`: a set of types, where one type is required.
    TypeSet { name: String },
}

/// What `text`, the literal argument of `function`, names that the configuration does
/// not have — one entry per missing part; a type list of `ОписаниеТипов` may miss
/// several. Empty when the path is fine or is not one this check can judge: another
/// shape, a kind outside the configuration (external processors and reports), a part
/// the model does not list.
pub(crate) fn missing_metadata(
    function: MetadataPathFunction,
    text: &str,
    resolver: &dyn ObjectResolver,
) -> Vec<MissingMetadata> {
    match function {
        // The platform trims the names and skips an empty one between commas; a
        // trailing comma or a blank string is accepted by one version and rejected by
        // another, so an empty name is not judged.
        MetadataPathFunction::TypeDescription => {
            let mut missing = Vec::new();
            for name in text.split(',').map(str::trim).filter(|name| !name.is_empty()) {
                if let Some(miss) = missing_type(name, resolver) {
                    if !missing.contains(&miss) {
                        missing.push(miss);
                    }
                }
            }
            missing
        }
        MetadataPathFunction::Type => missing_type(text, resolver).into_iter().collect(),
        MetadataPathFunction::Form | MetadataPathFunction::PredefinedValue => {
            missing_object_path(function, text, resolver).into_iter().collect()
        }
        MetadataPathFunction::NavigationLink => Vec::new(),
    }
}

/// A type name `<Вид><Фасет>.<Имя>`, or a bare `<Вид><Фасет>` that names a type set.
fn missing_type(text: &str, resolver: &dyn ObjectResolver) -> Option<MissingMetadata> {
    let segments: Vec<&str> = text.trim().split('.').collect();
    if !segments.iter().all(|segment| crate::lower::type_string::is_identifier_shaped(segment)) {
        return None;
    }
    match segments[..] {
        [name] => type_set(name),
        [prefix, name] => {
            let kind = crate::lower::metadata_kind_from_prefix(&kind_spelling(prefix))?;
            let mdo = crate::field_enum::mdo_type_for_kind(kind)
                .or_else(|| crate::field_enum::register_parent_for_kind(kind))
                .filter(|mdo| is_configuration_kind(*mdo))?;
            object_missing(resolver, mdo, name)
        }
        _ => None,
    }
}

/// A kind prefix written without the object name. `ОтчетОбъект` / `ReportObject` is the
/// exception: a type of its own on the server (`Тип("ОтчетОбъект")` and
/// `Новый ОписаниеТипов("ОтчетОбъект")` succeed there and fail on the client), so it is
/// not judged. Only the «е» spelling is exempt: the platform does not read «ё» as «е»
/// in a bare name (`ОтчётОбъект` fails where `ОтчетОбъект` succeeds), so any other kind
/// spelled with «ё» fails all the same.
fn type_set(name: &str) -> Option<MissingMetadata> {
    let folded = name.fold_lower();
    let is_set = matches!(folded.as_str(), "любаяссылка" | "anyref")
        || (crate::lower::metadata_kind_from_prefix(&kind_spelling(name)).is_some()
            && !matches!(folded.as_str(), "отчетобъект" | "reportobject"));
    is_set.then(|| MissingMetadata::TypeSet { name: name.to_string() })
}

/// A path `<Вид>.<Имя>…` of [`MetadataPathFunction::Form`] or
/// [`MetadataPathFunction::PredefinedValue`].
fn missing_object_path(
    function: MetadataPathFunction,
    text: &str,
    resolver: &dyn ObjectResolver,
) -> Option<MissingMetadata> {
    let segments: Vec<&str> = text.trim().split('.').collect();
    if !segments.iter().all(|segment| crate::lower::type_string::is_identifier_shaped(segment)) {
        return None;
    }
    match function {
        MetadataPathFunction::Type
        | MetadataPathFunction::TypeDescription
        | MetadataPathFunction::NavigationLink => None,
        MetadataPathFunction::Form => {
            let (mdo, name) = configuration_object(&segments)?;
            object_missing(resolver, mdo, name)
        }
        MetadataPathFunction::PredefinedValue => {
            let (mdo, name) = configuration_object(&segments)?;
            if let Some(missing) = object_missing(resolver, mdo, name) {
                return Some(missing);
            }
            let [_, _, value] = segments[..] else {
                return None;
            };
            predefined_value_missing(resolver, mdo, name, value)
        }
    }
}

/// A kind name with «ё» read as «е» (`Отчёт`, `РегистрРасчёта`, `ПланСчётов`), the
/// way the platform takes it; the kind tables list the «е» spelling.
fn kind_spelling(kind: &str) -> String {
    kind.replace(['ё', 'Ё'], "е")
}

/// `<Вид>.<Имя>…` of a kind the configuration holds by name.
fn configuration_object<'a>(segments: &[&'a str]) -> Option<(MdoType, &'a str)> {
    let [kind, name, ..] = segments[..] else {
        return None;
    };
    let mdo =
        MdoType::from_str(&kind_spelling(kind)).ok().filter(|mdo| is_configuration_kind(*mdo))?;
    Some((mdo, name))
}

/// The kinds a metadata path names a configuration object of. External processors and
/// reports are not in the configuration at all; the rest of [`MdoType`] is not named
/// by a path these functions take.
fn is_configuration_kind(mdo: MdoType) -> bool {
    matches!(
        mdo,
        MdoType::Catalog
            | MdoType::Document
            | MdoType::InformationRegister
            | MdoType::AccumulationRegister
            | MdoType::AccountingRegister
            | MdoType::CalculationRegister
            | MdoType::ChartOfCharacteristicTypes
            | MdoType::ChartOfAccounts
            | MdoType::ChartOfCalculationTypes
            | MdoType::BusinessProcess
            | MdoType::Task
            | MdoType::Enum
            | MdoType::ExchangePlan
            | MdoType::Constant
            | MdoType::DataProcessor
            | MdoType::Report
            | MdoType::Queue
            | MdoType::PaletteColor
    )
}

fn object_missing(
    resolver: &dyn ObjectResolver,
    kind: MdoType,
    name: &str,
) -> Option<MissingMetadata> {
    (!crate::manager_lookup::collection_member_exists(resolver, kind, name))
        .then(|| MissingMetadata::Object { kind, name: name.to_string() })
}

/// The same membership `Перечисления.Цвета.Красный` is judged by
/// ([`crate::manager_lookup::lookup_predefined`]) over the same closed set
/// ([`crate::manager_lookup::closed_member_owner`]), plus the empty reference every one
/// of these kinds has without declaring it.
fn predefined_value_missing(
    resolver: &dyn ObjectResolver,
    kind: MdoType,
    owner: &str,
    value: &str,
) -> Option<MissingMetadata> {
    if matches!(value.fold_lower().as_str(), "пустаяссылка" | "emptyref") {
        return None;
    }
    let mdo = crate::manager_lookup::closed_member_owner(resolver, kind, owner)?;
    let found = match kind {
        MdoType::Enum => mdo.find_enum_value(value).is_some(),
        _ => mdo.find_predefined_item(value).is_some(),
    };
    (!found).then(|| MissingMetadata::PredefinedValue {
        kind,
        owner: owner.to_string(),
        value: value.to_string(),
    })
}

/// One metadata object (and optional member) parsed from the unquoted string literal
/// argument of a deterministic platform call, with exact byte spans inside that text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StringMetadataRef {
    pub kind: MdoType,
    pub owner_name: String,
    pub owner_span: std::ops::Range<usize>,
    pub member: Option<(&'static str, String, std::ops::Range<usize>)>,
}

/// Extract deterministic metadata references and their exact byte ranges from the unquoted
/// string literal passed to `function`. Returns empty for any non-matching or malformed text.
pub fn parse_metadata_path_refs(
    function: MetadataPathFunction,
    text: &str,
) -> Vec<StringMetadataRef> {
    match function {
        MetadataPathFunction::Type => parse_type_ref(text, 0).into_iter().collect(),
        MetadataPathFunction::TypeDescription => {
            let mut refs = Vec::new();
            let mut offset = 0;
            for chunk in text.split(',') {
                if let Some(parsed) = parse_type_ref(chunk, offset) {
                    refs.push(parsed);
                }
                offset += chunk.len() + 1;
            }
            refs
        }
        MetadataPathFunction::PredefinedValue => parse_predefined_ref(text).into_iter().collect(),
        MetadataPathFunction::Form => parse_form_ref(text).into_iter().collect(),
        MetadataPathFunction::NavigationLink => {
            parse_navigation_link_ref(text).into_iter().collect()
        }
    }
}

fn trim_with_offset(slice: &str, base: usize) -> (&str, usize) {
    let trimmed_start = slice.trim_start();
    let leading = slice.len() - trimmed_start.len();
    (trimmed_start.trim_end(), base + leading)
}

fn split_dot_spans(slice: &str, base: usize) -> Vec<(&str, std::ops::Range<usize>)> {
    let mut out = Vec::new();
    let mut offset = base;
    for part in slice.split('.') {
        let end = offset + part.len();
        out.push((part, offset..end));
        offset = end + 1;
    }
    out
}

fn mdo_type_for_type_prefix(prefix: &str) -> Option<MdoType> {
    let spelled = kind_spelling(prefix);
    if let Some(kind) = crate::lower::metadata_kind_from_prefix(&spelled) {
        return crate::field_enum::mdo_type_for_kind(kind)
            .or_else(|| crate::field_enum::register_parent_for_kind(kind))
            .filter(|mdo| is_configuration_kind(*mdo));
    }
    let folded = spelled.fold_lower();
    const SUFFIXES: &[&str] = &[
        "наборзаписей",
        "менеджерзаписи",
        "менеджерзначения",
        "ключзаписи",
        "запись",
        "ссылка",
        "объект",
        "менеджер",
        "выборка",
        "список",
        "recordmanager",
        "valuemanager",
        "recordset",
        "recordkey",
        "selection",
        "manager",
        "object",
        "record",
        "list",
        "ref",
    ];
    for suffix in SUFFIXES {
        if let Some(stem) = folded.strip_suffix(suffix) {
            if let Ok(mdo) = MdoType::from_str(stem) {
                if is_configuration_kind(mdo) {
                    return Some(mdo);
                }
            }
        }
    }
    None
}

fn parse_type_ref(chunk: &str, base: usize) -> Option<StringMetadataRef> {
    let (trimmed, start) = trim_with_offset(chunk, base);
    let segments = split_dot_spans(trimmed, start);
    if !segments.iter().all(|(seg, _)| crate::lower::type_string::is_identifier_shaped(seg)) {
        return None;
    }
    let [(prefix, _), (name, name_span)] = segments.as_slice() else {
        return None;
    };
    let kind = mdo_type_for_type_prefix(prefix)?;
    Some(StringMetadataRef {
        kind,
        owner_name: (*name).to_string(),
        owner_span: name_span.clone(),
        member: None,
    })
}

fn parse_predefined_ref(text: &str) -> Option<StringMetadataRef> {
    let (trimmed, start) = trim_with_offset(text, 0);
    let segments = split_dot_spans(trimmed, start);
    if !segments.iter().all(|(seg, _)| crate::lower::type_string::is_identifier_shaped(seg)) {
        return None;
    }
    let [(kind_str, _), (name, name_span), rest @ ..] = segments.as_slice() else {
        return None;
    };
    let kind = MdoType::from_str(&kind_spelling(kind_str))
        .ok()
        .filter(|mdo| is_configuration_kind(*mdo))?;
    let member = match rest {
        [(value, value_span)]
            if kind == MdoType::Enum
                && !matches!(value.fold_lower().as_str(), "пустаяссылка" | "emptyref") =>
        {
            Some(("EnumValue", (*value).to_string(), value_span.clone()))
        }
        _ => None,
    };
    Some(StringMetadataRef {
        kind,
        owner_name: (*name).to_string(),
        owner_span: name_span.clone(),
        member,
    })
}

fn parse_form_ref(text: &str) -> Option<StringMetadataRef> {
    let (trimmed, start) = trim_with_offset(text, 0);
    let segments = split_dot_spans(trimmed, start);
    if !segments.iter().all(|(seg, _)| crate::lower::type_string::is_identifier_shaped(seg)) {
        return None;
    }
    let [(kind_str, _), (name, name_span), rest @ ..] = segments.as_slice() else {
        return None;
    };
    let kind = MdoType::from_str(&kind_spelling(kind_str))
        .ok()
        .filter(|mdo| is_configuration_kind(*mdo))?;
    let member = match rest {
        [(kw, _), (form_name, form_span), ..]
            if matches!(kw.fold_lower().as_str(), "форма" | "form") =>
        {
            Some(("Form", (*form_name).to_string(), form_span.clone()))
        }
        _ => None,
    };
    Some(StringMetadataRef {
        kind,
        owner_name: (*name).to_string(),
        owner_span: name_span.clone(),
        member,
    })
}

fn parse_navigation_link_ref(text: &str) -> Option<StringMetadataRef> {
    let (trimmed, start) = trim_with_offset(text, 0);
    let without_query = trimmed.split(['?', '#']).next()?;
    let lower_ascii_prefix = without_query.get(..6)?;
    if !lower_ascii_prefix.eq_ignore_ascii_case("e1cib/") {
        return None;
    }
    let after_scheme = &without_query[6..];
    let (section, tail) = after_scheme.split_once('/')?;
    if !matches!(section.to_ascii_lowercase().as_str(), "app" | "list" | "data" | "command") {
        return None;
    }
    let tail_start = start + 6 + section.len() + 1;
    let segments = split_dot_spans(tail, tail_start);
    if !segments.iter().all(|(seg, _)| crate::lower::type_string::is_identifier_shaped(seg)) {
        return None;
    }
    let [(kind_str, _), (name, name_span), ..] = segments.as_slice() else {
        return None;
    };
    let kind = MdoType::from_str(&kind_spelling(kind_str))
        .ok()
        .filter(|mdo| is_configuration_kind(*mdo))?;
    Some(StringMetadataRef {
        kind,
        owner_name: (*name).to_string(),
        owner_span: name_span.clone(),
        member: None,
    })
}
