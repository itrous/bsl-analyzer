//! The `global_function_additions` overlay section: global functions the extract lacks.

use crate::overlays::{
    existing_record, global_function_addition_entries, optional_bool, parse_version,
    require_only_fields, required_string, ExistingRecord, OverlayError,
};
use serde_json::{Map, Value};
use std::collections::HashSet;
use stdx::case::CaseExt;

/// A global function the extract lacks, declared in full. A corpus that carries it keeps
/// its own record, and a corpus of a release before `min_version` goes without it.
pub(crate) struct GlobalFunctionAddition {
    russian_name: String,
    english_name: String,
    min_version: Vec<u32>,
    /// The record in the spelling of the extract, without an id.
    record: Map<String, Value>,
}

/// Adds the global functions the extract lacks.
///
/// A corpus of a release before the function goes without it, so a call there is still
/// reported as unknown. The corpus names no release of its own at this point; it is of the
/// newest one that dates any of its records.
pub(crate) fn apply_global_function_additions(
    data: &mut Value,
    overlay_source: &str,
) -> Result<(), OverlayError> {
    let additions = parse_global_function_additions(overlay_source)?;
    if additions.is_empty() {
        return Ok(());
    }
    let release = ["types", "methods", "properties", "global_functions"]
        .iter()
        .filter_map(|section| data.get(*section).and_then(Value::as_array))
        .flatten()
        .filter_map(|record| record.get("min_version").and_then(Value::as_str))
        .filter_map(parse_version)
        .max()
        .unwrap_or_default();
    let functions =
        data.get_mut("global_functions").and_then(Value::as_array_mut).ok_or_else(|| {
            OverlayError("base platform data has no global_functions array".to_owned())
        })?;
    let mut next_id =
        functions.iter().filter_map(|function| function.get("id")?.as_u64()).max().unwrap_or(0) + 1;

    let mut seen: HashSet<String> = HashSet::new();
    for addition in additions {
        for name in [&addition.russian_name, &addition.english_name] {
            if !seen.insert(name.fold_lower()) {
                return Err(OverlayError(format!("duplicate global function addition {name}")));
            }
        }
        if release < addition.min_version {
            continue;
        }
        let existing = functions.iter().filter_map(Value::as_object);
        match existing_record(existing, &addition.russian_name, &addition.english_name) {
            ExistingRecord::Absent => {}
            ExistingRecord::AlreadyPresent => continue,
            ExistingRecord::Collides => {
                return Err(OverlayError(format!(
                    "global function addition {} already exists in the extracted data",
                    addition.english_name
                )))
            }
        }
        let mut record = addition.record;
        record.insert("id".to_owned(), Value::from(next_id));
        next_id += 1;
        functions.push(Value::Object(record));
    }

    Ok(())
}

pub(crate) fn parse_global_function_additions(
    overlay_source: &str,
) -> Result<Vec<GlobalFunctionAddition>, OverlayError> {
    global_function_addition_entries(overlay_source)?
        .iter()
        .enumerate()
        .map(|(index, entry)| parse_global_function_addition(index, entry))
        .collect()
}

fn parse_global_function_addition(
    index: usize,
    entry: &Value,
) -> Result<GlobalFunctionAddition, OverlayError> {
    let context = format!("global function addition {index}");
    let object =
        entry.as_object().ok_or_else(|| OverlayError(format!("{context} must be an object")))?;
    require_only_fields(
        object,
        &[
            "russian_name",
            "english_name",
            "return_type",
            "parameters",
            "min_version",
            "context",
            "evidence_source",
            "rationale",
        ],
        &context,
    )?;
    let russian_name = required_string(object, "russian_name", index)?;
    let english_name = required_string(object, "english_name", index)?;
    let released = required_string(object, "min_version", index)?;
    let min_version = parse_version(&released)
        .filter(|_| crate::PlatformVersion::parse_release(&released).is_some())
        .ok_or_else(|| OverlayError(format!("{context} min_version must be a platform version")))?;
    if !matches!(object.get("return_type"), None | Some(Value::Null)) {
        required_string(object, "return_type", index)?;
    }
    let parameters = object
        .get("parameters")
        .and_then(Value::as_array)
        .ok_or_else(|| OverlayError(format!("{context} parameters must be an array")))?;
    for parameter in parameters {
        let parameter = parameter
            .as_object()
            .ok_or_else(|| OverlayError(format!("{context} parameter must be an object")))?;
        require_only_fields(parameter, &["name", "param_type", "is_optional"], &context)?;
        required_string(parameter, "name", index)?;
        required_string(parameter, "param_type", index)?;
        if optional_bool(parameter, "is_optional", index)?.is_none() {
            return Err(OverlayError(format!("{context} parameter must state is_optional")));
        }
    }
    // An environment left out would read as one the function is unavailable in.
    const ENVIRONMENTS: &[&str] = &[
        "thick_client",
        "thin_client",
        "web_client",
        "server",
        "mobile_client",
        "external_connection",
    ];
    let environments = object
        .get("context")
        .and_then(Value::as_object)
        .ok_or_else(|| OverlayError(format!("{context} context must be an object")))?;
    require_only_fields(environments, ENVIRONMENTS, &context)?;
    for environment in ENVIRONMENTS {
        if optional_bool(environments, environment, index)?.is_none() {
            return Err(OverlayError(format!("{context} context must state {environment}")));
        }
    }
    required_string(object, "evidence_source", index)?;
    required_string(object, "rationale", index)?;

    let mut record = object.clone();
    record.remove("evidence_source");
    record.remove("rationale");
    record.remove("russian_name");
    record.insert("name".to_owned(), Value::String(russian_name.clone()));
    Ok(GlobalFunctionAddition { russian_name, english_name, min_version, record })
}

#[cfg(test)]
mod tests {
    use super::apply_global_function_additions;
    use serde_json::{json, Value};

    fn corpus(newest: &str) -> Value {
        json!({
            "types": [{"name": "Массив", "english_name": "Array", "min_version": newest}],
            "global_functions": [
                {"id": 7, "name": "Сообщить", "english_name": "Message", "min_version": "8.0"}
            ]
        })
    }

    fn addition(russian: &str, english: &str) -> Value {
        json!({
            "russian_name": russian,
            "english_name": english,
            "return_type": "Булево",
            "parameters": [{"name": "Режим", "param_type": "Строка", "is_optional": true}],
            "min_version": "8.3.27",
            "context": {
                "thick_client": true,
                "thin_client": false,
                "web_client": false,
                "server": true,
                "mobile_client": false,
                "external_connection": true
            },
            "evidence_source": "the help of the release",
            "rationale": "the extract lacks it"
        })
    }

    fn apply(newest: &str, entries: Value) -> Result<Vec<Value>, String> {
        let mut data = corpus(newest);
        let overlay = json!({"global_function_additions": entries}).to_string();
        apply_global_function_additions(&mut data, &overlay).map_err(|error| error.to_string())?;
        Ok(data["global_functions"].as_array().unwrap().clone())
    }

    #[test]
    fn a_function_is_added_from_its_release_on() {
        for newest in ["8.3.27", "8.3.27.2214", "8.5.1"] {
            let functions = apply(newest, json!([addition("Новая", "New")])).unwrap();
            assert_eq!(functions.len(), 2, "{newest}");
            let added = &functions[1];
            assert_eq!((&added["id"], &added["name"]), (&json!(8), &json!("Новая")));
            assert_eq!(added["parameters"][0]["is_optional"], true);
            assert_eq!(added["context"]["thin_client"], false);
            assert!(added.get("rationale").is_none() && added.get("russian_name").is_none());
        }
        for newest in ["8.3.24", "8.3.26.1", "8.3.27 (в режиме совместимости)"]
        {
            let functions = apply(newest, json!([addition("Новая", "New")])).unwrap();
            assert_eq!(functions.len(), 1, "the release of {newest} is not known to have it");
        }
    }

    #[test]
    fn the_record_of_the_corpus_stays() {
        let functions = apply("8.5.1", json!([addition("сообщить", "message")])).unwrap();
        assert_eq!(functions, *corpus("8.5.1")["global_functions"].as_array().unwrap());
    }

    #[test]
    fn a_shared_or_repeated_name_is_refused() {
        let error = apply("8.5.1", json!([addition("Сообщить", "New")])).unwrap_err();
        assert!(error.contains("New already exists"), "{error}");
        let twice = json!([addition("Новая", "New"), addition("Другая", "NEW")]);
        let error = apply("8.5.1", twice).unwrap_err();
        assert!(error.contains("duplicate global function addition NEW"), "{error}");
    }

    #[test]
    fn an_incomplete_record_is_refused() {
        let broken = |edit: fn(&mut Value)| {
            let mut entry = addition("Новая", "New");
            edit(&mut entry);
            // Refused for a corpus the function does not reach as well.
            apply("8.3.24", json!([entry])).unwrap_err()
        };
        for (error, named) in [
            (broken(|entry| entry["min_version"] = json!("новая")), "min_version"),
            (broken(|entry| entry["parameters"] = Value::Null), "parameters"),
            (broken(|entry| entry["parameters"][0]["is_optional"] = Value::Null), "is_optional"),
            (broken(|entry| entry["context"]["server"] = Value::Null), "server"),
            (broken(|entry| entry["rationale"] = json!(" ")), "rationale"),
            (broken(|entry| entry["note"] = json!("x")), "note"),
        ] {
            assert!(error.contains(named), "{named}: {error}");
        }
    }
}
