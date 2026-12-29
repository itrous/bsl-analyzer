//! Line-level span parsers shared by `docs::structure`.

use std::ops::Range;

use stdx::case::CaseExt;
use syntax::{LeadingCommentLine, TextRange, TextSize};

use super::structure::{
    is_forbidden_dash, DocEntrySpan, DocMapEntrySpan, DocSeeLinkContext, DocSeeLinkSpan,
    DocTypeSlot, DocTypeSpan, UntypedDocEntry, UntypedDocEntryKind,
};
use super::{
    fields, is_collection_type_name, is_likely_parameter_doc_name, is_likely_parameter_name,
    is_likely_type_name, parse_collection_type, see_reference_ranges, split_type_description,
    type_expr,
};

/// Bounds nested `A из B из ...` collection chains so synthetic inputs stay linear and
/// cannot overflow the stack.
const MAX_COLLECTION_NESTING: usize = 32;

/// Whether `name` is a valid BSL identifier according to the lexer (`[_\p{L}][_\p{L}0-9]*`,
/// with ASCII digits only).
pub fn is_bsl_identifier(name: &str) -> bool {
    type_expr::is_identifier_like(name)
}

/// Public helper for `DocCommentParameterInDescriptionSuggestion`: extracts leading `<Name>`
/// when a line has `<Ident> <dash> ...`.
pub fn split_leading_param_candidate(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    let (dash_rel, _, _) = find_separator_dash(trimmed)?;
    let name = trimmed[..dash_rel].trim();
    is_likely_parameter_name(name).then_some(name)
}

/// Result of splitting `<Name> <dash> <rest>` on a parameter or field line.
struct SplitNameDash {
    name: Range<usize>,
    dash: Range<usize>,
    dash_forbidden: bool,
    rest: Range<usize>,
}

/// Result of parsing a single type-declaration line into one [`DocTypeSlot`].
pub(super) struct ParsedTypeSlotLine {
    pub(super) slot: DocTypeSlot,
    pub(super) desc_range: Option<Range<usize>>,
    pub(super) forbidden_dashes: Vec<TextRange>,
}

/// Result of parsing a quoted map entry `* "key" - Type - description`.
pub(super) struct ParsedMapEntry {
    pub(super) entry: DocMapEntrySpan,
    pub(super) forbidden_dashes: Vec<TextRange>,
}

/// Splits `<Name> <dash> <rest>` on the first space/tab-flanked dash (ASCII or forbidden).
fn split_name_dash_rest(line: &LeadingCommentLine, range: Range<usize>) -> Option<SplitNameDash> {
    let slice = &line.text[range.clone()];
    let (dash_rel, dash_len, forbidden) = find_separator_dash(slice)?;
    let name_slice = slice[..dash_rel].trim_end();
    if name_slice.is_empty() {
        return None;
    }
    let name_start = range.start;
    let name_end = name_start + name_slice.len();
    let dash_start = range.start + dash_rel;
    let dash_end = dash_start + dash_len;

    let after = &slice[dash_rel + dash_len..];
    let after_lead = after.len() - after.trim_start().len();
    let rest_start = dash_end + after_lead;
    let rest_end = range.end;
    Some(SplitNameDash {
        name: name_start..name_end,
        dash: dash_start..dash_end,
        dash_forbidden: forbidden,
        rest: rest_start..rest_end,
    })
}

fn find_separator_dash(slice: &str) -> Option<(usize, usize, bool)> {
    let bytes = slice.as_bytes();
    for (idx, ch) in slice.char_indices() {
        let forbidden = is_forbidden_dash(ch);
        if ch != '-' && !forbidden {
            continue;
        }
        let ch_len = ch.len_utf8();
        let prev_ws = idx > 0 && bytes[idx - 1].is_ascii_whitespace();
        let next_idx = idx + ch_len;
        let next_ws = next_idx < bytes.len() && bytes[next_idx].is_ascii_whitespace();
        if prev_ws && next_ws {
            return Some((idx, ch_len, forbidden));
        }
    }
    None
}

fn find_type_desc_separator(slice: &str) -> Option<(usize, usize, Option<Range<usize>>)> {
    for (idx, ch) in slice.char_indices() {
        let ch_len = ch.len_utf8();
        let prev_ws = idx > 0 && slice.as_bytes()[idx - 1].is_ascii_whitespace();
        let next_idx = idx + ch_len;
        let next_ws = next_idx < slice.len() && slice.as_bytes()[next_idx].is_ascii_whitespace();

        if is_forbidden_dash(ch) && prev_ws && next_ws {
            return Some((idx, ch_len, Some(idx..next_idx)));
        }
        if ch == '-' && prev_ws {
            if slice[idx..].starts_with("--") {
                let end = idx + 2;
                if end < slice.len() && slice.as_bytes()[end].is_ascii_whitespace() {
                    return Some((idx, 2, None));
                }
            }
            if next_ws {
                return Some((idx, 1, None));
            }
        }
    }

    // One-sided or line-trailing dash (`Тип -`, `Тип —`, `Тип -описание`, `Тип- описание`).
    // Leading comment lines are `trim_end()`ed, so a trailing separator has `at_end == true`.
    for (idx, ch) in slice.char_indices() {
        let forbidden = is_forbidden_dash(ch);
        if ch != '-' && !forbidden {
            continue;
        }
        let ch_len = ch.len_utf8();
        let prev_ws = idx > 0 && slice.as_bytes()[idx - 1].is_ascii_whitespace();
        let next_idx = idx + ch_len;
        let next_ws = next_idx < slice.len() && slice.as_bytes()[next_idx].is_ascii_whitespace();
        let at_end = next_idx == slice.len();
        if prev_ws || next_ws || (prev_ws && at_end) {
            let forbidden_range = forbidden.then_some(idx..next_idx);
            return Some((idx, ch_len, forbidden_range));
        }
    }
    None
}

/// Parses a top-level parameter line in `Parameters:`, requiring a valid parameter doc name.
pub(super) fn parse_parameter_entry_line(
    line: &LeadingCommentLine,
    range: Range<usize>,
) -> Option<(DocEntrySpan, Option<Range<usize>>, Vec<TextRange>)> {
    let split = split_name_dash_rest(line, range)?;
    let name = &line.text[split.name.clone()];
    if name.chars().any(char::is_whitespace) || !is_likely_parameter_doc_name(name) {
        return None;
    }
    build_named_entry(line, split)
}

/// Parses a parameter or `*`-field line that declares a valid identifier without a `- Type`
/// section (`Параметр2`, `Параметр2 -`, `* Поле`, `* Поле -`).
pub(super) fn parse_untyped_entry_line(
    line: &LeadingCommentLine,
    range: Range<usize>,
    kind: UntypedDocEntryKind,
) -> Option<UntypedDocEntry> {
    let slice = line.text[range.clone()].trim_end();
    if slice.is_empty() {
        return None;
    }
    let last_ch = slice.chars().next_back()?;
    let (name_slice, has_trailing_dash) = if last_ch == '-' || is_forbidden_dash(last_ch) {
        let before = slice[..slice.len() - last_ch.len_utf8()].trim_end();
        (before, true)
    } else {
        (slice, false)
    };
    if !is_bsl_identifier(name_slice) {
        return None;
    }
    let name_end = range.start + name_slice.len();
    Some(UntypedDocEntry {
        name: name_slice.to_string(),
        name_range: subslice_range(line, range.start..name_end),
        kind,
        has_trailing_dash,
    })
}

/// Parses a quoted `* "Key"` or `* "Key" -` map entry lacking a value type.
pub(super) fn parse_untyped_map_entry_line(
    line: &LeadingCommentLine,
    range: Range<usize>,
) -> Option<(UntypedDocEntry, Option<TextRange>)> {
    let item = &line.text[range.clone()];
    let close = find_closing_bsl_quote(item)?;
    let key = crate::extension_merge::unquote_bsl_string(&item[..=close]);
    let key_range = subslice_range(line, range.start..range.start + close + 1);
    let after_quote = &item[close + 1..];
    let trimmed_after = after_quote.trim();
    let (has_trailing_dash, forbidden_dash) = if trimmed_after.is_empty() {
        (false, None)
    } else {
        let mut chars = trimmed_after.chars();
        let dash = chars.next()?;
        if chars.next().is_some() || (dash != '-' && !is_forbidden_dash(dash)) {
            return None;
        }
        let lead = after_quote.len() - after_quote.trim_start().len();
        let dash_pos = range.start + close + 1 + lead;
        let forbidden = is_forbidden_dash(dash)
            .then(|| subslice_range(line, dash_pos..dash_pos + dash.len_utf8()));
        (true, forbidden)
    };
    Some((
        UntypedDocEntry {
            name: key,
            name_range: key_range,
            kind: UntypedDocEntryKind::MapValue,
            has_trailing_dash,
        },
        forbidden_dash,
    ))
}

/// Parses a `* Field - Type` line inside a container type, preserving invalid field names
/// (including multi-word names like `* Код товара - Строка` or `* Код товара - таблицазначений`)
/// while rejecting bulleted prose like `* По умолчанию - Выключено.`, `* По умолчанию - см. выше`.
pub(super) fn parse_field_entry_line(
    line: &LeadingCommentLine,
    range: Range<usize>,
) -> Option<(DocEntrySpan, Option<Range<usize>>, Vec<TextRange>)> {
    let split = split_name_dash_rest(line, range)?;
    let name = &line.text[split.name.clone()];
    if name.chars().any(char::is_whitespace) {
        let (types, _, _) = parse_type_slot_and_desc(line, split.rest.clone());
        let looks_typed = !types.is_empty() && types.iter().all(is_valid_known_type_span);
        if !looks_typed {
            return None;
        }
    }
    build_named_entry(line, split)
}

/// Qualified type name (`СправочникСсылка.Товары`, `справочникссылка.товары`): at least two
/// valid identifier segments separated by `.`, with no whitespace and never a word ending
/// with a sentence dot (`Выключено.`, `БД.`, `Выключено. Описание`, `См. Список`).
fn is_qualified_type_name(name: &str) -> bool {
    name.contains('.')
        && !name.chars().any(char::is_whitespace)
        && type_expr::parse_qualified_name(name).is_some()
}

/// Validates that a parsed `DocTypeSpan` represents a real BSL type / collection chain /
/// target `См.`/`See` link (case-insensitive), rather than free-text prose (`Выключено.`,
/// `см. выше`, `БД.`, `базы загружаются...`).
fn is_valid_known_type_span(ty: &DocTypeSpan) -> bool {
    if ty.is_hyperlink {
        return type_expr::see_reference_of(&ty.bare_name).is_some();
    }
    if ty.has_element_type {
        return (is_known_builtin_or_collection_type(&ty.bare_name)
            || is_qualified_type_name(&ty.bare_name))
            && !ty.element_types.is_empty()
            && ty.element_types.iter().all(is_valid_known_type_span);
    }
    is_qualified_type_name(&ty.bare_name) || is_known_builtin_or_collection_type(&ty.bare_name)
}

fn strip_single_trailing_dot(s: &str) -> &str {
    match s.strip_suffix('.') {
        Some(stripped) if !stripped.ends_with('.') => stripped.trim_end(),
        _ => s,
    }
}

fn is_known_builtin_or_collection_type(name: &str) -> bool {
    is_doc_collection_type_name(name)
        || crate::TypeRef::from_bare_name(name).is_some()
        || matches!(name.fold_lower().as_str(), "произвольный" | "arbitrary" | "any")
        || bsl_platform::PlatformData::instance().get_type(name).is_some()
}

fn is_scalar_builtin_type(name: &str) -> bool {
    matches!(
        name.fold_lower().as_str(),
        "строка"
            | "string"
            | "число"
            | "number"
            | "булево"
            | "boolean"
            | "дата"
            | "date"
            | "неопределено"
            | "undefined"
            | "null"
            | "произвольный"
            | "arbitrary"
            | "any"
            | "тип"
            | "type"
            | "уникальныйидентификатор"
            | "uuid"
    )
}

fn is_doc_collection_type_name(name: &str) -> bool {
    is_collection_type_name(name)
        || matches!(name.fold_lower().as_str(), "фиксированнаяколлекция" | "fixedcollection")
}

/// Extracts an `из <ValidType>` / `of <ValidType>` element tail from a slot's description.
/// Only consumes `desc_range` when the slot declares a known bare collection type, so scalar
/// descriptions (`Код - Строка - из JSON`) stay intact for `DocCommentDescriptionEndsOnDot`
/// while custom `collectionTypes` still populate `description_element`.
pub(super) fn extract_description_element(
    line: &LeadingCommentLine,
    types: &[DocTypeSpan],
    desc_range: &mut Option<Range<usize>>,
    dashes: &mut Vec<TextRange>,
) -> Option<DocTypeSpan> {
    let dr = desc_range.as_ref()?.clone();
    let has_known_bare_collection =
        types.iter().any(|t| !t.has_element_type && is_doc_collection_type_name(&t.bare_name));
    let has_bare_non_scalar = types
        .iter()
        .any(|t| !t.has_element_type && !t.is_hyperlink && !is_scalar_builtin_type(&t.bare_name));
    if !has_known_bare_collection && !has_bare_non_scalar {
        return None;
    }
    let (elem, remaining, elem_dash) = try_extract_collection_element_from_desc(line, dr);
    let elem = elem?;
    if has_known_bare_collection {
        *desc_range = remaining;
        if let Some(d) = elem_dash {
            dashes.push(d);
        }
    }
    Some(elem)
}

fn build_named_entry(
    line: &LeadingCommentLine,
    split: SplitNameDash,
) -> Option<(DocEntrySpan, Option<Range<usize>>, Vec<TextRange>)> {
    let name = &line.text[split.name.clone()];
    let mut dashes = Vec::new();
    if split.dash_forbidden {
        dashes.push(subslice_range(line, split.dash));
    }

    let (types, mut desc_range, type_dash) = parse_type_slot_and_desc(line, split.rest);
    if let Some(d) = type_dash {
        dashes.push(d);
    }
    let description_element =
        extract_description_element(line, &types, &mut desc_range, &mut dashes);

    Some((
        DocEntrySpan {
            name: name.to_string(),
            name_range: subslice_range(line, split.name),
            slots: vec![DocTypeSlot {
                types,
                description_element,
                description_see_links: Vec::new(),
            }],
        },
        desc_range,
        dashes,
    ))
}

/// Extracts an `из <ValidType>` / `of <ValidType>` collection element tail from the start
/// of a slot's description (`Массив - из Строка`, `FixedCollection - of String`), while
/// leaving ordinary prose starting with `из`/`of` (`из базы загружаются...`, `из БД.`) untouched.
fn try_extract_collection_element_from_desc(
    line: &LeadingCommentLine,
    desc_range: Range<usize>,
) -> (Option<DocTypeSpan>, Option<Range<usize>>, Option<TextRange>) {
    let desc_slice = &line.text[desc_range.clone()];
    let trimmed = desc_slice.trim_start();
    if !type_expr::collection_tail_starts(trimmed) {
        return (None, Some(desc_range), None);
    }

    let lead = desc_slice.len() - trimmed.len();
    let kw_len = ["из", "of"]
        .iter()
        .find_map(|kw| {
            stdx::case::find_ignore_case(trimmed, kw).filter(|at| at.start == 0).map(|at| at.end)
        })
        .unwrap_or(0);
    if kw_len == 0 {
        return (None, Some(desc_range), None);
    }

    let after_kw = &trimmed[kw_len..];
    let after_kw_lead = after_kw.len() - after_kw.trim_start().len();
    let elem_start = desc_range.start + lead + kw_len + after_kw_lead;
    if elem_start >= desc_range.end {
        return (None, Some(desc_range), None);
    }

    let tail_slice = &line.text[elem_start..desc_range.end];
    let (elem_end, remaining_desc, sep_dash) = match find_type_desc_separator(tail_slice) {
        Some((sep_rel, sep_len, forbidden_rel)) => {
            let elem_end = elem_start + tail_slice[..sep_rel].trim_end().len();
            let after = &tail_slice[sep_rel + sep_len..];
            let prose_lead = after.len() - after.trim_start().len();
            let prose_start = elem_start + sep_rel + sep_len + prose_lead;
            let remaining = (prose_start < desc_range.end).then_some(prose_start..desc_range.end);
            let dash = forbidden_rel
                .map(|r| subslice_range(line, elem_start + r.start..elem_start + r.end));
            (elem_end, remaining, dash)
        }
        None => (desc_range.end, None, None),
    };

    let Some(elem_ty) = parse_single_type_span(line, elem_start..elem_end) else {
        return (None, Some(desc_range), None);
    };
    if !is_valid_known_type_span(&elem_ty) {
        return (None, Some(desc_range), None);
    }
    (Some(elem_ty), remaining_desc, sep_dash)
}

fn parse_type_slot_and_desc(
    line: &LeadingCommentLine,
    range: Range<usize>,
) -> (Vec<DocTypeSpan>, Option<Range<usize>>, Option<TextRange>) {
    let slice = &line.text[range.clone()];
    let (slot_bytes, desc_bytes, sep_dash) = match find_type_desc_separator(slice) {
        Some((sep_rel, sep_len, forbidden_rel)) => {
            let slot_end = range.start + slice[..sep_rel].trim_end().len();
            let after = &slice[sep_rel + sep_len..];
            let lead = after.len() - after.trim_start().len();
            let desc_start = range.start + sep_rel + sep_len + lead;
            let desc = (desc_start < range.end).then_some(desc_start..range.end);
            let dash = forbidden_rel
                .map(|r| subslice_range(line, range.start + r.start..range.start + r.end));
            (range.start..slot_end, desc, dash)
        }
        None => (range, None, None),
    };

    let types = parse_comma_types(line, slot_bytes);
    (types, desc_bytes, sep_dash)
}

fn parse_comma_types(line: &LeadingCommentLine, range: Range<usize>) -> Vec<DocTypeSpan> {
    let slice = &line.text[range.clone()];
    let mut types = Vec::new();
    let mut part_start = range.start;
    for part in slice.split(',') {
        let part_end = part_start + part.len();
        if let Some(ty) = parse_single_type_span(line, part_start..part_end) {
            types.push(ty);
        }
        part_start = part_end + 1;
    }
    types
}

/// Iteratively parses a type (and nested `из`/`of` element chains up to
/// [`MAX_COLLECTION_NESTING`]) without recursion or quadratic re-lowering.
fn parse_single_type_span(line: &LeadingCommentLine, range: Range<usize>) -> Option<DocTypeSpan> {
    let mut layers: Vec<(String, TextRange)> = Vec::new();
    let mut cur = range;

    let leaf = loop {
        let raw = &line.text[cur.clone()];
        let lead = raw.len() - raw.trim_start().len();
        let start = cur.start + lead;
        let raw_trimmed = raw.trim();
        let trimmed = strip_single_trailing_dot(raw_trimmed.trim_end_matches(':').trim_end());
        if trimmed.is_empty() {
            return None;
        }
        let end = start + trimmed.len();

        if type_expr::is_formal_hyperlink_line(raw_trimmed) {
            break DocTypeSpan {
                bare_name: trimmed.to_string(),
                name_range: subslice_range(line, start..end),
                has_element_type: false,
                element_types: Vec::new(),
                is_hyperlink: true,
                fields: Vec::new(),
                map_entries: Vec::new(),
            };
        }

        if layers.len() < MAX_COLLECTION_NESTING {
            if let Some((coll_end_rel, elem_start_rel)) = find_collection_split(trimmed) {
                let coll = trimmed[..coll_end_rel].trim_end();
                let coll_range = subslice_range(line, start..start + coll.len());
                layers.push((coll.to_string(), coll_range));
                cur = start + elem_start_rel..end;
                continue;
            }
        }

        break DocTypeSpan {
            bare_name: trimmed.to_string(),
            name_range: subslice_range(line, start..end),
            has_element_type: false,
            element_types: Vec::new(),
            is_hyperlink: false,
            fields: Vec::new(),
            map_entries: Vec::new(),
        };
    };

    let mut acc = leaf;
    for (bare_name, name_range) in layers.into_iter().rev() {
        acc = DocTypeSpan {
            bare_name,
            name_range,
            has_element_type: true,
            element_types: vec![acc],
            is_hyperlink: false,
            fields: Vec::new(),
            map_entries: Vec::new(),
        };
    }
    Some(acc)
}

fn find_collection_split(text: &str) -> Option<(usize, usize)> {
    let first_ws = text.find(char::is_whitespace)?;
    let head = &text[..first_ws];
    if head.is_empty() || !(is_likely_type_name(head) || is_known_builtin_or_collection_type(head))
    {
        return None;
    }
    let after_ws = &text[first_ws..];
    let ws_len = after_ws.len() - after_ws.trim_start().len();
    let kw_start = first_ws + ws_len;
    let rest = &text[kw_start..];
    let kw_len = match_collection_keyword_prefix(rest)?;
    let after_kw = &rest[kw_len..];
    if !after_kw.starts_with(char::is_whitespace) {
        return None;
    }
    let elem_lead = after_kw.len() - after_kw.trim_start().len();
    let elem_start = kw_start + kw_len + elem_lead;
    if elem_start >= text.len() {
        return None;
    }
    Some((head.len(), elem_start))
}

fn match_collection_keyword_prefix(rest: &str) -> Option<usize> {
    let mut chars = rest.chars();
    let (Some(a), Some(b)) = (chars.next(), chars.next()) else {
        return None;
    };
    if (a.to_lowercase().eq(['и']) && b.to_lowercase().eq(['з']))
        || (a.eq_ignore_ascii_case(&'o') && b.eq_ignore_ascii_case(&'f'))
    {
        Some(a.len_utf8() + b.len_utf8())
    } else {
        None
    }
}

pub(super) fn starts_with_dash_marker(trimmed: &str) -> bool {
    trimmed.chars().next().is_some_and(|c| c == '-' || is_forbidden_dash(c))
}

fn strip_leading_dash_marker(
    line: &LeadingCommentLine,
    range: Range<usize>,
) -> (Range<usize>, Option<TextRange>, bool) {
    let slice = &line.text[range.clone()];
    let Some(first) = slice.chars().next() else {
        return (range, None, false);
    };
    if first != '-' && !is_forbidden_dash(first) {
        return (range, None, false);
    }
    let len = first.len_utf8();
    let dash =
        is_forbidden_dash(first).then(|| subslice_range(line, range.start..range.start + len));
    let after = &slice[len..];
    let lead = after.len() - after.trim_start().len();
    (range.start + len + lead..range.end, dash, true)
}

pub(super) fn parse_continuation_type_line(
    line: &LeadingCommentLine,
    range: Range<usize>,
) -> Option<ParsedTypeSlotLine> {
    let (inner, leading_dash, _) = strip_leading_dash_marker(line, range);
    let inner_slice = line.text[inner.clone()].trim();
    if inner_slice.is_empty() {
        return None;
    }
    let (types, mut desc_range, sep_dash) = parse_type_slot_and_desc(line, inner);
    if types.is_empty()
        || !types.iter().all(|t| t.is_hyperlink || is_likely_type_name(&t.bare_name))
        || (types.len() == 1
            && types[0].is_hyperlink
            && desc_range.is_some()
            && !hyperlink_slot_has_formal_target(&types[0].bare_name))
    {
        return None;
    }
    let mut forbidden_dashes = Vec::new();
    if let Some(d) = leading_dash {
        forbidden_dashes.push(d);
    }
    if let Some(d) = sep_dash {
        forbidden_dashes.push(d);
    }
    let description_element =
        extract_description_element(line, &types, &mut desc_range, &mut forbidden_dashes);
    Some(ParsedTypeSlotLine {
        slot: DocTypeSlot { types, description_element, description_see_links: Vec::new() },
        desc_range,
        forbidden_dashes,
    })
}

pub(super) fn parse_dotted_continuation_type_line(
    line: &LeadingCommentLine,
    range: Range<usize>,
) -> Option<ParsedTypeSlotLine> {
    let (types, desc_range, sep_dash) = parse_type_slot_and_desc(line, range);
    if types.len() == 1 && !types[0].is_hyperlink && is_qualified_type_name(&types[0].bare_name) {
        Some(ParsedTypeSlotLine {
            slot: DocTypeSlot {
                types,
                description_element: None,
                description_see_links: Vec::new(),
            },
            desc_range,
            forbidden_dashes: sep_dash.into_iter().collect(),
        })
    } else {
        None
    }
}

/// Checks whether a line starting with `См.`/`See` actually declares a comma-separated union
/// (`См. М.Ф, Строка - описание`) without materializing or cloning the description text.
pub(super) fn is_hyperlink_comma_union(trimmed: &str) -> bool {
    let type_line = trimmed.strip_prefix('-').map(str::trim).unwrap_or(trimmed);
    let slot = find_type_desc_separator(type_line)
        .map_or(type_line, |(sep_rel, _, _)| type_line[..sep_rel].trim_end());
    if !slot.contains(',') {
        return false;
    }
    let mut count = 0usize;
    for member in slot.split(',') {
        let member = member.trim().trim_end_matches(':').trim();
        if member.is_empty() {
            return false;
        }
        let valid = is_likely_type_name(member)
            || find_collection_split(member).is_some()
            || type_expr::parse_hyperlink_target(member).is_some();
        if !valid {
            return false;
        }
        count += 1;
    }
    count >= 2
}

pub(super) fn parse_return_types_line(
    line: &LeadingCommentLine,
    range: Range<usize>,
    allow_bare_hyperlink: bool,
) -> Option<ParsedTypeSlotLine> {
    let (inner, leading_dash, had_leading_dash) = strip_leading_dash_marker(line, range);
    let inner_slice = line.text[inner.clone()].trim();
    if inner_slice.is_empty() {
        return None;
    }
    let (types, mut desc_range, sep_dash) = parse_type_slot_and_desc(line, inner);
    if types.is_empty() {
        return None;
    }
    // Mirror `docs.rs::parse_returns`: once a return type is open, a bare `См. Цель`
    // continuation line extends that type's description rather than opening a second union
    // alternative; when no return type exists yet (including inline `Возвращаемое значение: См. …`),
    // the hyperlink itself opens the return slot.
    if types.len() == 1
        && types[0].is_hyperlink
        && ((!allow_bare_hyperlink && !had_leading_dash)
            || (desc_range.is_some() && !hyperlink_slot_has_formal_target(&types[0].bare_name)))
    {
        return None;
    }
    let all_valid = types
        .iter()
        .all(|t| t.is_hyperlink || t.has_element_type || is_likely_type_name(&t.bare_name));
    if !all_valid {
        return None;
    }
    let mut forbidden_dashes = Vec::new();
    if let Some(d) = leading_dash {
        forbidden_dashes.push(d);
    }
    if let Some(d) = sep_dash {
        forbidden_dashes.push(d);
    }
    let description_element =
        extract_description_element(line, &types, &mut desc_range, &mut forbidden_dashes);
    Some(ParsedTypeSlotLine {
        slot: DocTypeSlot { types, description_element, description_see_links: Vec::new() },
        desc_range,
        forbidden_dashes,
    })
}

fn hyperlink_slot_has_formal_target(bare_name: &str) -> bool {
    type_expr::parse_hyperlink_target(bare_name).is_some_and(|q| {
        q.segments().len() >= 2
            || q.first().as_str().chars().next().is_some_and(|c| c == '_' || c.is_uppercase())
    })
}

pub(super) fn parse_field_continuation_types(
    line: &LeadingCommentLine,
    range: Range<usize>,
) -> Option<ParsedTypeSlotLine> {
    let slice = &line.text[range.clone()];
    let trimmed_range = if split_type_description(slice).is_none() {
        let trimmed = slice.trim_end_matches(',').trim_end();
        range.start..range.start + trimmed.len()
    } else {
        range
    };
    parse_return_types_line(line, trimmed_range, /* allow_bare_hyperlink */ false)
}

pub(super) fn parse_map_entry_span(
    line: &LeadingCommentLine,
    range: Range<usize>,
) -> Option<ParsedMapEntry> {
    let item = &line.text[range.clone()];
    let close = find_closing_bsl_quote(item)?;
    let key = crate::extension_merge::unquote_bsl_string(&item[..=close]);
    let key_range = subslice_range(line, range.start..range.start + close + 1);
    let after_quote = &item[close + 1..];
    let lead = after_quote.len() - after_quote.trim_start().len();
    let dash_pos = range.start + close + 1 + lead;
    let dash_ch = line.text[dash_pos..].chars().next()?;
    let dash_forbidden = is_forbidden_dash(dash_ch);
    if dash_ch != '-' && !dash_forbidden {
        return None;
    }
    let dash_end = dash_pos + dash_ch.len_utf8();
    let after_dash = &line.text[dash_end..range.end];
    if !after_dash.starts_with(char::is_whitespace) {
        return None;
    }
    let rest_lead = after_dash.len() - after_dash.trim_start().len();
    let rest_start = dash_end + rest_lead;

    let mut dashes = Vec::new();
    if dash_forbidden {
        dashes.push(subslice_range(line, dash_pos..dash_end));
    }
    let (types, mut desc_range, sep_dash) = parse_type_slot_and_desc(line, rest_start..range.end);
    if let Some(d) = sep_dash {
        dashes.push(d);
    }
    let description_element =
        extract_description_element(line, &types, &mut desc_range, &mut dashes);
    let mut description_see_links = Vec::new();
    if let Some(desc_range) = desc_range {
        let links = collect_line_see_links(line, desc_range.clone());
        let scan_end = links
            .first()
            .map(|l| usize::from(l.marker_range.start()) - usize::from(line.content_start))
            .unwrap_or(desc_range.end);
        if scan_end > desc_range.start {
            collect_forbidden_dashes(line, desc_range.start..scan_end, &mut dashes);
        }
        description_see_links = links;
    }
    Some(ParsedMapEntry {
        entry: DocMapEntrySpan {
            key,
            key_range,
            slot: DocTypeSlot { types, description_element, description_see_links },
        },
        forbidden_dashes: dashes,
    })
}

/// Finds the closing `"` of a BSL string literal starting at byte 0 of `item` (`""` is escaped).
fn find_closing_bsl_quote(item: &str) -> Option<usize> {
    if !item.starts_with('"') {
        return None;
    }
    let mut chars = item.char_indices().skip(1).peekable();
    loop {
        let (index, ch) = chars.next()?;
        if ch != '"' {
            continue;
        }
        if chars.peek().is_some_and(|(_, next)| *next == '"') {
            chars.next();
            continue;
        }
        return Some(index);
    }
}

/// Collects `См.`/`See` references from a documentation line while skipping a leading
/// quoted map key (`* "См.Схемы.Код" - Строка`). If the quote is unclosed or the map entry
/// separator is malformed, references outside the closed string literal are still scanned.
pub(super) fn collect_see_links_outside_quoted_key(
    line: &LeadingCommentLine,
) -> Vec<DocSeeLinkSpan> {
    let trimmed = line.text.trim_start();
    let trim_start = line.text.len() - trimmed.len();
    if let Some(level) = fields::marker_depth(trimmed) {
        let after_stars = &line.text[trim_start + level..];
        let item_lead = after_stars.len() - after_stars.trim_start().len();
        let item_start = trim_start + level + item_lead;
        if let Some(close_rel) = find_closing_bsl_quote(&line.text[item_start..]) {
            let after_quote = item_start + close_rel + 1;
            return collect_line_see_links(line, after_quote..line.text.len());
        }
    }
    collect_line_see_links(line, 0..line.text.len())
}

pub(super) fn looks_like_formal_field_line(trimmed: &str) -> bool {
    let Some(level) = fields::marker_depth(trimmed) else {
        return false;
    };
    let rest = trimmed[level..].trim_start();
    if rest.starts_with('"') {
        return fields::parse_map_entry(rest).is_some();
    }
    let Some((dash_rel, dash_len, _)) = find_separator_dash(rest) else {
        return false;
    };
    let name = rest[..dash_rel].trim();
    if !is_likely_parameter_name(name) {
        return false;
    }
    let after_dash = rest[dash_rel + dash_len..].trim();
    let type_slot = split_type_description(after_dash)
        .map_or(after_dash, |(ty, _)| ty)
        .trim()
        .trim_end_matches(':')
        .trim();
    if type_slot.is_empty() {
        return false;
    }
    type_slot.split(',').all(|part| {
        let part = part.trim();
        !part.is_empty()
            && (is_likely_type_name(part)
                || parse_collection_type(part).is_some()
                || type_expr::see_reference_of(part).is_some())
    })
}

pub(super) fn collect_forbidden_dashes(
    line: &LeadingCommentLine,
    range: Range<usize>,
    out: &mut Vec<TextRange>,
) {
    let slice = &line.text[range.clone()];
    for (idx, ch) in slice.char_indices() {
        if is_forbidden_dash(ch) {
            let abs = range.start + idx;
            out.push(subslice_range(line, abs..abs + ch.len_utf8()));
        }
    }
}

fn scan_see_links(
    slice: &str,
    base: TextSize,
    context: DocSeeLinkContext,
    collection_elem_override: Option<bool>,
) -> Vec<DocSeeLinkSpan> {
    see_reference_ranges(slice)
        .into_iter()
        .map(|(marker, target)| {
            let target_str = &slice[target.clone()];
            let after_target = &slice[target.end..];
            let is_url = after_target.starts_with("://")
                && matches!(target_str.to_ascii_lowercase().as_str(), "http" | "https" | "ftp");
            DocSeeLinkSpan {
                marker_range: TextRange::new(
                    base + TextSize::from(marker.start as u32),
                    base + TextSize::from(marker.end as u32),
                ),
                target_range: TextRange::new(
                    base + TextSize::from(target.start as u32),
                    base + TextSize::from(target.end as u32),
                ),
                target: target_str.to_string(),
                qualified_target: if is_url {
                    None
                } else {
                    type_expr::parse_qualified_name(target_str)
                },
                has_space_after_marker: target.start > marker.end,
                followed_by_parens: after_target.starts_with('('),
                is_url,
                is_collection_element_link: collection_elem_override
                    .unwrap_or_else(|| ends_with_collection_keyword(&slice[..marker.start])),
                context,
            }
        })
        .collect()
}

pub(super) fn collect_type_span_see_links(
    ty: &DocTypeSpan,
    is_collection_element_link: bool,
) -> Vec<DocSeeLinkSpan> {
    let base = ty.name_range.start();
    scan_see_links(
        &ty.bare_name,
        base,
        DocSeeLinkContext::TypeSlot,
        Some(is_collection_element_link),
    )
    .into_iter()
    .filter(|link| link.marker_range.start() == base)
    .take(1)
    .collect()
}

pub(super) fn collect_line_see_links(
    line: &LeadingCommentLine,
    range: Range<usize>,
) -> Vec<DocSeeLinkSpan> {
    scan_see_links(
        &line.text[range.clone()],
        line.content_start + TextSize::from(range.start as u32),
        DocSeeLinkContext::Description,
        None,
    )
}

pub(super) fn ends_with_collection_keyword(text: &str) -> bool {
    let trimmed = text.trim_end();
    for kw in ["из", "of"] {
        if let Some(prefix_len) = trimmed.len().checked_sub(kw.len()) {
            if trimmed.is_char_boundary(prefix_len)
                && stdx::case::eq_ignore_case(&trimmed[prefix_len..], kw)
                && trimmed[..prefix_len]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
            {
                return true;
            }
        }
    }
    false
}

pub(super) fn line_ends_with_see_link(line: &LeadingCommentLine, links: &[DocSeeLinkSpan]) -> bool {
    let trimmed_end = line.text.trim_end().len();
    links.last().is_some_and(|l| {
        let link_end = usize::from(l.target_range.end()) - usize::from(line.content_start);
        link_end <= trimmed_end
            && line.text[link_end..trimmed_end]
                .trim_matches(|c: char| matches!(c, '(' | ')' | '.' | ';' | ',' | ' ' | '\t'))
                .is_empty()
    })
}

pub(super) fn trimmed_line_range(line: &LeadingCommentLine) -> TextRange {
    let trimmed = line.text.trim();
    let lead = line.text.len() - line.text.trim_start().len();
    subslice_range(line, lead..lead + trimmed.len())
}

pub(super) fn subslice_range(line: &LeadingCommentLine, range: Range<usize>) -> TextRange {
    TextRange::new(
        line.content_start + TextSize::from(range.start as u32),
        line.content_start + TextSize::from(range.end as u32),
    )
}
