//! The `global_function_additions` overlay section: global functions the extract lacks.

use crate::overlays::{
    existing_record, global_function_addition_entries, optional_bool, parse_version,
    require_only_fields, required_string, ExistingRecord, OverlayError,
};
use serde_json::{Map, Value};
use std::collections::HashSet;
use stdx::case::CaseExt;

pub(crate) type VersionKey = (u32, u32, u32, u32);

/// Returns the newest release key present across all dated sections of the original corpus.
pub(crate) fn corpus_release(data: &Value) -> Option<VersionKey> {
    ["types", "methods", "properties", "global_functions", "constructors"]
        .iter()
        .filter_map(|section| data.get(*section).and_then(Value::as_array))
        .flatten()
        .filter_map(|record| record.get("min_version").and_then(Value::as_str))
        .filter_map(parse_release_key)
        .max()
}

/// A global function the extract lacks, declared in full. A corpus that carries it keeps
/// its own record, and a corpus of a release before `min_version` goes without it.
pub(crate) struct GlobalFunctionAddition {
    russian_name: String,
    english_name: String,
    min_version: VersionKey,
    /// The record in the spelling of the extract, without an id.
    record: Map<String, Value>,
}

fn parse_release_key(value: &str) -> Option<VersionKey> {
    // Reject leading/trailing whitespace and suffixes via `parse_version`, then enforce
    // 2..=4 components and normalize missing components to zero via `PlatformVersion`.
    parse_version(value)?;
    let version = crate::PlatformVersion::parse_release(value)?;
    Some((version.major, version.minor, version.patch, version.build.unwrap_or(0)))
}

/// Picks an unused `u32` record id, preferring `max + 1` and falling back to the lowest
/// free positive id when `max` is already `u32::MAX` so sparse corpora never fail decoding.
pub(crate) fn allocate_free_u32_id(records: &[Value]) -> Result<u32, OverlayError> {
    let used: HashSet<u32> = records
        .iter()
        .filter_map(|record| record.get("id")?.as_u64())
        .filter_map(|id| u32::try_from(id).ok())
        .collect();
    if let Some(candidate) = used.iter().copied().max().unwrap_or(0).checked_add(1) {
        return Ok(candidate);
    }
    (1..=u32::MAX)
        .find(|id| !used.contains(id))
        .ok_or_else(|| OverlayError("no free u32 id left for platform record".to_owned()))
}

fn collides_with_legacy_alias(functions: &[Value], russian_name: &str, english_name: &str) -> bool {
    functions.iter().filter_map(Value::as_object).any(|record| {
        let existing_ru = record.get("name").and_then(Value::as_str);
        let existing_en = record.get("english_name").and_then(Value::as_str);
        crate::LEGACY_GLOBAL_FUNCTION_EN_ALIASES.iter().any(|(ru, legacy_en)| {
            let existing_owns_legacy = existing_ru
                .is_some_and(|name| stdx::case::eq_ignore_case(name, ru))
                && (stdx::case::eq_ignore_case(russian_name, legacy_en)
                    || stdx::case::eq_ignore_case(english_name, legacy_en));
            let addition_owns_legacy = stdx::case::eq_ignore_case(russian_name, ru)
                && (existing_ru.is_some_and(|name| stdx::case::eq_ignore_case(name, legacy_en))
                    || existing_en.is_some_and(|name| stdx::case::eq_ignore_case(name, legacy_en)));
            existing_owns_legacy || addition_owns_legacy
        })
    })
}

/// Adds the global functions the extract lacks.
///
/// A corpus of a release before the function goes without it, so a call there is still
/// reported as unknown. `release` is measured on the original corpus before overlay
/// stages synthesize additional records.
pub(crate) fn apply_global_function_additions(
    data: &mut Value,
    overlay_source: &str,
    release: Option<VersionKey>,
) -> Result<(), OverlayError> {
    let additions = parse_global_function_additions(overlay_source)?;
    if additions.is_empty() {
        return Ok(());
    }
    let functions =
        data.get_mut("global_functions").and_then(Value::as_array_mut).ok_or_else(|| {
            OverlayError("base platform data has no global_functions array".to_owned())
        })?;

    let mut seen: HashSet<String> = HashSet::new();
    for addition in additions {
        let ru_folded = addition.russian_name.fold_lower();
        if !seen.insert(ru_folded.clone()) {
            return Err(OverlayError(format!(
                "duplicate global function addition {}",
                addition.russian_name
            )));
        }
        let en_folded = addition.english_name.fold_lower();
        if en_folded != ru_folded && !seen.insert(en_folded) {
            return Err(OverlayError(format!(
                "duplicate global function addition {}",
                addition.english_name
            )));
        }
        if release.is_none_or(|corpus_release| corpus_release < addition.min_version) {
            continue;
        }
        let existing = functions.iter().filter_map(Value::as_object);
        match existing_record(existing, &addition.russian_name, &addition.english_name) {
            ExistingRecord::Absent => {}
            ExistingRecord::AlreadyPresent => continue,
            ExistingRecord::Collides => {
                return Err(OverlayError(format!(
                    "global function addition {} ({}) collides with an existing record in the extracted data",
                    addition.russian_name, addition.english_name
                )))
            }
        }
        if collides_with_legacy_alias(functions, &addition.russian_name, &addition.english_name) {
            return Err(OverlayError(format!(
                "global function addition {} ({}) collides with a legacy alias in the extracted data",
                addition.russian_name, addition.english_name
            )));
        }
        let id = allocate_free_u32_id(functions)?;
        let mut record = addition.record;
        record.insert("id".to_owned(), Value::from(id));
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
    let min_version = parse_release_key(&released)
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
    use super::{apply_global_function_additions, corpus_release};
    use crate::PlatformSnapshot;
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
        let release = corpus_release(&data);
        let overlay = json!({"global_function_additions": entries}).to_string();
        apply_global_function_additions(&mut data, &overlay, release)
            .map_err(|error| error.to_string())?;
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
        for newest in ["8.3.24", "8.3.26.1", "8.3.27 (в режиме совместимости)", "27"]
        {
            let functions = apply(newest, json!([addition("Новая", "New")])).unwrap();
            assert_eq!(functions.len(), 1, "the release of {newest} is not known to have it");
        }
        let mut trailing_zero = addition("Новая", "New");
        trailing_zero["min_version"] = json!("8.3.27.0");
        let functions = apply("8.3.27", json!([trailing_zero])).unwrap();
        assert_eq!(functions.len(), 2, "8.3.27 and 8.3.27.0 name the same release");
    }

    #[test]
    fn constructor_dates_count_and_removed_members_do_not_inflate_corpus_release() {
        let constructor_dated = json!({
            "types": [{"name": "Массив", "english_name": "Array", "min_version": "8.3.24"}],
            "constructors": [{"id": 1, "type_name": "Array", "min_version": "8.3.27"}],
            "global_functions": [
                {"id": 7, "name": "Сообщить", "english_name": "Message", "min_version": "8.0"}
            ]
        });
        let overlay = json!({
            "schema_version": 1,
            "method_parameter_overrides": [],
            "global_function_additions": [addition("Новая", "New")]
        });
        let snapshot = PlatformSnapshot::from_corpus_json_with_overlays(
            constructor_dated.to_string().as_bytes(),
            &overlay.to_string(),
        )
        .unwrap();
        assert!(snapshot.global_functions.iter().any(|f| f.english_name == "New"));

        let older_corpus = corpus("8.3.24");
        let overlay_with_removed = json!({
            "schema_version": 1,
            "method_parameter_overrides": [],
            "removed_members": [{
                "kind": "type",
                "russian_name": "СтарыйТип",
                "english_name": "OldType",
                "min_version": "8.5.1",
                "removed_in": "8.5.4",
                "evidence_source": "the help"
            }],
            "global_function_additions": [addition("Новая", "New")]
        });
        let snapshot = PlatformSnapshot::from_corpus_json_with_overlays(
            older_corpus.to_string().as_bytes(),
            &overlay_with_removed.to_string(),
        )
        .unwrap();
        assert!(
            snapshot.global_functions.iter().all(|f| f.english_name != "New"),
            "removed_members from the overlay must not raise the release of an 8.3.24 corpus"
        );
    }

    #[test]
    fn synthetic_ids_stay_within_u32_when_corpus_uses_high_ids() {
        let high_id_corpus = json!({
            "types": [{"name": "Массив", "english_name": "Array", "min_version": "8.3.27"}],
            "methods": [
                {"id": u32::MAX, "type_name": "Array", "name": "Проба", "english_name": "Probe"}
            ],
            "properties": [
                {"id": u32::MAX, "type_name": "Array", "name": "Свойство", "english_name": "Prop"}
            ],
            "global_functions": [
                {"id": u32::MAX - 1, "name": "Проба", "english_name": "Probe", "min_version": "8.3.27"}
            ]
        });
        let overlay = json!({
            "schema_version": 1,
            "method_parameter_overrides": [],
            "removed_members": [
                {
                    "kind": "global_function",
                    "russian_name": "Удаленная",
                    "english_name": "RemovedFn",
                    "min_version": "8.3.20",
                    "removed_in": "8.5.1",
                    "evidence_source": "the help"
                },
                {
                    "kind": "method",
                    "canonical_type": "Array",
                    "russian_name": "СтарыйМетод",
                    "english_name": "OldMethod",
                    "removed_in": "8.5.1",
                    "evidence_source": "the help"
                },
                {
                    "kind": "property",
                    "canonical_type": "Array",
                    "russian_name": "СтароеСвойство",
                    "english_name": "OldProp",
                    "removed_in": "8.5.1",
                    "evidence_source": "the help"
                }
            ],
            "global_function_additions": [
                addition("Первая", "FirstAdded"),
                addition("Вторая", "SecondAdded")
            ]
        });
        let snapshot = PlatformSnapshot::from_corpus_json_with_overlays(
            high_id_corpus.to_string().as_bytes(),
            &overlay.to_string(),
        )
        .unwrap();
        assert_eq!(snapshot.global_functions.len(), 4);
        assert_eq!(snapshot.methods.len(), 2);
        assert_eq!(snapshot.properties.len(), 2);
    }

    #[test]
    fn collisions_with_removed_members_and_reverse_legacy_order_are_refused() {
        let colliding_removed = json!({
            "schema_version": 1,
            "method_parameter_overrides": [],
            "global_function_additions": [addition("Новая", "New")],
            "removed_members": [{
                "kind": "global_function",
                "russian_name": "Старая",
                "english_name": "New",
                "removed_in": "8.5.1",
                "evidence_source": "the help"
            }]
        });
        let error = PlatformSnapshot::from_corpus_json_with_overlays(
            corpus("8.3.27").to_string().as_bytes(),
            &colliding_removed.to_string(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("Новая") && error.contains("New"), "{error}");

        let reverse_legacy =
            json!([addition("Другая", "FileCopy"), addition("КопироватьФайл", "CopyFile")]);
        let error = apply("8.5.1", reverse_legacy).unwrap_err();
        assert!(error.contains("legacy alias"), "{error}");
    }

    #[test]
    fn the_record_of_the_corpus_stays() {
        let functions = apply("8.5.1", json!([addition("сообщить", "message")])).unwrap();
        assert_eq!(functions, *corpus("8.5.1")["global_functions"].as_array().unwrap());
    }

    #[test]
    fn a_shared_or_repeated_name_is_refused() {
        let error = apply("8.5.1", json!([addition("Сообщить", "New")])).unwrap_err();
        assert!(error.contains("Сообщить") && error.contains("New"), "{error}");
        let twice = json!([addition("Новая", "New"), addition("Другая", "NEW")]);
        let error = apply("8.5.1", twice).unwrap_err();
        assert!(error.contains("duplicate global function addition NEW"), "{error}");

        let legacy_corpus = json!({
            "global_functions": [
                {"id": 7, "name": "КопироватьФайл", "english_name": "CopyFile", "min_version": "8.3.27"}
            ]
        });
        let overlay = json!({
            "schema_version": 1,
            "method_parameter_overrides": [],
            "global_function_additions": [addition("Другая", "FileCopy")]
        });
        let error = PlatformSnapshot::from_corpus_json_with_overlays(
            legacy_corpus.to_string().as_bytes(),
            &overlay.to_string(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("FileCopy") && error.contains("legacy alias"), "{error}");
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
