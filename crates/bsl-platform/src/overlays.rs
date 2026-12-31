#[path = "overlay_schema.rs"]
mod overlay_schema;

use crate::snapshot::ParameterPassingAttestationRecord;
use crate::types::ParamPassing;
pub(crate) use overlay_schema::OverlayError;
pub(crate) use overlay_schema::{
    call_value_effect_entries, element_name_correction_entries, global_function_addition_entries,
    optional_bool, property_name_alias_entries, require_only_fields, required_string,
    system_enum_environment_entries,
};
use overlay_schema::{
    parse_global_function_overrides, parse_member_surface_attestations,
    parse_member_version_corrections, parse_method_return_type_corrections, parse_overrides,
    parse_parameter_passing_attestations, parse_property_additions, parse_property_corrections,
    parse_removed_members, parse_type_version_corrections, validate_version_bounds,
    AttestedMemberSet, MethodParameterOverride, TypeMemberSurfaceAttestation, TypePropertyAddition,
};
use serde_json::{Map, Value};
use std::collections::HashSet;
use stdx::case::CaseExt;

/// A dotted numeric version (`8.3.27.2214`) as comparable components. The
/// curated overlays and the served corpus stand at different depths, so a
/// shorter version borrows nothing: components are compared pair by pair with
/// the missing ones taken as zero (`8.3.27` is not newer than `8.3.27.2214`).
pub(crate) fn parse_version(value: &str) -> Option<Vec<u32>> {
    overlay_schema::parse_version(value)
}

pub(crate) fn apply_method_parameter_overlays(
    data: &mut Value,
    overlay_source: &str,
) -> Result<(), OverlayError> {
    let mut overrides = parse_overrides(overlay_source)?;
    let type_names = extracted_type_names(data);
    // The help of an older platform lacks a type added later, and nothing in such a corpus
    // is left to correct. A type present without its method is a broken extract.
    overrides.retain(|overlay| {
        overlay.canonical_type.as_deref().is_some_and(|name| has_type(data, name))
    });
    let methods = data
        .get_mut("methods")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| OverlayError("base platform data has no methods array".to_owned()))?;
    apply_parameter_overrides(methods, overrides, &type_names)
}

fn has_type(data: &Value, canonical_type: &str) -> bool {
    data.get("types").and_then(Value::as_array).into_iter().flatten().any(|ty| {
        ty.get("english_name")
            .and_then(Value::as_str)
            .is_some_and(|name| stdx::case::eq_ignore_case(name, canonical_type))
    })
}

/// Global-context functions live apart from type methods in the extract, so
/// their overrides name no `canonical_type` and resolve by name alone.
pub(crate) fn apply_global_function_parameter_overlays(
    data: &mut Value,
    overlay_source: &str,
) -> Result<(), OverlayError> {
    let mut overrides = parse_global_function_overrides(overlay_source)?;
    if overrides.is_empty() {
        return Ok(());
    }
    let type_names = extracted_type_names(data);
    let functions =
        data.get_mut("global_functions").and_then(Value::as_array_mut).ok_or_else(|| {
            OverlayError("base platform data has no global_functions array".to_owned())
        })?;
    // A partial help extract can omit a function entirely, which only a type correction
    // tolerates; a present alias still has to identify one consistent record. A stated
    // passing changes what a call does to its argument, so its target is always checked.
    overrides.retain(|overlay| {
        overlay.passing.is_some()
            || !method_matches(functions, None, "name", &overlay.russian_name).is_empty()
            || !method_matches(functions, None, "english_name", &overlay.english_name).is_empty()
    });
    apply_parameter_overrides(functions, overrides, &type_names)
}

fn extracted_type_names(data: &Value) -> Vec<String> {
    data.get("types")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|ty| ty.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

/// A `Семейство: *` entry stands for every extracted type of that family
/// (`ОбъектМетаданных: Справочник`, `ОбъектМетаданных: Документ`, …) and for the
/// bare `Семейство`, a member of the family whose kind is not known, where the
/// extract has such a type: a name it lacks would leave the parameter unchecked. A
/// parameter documented as any metadata object admits some seventy kinds;
/// spelling them out in each override would repeat the list and drift from the
/// extract once it is regenerated with new kinds.
fn expand_replacement(
    overlay: &MethodParameterOverride,
    replacement_type_list: &[String],
    type_names: &[String],
) -> Result<Vec<String>, OverlayError> {
    let mut expanded = Vec::new();
    for entry in replacement_type_list {
        let Some(family) = entry.strip_suffix('*').filter(|family| family.ends_with(": ")) else {
            if !expanded.contains(entry) {
                expanded.push(entry.clone());
            }
            continue;
        };
        let mut members: Vec<&String> =
            type_names.iter().filter(|name| name.starts_with(family)).collect();
        if let Some(bare) =
            family.strip_suffix(": ").and_then(|bare| type_names.iter().find(|name| *name == bare))
        {
            members.push(bare);
        }
        if members.is_empty() {
            return Err(OverlayError(format!(
                "overlay target {} replacement {entry} names no extracted type",
                overlay.target()
            )));
        }
        for member in members {
            if !expanded.contains(member) {
                expanded.push(member.clone());
            }
        }
    }
    Ok(expanded)
}

fn apply_parameter_overrides(
    methods: &mut [Value],
    overrides: Vec<MethodParameterOverride>,
    type_names: &[String],
) -> Result<(), OverlayError> {
    let mut overridden_parameters = HashSet::new();

    for overlay in overrides {
        let owner = overlay.canonical_type.as_deref();
        let ru_matches = method_matches(methods, owner, "name", &overlay.russian_name);
        let en_matches = method_matches(methods, owner, "english_name", &overlay.english_name);
        let method_index = resolve_method_index(&overlay, &ru_matches, &en_matches)?;
        let parameter_key = (method_index, overlay.parameter_index);
        if !overridden_parameters.insert(parameter_key) {
            return Err(OverlayError(format!(
                "duplicate override for {} parameter {}",
                overlay.target(),
                overlay.parameter_index
            )));
        }

        let replacement = overlay
            .replacement_type_list
            .as_deref()
            .map(|list| expand_replacement(&overlay, list, type_names))
            .transpose()?;
        let method = &mut methods[method_index];
        validate_version_bounds(method, &overlay)?;
        // A call is judged against the variants, which the flat list does not reach.
        if overlay.is_optional.is_some()
            && method.get("variants").and_then(Value::as_array).is_some_and(|v| !v.is_empty())
        {
            return Err(OverlayError(format!(
                "overlay target {} has call variants, is_optional does not reach them",
                overlay.target()
            )));
        }
        let parameters = match method.get_mut("parameters") {
            Some(Value::Array(parameters)) => parameters,
            None | Some(Value::Null) if overlay.parameter_min_version.is_some() => continue,
            _ => {
                return Err(OverlayError(format!(
                    "overlay target {} has no parameters array",
                    overlay.target()
                )));
            }
        };
        let Some(parameter) = parameters.get_mut(overlay.parameter_index) else {
            if overlay.parameter_min_version.is_some() {
                continue;
            }
            return Err(OverlayError(format!(
                "overlay target {} has no parameter at index {}",
                overlay.target(),
                overlay.parameter_index
            )));
        };
        let parameter_object = parameter.as_object_mut().ok_or_else(|| {
            OverlayError(format!(
                "overlay target {} parameter {} is not an object",
                overlay.target(),
                overlay.parameter_index
            ))
        })?;
        if let Some(replacement) = replacement {
            parameter_object.insert("param_type".to_owned(), Value::String(replacement.join(", ")));
        }
        // The literal is the single medium; the snapshot decoder parses it into `MethodParam`.
        if let Some(passing) = overlay.passing {
            let literal = match passing {
                ParamPassing::ByVal => "by_value",
                ParamPassing::ByRef => "by_ref",
            };
            parameter_object.insert("passing".to_owned(), Value::String(literal.to_owned()));
        }
        if let Some(is_optional) = overlay.is_optional {
            parameter_object.insert("is_optional".to_owned(), Value::Bool(is_optional));
        }
        if let Some(follows) = overlay.result_follows_argument_text {
            parameter_object
                .insert("result_follows_argument_text".to_owned(), Value::Bool(follows));
        }
        if let Some(introduced) = &overlay.parameter_min_version {
            let parameter_name =
                parameter_object.get("name").and_then(Value::as_str).map(str::to_owned);
            parameter_object.insert("min_version".to_owned(), Value::String(introduced.clone()));
            // A call is judged against the variant that matches its arguments, so the variants
            // carry their own copies of the parameter. When the flat list is the concatenation of
            // variant parameter lists (the extractor layout), `parameter_index` identifies one
            // exact variant slot; otherwise fall back to matching by name.
            let flat_names: Vec<Option<&str>> = methods[method_index]
                .get("parameters")
                .and_then(Value::as_array)
                .map(|params| {
                    params.iter().map(|param| param.get("name").and_then(Value::as_str)).collect()
                })
                .unwrap_or_default();
            let variant_concat_names: Vec<Option<&str>> = methods[method_index]
                .get("variants")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .flat_map(|variant| {
                    variant
                        .get("parameters")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .map(|param| param.get("name").and_then(Value::as_str))
                })
                .collect();
            let variants_match_flat =
                !variant_concat_names.is_empty() && flat_names == variant_concat_names;
            if variants_match_flat {
                let mut offset = 0;
                let variants =
                    methods[method_index].get_mut("variants").and_then(Value::as_array_mut);
                for variant in variants.into_iter().flatten() {
                    let Some(variant_parameters) =
                        variant.get_mut("parameters").and_then(Value::as_array_mut)
                    else {
                        continue;
                    };
                    if overlay.parameter_index < offset + variant_parameters.len() {
                        if let Some(object) =
                            variant_parameters[overlay.parameter_index - offset].as_object_mut()
                        {
                            object.insert(
                                "min_version".to_owned(),
                                Value::String(introduced.clone()),
                            );
                        }
                        break;
                    }
                    offset += variant_parameters.len();
                }
            } else if let Some(name) = parameter_name {
                let variants =
                    methods[method_index].get_mut("variants").and_then(Value::as_array_mut);
                for variant in variants.into_iter().flatten() {
                    let variant_parameters =
                        variant.get_mut("parameters").and_then(Value::as_array_mut);
                    for candidate in variant_parameters.into_iter().flatten() {
                        if candidate.get("name").and_then(Value::as_str) == Some(name.as_str()) {
                            if let Some(object) = candidate.as_object_mut() {
                                object.insert(
                                    "min_version".to_owned(),
                                    Value::String(introduced.clone()),
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

pub(crate) fn apply_removed_members(
    data: &mut Value,
    overlay_source: &str,
) -> Result<(), OverlayError> {
    let removed = parse_removed_members(overlay_source)?;
    if removed.is_empty() {
        return Ok(());
    }

    let next_id = |data: &Value, section: &str| -> u64 {
        data.get(section)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| item.get("id").and_then(Value::as_u64))
            .max()
            .unwrap_or(0)
            + 1
    };

    let mut next_method_id = next_id(data, "methods");
    let mut next_gf_id = next_id(data, "global_functions");
    let mut next_prop_id = next_id(data, "properties");

    for entry in removed {
        match entry.kind.as_str() {
            "type" => {
                let types =
                    data.get_mut("types").and_then(Value::as_array_mut).ok_or_else(|| {
                        OverlayError("base platform data has no types array".to_owned())
                    })?;
                if let Some(existing) = types.iter_mut().find(|item| {
                    item.get("english_name")
                        .and_then(Value::as_str)
                        .is_some_and(|en| en.eq_ignore_ascii_case(&entry.english_name))
                }) {
                    if let Some(obj) = existing.as_object_mut() {
                        obj.insert("removed_in".to_owned(), Value::String(entry.removed_in));
                    }
                } else {
                    let mut map = Map::new();
                    map.insert("name".to_owned(), Value::String(entry.russian_name));
                    map.insert("english_name".to_owned(), Value::String(entry.english_name));
                    if let Some(mv) = entry.min_version {
                        map.insert("min_version".to_owned(), Value::String(mv));
                    }
                    map.insert("removed_in".to_owned(), Value::String(entry.removed_in));
                    if let Some(ctx) = entry.context {
                        map.insert("context".to_owned(), ctx);
                    }
                    types.push(Value::Object(map));
                }
            }
            "global_function" => {
                let gfs = data
                    .get_mut("global_functions")
                    .and_then(Value::as_array_mut)
                    .ok_or_else(|| {
                        OverlayError("base platform data has no global_functions array".to_owned())
                    })?;
                if let Some(existing) = gfs.iter_mut().find(|item| {
                    item.get("english_name")
                        .and_then(Value::as_str)
                        .is_some_and(|en| en.eq_ignore_ascii_case(&entry.english_name))
                }) {
                    if let Some(obj) = existing.as_object_mut() {
                        obj.insert("removed_in".to_owned(), Value::String(entry.removed_in));
                    }
                } else {
                    let mut map = Map::new();
                    map.insert("id".to_owned(), Value::Number(next_gf_id.into()));
                    next_gf_id += 1;
                    map.insert("name".to_owned(), Value::String(entry.russian_name));
                    map.insert("english_name".to_owned(), Value::String(entry.english_name));
                    if let Some(rt) = entry.return_type {
                        map.insert("return_type".to_owned(), Value::String(rt));
                    }
                    map.insert("parameters".to_owned(), Value::Array(entry.parameters));
                    if let Some(mv) = entry.min_version {
                        map.insert("min_version".to_owned(), Value::String(mv));
                    }
                    map.insert("removed_in".to_owned(), Value::String(entry.removed_in));
                    if let Some(ctx) = entry.context {
                        map.insert("context".to_owned(), ctx);
                    }
                    gfs.push(Value::Object(map));
                }
            }
            "method" => {
                let Some(owner) = entry.canonical_type else { continue };
                let has_owner = data.get("types").and_then(Value::as_array).is_some_and(|types| {
                    types.iter().any(|t| {
                        t.get("english_name")
                            .and_then(Value::as_str)
                            .is_some_and(|en| en.eq_ignore_ascii_case(&owner))
                    })
                });
                if !has_owner {
                    continue;
                }
                let methods =
                    data.get_mut("methods").and_then(Value::as_array_mut).ok_or_else(|| {
                        OverlayError("base platform data has no methods array".to_owned())
                    })?;
                if let Some(existing) = methods.iter_mut().find(|item| {
                    item.get("type_name")
                        .and_then(Value::as_str)
                        .is_some_and(|t| t.eq_ignore_ascii_case(&owner))
                        && item
                            .get("english_name")
                            .and_then(Value::as_str)
                            .is_some_and(|en| en.eq_ignore_ascii_case(&entry.english_name))
                }) {
                    if let Some(obj) = existing.as_object_mut() {
                        obj.insert("removed_in".to_owned(), Value::String(entry.removed_in));
                    }
                } else {
                    let mut map = Map::new();
                    map.insert("id".to_owned(), Value::Number(next_method_id.into()));
                    next_method_id += 1;
                    map.insert("type_name".to_owned(), Value::String(owner));
                    map.insert("name".to_owned(), Value::String(entry.russian_name));
                    map.insert("english_name".to_owned(), Value::String(entry.english_name));
                    if let Some(rt) = entry.return_type {
                        map.insert("return_type".to_owned(), Value::String(rt));
                    }
                    map.insert("parameters".to_owned(), Value::Array(entry.parameters));
                    if let Some(mv) = entry.min_version {
                        map.insert("min_version".to_owned(), Value::String(mv));
                    }
                    map.insert("removed_in".to_owned(), Value::String(entry.removed_in));
                    if let Some(ctx) = entry.context {
                        map.insert("context".to_owned(), ctx);
                    }
                    methods.push(Value::Object(map));
                }
            }
            "property" => {
                let Some(owner) = entry.canonical_type else { continue };
                let has_owner = data.get("types").and_then(Value::as_array).is_some_and(|types| {
                    types.iter().any(|t| {
                        t.get("english_name")
                            .and_then(Value::as_str)
                            .is_some_and(|en| en.eq_ignore_ascii_case(&owner))
                    })
                });
                if !has_owner {
                    continue;
                }
                let props =
                    data.get_mut("properties").and_then(Value::as_array_mut).ok_or_else(|| {
                        OverlayError("base platform data has no properties array".to_owned())
                    })?;
                if let Some(existing) = props.iter_mut().find(|item| {
                    item.get("type_name")
                        .and_then(Value::as_str)
                        .is_some_and(|t| t.eq_ignore_ascii_case(&owner))
                        && item
                            .get("english_name")
                            .and_then(Value::as_str)
                            .is_some_and(|en| en.eq_ignore_ascii_case(&entry.english_name))
                }) {
                    if let Some(obj) = existing.as_object_mut() {
                        obj.insert("removed_in".to_owned(), Value::String(entry.removed_in));
                    }
                } else {
                    let mut map = Map::new();
                    map.insert("id".to_owned(), Value::Number(next_prop_id.into()));
                    next_prop_id += 1;
                    map.insert("type_name".to_owned(), Value::String(owner));
                    map.insert("name".to_owned(), Value::String(entry.russian_name));
                    map.insert("english_name".to_owned(), Value::String(entry.english_name));
                    map.insert(
                        "property_types".to_owned(),
                        Value::Array(entry.property_types.into_iter().map(Value::String).collect()),
                    );
                    map.insert("is_readonly".to_owned(), Value::Bool(entry.is_readonly));
                    if let Some(mv) = entry.min_version {
                        map.insert("min_version".to_owned(), Value::String(mv));
                    }
                    map.insert("removed_in".to_owned(), Value::String(entry.removed_in));
                    if let Some(ctx) = entry.context {
                        map.insert("context".to_owned(), ctx);
                    }
                    props.push(Value::Object(map));
                }
            }
            other => {
                return Err(OverlayError(format!("unknown removed_members kind: {other}")));
            }
        }
    }

    Ok(())
}

pub(crate) fn apply_type_property_additions(
    data: &mut Value,
    overlay_source: &str,
) -> Result<(), OverlayError> {
    let additions = parse_property_additions(overlay_source)?;
    if additions.is_empty() {
        return Ok(());
    }

    // `canonical_type` must be the English canonical name: the generated
    // `properties_by_type` index keys on the property's `type_name` as the
    // English type key, so a Russian alias here would produce a property that
    // `get_type_properties` (which resolves RU → EN first) can never find.
    let known_types: HashSet<String> = data
        .get("types")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(|object| object.get("english_name").and_then(Value::as_str).map(str::to_owned))
        .collect();

    // A synthetic id keeps documentation lookups (keyed by property id) from
    // aliasing an existing property's docs; the additions carry no docs of their
    // own, and each takes the next slot after the current maximum.
    let base_id = data
        .get("properties")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|prop| prop.get("id").and_then(Value::as_u64))
        .max()
        .unwrap_or(0)
        + 1;

    let mut seen: HashSet<(String, String)> = HashSet::new();
    for (offset, addition) in additions.into_iter().enumerate() {
        if !known_types.contains(&addition.canonical_type) {
            return Err(OverlayError(format!(
                "type property addition target {} is not a known platform type (canonical_type must be the English type name)",
                addition.canonical_type
            )));
        }
        for name in [&addition.russian_name, &addition.english_name] {
            use stdx::case::CaseExt as _;
            let key = (addition.canonical_type.clone(), name.fold_lower());
            if !seen.insert(key) {
                return Err(OverlayError(format!(
                    "duplicate type property addition for {}.{}",
                    addition.canonical_type, addition.english_name
                )));
            }
        }
        match existing_property(data, &addition) {
            ExistingRecord::Absent => {}
            // A newer archive files the property itself (8.5 has
            // ClientApplicationForm.РежимОткрытияОкна on the form); its record
            // carries documentation the synthetic one lacks, so it stays.
            ExistingRecord::AlreadyPresent => continue,
            ExistingRecord::Collides => {
                return Err(OverlayError(format!(
                    "type property addition {}.{} already exists in the extracted data",
                    addition.canonical_type, addition.english_name
                )))
            }
        }

        let property = build_property_value(base_id + offset as u64, &addition);
        data.get_mut("properties")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| OverlayError("base platform data has no properties array".to_owned()))?
            .push(property);
    }

    Ok(())
}

/// Corrects properties the extract carries with a wrong fact, in place.
///
/// The overlay is applied to every corpus the analyzer loads, and a corpus of
/// another platform release may well lack the target (`SpreadsheetDocumentRange`
/// exists since 8.2, a property since some later release). Such a corpus is not
/// rejected: the correction simply does not apply to it. `bsl-platform` carries
/// no logger of its own, so a skipped target is not journaled at runtime; the
/// curated entries are instead guarded by the tests over the built-in facts
/// (`tests/bundled_facts.rs`), which fail if a target stops resolving there.
///
/// Resolved targets are unique: two entries that name one property through
/// different spellings (`SpreadsheetDocumentRange.Значение` and
/// `ОбластьЯчеекТабличногоДокумента.Value`) would otherwise fight over one
/// record, and which of them won would be an accident of their order.
pub(crate) fn apply_type_property_corrections(
    data: &mut Value,
    overlay_source: &str,
) -> Result<(), OverlayError> {
    let corrections = parse_property_corrections(overlay_source)?;
    if corrections.is_empty() {
        return Ok(());
    }

    let type_keys = extracted_type_keys(data);
    let mut corrected: std::collections::HashMap<(String, usize), String> =
        std::collections::HashMap::new();
    for correction in corrections {
        let written = format!("{}.{}", correction.type_name, correction.property_name);
        let folded_type = correction.type_name.fold_lower();
        let Some(canonical_type) = type_keys.get(folded_type.as_str()).cloned() else {
            continue;
        };
        let Some(index) = unique_property_index(data, &canonical_type, &correction.property_name)
        else {
            continue;
        };
        let key = (canonical_type.clone(), index);
        if let Some(previous) = corrected.insert(key, written.clone()) {
            return Err(OverlayError(format!(
                "type property corrections {previous} and {written} resolve to the same property of {canonical_type}"
            )));
        }
        let Some(property) = data
            .get_mut("properties")
            .and_then(Value::as_array_mut)
            .and_then(|properties| properties.get_mut(index))
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        if let Some(is_readonly) = correction.is_readonly {
            property.insert("is_readonly".to_owned(), Value::Bool(is_readonly));
        }
        if let Some(property_types) = &correction.property_types {
            property.insert(
                "property_types".to_owned(),
                Value::Array(property_types.iter().cloned().map(Value::String).collect()),
            );
        }
    }

    Ok(())
}

/// Corrects the return types of methods the extract carries with a wrong list,
/// in place. Targets resolve and skip exactly as in
/// [`apply_type_property_corrections`]: an absent type or method leaves the
/// corpus alone, and two entries resolving to one method are refused.
pub(crate) fn apply_method_return_type_corrections(
    data: &mut Value,
    overlay_source: &str,
) -> Result<(), OverlayError> {
    let corrections = parse_method_return_type_corrections(overlay_source)?;
    if corrections.is_empty() {
        return Ok(());
    }

    let type_keys = extracted_type_keys(data);
    let mut corrected: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
    for correction in corrections {
        let written = format!("{}.{}", correction.type_name, correction.method_name);
        let folded_type = correction.type_name.fold_lower();
        let Some(canonical_type) = type_keys.get(folded_type.as_str()).cloned() else {
            continue;
        };
        let Some(index) = unique_method_index(data, &canonical_type, &correction.method_name)
        else {
            continue;
        };
        if let Some(previous) = corrected.insert(index, written.clone()) {
            return Err(OverlayError(format!(
                "method return type corrections {previous} and {written} resolve to the same method of {canonical_type}"
            )));
        }
        let Some(method) = data
            .get_mut("methods")
            .and_then(Value::as_array_mut)
            .and_then(|methods| methods.get_mut(index))
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        method.insert("return_type".to_owned(), Value::String(correction.return_types.join(", ")));
    }

    Ok(())
}

/// Corrects the `min_version` of platform types whose help page is dated later
/// than the release that really introduced them, in place. Only the type record
/// is written: the members of the type keep their own dates.
///
/// The overlay is applied to every corpus the analyzer loads, so a type the
/// corpus does not have is not an error: the correction simply does not apply to
/// it (an older corpus may lack the type altogether). The curated entries are
/// guarded by `tests/bundled_facts.rs`, which fails if a target stops resolving
/// in the built-in facts. Two entries resolving to one type record are refused.
pub(crate) fn apply_type_version_corrections(
    data: &mut Value,
    overlay_source: &str,
) -> Result<(), OverlayError> {
    let corrections = parse_type_version_corrections(overlay_source)?;
    if corrections.is_empty() {
        return Ok(());
    }

    let type_keys = extracted_type_keys(data);
    let mut corrected: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for correction in corrections {
        let folded_type = correction.type_name.fold_lower();
        let Some(canonical_type) = type_keys.get(folded_type.as_str()).cloned() else {
            continue;
        };
        if let Some(previous) =
            corrected.insert(canonical_type.fold_lower(), correction.type_name.clone())
        {
            return Err(OverlayError(format!(
                "type version corrections {previous} and {} resolve to the same type {canonical_type}",
                correction.type_name
            )));
        }
        let Some(types) = data.get_mut("types").and_then(Value::as_array_mut) else {
            continue;
        };
        let mut matching = types.iter_mut().filter_map(Value::as_object_mut).filter(|record| {
            record
                .get("english_name")
                .and_then(Value::as_str)
                .is_some_and(|name| stdx::case::eq_ignore_case(name, &canonical_type))
        });
        let (Some(record), None) = (matching.next(), matching.next()) else {
            continue;
        };
        record.insert("min_version".to_owned(), Value::String(correction.min_version));
    }

    Ok(())
}

/// Corrects the `min_version` of properties and methods whose help page is dated
/// later than the release that really introduced them, in place. A name is
/// looked up among the properties first and the methods second; a name that is
/// both leaves the record uncorrected, because picking one would be an accident
/// of order.
///
/// A type or member the corpus does not have is skipped rather than refused, for
/// the reason given at [`apply_type_version_corrections`]; the curated entries are
/// guarded by `tests/bundled_facts.rs`. Two entries resolving to one record are
/// refused.
pub(crate) fn apply_member_version_corrections(
    data: &mut Value,
    overlay_source: &str,
) -> Result<(), OverlayError> {
    let corrections = parse_member_version_corrections(overlay_source)?;
    if corrections.is_empty() {
        return Ok(());
    }

    let type_keys = extracted_type_keys(data);
    let mut corrected: std::collections::HashMap<(&'static str, String, usize), String> =
        std::collections::HashMap::new();
    for correction in corrections {
        let written = format!("{}.{}", correction.type_name, correction.member_name);
        let folded_type = correction.type_name.fold_lower();
        let Some(canonical_type) = type_keys.get(folded_type.as_str()).cloned() else {
            continue;
        };
        let property = unique_property_index(data, &canonical_type, &correction.member_name);
        let method = unique_method_index(data, &canonical_type, &correction.member_name);
        let (section, index) = match (property, method) {
            (Some(index), None) => ("properties", index),
            (None, Some(index)) => ("methods", index),
            _ => continue,
        };
        if let Some(previous) =
            corrected.insert((section, canonical_type.clone(), index), written.clone())
        {
            return Err(OverlayError(format!(
                "member version corrections {previous} and {written} resolve to the same member of {canonical_type}"
            )));
        }
        let Some(record) = data
            .get_mut(section)
            .and_then(Value::as_array_mut)
            .and_then(|records| records.get_mut(index))
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        record.insert("min_version".to_owned(), Value::String(correction.min_version));
    }

    Ok(())
}

/// Index of the single method `canonical_type.name` names, by either spelling of
/// the method; two records of one pair leave the method uncorrected, as
/// [`unique_property_index`] does for properties.
fn unique_method_index(data: &Value, canonical_type: &str, method_name: &str) -> Option<usize> {
    let wanted = method_name.fold_lower();
    let mut found = None;
    for (index, method) in
        data.get("methods").and_then(Value::as_array).into_iter().flatten().enumerate()
    {
        let Some(object) = method.as_object() else { continue };
        if !stdx::case::eq_ignore_case(
            object.get("type_name").and_then(Value::as_str).unwrap_or(""),
            canonical_type,
        ) {
            continue;
        }
        let named = ["name", "english_name"].iter().any(|field| {
            object
                .get(*field)
                .and_then(Value::as_str)
                .is_some_and(|existing| existing.fold_lower() == wanted)
        });
        if !named {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some(index);
    }
    found
}

/// Folded Russian and English spellings of every extracted type → that type's
/// English name, which is how `properties_by_type` and `methods_by_type` key
/// their entries.
///
/// A spelling is dropped from the map when it does not denote exactly one type.
/// Two cases make that happen, and both must be ruled out or an overlay would
/// correct a record picked from two candidates by accident of order: two records
/// answering to one spelling under *different* English names (`ЭлементыФормы` is
/// both `FormItems` and `Controls`), and one English name shared by more than one
/// record — the corpus has such pairs, and everything that resolves to that name
/// means an arbitrary one of them.
fn extracted_type_keys(data: &Value) -> std::collections::HashMap<String, String> {
    let mut records: Vec<(String, String)> = Vec::new();
    let mut english_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for ty in data.get("types").and_then(Value::as_array).into_iter().flatten() {
        let Some(object) = ty.as_object() else { continue };
        let Some(english_name) = object.get("english_name").and_then(Value::as_str) else {
            continue;
        };
        *english_counts.entry(english_name.fold_lower()).or_insert(0) += 1;
        let russian_name = object.get("name").and_then(Value::as_str).unwrap_or("");
        records.push((russian_name.to_owned(), english_name.to_owned()));
    }

    let mut keys: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut ambiguous = HashSet::new();
    for (russian_name, english_name) in &records {
        let shared_english_name =
            english_counts.get(english_name.fold_lower().as_str()).is_some_and(|count| *count > 1);
        for name in [russian_name.as_str(), english_name.as_str()] {
            if name.is_empty() {
                continue;
            }
            let key = name.fold_lower();
            if shared_english_name {
                ambiguous.insert(key);
                continue;
            }
            match keys.get(&key) {
                Some(existing) if existing != english_name => {
                    ambiguous.insert(key);
                }
                Some(_) => {}
                None => {
                    keys.insert(key, english_name.clone());
                }
            }
        }
    }
    for key in ambiguous {
        keys.remove(&key);
    }
    keys
}

/// Index of the single property `canonical_type.name` names, by either spelling
/// of the property and with the type's English name as the record carries it.
fn unique_property_index(data: &Value, canonical_type: &str, property_name: &str) -> Option<usize> {
    let wanted = property_name.fold_lower();
    let mut found = None;
    for (index, property) in
        data.get("properties").and_then(Value::as_array).into_iter().flatten().enumerate()
    {
        let Some(object) = property.as_object() else { continue };
        if !stdx::case::eq_ignore_case(
            object.get("type_name").and_then(Value::as_str).unwrap_or(""),
            canonical_type,
        ) {
            continue;
        }
        let named = ["name", "english_name"].iter().any(|field| {
            object
                .get(*field)
                .and_then(Value::as_str)
                .is_some_and(|existing| existing.fold_lower() == wanted)
        });
        if !named {
            continue;
        }
        // Two records of one (type, name) pair cannot both answer a lookup, so
        // neither is corrected rather than an arbitrary one of them.
        if found.is_some() {
            return None;
        }
        found = Some(index);
    }
    found
}

/// The attestations of `type_member_surface_attestations`, resolved to the
/// corpus: an entry whose type the corpus does not have is dropped, for the
/// same reason a correction with a missing target is, and the entry then names
/// the type by its English canonical name.
///
/// One type is attested once: two entries naming it through different spellings
/// (`SpreadsheetDocumentRange` and `ОбластьЯчеекТабличногоДокумента`) would
/// silently keep whichever version came last.
pub(crate) fn parse_resolved_member_surface_attestations(
    data: &Value,
    overlay_source: &str,
) -> Result<Vec<TypeMemberSurfaceAttestation>, OverlayError> {
    let attestations = parse_member_surface_attestations(overlay_source)?;
    if attestations.is_empty() {
        return Ok(Vec::new());
    }
    let type_keys = extracted_type_keys(data);
    let prefix_index = ExtractedPrefixIndex::from_corpus(data);
    let mut attested: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut resolved = Vec::new();
    for mut attestation in attestations {
        let folded_type = attestation.type_name.fold_lower();
        let canonical_name = match type_keys.get(folded_type.as_str()) {
            Some(canonical) => canonical.clone(),
            // An exact type name present in the corpus but omitted from `type_keys`
            // is an ambiguous exact name (homonym or shared English name); it must be
            // dropped rather than falling through to a dotted prefix of another type.
            None if prefix_index.exact_names.contains(folded_type.as_str()) => continue,
            None => {
                let Some((canonical, aliases)) =
                    bare_prefix_type(data, &folded_type, &prefix_index)
                else {
                    continue;
                };
                attestation.bare_aliases = aliases;
                canonical
            }
        };
        if let Some(previous) =
            attested.insert(canonical_name.clone(), attestation.type_name.clone())
        {
            return Err(OverlayError(format!(
                "type member surface attestations {previous} and {} resolve to the same type {canonical_name}",
                attestation.type_name
            )));
        }
        if attestation
            .members
            .as_ref()
            .is_some_and(|members| !member_surface_matches(data, &canonical_name, members))
        {
            continue;
        }
        attestation.type_name = canonical_name;
        resolved.push(attestation);
    }
    Ok(resolved)
}

pub(crate) struct ExtractedPrefixIndex {
    exact_names: HashSet<String>,
    english_counts: std::collections::HashMap<String, usize>,
    prefix_counts: std::collections::HashMap<String, usize>,
}

impl ExtractedPrefixIndex {
    pub(crate) fn from_type_names<'a>(types: impl Iterator<Item = (&'a str, &'a str)>) -> Self {
        let mut exact_names = HashSet::new();
        let mut english_counts: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut prefix_counts: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();

        for (ru_name, english_name) in types {
            *english_counts.entry(english_name.fold_lower()).or_insert(0) += 1;

            let mut record_heads: Vec<String> = Vec::with_capacity(2);
            for raw in [ru_name, english_name] {
                if !raw.is_empty() {
                    exact_names.insert(raw.fold_lower());
                }
                if let Some((head, _)) = raw.split_once('.') {
                    if !head.is_empty() {
                        let folded = head.fold_lower();
                        if !record_heads.contains(&folded) {
                            record_heads.push(folded);
                        }
                    }
                }
            }
            for head in record_heads {
                *prefix_counts.entry(head).or_insert(0) += 1;
            }
        }

        Self { exact_names, english_counts, prefix_counts }
    }

    fn from_corpus(data: &Value) -> Self {
        Self::from_type_names(
            data.get("types").and_then(Value::as_array).into_iter().flatten().filter_map(|ty| {
                let object = ty.as_object()?;
                let english_name = object.get("english_name").and_then(Value::as_str)?;
                let ru_name = object.get("name").and_then(Value::as_str).unwrap_or("");
                Some((ru_name, english_name))
            }),
        )
    }

    /// Unique, non-colliding folded dot-prefixes for one type whose English name is unique.
    pub(crate) fn bare_aliases_for(&self, name: &str, english_name: &str) -> Vec<String> {
        if self.english_counts.get(english_name.fold_lower().as_str()) != Some(&1) {
            return Vec::new();
        }
        let mut heads: Vec<String> = Vec::with_capacity(2);
        for raw in [name, english_name] {
            let Some((head, _)) = raw.split_once('.') else { continue };
            if head.is_empty() {
                continue;
            }
            let folded = head.fold_lower();
            if self.exact_names.contains(&folded)
                || self.prefix_counts.get(&folded) != Some(&1)
                || heads.contains(&folded)
            {
                continue;
            }
            heads.push(folded);
        }
        heads
    }
}

/// The corpus type a bare attested name stands for, by the single-prefix rule.
///
/// The analyzer names the object type of an object module by its kind alone
/// (`СправочникОбъект`), while the corpus spells it with the placeholder for the
/// configuration object (`СправочникОбъект.<Имя справочника>`). They are one type
/// family, not two types, and that identity is stated here and nowhere else: a bare
/// name matches when EXACTLY ONE corpus type has it as the non-empty segment before
/// the first dot, in either spelling, and that type's English name is unique in the
/// corpus. Two or more such types is ambiguity and means no match, the verdict
/// `is_ambiguous_type_name` gives a shared name; a pick would attest a namesake.
/// Only the segment before the first dot counts, so how the corpus escapes the
/// placeholder's angle brackets does not matter. The result is the matched type's
/// English canonical name and those non-empty folded bare kind names of the family
/// that are themselves unique prefixes and do not collide with any exact corpus type
/// name: the checker asks for the English one (`CatalogObject`), the entry is written
/// with the Russian one.
fn bare_prefix_type(
    data: &Value,
    folded_bare: &str,
    index: &ExtractedPrefixIndex,
) -> Option<(String, Vec<String>)> {
    if folded_bare.is_empty() || index.prefix_counts.get(folded_bare) != Some(&1) {
        return None;
    }
    for ty in data.get("types").and_then(Value::as_array).into_iter().flatten() {
        let Some(object) = ty.as_object() else { continue };
        let Some(english_name) = object.get("english_name").and_then(Value::as_str) else {
            continue;
        };
        let head_matches = ["name", "english_name"].iter().any(|field| {
            object
                .get(*field)
                .and_then(Value::as_str)
                .and_then(|name| name.split_once('.'))
                .is_some_and(|(head, _)| !head.is_empty() && head.fold_lower() == folded_bare)
        });
        if !head_matches {
            continue;
        }
        if index.english_counts.get(english_name.fold_lower().as_str()) != Some(&1) {
            return None;
        }
        let ru_name = object.get("name").and_then(Value::as_str).unwrap_or("");
        return Some((english_name.to_owned(), index.bare_aliases_for(ru_name, english_name)));
    }
    None
}

fn member_surface_matches(data: &Value, canonical_type: &str, members: &AttestedMemberSet) -> bool {
    let section_matches =
        |section: &str, names: &[String], resolve: fn(&Value, &str, &str) -> Option<usize>| {
            let actual: HashSet<usize> = data
                .get(section)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .enumerate()
                .filter(|(_, member)| {
                    stdx::case::eq_ignore_case(
                        member.get("type_name").and_then(Value::as_str).unwrap_or(""),
                        canonical_type,
                    )
                })
                .map(|(index, _)| index)
                .collect();
            let expected: Option<HashSet<usize>> =
                names.iter().map(|name| resolve(data, canonical_type, name)).collect();
            expected.is_some_and(|expected| expected.len() == names.len() && expected == actual)
        };
    section_matches("methods", &members.methods, unique_method_index)
        && section_matches("properties", &members.properties, unique_property_index)
}

/// The attestations of `parameter_passing_attestations`, resolved to the corpus. Only the
/// `global_context` scope is supported: any other scope is refused rather than guessed at,
/// though the schema stays general for the type methods to come.
///
/// An `unverified_functions` entry is resolved by its Russian or English spelling and carried
/// under the Russian one; an entry the corpus lacks is dropped. Unlike the member surface, where
/// dropping makes the check more cautious, this moves the function to "by value": it is sound
/// only because the exclusion has a subject solely where the function exists in the corpus.
/// A typo in our own data is caught by the test over the bundled corpus, not by this loader.
pub(crate) fn parse_resolved_parameter_passing_attestations(
    data: &Value,
    overlay_source: &str,
) -> Result<Vec<ParameterPassingAttestationRecord>, OverlayError> {
    let attestations = parse_parameter_passing_attestations(overlay_source)?;
    let mut resolved = Vec::new();
    for attestation in attestations {
        if attestation.scope != "global_context" {
            return Err(OverlayError(format!(
                "parameter passing attestation scope {} is not supported yet: only global_context",
                attestation.scope
            )));
        }
        let mut unverified_functions = Vec::new();
        for name in &attestation.unverified_functions {
            let folded = name.fold_lower();
            let russian_name = global_function_russian_name(data, &folded);
            if let Some(russian_name) = russian_name {
                unverified_functions.push(russian_name);
            }
        }
        resolved.push(ParameterPassingAttestationRecord {
            scope: attestation.scope,
            verified_against_version: attestation.verified_against_version,
            unverified_functions,
        });
    }
    Ok(resolved)
}

/// The extract's Russian name of the global function spelled `folded` (lower-cased) in either
/// language, `None` when the corpus has no such function.
fn global_function_russian_name(data: &Value, folded: &str) -> Option<String> {
    data.get("global_functions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .find_map(|function| {
            let russian = function.get("name").and_then(Value::as_str)?;
            let english = function.get("english_name").and_then(Value::as_str);
            (russian.fold_lower() == folded
                || english.is_some_and(|english| english.fold_lower() == folded))
            .then(|| russian.to_owned())
        })
}

pub(crate) enum ExistingRecord {
    Absent,
    /// Exactly one record carries both of the addition's names and no other
    /// record shares either.
    AlreadyPresent,
    /// An ambiguous or conflicting match: a record shares only one of the
    /// addition's names, or several records carry both.
    Collides,
}

fn existing_property(data: &Value, addition: &TypePropertyAddition) -> ExistingRecord {
    let properties = data
        .get("properties")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|object| {
            object.get("type_name").and_then(Value::as_str) == Some(&addition.canonical_type)
        });
    existing_record(properties, &addition.russian_name, &addition.english_name)
}

pub(crate) fn existing_record<'a>(
    records: impl Iterator<Item = &'a Map<String, Value>>,
    russian_name: &str,
    english_name: &str,
) -> ExistingRecord {
    let same_name = |object: &Map<String, Value>, field: &str, name: &str| {
        object
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(|existing| stdx::case::eq_ignore_case(existing, name))
    };

    let mut full_matches = 0;
    for object in records {
        if same_name(object, "name", russian_name)
            && same_name(object, "english_name", english_name)
        {
            full_matches += 1;
            continue;
        }
        // The runtime name index keys both the RU and EN alias of every
        // record into one namespace, so a collision on *either* alias
        // silently shadows the existing entry. Compare both of the
        // addition's names against both of the existing record's names.
        let addition_names = [russian_name, english_name];
        if ["name", "english_name"]
            .iter()
            .any(|field| addition_names.iter().any(|name| same_name(object, field, name)))
        {
            return ExistingRecord::Collides;
        }
    }
    match full_matches {
        0 => ExistingRecord::Absent,
        1 => ExistingRecord::AlreadyPresent,
        _ => ExistingRecord::Collides,
    }
}

fn build_property_value(id: u64, addition: &TypePropertyAddition) -> Value {
    let mut object = Map::new();
    object.insert("id".to_owned(), Value::from(id));
    object.insert("type_name".to_owned(), Value::String(addition.canonical_type.clone()));
    object.insert("name".to_owned(), Value::String(addition.russian_name.clone()));
    object.insert("english_name".to_owned(), Value::String(addition.english_name.clone()));
    object.insert(
        "property_types".to_owned(),
        Value::Array(addition.property_types.iter().cloned().map(Value::String).collect()),
    );
    object.insert("is_readonly".to_owned(), Value::Bool(addition.is_readonly));
    if let Some(min_version) = &addition.min_version {
        object.insert("min_version".to_owned(), Value::String(min_version.clone()));
    }
    Value::Object(object)
}

/// Entries named `name`; with an owner, only that type's methods.
fn method_matches(
    methods: &[Value],
    canonical_type: Option<&str>,
    name_field: &str,
    name: &str,
) -> Vec<usize> {
    methods
        .iter()
        .enumerate()
        .filter_map(|(index, method)| {
            let object = method.as_object()?;
            let owned = match canonical_type {
                Some(canonical_type) => {
                    stdx::case::eq_ignore_case(object.get("type_name")?.as_str()?, canonical_type)
                }
                None => true,
            };
            let method_name = object.get(name_field)?.as_str()?;
            (owned && stdx::case::eq_ignore_case(method_name, name)).then_some(index)
        })
        .collect()
}

fn resolve_method_index(
    overlay: &MethodParameterOverride,
    ru_matches: &[usize],
    en_matches: &[usize],
) -> Result<usize, OverlayError> {
    match (ru_matches, en_matches) {
        ([ru_index], [en_index]) if ru_index == en_index => Ok(*ru_index),
        ([ru_index], [en_index]) => Err(OverlayError(format!(
            "overlay aliases for {} resolve to different methods ({ru_index} and {en_index})",
            overlay.target()
        ))),
        _ => Err(OverlayError(format!(
            "overlay target {} is missing or ambiguous",
            overlay.target()
        ))),
    }
}

#[cfg(test)]
#[path = "overlays_tests.rs"]
mod tests;
