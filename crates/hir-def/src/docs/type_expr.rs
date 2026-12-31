use super::{MapEntryDoc, ParameterDoc, TypeDoc};
use crate::{Name, QualifiedName, TypeRef};
use stdx::case::CaseExt;

/// A type expression retained from structured documentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocTypeExpr {
    /// A regular type that can use the existing type-reference representation.
    TypeRef(TypeRef),
    /// A qualified documentation cross-reference.
    See(QualifiedName),
    /// A structure with recursively documented fields.
    Structure {
        /// The fields declared at this level of the documentation bullets.
        fields: Vec<DocField>,
    },
    /// An array with a documented element expression.
    Array(Box<DocTypeExpr>),
    /// A `Соответствие` whose string keys are documented by quoted items.
    Map {
        /// The key items declared directly under the slot.
        entries: Vec<DocMapEntry>,
    },
    /// A `ВыборкаИзРезультатаЗапроса` with documented columns.
    QueryResultSelection {
        /// The columns declared at this level of the documentation bullets.
        fields: Vec<DocField>,
    },
}

/// A quoted key item of a documented map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocMapEntry {
    /// The unquoted key as written.
    pub key: String,
    /// The alternatives documented for the key's value.
    pub types: Vec<DocTypeExpr>,
}

/// A direct field declared in a documented structure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocField {
    /// The documented field name.
    pub name: String,
    /// The alternatives documented for the field.
    pub types: Vec<DocTypeExpr>,
}

impl DocTypeExpr {
    /// Whether the expression names another method's documentation somewhere inside it.
    ///
    /// Two segments name a method and mean its returned value; three name one of that method's
    /// parameters. One segment is prose — `см. в`, `см. также`, `см. описание` all parse into a
    /// single-segment reference, and treating those as cross-references would claim a target for
    /// tens of thousands of slots that never had one.
    ///
    /// The search is recursive because a reference is not only ever the whole slot:
    /// `Массив из см. Модуль.Метод` puts it under an array, and `* Поле - см. Модуль.Метод` puts
    /// it in a field of a documented structure.
    pub fn names_documentation_target(&self) -> bool {
        match self {
            Self::See(name) => is_target_reference(name),
            Self::Array(element) => element.names_documentation_target(),
            Self::Structure { fields } | Self::QueryResultSelection { fields } => {
                fields.iter().any(|field| field.types.iter().any(Self::names_documentation_target))
            }
            Self::Map { entries } => {
                entries.iter().any(|entry| entry.types.iter().any(Self::names_documentation_target))
            }
            Self::TypeRef(_) => false,
        }
    }

    /// The same expression with every documented map, at any depth, read as the plain
    /// `Соответствие` the slot names without its key items.
    pub fn without_map_keys(self) -> Self {
        match self {
            Self::Map { .. } => Self::TypeRef(TypeRef::Map(None)),
            Self::Array(element) => Self::Array(Box::new(element.without_map_keys())),
            Self::Structure { fields } => Self::Structure {
                fields: fields
                    .into_iter()
                    .map(|field| DocField {
                        name: field.name,
                        types: field.types.into_iter().map(Self::without_map_keys).collect(),
                    })
                    .collect(),
            },
            Self::QueryResultSelection { fields } => Self::QueryResultSelection {
                fields: fields
                    .into_iter()
                    .map(|field| DocField {
                        name: field.name,
                        types: field.types.into_iter().map(Self::without_map_keys).collect(),
                    })
                    .collect(),
            },
            other @ (Self::TypeRef(_) | Self::See(_)) => other,
        }
    }
}

/// Parses a documentation type slot into the rich expression preserved by `hir-def`.
pub fn parse_type_expr(type_doc: &TypeDoc) -> Option<DocTypeExpr> {
    if type_doc.is_hyperlink || is_see_candidate(&type_doc.name) {
        return parse_see_reference(&type_doc.name).map(DocTypeExpr::See);
    }

    // `Имя - Структура - см. Модуль.Метод`: the marker stands in the DESCRIPTION, and the
    // declared `Структура` is a placeholder — the keys are documented at the target, exactly
    // as in the plain `Имя - см. Модуль.Метод` form. Only a structure slot with no bullets of
    // its own takes this path: a slot that documents fields locally has already said where its
    // keys are, and a reference beside them would drop them (documentation adds, never removes).
    let bare_name = type_doc.name.trim().trim_end_matches(':').trim();
    if type_doc.parameters.is_empty()
        && (is_structure_name(bare_name)
            || collection_head(bare_name).is_some_and(is_structure_name))
    {
        if let Some(target) = type_doc.description.as_deref().and_then(see_reference_of) {
            return Some(DocTypeExpr::See(target));
        }
    }

    parse_non_hyperlink_type(
        &type_doc.name,
        type_doc.description.as_deref(),
        &type_doc.parameters,
        &type_doc.map_entries,
    )
}

fn parse_non_hyperlink_type(
    name: &str,
    description: Option<&str>,
    fields: &[ParameterDoc],
    entries: &[MapEntryDoc],
) -> Option<DocTypeExpr> {
    if is_see_candidate(name) {
        return parse_see_reference(name).map(DocTypeExpr::See);
    }

    if let Some(element) = collection_element(name, description) {
        // Key items describe the slot itself, never an element of a collection.
        return parse_non_hyperlink_type(element, None, fields, &[])
            .map(Box::new)
            .map(DocTypeExpr::Array);
    }

    let name = name.trim().trim_end_matches(':').trim();
    // `Произвольный` is a declaration of no constraint, and it has to survive as the top type: the
    // kernel drops `Unknown` from a union (`T | Unknown == T`), so lowering this word as an
    // unrecognised name would silently narrow the slot to whatever was documented beside it. The
    // other doc-type parser has always spelled this out (`ty/doc_types.rs`); a slot rebuilt through
    // this one has to agree, or the two disagree exactly where permissiveness is at stake.
    if matches!(name.fold_lower().as_str(), "произвольный" | "any" | "arbitrary") {
        return Some(DocTypeExpr::TypeRef(TypeRef::Any));
    }
    // `Структура из КлючИЗначение` names a structure whose values share a type. The kernel has no
    // place for that value type, so the tail is dropped and the slot stays the structure its
    // bullets describe — the return path already arrives here with the tail moved into the
    // description, and a parameter keeps it in the name.
    // Only the bare head takes key items: `Соответствие из КлючИЗначение` is the general form,
    // whose `* Ключ` / `* Значение` items are not keys, and its tail may stand in the description.
    if is_map_name(name)
        && !entries.is_empty()
        && !description.is_some_and(|text| collection_tail_starts(text.trim_start()))
    {
        return Some(DocTypeExpr::Map { entries: parse_map_entries(entries) });
    }
    if is_structure_name(name) || collection_head(name).is_some_and(is_structure_name) {
        return Some(DocTypeExpr::Structure { fields: parse_fields(fields) });
    }
    if is_query_result_selection_name(name) && !fields.is_empty() {
        return Some(DocTypeExpr::QueryResultSelection { fields: parse_selection_fields(fields) });
    }

    parse_qualified_name(name)
        .map(|qualified_name| {
            TypeRef::from_bare_name(name).unwrap_or(TypeRef::Name(qualified_name))
        })
        .map(DocTypeExpr::TypeRef)
}

/// A structure field never carries map keys: only the slot itself may document them.
fn parse_fields(fields: &[ParameterDoc]) -> Vec<DocField> {
    fields
        .iter()
        .map(|field| DocField {
            name: field.name.clone(),
            types: field
                .types
                .iter()
                .filter_map(parse_type_expr)
                .map(DocTypeExpr::without_map_keys)
                .collect(),
        })
        .collect()
}

/// Preserves an unparseable alternative as `Unknown` so downstream lowering does not silently
/// narrow a selection column's union to its remaining arms.
fn parse_selection_fields(fields: &[ParameterDoc]) -> Vec<DocField> {
    fields
        .iter()
        .map(|field| DocField {
            name: field.name.clone(),
            types: field
                .types
                .iter()
                .map(|ty| {
                    parse_type_expr(ty)
                        .map(DocTypeExpr::without_map_keys)
                        .unwrap_or(DocTypeExpr::TypeRef(TypeRef::Unknown))
                })
                .collect(),
        })
        .collect()
}

/// An alternative this parser cannot read stays as an unknown type rather than being dropped:
/// dropping it would narrow the key's value to whatever else was documented beside it.
fn parse_map_entries(entries: &[MapEntryDoc]) -> Vec<DocMapEntry> {
    entries
        .iter()
        .map(|entry| DocMapEntry {
            key: entry.key.clone(),
            types: entry
                .types
                .iter()
                .map(|ty| parse_type_expr(ty).unwrap_or(DocTypeExpr::TypeRef(TypeRef::Unknown)))
                .collect(),
        })
        .collect()
}

fn collection_element<'a>(name: &'a str, description: Option<&'a str>) -> Option<&'a str> {
    collection_element_from_name(name).or_else(|| {
        is_array_name(name)
            .then(|| description.and_then(collection_element_from_description))
            .flatten()
    })
}

fn collection_element_from_name(name: &str) -> Option<&str> {
    for marker in [" из ", " of "] {
        let Some(at) = stdx::case::find_ignore_case(name, marker) else {
            continue;
        };
        if is_array_name(&name[..at.start]) {
            return declaration_fragment(&name[at.end..]);
        }
    }
    None
}

/// Whether the text starts with the `из` / `of` tail of a collection declaration.
pub(super) fn collection_tail_starts(text: &str) -> bool {
    ["из ", "of ", "из\t", "of\t"]
        .iter()
        .any(|prefix| stdx::case::find_ignore_case(text, prefix).is_some_and(|at| at.start == 0))
}

fn collection_element_from_description(description: &str) -> Option<&str> {
    for prefix in ["из ", "of "] {
        match stdx::case::find_ignore_case(description, prefix) {
            Some(at) if at.start == 0 => return declaration_fragment(&description[at.end..]),
            _ => continue,
        }
    }
    None
}

fn declaration_fragment(text: &str) -> Option<&str> {
    let fragment = text.split_once(" - ").map_or(text, |(fragment, _)| fragment);
    let fragment = fragment.trim().trim_end_matches(':').trim();
    (!fragment.is_empty()).then_some(fragment)
}

/// The collection name in front of an `из` / `of` tail, if the name carries one. The marker is
/// matched in either language regardless of the head's language: documentation mixes them.
fn collection_head(name: &str) -> Option<&str> {
    [" из ", " of "].iter().find_map(|marker| {
        stdx::case::find_ignore_case(name, marker).map(|at| name[..at.start].trim())
    })
}

fn is_array_name(name: &str) -> bool {
    matches!(name.trim().fold_lower().as_str(), "массив" | "array")
}

fn is_map_name(name: &str) -> bool {
    matches!(name.fold_lower().as_str(), "соответствие" | "map")
}

fn is_structure_name(name: &str) -> bool {
    matches!(name.fold_lower().as_str(), "структура" | "structure")
}

fn is_query_result_selection_name(name: &str) -> bool {
    matches!(name.fold_lower().as_str(), "выборкаизрезультатазапроса" | "queryresultselection")
}

fn is_see_candidate(name: &str) -> bool {
    let name = name.trim();
    name.fold_lower().starts_with("см.")
        || name
            .fold_lower()
            .strip_prefix("see")
            .is_some_and(|tail| tail.chars().next().is_some_and(char::is_whitespace))
}

/// The target of a `см.` / `See` marker standing as a whole text — a type name, a slot's
/// description, a union member. Prose that merely starts with the marker (`см. в описании`,
/// `см. также`) names no target and stays prose.
pub(super) fn see_reference_of(text: &str) -> Option<QualifiedName> {
    let text = text.trim();
    is_see_candidate(text).then(|| parse_see_reference(text)).flatten().filter(is_target_reference)
}

/// `Модуль.Метод` or `Модуль.Метод.Параметр`: one segment is prose (`см. в`, `см. также`).
fn is_target_reference(name: &QualifiedName) -> bool {
    matches!(name.segments().len(), 2 | 3)
}

fn parse_see_reference(name: &str) -> Option<QualifiedName> {
    let name = name.trim();
    let tail = strip_prefix_ci(name, "см.").or_else(|| strip_prefix_ci(name, "see"))?;
    let target = tail.trim_start();
    if target.len() == tail.len() {
        return None;
    }
    parse_qualified_name(target.strip_suffix('.').unwrap_or(target))
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    if !text.fold_lower().starts_with(&prefix.fold_lower()) {
        return None;
    }
    let prefix_end =
        text.char_indices().nth(prefix.chars().count()).map_or(text.len(), |(index, _)| index);
    Some(&text[prefix_end..])
}

pub(super) fn parse_qualified_name(name: &str) -> Option<QualifiedName> {
    let segments = name.split('.').map(str::trim).collect::<Vec<_>>();
    (!segments.is_empty() && segments.iter().all(|segment| is_identifier_like(segment)))
        .then(|| QualifiedName::from_segments(segments.into_iter().map(Name::new)))
}

pub(super) fn is_identifier_like(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(first) if first == '_' || lexer::is_identifier_letter(first))
        && chars.all(|c| c == '_' || c.is_ascii_digit() || lexer::is_identifier_letter(c))
}

pub(super) fn is_hyperlink_line(line: &str) -> bool {
    let lower = line.fold_lower();
    lower.starts_with("см.")
        || lower.strip_prefix("see").is_some_and(|rest| rest.starts_with([' ', '\t']))
}

/// Whether `line` starts with a formal `См.` / `See` hyperlink (`См. Метод`, `См. Модуль.Метод()`,
/// `See Module.Method.`, `См. ДругойМетод. Устарела.`, `См. ДругойМетод - подробнее.`,
/// `См. Модуль.Метод (см. также Другой)`), as opposed to a prose sentence starting with `См.` / `See`
/// (`См. описание метода ...`, `See the user guide ...`, `See user-defined types ...`) or a comma
/// union (`See First, See Second`).
pub(super) fn is_formal_hyperlink_line(line: &str) -> bool {
    formal_hyperlink_target_range(line).is_some()
}

/// Whether a line containing `Устарела` / `Deprecated` only mentions that word inside a
/// leading `См.` / `See` target identifier (`См. Модуль.УстарелаПроцедура`,
/// `See IsDeprecated: checks status`), rather than as a deprecation note after the target
/// (`См. Основа. Устарела.`).
pub(super) fn is_deprecation_only_in_hyperlink_target(line: &str) -> bool {
    let trimmed = line.trim();
    if !is_hyperlink_line(trimmed) {
        return false;
    }
    let Some((marker, target_range)) = see_reference_ranges(trimmed).into_iter().next() else {
        return false;
    };
    if marker.start != 0 {
        return false;
    }
    let after = trimmed[target_range.end..].fold_lower();
    !after.contains("устарела") && !after.contains("deprecated")
}

fn formal_hyperlink_target_range(trimmed: &str) -> Option<std::ops::Range<usize>> {
    if !is_hyperlink_line(trimmed) {
        return None;
    }
    let (marker, target_range) = see_reference_ranges(trimmed).into_iter().next()?;
    if marker.start != 0 {
        return None;
    }
    let target = &trimmed[target_range.clone()];
    has_formal_hyperlink_tail(target, &trimmed[target_range.end..]).then_some(target_range)
}

fn has_formal_hyperlink_tail(target: &str, after: &str) -> bool {
    if after.starts_with("://") {
        return false;
    }
    if after.is_empty()
        || after.starts_with("()")
        || after.trim_matches(|c: char| matches!(c, '.' | ' ' | '\t')).is_empty()
    {
        return true;
    }
    if (after.starts_with(':') || after.starts_with(';')) && target.contains('.') {
        return true;
    }
    let has_formal_target =
        target.contains('.') || target.chars().next().is_some_and(|c| c == '_' || c.is_uppercase());
    if !has_formal_target {
        return false;
    }
    if let Some(after_dot) = after.strip_prefix('.') {
        return after_dot.is_empty() || after_dot.starts_with(char::is_whitespace);
    }
    if after.starts_with(char::is_whitespace) {
        let rest = after.trim_start();
        if rest.starts_with('(') {
            return true;
        }
        if let Some(after_double) = rest.strip_prefix("--") {
            return after_double.is_empty() || after_double.starts_with(char::is_whitespace);
        }
        if let Some(ch) = rest.chars().next() {
            if ch == '-' || super::structure::is_forbidden_dash(ch) {
                let after_dash = &rest[ch.len_utf8()..];
                return after_dash.is_empty() || after_dash.starts_with(char::is_whitespace);
            }
        }
    }
    false
}

/// Extracts the validated target qualified name from a formal `См.`/`See` hyperlink line
/// (e.g. `"См. Модуль.Метод()"`, `"See Target"`), rejecting prose sentences, URLs, comma unions,
/// and malformed dot tails.
pub fn parse_hyperlink_target(line: &str) -> Option<QualifiedName> {
    let trimmed = line.trim();
    let target_range = formal_hyperlink_target_range(trimmed)?;
    parse_qualified_name(&trimmed[target_range])
}

/// Generic form-control name per element kind. SSoT shared between `hir-def` and `hir-ty`.
pub fn form_control_name_for(
    kind: bsl_metadata::FormElementKind,
) -> Option<(&'static str, &'static str)> {
    use bsl_metadata::FormElementKind as K;
    Some(match kind {
        K::Table => ("ТаблицаФормы", "FormTable"),
        K::Field => ("ПолеФормы", "FormField"),
        K::Group | K::UsualGroup | K::Pages | K::Page | K::CommandBar | K::ButtonGroup => {
            ("ГруппаФормы", "FormGroup")
        }
        K::Button => ("КнопкаФормы", "FormButton"),
        K::Decoration => ("ДекорацияФормы", "FormDecoration"),
        K::Addition => ("ДополнениеЭлементаФормы", "FormItemAddition"),
        K::Other => return None,
    })
}

/// Canonical form-control kinds represented by generic platform type names.
pub const FORM_CONTROL_KINDS: &[bsl_metadata::FormElementKind] = &[
    bsl_metadata::FormElementKind::Table,
    bsl_metadata::FormElementKind::Field,
    bsl_metadata::FormElementKind::Group,
    bsl_metadata::FormElementKind::Button,
    bsl_metadata::FormElementKind::Decoration,
    bsl_metadata::FormElementKind::Addition,
];

/// The four form-data container family names shared between `hir-def` and `hir-ty`.
pub const FORM_DATA_NAMES: &[(&str, &str)] = &[
    ("ДанныеФормыСтруктура", "FormDataStructure"),
    ("ДанныеФормыКоллекция", "FormDataCollection"),
    ("ДанныеФормыСтруктураСКоллекцией", "FormDataStructureAndCollection"),
    ("ДанныеФормыДерево", "FormDataTree"),
];

/// Exactly-named real platform types omitted from the generated help corpus, shared as
/// single source of truth between `hir-def` doc parsing and `hir-ty` type lowering/validation.
pub const NON_CORPUS_SINGLETONS: &[(&str, &str)] = &[
    ("ЭлементФормы", "FormControl"),
    ("КоллекцияЭлементовФормы", "FormItemsCollection"),
    ("ЭлементУправления", "ManagedFormControl"),
    ("УправляемаяФорма", "ManagedForm"),
    ("ФормаКлиентскогоПриложения", "ClientApplicationForm"),
    ("ФормаУправляемогоПриложения", "ManagedApplicationForm"),
    ("ВнешняяКомпонента", "AddIn"),
    ("ОбъектВнешнейКомпоненты", "ExternalComponentObject"),
    ("НаборЗаписей", "RecordSet"),
    ("НаборЗаписейРегистра", "RegisterRecordSet"),
    ("КонстантаМенеджерЗначения", "ConstantValueManager"),
    ("РеквизитФормыКоллекция", "FormAttributeCollection"),
    // Asynchronous call result (absent from the help corpus `types` table).
    ("Обещание", "Promise"),
];

/// Tabular-section row spellings shared between `hir-def` and `hir-ty`.
pub fn is_tabular_row_type_name(name: &str) -> bool {
    let lc = name.trim().fold_lower();
    lc == "строка табличной части"
        || lc == "line of a tabular section"
        || lc == "строкатабличнойчасти"
        || lc == "tabularsectionrow"
}

/// Metadata-object description types (`ОбъектМетаданных*`, `MetadataObject*`).
pub fn is_metadata_object_desc_type_name(lc: &str) -> bool {
    lc.starts_with("объектметаданных") || lc.starts_with("metadataobject")
}

/// Managed-form extension types (`Расширение*Форм*`, `*FormExtension*`).
pub fn is_form_extension_type_name(lc: &str) -> bool {
    (lc.starts_with("расширение") && lc.contains("форм")) || lc.contains("formextension")
}

/// Recognises lowercase generic metadata-kind and well-known non-corpus platform type names
/// (`справочникссылка`, `документобъект`, `наборзаписейрегистра`, `управляемаяформа`, …).
pub(super) fn is_lowercase_metadata_or_platform_type(lower: &str) -> bool {
    if bsl_metadata::MdoType::from_plural(lower).is_some() {
        return true;
    }
    let normalized = lower.replace('ё', "е");
    const SUFFIXES: &[&str] = &[
        "ссылка",
        "ref",
        "объект",
        "object",
        "менеджер",
        "manager",
        "менеджерзначения",
        "valuemanager",
        "выборка",
        "selection",
        "список",
        "list",
        "наборзаписей",
        "recordset",
        "запись",
        "record",
        "ключзаписи",
        "recordkey",
        "менеджерзаписи",
        "recordmanager",
        "табличнаячасть",
        "tabularsection",
        "табличнаячастьстрока",
        "tabularsectionrow",
    ];
    for suf in SUFFIXES {
        if let Some(stem) = normalized.strip_suffix(suf) {
            if !stem.is_empty()
                && (stem.parse::<bsl_metadata::MdoType>().is_ok()
                    || matches!(
                        stem,
                        "журналдокументов"
                            | "documentjournal"
                            | "перерасчет"
                            | "recalculation"
                            | "последовательность"
                            | "sequence"
                    ))
            {
                return true;
            }
        }
    }
    let matches_pair = |(ru, en): &(&str, &str)| {
        normalized == ru.fold_lower().replace('ё', "е") || normalized.eq_ignore_ascii_case(en)
    };
    NON_CORPUS_SINGLETONS.iter().any(matches_pair)
        || FORM_DATA_NAMES.iter().any(matches_pair)
        || FORM_CONTROL_KINDS
            .iter()
            .filter_map(|k| form_control_name_for(*k))
            .any(|pair| matches_pair(&pair))
        || is_tabular_row_type_name(&normalized)
        || matches!(normalized.as_str(), "табличнаячасть" | "tabularsection")
        || is_metadata_object_desc_type_name(&normalized)
        || is_form_extension_type_name(&normalized)
}

/// Whether the text contains a `См.` / `See` cross-reference (not only at the start of a
/// line), e.g. `Продолжение процедуры (см. выше)`. Mirrors bsl-ls, which parses such
/// references as documentation links. Delegates to the same scanner that collects link
/// targets, so detection and collection cannot drift apart: a reference counts only when
/// a plausible target follows the marker.
pub(super) fn contains_see_reference(text: &str) -> bool {
    let mut targets = Vec::new();
    for line in text.lines() {
        append_see_targets(line, &mut targets);
        if !targets.is_empty() {
            return true;
        }
    }
    false
}

/// Collect `см.` / `see` reference targets from a single line, applying the
/// word-boundary guards that make the marker a real cross-reference: a
/// Russian `см.` counts anywhere except after a letter (compound word) or a
/// number (the unit abbreviation `5 см.`), and it must be followed by a
/// plausible target; the English `see` only at line start, so the common
/// verb mid-sentence is not matched.
fn append_see_targets(line: &str, out: &mut Vec<String>) {
    out.extend(see_reference_ranges(line).into_iter().map(|(_, target)| line[target].to_string()));
}

/// Byte ranges keep link detection and editor highlighting on the same boundaries.
pub(super) fn see_reference_ranges(
    line: &str,
) -> Vec<(std::ops::Range<usize>, std::ops::Range<usize>)> {
    let mut out = Vec::new();
    let offsets: Vec<_> = line.char_indices().map(|(i, _)| i).chain([line.len()]).collect();
    let chars: Vec<char> = line.chars().collect();

    let mut i = 0;
    while i < chars.len() {
        let is_marker = i + 2 < chars.len()
            && matches!(chars[i], 'с' | 'С')
            && matches!(chars[i + 1], 'м' | 'М')
            && chars[i + 2] == '.';
        if !is_marker {
            i += 1;
            continue;
        }

        let preceded_by_letter = i > 0 && chars[i - 1].is_alphabetic();
        let preceded_by_number =
            chars[..i].iter().rev().find(|c| !c.is_whitespace()).is_some_and(|c| c.is_numeric());
        if preceded_by_letter || preceded_by_number {
            i += 1;
            continue;
        }

        let mut j = i + 3;
        while j < chars.len() && chars[j].is_whitespace() {
            j += 1;
        }
        if !chars.get(j).is_some_and(|c| c.is_alphabetic() || *c == '_') {
            i += 1;
            continue;
        }

        let start = j;
        while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_' || chars[j] == '.')
        {
            j += 1;
        }
        let raw_target: String = chars[start..j].iter().collect();
        let after_target = &line[offsets[j]..];
        let target = trim_single_sentence_dot(&raw_target, after_target);
        if !target.is_empty() {
            out.push((offsets[i]..offsets[i + 3], offsets[start]..offsets[start] + target.len()));
        }
        i = j;
    }

    let trimmed = line.trim_start();
    if trimmed.is_char_boundary(3)
        && trimmed[..3].eq_ignore_ascii_case("see")
        && trimmed[3..].starts_with([' ', '\t'])
    {
        let after_see = trimmed[3..].trim_start();
        let raw_target: String = after_see
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '.')
            .collect();
        let after_target = &after_see[raw_target.len()..];
        let target = trim_single_sentence_dot(&raw_target, after_target);
        if target.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_') {
            let marker_start = line.len() - trimmed.len();
            let target_start = line.len() - after_see.len();
            // Line-start English `See` always precedes any Russian `см.` later on the line.
            out.insert(
                0,
                (marker_start..marker_start + 3, target_start..target_start + target.len()),
            );
        }
    }
    out
}

/// Strips at most one sentence-ending period from a scanned reference target.
/// Multiple trailing dots (`_Создать..`) or a dot immediately before `(` (`_Создать.()`)
/// are kept intact so downstream validation rejects malformed targets.
fn trim_single_sentence_dot<'a>(target: &'a str, after_target: &str) -> &'a str {
    if after_target.starts_with('(') {
        return target;
    }
    match target.strip_suffix('.') {
        Some(stripped) if !stripped.ends_with('.') => stripped,
        _ => target,
    }
}

#[cfg(test)]
#[path = "type_expr_tests.rs"]
mod tests;
