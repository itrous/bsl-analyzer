//! Spanned structural view of a method's BSLDoc comment built on top of `docs.rs` rules.
//!
//! Keeps exact source byte ranges for sections, parameters, fields, type slots, descriptions,
//! forbidden dashes, and `См.`/`See` references so documentation diagnostics share the single
//! BSLDoc grammar (`split_section_markers`, `is_hyperlink_line`, `see_reference_ranges`,
//! `fields::*`, `type_expr::*`) without duplicating section/slot semantics.

use std::ops::Range;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use syntax::{
    comment_runs, extract_leading_comment_lines_with_ranges_at_offset, CommentRun,
    LeadingCommentLine, Parse, SyntaxNode, TextRange,
};

use super::structure_lines::{
    collect_forbidden_dashes, collect_line_see_links, collect_see_links_outside_quoted_key,
    ends_with_collection_keyword, extract_description_element, is_hyperlink_comma_union,
    line_ends_with_see_link, looks_like_formal_field_line, parse_continuation_type_line,
    parse_dotted_continuation_type_line, parse_field_continuation_types, parse_field_entry_line,
    parse_map_entry_span, parse_parameter_entry_line, parse_return_types_line,
    starts_with_dash_marker, subslice_range, trimmed_line_range,
};
use super::{
    fields, has_structural_section, is_hyperlink_line, is_likely_type_name, split_section_markers,
    Section,
};
use crate::{item_tree::ItemTree, MethodId, ModuleData, QualifiedName};

pub use super::structure_lines::{is_bsl_identifier, split_leading_param_candidate};

/// Map of spanned documentation structures for all documented methods in a module.
pub type ModuleDocStructures = FxHashMap<MethodId, MethodDocStructure>;

/// Spanned structural analysis of one method's leading documentation comment block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodDocStructure {
    /// Total number of lines in the leading comment block (including empty `//` lines).
    pub line_count: usize,
    /// Full byte range of the last comment line in the block.
    pub last_line_range: TextRange,
    /// Whether the last comment line immediately before the method is an empty `//`.
    pub ends_with_empty_line: bool,
    /// Whether the entire comment is a hyperlink (`// См. ...` / `// See ...`).
    pub is_hyperlink: bool,
    /// Whether a `Параметры:` / `Parameters:` section header is present (even if empty).
    pub has_parameters_section: bool,
    /// Root description (purpose) lines before the first section header.
    pub root_description: DescriptionSpan,
    /// Parsed entries in `Parameters:` section(s).
    pub parameters: Vec<DocEntrySpan>,
    /// Parsed type slots in `Returns:` section(s).
    pub return_slots: Vec<DocTypeSlot>,
    /// Forbidden non-ASCII dash characters in parameter/field/type separators or first text parts.
    pub forbidden_dashes: Vec<TextRange>,
    /// Formal `* Field - Type` lines that appeared outside any owning type definition.
    pub misplaced_field_lines: Vec<TextRange>,
    /// Every `См.`/`See` reference outside code sections (`Examples`, `CallOptions`).
    pub see_links: Vec<DocSeeLinkSpan>,
    /// All multiline prose descriptions (root, parameter, field, return) outside code sections.
    pub multiline_descriptions: Vec<DescriptionSpan>,
}

/// Spanned lines of a prose description block.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DescriptionSpan {
    /// Trimmed text and exact file range of every non-empty line in this description.
    pub lines: Vec<(String, TextRange)>,
    /// Whether the last non-empty line ends directly with a `См.`/`See` link.
    pub last_line_ends_with_see_link: bool,
}

impl DescriptionSpan {
    pub fn non_empty_lines(&self) -> usize {
        self.lines.len()
    }

    pub fn last_line(&self) -> Option<(&str, TextRange)> {
        self.lines.last().map(|(text, range)| (text.as_str(), *range))
    }
}

/// One type-declaration line (possibly a comma union like `Массив, Неопределено`) together
/// with its shared description links and optional shared `из`/`of` element declared in the
/// description. Shared facts live once on the slot rather than being cloned per alternative.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocTypeSlot {
    pub types: Vec<DocTypeSpan>,
    pub description_element: Option<DocTypeSpan>,
    pub description_see_links: Vec<DocSeeLinkSpan>,
}

/// A documented parameter entry (`Name - Types - description`) with its source spans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocEntrySpan {
    pub name: String,
    pub name_range: TextRange,
    pub slots: Vec<DocTypeSlot>,
}

/// A documented `* Field - Types` entry inside a container type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocFieldSpan {
    pub name: String,
    pub name_range: TextRange,
    pub slots: Vec<DocTypeSlot>,
}

/// A documented `* "key" - Types` map entry inside a `Соответствие`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocMapEntrySpan {
    pub key: String,
    pub key_range: TextRange,
    pub slot: DocTypeSlot,
}

/// A single documented type alternative with its source span, nested elements, and fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocTypeSpan {
    /// Bare type name (e.g. `"Массив"`, `"Структура"`, `"Соответствие"`), trimmed of `:`.
    pub bare_name: String,
    /// Exact byte range of `bare_name` in the source file.
    pub name_range: TextRange,
    /// Whether the type declared an element type via `из <T>` / `of <T>`.
    pub has_element_type: bool,
    /// Element types parsed from `из <T>` / `of <T>` (recursively structured).
    pub element_types: Vec<DocTypeSpan>,
    /// Whether this type alternative itself is a `См.`/`See` link.
    pub is_hyperlink: bool,
    /// Direct `*` fields attached to this type.
    pub fields: Vec<DocFieldSpan>,
    /// Direct `* "key" - Type` map entries attached to this type.
    pub map_entries: Vec<DocMapEntrySpan>,
}

/// A `См.` / `See` reference found in a documentation comment line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocSeeLinkSpan {
    pub marker_range: TextRange,
    pub target_range: TextRange,
    pub target: String,
    /// Validated qualified name (`None` for URLs or malformed targets such as `Схемы..Создать`).
    pub qualified_target: Option<QualifiedName>,
    pub has_space_after_marker: bool,
    pub followed_by_parens: bool,
    pub is_url: bool,
    /// Whether the link is directly preceded by `из` / `of` (describing a collection's
    /// element type rather than the container type itself).
    pub is_collection_element_link: bool,
}

/// Whether `c` is a non-ASCII dash character that should be written as ASCII `-` in BSLDoc.
pub fn is_forbidden_dash(c: char) -> bool {
    matches!(
        c,
        '\u{2010}'
            | '\u{2011}'
            | '\u{2012}'
            | '\u{2013}'
            | '\u{2014}'
            | '\u{2015}'
            | '\u{2212}'
            | '\u{FE58}'
            | '\u{FE63}'
            | '\u{FF0D}'
    )
}

/// Collects spanned documentation structures for all documented methods of a module once.
pub fn collect_module_doc_structures(
    parse: &Parse<SyntaxNode>,
    tree: &ItemTree,
    module_data: &ModuleData,
    file_text: &str,
) -> Arc<ModuleDocStructures> {
    let runs = comment_runs(&parse.syntax_node());
    let mut out = FxHashMap::default();
    for id in module_data.procedures.iter().chain(module_data.functions.iter()) {
        if let Some(structure) = compute_method_doc_structure(&runs, tree, *id, file_text) {
            out.insert(*id, structure);
        }
    }
    Arc::new(out)
}

/// Computes spanned structural facts for `method_id`'s leading BSLDoc comment, if present.
pub fn compute_method_doc_structure(
    comment_runs: &[CommentRun],
    tree: &ItemTree,
    method_id: MethodId,
    file_text: &str,
) -> Option<MethodDocStructure> {
    let source_range = tree.method(method_id.local_id)?.source_range();
    let offset: usize = source_range.start().into();
    let lines =
        extract_leading_comment_lines_with_ranges_at_offset(offset, file_text, comment_runs)?;
    analyze_method_doc_lines(&lines)
}

/// Analyzes leading comment lines (with exact source ranges) using the `docs.rs` grammar.
pub fn analyze_method_doc_lines(lines: &[LeadingCommentLine]) -> Option<MethodDocStructure> {
    if lines.is_empty() {
        return None;
    }

    let last = lines.last()?;
    let line_count = lines.len();
    let last_line_range = last.comment_range;
    let ends_with_empty_line = last.text.trim().is_empty();

    let raw_texts: Vec<String> = lines.iter().map(|l| l.text.clone()).collect();
    let line_refs: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
    let is_hyperlink = is_hyperlink_block(&raw_texts);
    let section_markers = split_section_markers(&line_refs);

    let mut out = MethodDocStructure {
        line_count,
        last_line_range,
        ends_with_empty_line,
        is_hyperlink,
        has_parameters_section: false,
        root_description: DescriptionSpan::default(),
        parameters: Vec::new(),
        return_slots: Vec::new(),
        forbidden_dashes: Vec::new(),
        misplaced_field_lines: Vec::new(),
        see_links: Vec::new(),
        multiline_descriptions: Vec::new(),
    };

    let purpose_end = section_markers.first().map(|m| m.index).unwrap_or(lines.len());

    if is_hyperlink {
        for line in &lines[..purpose_end] {
            out.see_links.extend(collect_see_links_outside_quoted_key(line));
        }
        for (idx, marker) in section_markers.iter().enumerate() {
            if matches!(marker.section, Section::Examples | Section::CallOptions) {
                continue;
            }
            let end_idx = section_markers.get(idx + 1).map(|m| m.index).unwrap_or(lines.len());
            for line in &lines[marker.index..end_idx] {
                out.see_links.extend(collect_see_links_outside_quoted_key(line));
            }
        }
        return Some(out);
    }

    for line in &lines[..purpose_end] {
        let trimmed = line.text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let range = trimmed_line_range(line);
        let links = collect_see_links_outside_quoted_key(line);
        let ends_with_link = line_ends_with_see_link(line, &links);
        out.see_links.extend(links);
        if looks_like_formal_field_line(trimmed) {
            out.misplaced_field_lines.push(range);
        }
        out.root_description.lines.push((trimmed.to_string(), range));
        out.root_description.last_line_ends_with_see_link = ends_with_link;
    }
    if out.root_description.non_empty_lines() >= 2 {
        out.multiline_descriptions.push(out.root_description.clone());
    }

    for (idx, marker) in section_markers.iter().enumerate() {
        let end_idx = section_markers.get(idx + 1).map(|m| m.index).unwrap_or(lines.len());
        let body = &lines[marker.index + 1..end_idx];

        match marker.section {
            Section::Parameters => {
                out.has_parameters_section = true;
                parse_parameters_section(body, &mut out);
            }
            Section::Returns => {
                let header_line = &lines[marker.index];
                let inline_line = marker.inline_payload.as_ref().and_then(|p| {
                    let trimmed = header_line.text.trim();
                    let trim_start = header_line.text.len() - header_line.text.trim_start().len();
                    trimmed.len().checked_sub(p.len()).map(|rel| (header_line, trim_start + rel))
                });
                parse_returns_section(inline_line, body, &mut out);
            }
            Section::Deprecated => {
                for line in &lines[marker.index..end_idx] {
                    out.see_links.extend(collect_see_links_outside_quoted_key(line));
                }
            }
            Section::Examples | Section::CallOptions => {}
        }
    }

    Some(out)
}

fn is_hyperlink_block(comments: &[String]) -> bool {
    if let Some(first_non_empty) = comments.iter().find(|c| !c.trim().is_empty()) {
        if is_hyperlink_line(first_non_empty.trim()) {
            return true;
        }
    }
    if let Some(last_non_empty) = comments.iter().rev().find(|c| !c.trim().is_empty()) {
        if is_hyperlink_line(last_non_empty.trim()) && !has_structural_section(comments) {
            return true;
        }
    }
    false
}

/// Active description accumulator for a parameter, return, or field type slot.
#[derive(Default)]
struct ActiveDesc {
    span: DescriptionSpan,
    seen_non_text_part: bool,
}

impl ActiveDesc {
    fn reset(&mut self, multiline_out: &mut Vec<DescriptionSpan>) {
        if self.span.non_empty_lines() >= 2 {
            multiline_out.push(std::mem::take(&mut self.span));
        } else {
            self.span = DescriptionSpan::default();
        }
        self.seen_non_text_part = false;
    }

    fn push_fragment(
        &mut self,
        line: &LeadingCommentLine,
        byte_range: Range<usize>,
        forbidden_dashes: &mut Vec<TextRange>,
        all_see_links: &mut [DocSeeLinkSpan],
        active_slot: Option<&mut DocTypeSlot>,
    ) {
        let slice = &line.text[byte_range.clone()];
        let trimmed = slice.trim();
        if trimmed.is_empty() {
            return;
        }
        let lead = slice.len() - slice.trim_start().len();
        let trimmed_start = byte_range.start + lead;
        let trimmed_end = trimmed_start + trimmed.len();
        let range = subslice_range(line, trimmed_start..trimmed_end);

        let mut links = collect_line_see_links(line, trimmed_start..trimmed_end);
        let first_link_rel = links
            .first()
            .map(|l| usize::from(l.marker_range.start()) - usize::from(line.content_start));
        if first_link_rel == Some(trimmed_start)
            && self.span.lines.last().is_some_and(|(prev, _)| ends_with_collection_keyword(prev))
        {
            links[0].is_collection_element_link = true;
            if let Some(existing) =
                all_see_links.iter_mut().rev().find(|l| l.marker_range == links[0].marker_range)
            {
                existing.is_collection_element_link = true;
            }
        }

        if !self.seen_non_text_part {
            let scan_end = first_link_rel.unwrap_or(trimmed_end);
            if scan_end > trimmed_start {
                collect_forbidden_dashes(line, trimmed_start..scan_end, forbidden_dashes);
            }
            if first_link_rel.is_some() {
                self.seen_non_text_part = true;
            }
        }

        let ends_with_link = links.last().is_some_and(|l| {
            let tail = &line.text
                [usize::from(l.target_range.end()) - usize::from(line.content_start)..trimmed_end];
            tail.trim_matches(|c: char| matches!(c, '(' | ')' | '.' | ';' | ',' | ' ' | '\t'))
                .is_empty()
        });

        if let Some(slot) = active_slot {
            slot.description_see_links.extend(links);
        }

        self.span.lines.push((trimmed.to_string(), range));
        self.span.last_line_ends_with_see_link = ends_with_link;
    }
}

fn push_continuation_line(
    active_desc: &mut ActiveDesc,
    line: &LeadingCommentLine,
    range: Range<usize>,
    forbidden_dashes: &mut Vec<TextRange>,
    all_see_links: &mut [DocSeeLinkSpan],
    mut active_slot: Option<&mut DocTypeSlot>,
) {
    let mut remaining = Some(range);
    if active_desc.span.non_empty_lines() == 0 {
        if let Some(slot) = active_slot.as_deref_mut().filter(|s| s.description_element.is_none()) {
            slot.description_element =
                extract_description_element(line, &slot.types, &mut remaining, forbidden_dashes);
        }
    }
    if let Some(desc_range) = remaining {
        active_desc.push_fragment(line, desc_range, forbidden_dashes, all_see_links, active_slot);
    }
}

fn last_type_in_slots(slots: &mut [DocTypeSlot]) -> Option<&mut DocTypeSpan> {
    slots.last_mut().and_then(|slot| slot.types.last_mut())
}

fn parse_parameters_section(lines: &[LeadingCommentLine], out: &mut MethodDocStructure) {
    let mut current_param: Option<DocEntrySpan> = None;
    let mut active_desc = ActiveDesc::default();
    let mut cursor = 0;

    while let Some(line) = lines.get(cursor) {
        let trimmed = line.text.trim();
        cursor += 1;

        if trimmed.is_empty() {
            continue;
        }

        if trimmed.starts_with('*') {
            cursor -= 1;
            active_desc.reset(&mut out.multiline_descriptions);
            if let Some(last_type) =
                current_param.as_mut().and_then(|p| last_type_in_slots(&mut p.slots))
            {
                let (fields, entries) = parse_field_block(lines, &mut cursor, out);
                last_type.fields.extend(fields);
                last_type.map_entries.extend(entries);
                continue;
            }
            let orphan_line = &lines[cursor];
            cursor += 1;
            out.see_links.extend(collect_see_links_outside_quoted_key(orphan_line));
            if looks_like_formal_field_line(orphan_line.text.trim()) {
                out.misplaced_field_lines.push(trimmed_line_range(orphan_line));
            }
            continue;
        }

        out.see_links.extend(collect_line_see_links(line, 0..line.text.len()));

        let trim_start = line.text.len() - line.text.trim_start().len();
        let trim_end = trim_start + trimmed.len();

        if current_param.is_some() && starts_with_dash_marker(trimmed) {
            if let Some(parsed) = parse_continuation_type_line(line, trim_start..trim_end) {
                out.forbidden_dashes.extend(parsed.forbidden_dashes);
                active_desc.reset(&mut out.multiline_descriptions);
                if let Some(param) = current_param.as_mut() {
                    param.slots.push(parsed.slot);
                    if let Some(desc_range) = parsed.desc_range {
                        active_desc.push_fragment(
                            line,
                            desc_range,
                            &mut out.forbidden_dashes,
                            &mut out.see_links,
                            param.slots.last_mut(),
                        );
                    }
                }
                continue;
            }
        }

        if current_param.is_some() {
            if let Some(parsed) = parse_dotted_continuation_type_line(line, trim_start..trim_end) {
                out.forbidden_dashes.extend(parsed.forbidden_dashes);
                active_desc.reset(&mut out.multiline_descriptions);
                if let Some(param) = current_param.as_mut() {
                    param.slots.push(parsed.slot);
                    if let Some(desc_range) = parsed.desc_range {
                        active_desc.push_fragment(
                            line,
                            desc_range,
                            &mut out.forbidden_dashes,
                            &mut out.see_links,
                            param.slots.last_mut(),
                        );
                    }
                }
                continue;
            }
        }

        if let Some((entry, desc_range, dashes)) =
            parse_parameter_entry_line(line, trim_start..trim_end)
        {
            active_desc.reset(&mut out.multiline_descriptions);
            if let Some(prev) = current_param.take() {
                out.parameters.push(prev);
            }
            out.forbidden_dashes.extend(dashes);
            current_param = Some(entry);
            if let Some(desc_range) = desc_range {
                if let Some(param) = current_param.as_mut() {
                    active_desc.push_fragment(
                        line,
                        desc_range,
                        &mut out.forbidden_dashes,
                        &mut out.see_links,
                        param.slots.last_mut(),
                    );
                }
            }
            continue;
        }

        if let Some(param) = current_param.as_mut() {
            push_continuation_line(
                &mut active_desc,
                line,
                trim_start..trim_end,
                &mut out.forbidden_dashes,
                &mut out.see_links,
                param.slots.last_mut(),
            );
        }
    }

    active_desc.reset(&mut out.multiline_descriptions);
    if let Some(prev) = current_param {
        out.parameters.push(prev);
    }
}

fn parse_returns_section(
    inline: Option<(&LeadingCommentLine, usize)>,
    lines: &[LeadingCommentLine],
    out: &mut MethodDocStructure,
) {
    let section_start = out.return_slots.len();
    let mut active_desc = ActiveDesc::default();

    if let Some((line, start)) = inline {
        out.see_links.extend(collect_line_see_links(line, 0..line.text.len()));
        let trimmed = line.text[start..].trim();
        if !trimmed.is_empty() {
            let lead = line.text[start..].len() - line.text[start..].trim_start().len();
            let s = start + lead;
            let e = s + trimmed.len();
            handle_return_line(line, s..e, section_start, &mut active_desc, out);
        }
    }

    // Whole-section hyperlink return (`// Возвращаемое значение:\n//  См. Модуль.Метод`)
    if out.return_slots.len() == section_start {
        for line in lines {
            let trimmed = line.text.trim();
            if trimmed.is_empty() {
                continue;
            }
            if is_hyperlink_line(trimmed) && !is_hyperlink_comma_union(trimmed) {
                for l in lines {
                    out.see_links.extend(collect_see_links_outside_quoted_key(l));
                }
                let range = trimmed_line_range(line);
                out.return_slots.push(DocTypeSlot {
                    types: vec![DocTypeSpan {
                        bare_name: trimmed.to_string(),
                        name_range: range,
                        has_element_type: false,
                        element_types: Vec::new(),
                        is_hyperlink: true,
                        fields: Vec::new(),
                        map_entries: Vec::new(),
                    }],
                    description_element: None,
                    description_see_links: Vec::new(),
                });
                return;
            }
            break;
        }
    }

    let mut cursor = 0;
    while let Some(line) = lines.get(cursor) {
        let trimmed = line.text.trim();
        cursor += 1;

        if trimmed.is_empty() {
            continue;
        }

        if trimmed.starts_with('*') {
            cursor -= 1;
            active_desc.reset(&mut out.multiline_descriptions);
            if out.return_slots.len() > section_start {
                let (fields, entries) = parse_field_block(lines, &mut cursor, out);
                if let Some(last_type) = last_type_in_slots(&mut out.return_slots) {
                    last_type.fields.extend(fields);
                    last_type.map_entries.extend(entries);
                }
                continue;
            }
            let orphan_line = &lines[cursor];
            cursor += 1;
            out.see_links.extend(collect_see_links_outside_quoted_key(orphan_line));
            if looks_like_formal_field_line(orphan_line.text.trim()) {
                out.misplaced_field_lines.push(trimmed_line_range(orphan_line));
            }
            continue;
        }

        out.see_links.extend(collect_line_see_links(line, 0..line.text.len()));
        let trim_start = line.text.len() - line.text.trim_start().len();
        let trim_end = trim_start + trimmed.len();
        handle_return_line(line, trim_start..trim_end, section_start, &mut active_desc, out);
    }

    active_desc.reset(&mut out.multiline_descriptions);
}

fn handle_return_line(
    line: &LeadingCommentLine,
    range: Range<usize>,
    section_start: usize,
    active_desc: &mut ActiveDesc,
    out: &mut MethodDocStructure,
) {
    let allow_bare_hyperlink = out.return_slots.len() == section_start;
    if let Some(parsed) = parse_return_types_line(line, range.clone(), allow_bare_hyperlink) {
        active_desc.reset(&mut out.multiline_descriptions);
        out.forbidden_dashes.extend(parsed.forbidden_dashes);
        out.return_slots.push(parsed.slot);
        if let Some(desc_range) = parsed.desc_range {
            active_desc.push_fragment(
                line,
                desc_range,
                &mut out.forbidden_dashes,
                &mut out.see_links,
                out.return_slots.last_mut(),
            );
        }
        return;
    }

    if out.return_slots.len() == section_start {
        let slice = &line.text[range.clone()];
        let stripped = slice.trim_end_matches(['.', ',', ';', ':', '!', '?']).trim();
        if !stripped.is_empty() && is_likely_type_name(stripped) {
            let s = range.start;
            let e = s + stripped.len();
            out.return_slots.push(DocTypeSlot {
                types: vec![DocTypeSpan {
                    bare_name: stripped.to_string(),
                    name_range: subslice_range(line, s..e),
                    has_element_type: false,
                    element_types: Vec::new(),
                    is_hyperlink: false,
                    fields: Vec::new(),
                    map_entries: Vec::new(),
                }],
                description_element: None,
                description_see_links: Vec::new(),
            });
            return;
        }
    }

    if out.return_slots.len() > section_start {
        if let Some(active_slot) = out.return_slots.last_mut() {
            push_continuation_line(
                active_desc,
                line,
                range,
                &mut out.forbidden_dashes,
                &mut out.see_links,
                Some(active_slot),
            );
        }
    }
}

fn parse_field_block(
    lines: &[LeadingCommentLine],
    cursor: &mut usize,
    out: &mut MethodDocStructure,
) -> (Vec<DocFieldSpan>, Vec<DocMapEntrySpan>) {
    let Some(level) = lines.get(*cursor).and_then(|l| fields::marker_depth(l.text.trim())) else {
        return (Vec::new(), Vec::new());
    };
    parse_fields_at_level(lines, cursor, level, out)
}

fn parse_fields_at_level(
    lines: &[LeadingCommentLine],
    cursor: &mut usize,
    level: usize,
    out: &mut MethodDocStructure,
) -> (Vec<DocFieldSpan>, Vec<DocMapEntrySpan>) {
    let mut fields_out = Vec::<DocFieldSpan>::new();
    let mut entries_out = Vec::<DocMapEntrySpan>::new();
    let mut current: Option<usize> = None;
    let mut field_indent = fields::indentation(&lines[*cursor].text);
    let mut open_union = false;
    let mut active_desc = ActiveDesc::default();

    while let Some(line) = lines.get(*cursor) {
        let trimmed = line.text.trim();
        if trimmed.is_empty() {
            *cursor += 1;
            continue;
        }
        if let Some(marker_level) = fields::marker_depth(trimmed) {
            if marker_level < level {
                break;
            }
            if marker_level > level {
                active_desc.reset(&mut out.multiline_descriptions);
                let (nested, nested_entries) =
                    parse_fields_at_level(lines, cursor, marker_level, out);
                if let Some(last_type) =
                    current.and_then(|idx| last_type_in_slots(&mut fields_out[idx].slots))
                {
                    last_type.fields.extend(nested);
                    last_type.map_entries.extend(nested_entries);
                }
                continue;
            }

            active_desc.reset(&mut out.multiline_descriptions);
            out.see_links.extend(collect_see_links_outside_quoted_key(line));

            let trim_start = line.text.len() - line.text.trim_start().len();
            let after_stars_start = trim_start + level;
            let after_stars = &line.text[after_stars_start..];
            let item_lead = after_stars.len() - after_stars.trim_start().len();
            let item_start = after_stars_start + item_lead;
            let item_end = trim_start + trimmed.len();
            let item = &line.text[item_start..item_end];

            current = if item.starts_with('"') {
                if let Some(parsed) = parse_map_entry_span(line, item_start..item_end) {
                    out.forbidden_dashes.extend(parsed.forbidden_dashes);
                    entries_out.push(parsed.entry);
                }
                None
            } else if let Some((entry, desc_range, dashes)) =
                parse_field_entry_line(line, item_start..item_end)
            {
                out.forbidden_dashes.extend(dashes);
                let field = DocFieldSpan {
                    name: entry.name,
                    name_range: entry.name_range,
                    slots: entry.slots,
                };
                fields_out.push(field);
                let idx = fields_out.len() - 1;
                if let Some(desc_range) = desc_range {
                    active_desc.push_fragment(
                        line,
                        desc_range,
                        &mut out.forbidden_dashes,
                        &mut out.see_links,
                        fields_out[idx].slots.last_mut(),
                    );
                }
                Some(idx)
            } else {
                None
            };
            field_indent = fields::indentation(&line.text);
            open_union = fields::field_union_is_open(trimmed);
        } else if fields::indentation(&line.text) > field_indent {
            out.see_links.extend(collect_line_see_links(line, 0..line.text.len()));
            let trim_start = line.text.len() - line.text.trim_start().len();
            let trim_end = trim_start + trimmed.len();
            if let Some(idx) = current {
                let field = &mut fields_out[idx];
                let continuation = (open_union || starts_with_dash_marker(trimmed))
                    .then(|| parse_field_continuation_types(line, trim_start..trim_end))
                    .flatten();
                if let Some(parsed) = continuation {
                    active_desc.reset(&mut out.multiline_descriptions);
                    out.forbidden_dashes.extend(parsed.forbidden_dashes);
                    field.slots.push(parsed.slot);
                    open_union = fields::type_union_is_open(trimmed);
                    if let Some(desc_range) = parsed.desc_range {
                        active_desc.push_fragment(
                            line,
                            desc_range,
                            &mut out.forbidden_dashes,
                            &mut out.see_links,
                            field.slots.last_mut(),
                        );
                    }
                } else {
                    open_union = false;
                    push_continuation_line(
                        &mut active_desc,
                        line,
                        trim_start..trim_end,
                        &mut out.forbidden_dashes,
                        &mut out.see_links,
                        field.slots.last_mut(),
                    );
                }
            }
        } else {
            break;
        }
        *cursor += 1;
    }

    active_desc.reset(&mut out.multiline_descriptions);
    (fields_out, entries_out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use syntax::comment_runs;

    fn analyze(code: &str) -> MethodDocStructure {
        let parse = parser::parse(code);
        let runs = comment_runs(&parse.syntax_node());
        let tree = crate::item_tree::ItemTree::from_parse(&parse);
        let method_id = MethodId {
            module: crate::ModuleId::new(vfs::FileId(0)),
            local_id: crate::MethodKey::first("Тест"),
        };
        compute_method_doc_structure(&runs, &tree, method_id, code).expect("method doc structure")
    }

    #[test]
    fn parses_forbidden_dash_and_duplicate_sibling_fields() {
        let code = r#"// Параметры:
//  Данные - Структура:
//   * Код — Число - Код.
//   * код - Число - Дубль поля.
Процедура Тест(Данные)
КонецПроцедуры"#;
        let s = analyze(code);
        assert_eq!(s.forbidden_dashes.len(), 1);
        assert_eq!(&code[s.forbidden_dashes[0]], "—");
        assert_eq!(s.parameters.len(), 1);
        let fields = &s.parameters[0].slots[0].types[0].fields;
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].name, "Код");
        assert_eq!(fields[1].name, "код");
    }

    #[test]
    fn stops_forbidden_dash_scan_at_see_link() {
        let code = r#"// Описание — допустимое тире в корне.
// Параметры:
//  Данные - Строка - см. Схемы.Создать — после ссылки не проверяется.
Процедура Тест(Данные)
КонецПроцедуры"#;
        let s = analyze(code);
        assert!(s.forbidden_dashes.is_empty());
    }

    #[test]
    fn detects_collection_nested_element_and_key_value() {
        let code = r#"// Параметры:
//  А - Массив из Массив - вложенный.
//  Б - Соответствие из КлючИЗначение:
//   * Ключ - Строка - к.
//   * ЛишнееПоле - Число - лишнее.
Процедура Тест(А, Б)
КонецПроцедуры"#;
        let s = analyze(code);
        assert!(s.parameters[0].slots[0].types[0].has_element_type);
        assert_eq!(s.parameters[0].slots[0].types[0].element_types[0].bare_name, "Массив");
        assert!(!s.parameters[0].slots[0].types[0].element_types[0].has_element_type);
        assert_eq!(s.parameters[1].slots[0].types[0].element_types[0].bare_name, "КлючИЗначение");
        assert_eq!(s.parameters[1].slots[0].types[0].fields.len(), 2);
    }

    #[test]
    fn detects_missing_space_after_see_marker() {
        let code = r#"// См.Схемы.Создать
Процедура Тест()
КонецПроцедуры"#;
        let s = analyze(code);
        assert_eq!(s.see_links.len(), 1);
        assert!(!s.see_links[0].has_space_after_marker);
        assert_eq!(s.see_links[0].target, "Схемы.Создать");
    }

    #[test]
    fn deep_collection_chain_does_not_overflow_stack() {
        std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(|| {
                let code = format!(
                    "// Параметры:\n//  П - {}Строка\nПроцедура Тест(П)\nКонецПроцедуры",
                    "A из ".repeat(8192)
                );
                let s = analyze(&code);
                assert_eq!(s.parameters.len(), 1);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn union_description_links_are_stored_once_per_slot() {
        let types = (0..256).map(|i| format!("T{i}")).collect::<Vec<_>>().join(", ");
        let links = "см. М.Ф ".repeat(256);
        let code =
            format!("// Параметры:\n//  А - {types} - {links}\nПроцедура Тест(А)\nКонецПроцедуры");
        let s = analyze(&code);
        assert_eq!(s.parameters[0].slots.len(), 1);
        assert_eq!(s.parameters[0].slots[0].types.len(), 256);
        assert_eq!(s.parameters[0].slots[0].description_see_links.len(), 256);
    }

    #[test]
    fn preserves_inline_and_tab_return_hyperlinks_and_ignores_capitalized_prose_bullets() {
        let inline = "// Возвращаемое значение: См. Модуль.Метод\nПроцедура Тест()\nКонецПроцедуры";
        let s = analyze(inline);
        assert_eq!(s.return_slots.len(), 1);
        assert!(s.return_slots[0].types[0].is_hyperlink);

        let see_tab =
            "// Возвращаемое значение:\n//  See\tМодуль.Метод\nПроцедура Тест()\nКонецПроцедуры";
        let s = analyze(see_tab);
        assert_eq!(s.return_slots.len(), 1);
        assert!(s.return_slots[0].types[0].is_hyperlink);

        let prose = "// Параметры:\n//  Данные - Структура:\n//   * По умолчанию - Выключено\n//   * Первый вариант - Быстро\n//   * По умолчанию - Истина\nПроцедура Тест(Данные)\nКонецПроцедуры";
        let s = analyze(prose);
        assert!(s.parameters[0].slots[0].types[0].fields.is_empty());

        let wide_return = format!(
            "// Returns:\n//  See\tM.F{} - {}\nФункция Тест()\nКонецФункции",
            ", String".repeat(255),
            "x".repeat(4096),
        );
        let s = analyze(&wide_return);
        assert_eq!(s.return_slots.len(), 1);
        assert_eq!(s.return_slots[0].types.len(), 256);

        let wrapped_element_link =
            "// Параметры:\n//  Данные - Массив - из\n//    см. СоздатьЭлемент\nПроцедура Тест(Данные)\nКонецПроцедуры";
        let s = analyze(wrapped_element_link);
        let slot_link = &s.parameters[0].slots[0].description_see_links[0];
        assert!(slot_link.is_collection_element_link);
        assert_eq!(slot_link, &s.see_links[0]);
    }
}
