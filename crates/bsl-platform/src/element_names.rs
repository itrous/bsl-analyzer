//! Corrections of the names a corpus gives to platform elements: the
//! `element_name_corrections` and `property_name_aliases` sections of the curated
//! overlays.
//!
//! The installed help and the EDT model repeat the same misspelt names, so they are
//! corrected in every corpus. The sections are applied after all the others: those address
//! an element by the name the corpus gives it.

use rustc_hash::FxHashMap;
use serde_json::{Map, Value};

use crate::overlays::{require_only_fields, required_string, OverlayError};

/// A misspelt pair of names: `(russian_name, english_name)` as the corpus has them.
type NamePair = (String, String);

/// Corrects the names of the corpus `data`. A pair it does not have is skipped: the help
/// of another release may lack the element or spell it right.
pub(crate) fn apply(data: &mut Value, overlays: &str) -> Result<(), OverlayError> {
    let root: Value = serde_json::from_str(overlays)
        .map_err(|error| OverlayError(format!("malformed overlay JSON: {error}")))?;
    let corrections = parse_corrections(&root)?;
    correct_types(data, &corrections);
    for section in ["methods", "global_functions", "properties"] {
        for record in records(data, section) {
            let Some(corrected) = name_pair(record).and_then(|pair| corrections.get(&pair)) else {
                continue;
            };
            let documented =
                record.get_mut("documentation").and_then(|docs| docs.get_mut("syntax"));
            if let Some(Value::String(syntax)) = documented {
                *syntax = syntax.replace(&corrected.wrong_russian, &corrected.names.0);
            }
            corrected.write_to(record);
        }
    }
    add_aliases(data, &root)
}

struct Correction {
    wrong_russian: String,
    names: NamePair,
}

impl Correction {
    fn write_to(&self, record: &mut Value) {
        record["name"] = Value::String(self.names.0.clone());
        record["english_name"] = Value::String(self.names.1.clone());
    }
}

fn records<'a>(data: &'a mut Value, section: &str) -> impl Iterator<Item = &'a mut Value> {
    data.get_mut(section).and_then(Value::as_array_mut).into_iter().flatten()
}

fn name_pair(record: &Value) -> Option<NamePair> {
    let name = |field: &str| record.get(field).and_then(Value::as_str).map(str::to_owned);
    Some((name("name")?, name("english_name")?))
}

/// Corrects the type records and everything that refers to them: the members by the English
/// name of their owner, the type lists by the Russian one.
fn correct_types(data: &mut Value, corrections: &FxHashMap<NamePair, Correction>) {
    let taken: Vec<NamePair> = records(data, "types").filter_map(|ty| name_pair(ty)).collect();
    let mut owners: FxHashMap<String, String> = FxHashMap::default();
    let mut references: Vec<(String, String)> = Vec::new();
    for ty in records(data, "types") {
        let Some(pair) = name_pair(ty) else { continue };
        let Some(corrected) = corrections.get(&pair) else { continue };
        let (russian, english) = &corrected.names;
        // Two types of one name could not be told apart.
        if taken.iter().any(|other| {
            *other != pair && (other.0 == *russian || other.1.eq_ignore_ascii_case(english))
        }) {
            continue;
        }
        corrected.write_to(ty);
        if pair.1 != *english {
            owners.insert(pair.1, english.clone());
        }
        if pair.0 != *russian {
            references.push((pair.0, russian.clone()));
        }
    }
    for section in ["methods", "properties", "constructors"] {
        for record in records(data, section) {
            let owner = record.get("type_name").and_then(Value::as_str);
            if let Some(corrected) = owner.and_then(|owner| owners.get(owner)) {
                record["type_name"] = Value::String(corrected.clone());
            }
        }
    }
    if references.is_empty() {
        return;
    }
    for section in ["types", "methods", "global_functions", "properties", "constructors"] {
        for record in records(data, section) {
            for field in
                ["iter_element_types", "return_type", "property_types", "parameters", "variants"]
            {
                if let Some(value) = record.get_mut(field) {
                    correct_references(value, &references);
                }
            }
        }
    }
}

/// Corrects the type names inside `value`: a type list, a list of them, or parameters, of
/// which only `param_type` names types.
fn correct_references(value: &mut Value, references: &[(String, String)]) {
    match value {
        Value::String(types) => {
            for (wrong, right) in references {
                if types.contains(wrong.as_str()) {
                    *types = types.replace(wrong.as_str(), right);
                }
            }
        }
        Value::Array(items) => {
            items.iter_mut().for_each(|item| correct_references(item, references));
        }
        Value::Object(parameter) => {
            for field in ["param_type", "parameters"] {
                if let Some(value) = parameter.get_mut(field) {
                    correct_references(value, references);
                }
            }
        }
        _ => {}
    }
}

fn section<'a>(root: &'a Value, name: &str) -> Result<Vec<&'a Map<String, Value>>, OverlayError> {
    match root.get(name) {
        None => Ok(Vec::new()),
        Some(Value::Array(entries)) => entries
            .iter()
            .map(|entry| {
                entry
                    .as_object()
                    .ok_or_else(|| OverlayError(format!("overlay {name} must hold objects")))
            })
            .collect(),
        Some(_) => Err(OverlayError(format!("overlay {name} must be an array"))),
    }
}

fn parse_corrections(root: &Value) -> Result<FxHashMap<NamePair, Correction>, OverlayError> {
    let mut corrections = FxHashMap::default();
    for (index, entry) in section(root, "element_name_corrections")?.into_iter().enumerate() {
        let context = format!("element name correction {index}");
        let invalid = |message: String| OverlayError(format!("{context} {message}"));
        require_only_fields(entry, &["elements", "evidence_source", "rationale"], &context)?;
        required_string(entry, "evidence_source", index)?;
        required_string(entry, "rationale", index)?;
        let elements = entry
            .get("elements")
            .and_then(Value::as_array)
            .filter(|elements| !elements.is_empty())
            .ok_or_else(|| invalid("elements must be a non-empty array".to_owned()))?;
        for element in elements {
            let element = element
                .as_object()
                .ok_or_else(|| invalid("elements must be objects".to_owned()))?;
            require_only_fields(
                element,
                &["russian_name", "english_name", "platform_russian_name", "platform_english_name"],
                &context,
            )?;
            let russian = required_string(element, "russian_name", index)?;
            let english = required_string(element, "english_name", index)?;
            let corrected = |field: &str, wrong: &str| match element.get(field) {
                None => Ok(wrong.to_owned()),
                Some(_) => required_string(element, field, index),
            };
            let names = (
                corrected("platform_russian_name", &russian)?,
                corrected("platform_english_name", &english)?,
            );
            let pair = (russian, english);
            if names == pair {
                return Err(invalid(format!("changes nothing in {}", pair.1)));
            }
            let correction = Correction { wrong_russian: pair.0.clone(), names };
            if let Some(repeated) = corrections.insert(pair, correction) {
                return Err(invalid(format!("repeats {}", repeated.wrong_russian)));
            }
        }
    }
    Ok(corrections)
}

/// Gives a property every English name the platform knows it by. The corpus holds one record
/// per name, as it already does for the pairs it documents itself.
fn add_aliases(data: &mut Value, root: &Value) -> Result<(), OverlayError> {
    for (index, entry) in section(root, "property_name_aliases")?.into_iter().enumerate() {
        let context = format!("property name alias {index}");
        require_only_fields(
            entry,
            &["type", "russian_name", "english_names", "evidence_source", "rationale"],
            &context,
        )?;
        required_string(entry, "evidence_source", index)?;
        required_string(entry, "rationale", index)?;
        let owner = required_string(entry, "type", index)?;
        let russian = required_string(entry, "russian_name", index)?;
        let names: Option<Vec<&str>> = entry
            .get("english_names")
            .and_then(Value::as_array)
            .filter(|names| names.len() > 1)
            .and_then(|names| names.iter().map(Value::as_str).collect());
        let names = names.ok_or_else(|| {
            OverlayError(format!("{context} english_names must be two or more strings"))
        })?;

        let Some(properties) = data.get_mut("properties").and_then(Value::as_array_mut) else {
            continue;
        };
        let known: Vec<&Value> = properties
            .iter()
            .filter(|property| {
                property["type_name"] == owner.as_str() && property["name"] == russian.as_str()
            })
            .collect();
        let Some(first) = known.first() else { continue };
        let last_id = properties.iter().filter_map(|property| property["id"].as_u64()).max();
        let added: Vec<Value> = names
            .into_iter()
            .filter(|name| known.iter().all(|property| property["english_name"] != *name))
            .zip(last_id.unwrap_or(0) + 1..)
            .map(|(name, id)| {
                let mut property = (*first).clone();
                property["english_name"] = Value::String(name.to_owned());
                property["id"] = Value::from(id);
                property
            })
            .collect();
        properties.extend(added);
    }
    Ok(())
}

/// How many entries of the two sections the document holds, all of them checked.
#[cfg(test)]
pub(crate) fn entries(overlays: &str) -> Result<usize, OverlayError> {
    apply(&mut Value::Null, overlays)?;
    let root: Value = serde_json::from_str(overlays).expect("parsed above");
    Ok(section(&root, "element_name_corrections")?.len()
        + section(&root, "property_name_aliases")?.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn corpus() -> Value {
        json!({
            "types": [
                {"name": "МеткаNDEF", "english_name": "TagNDEF"},
                {"name": "ВариантИспользовании", "english_name": "UseVariant"},
                {"name": "Менеджер", "english_name": "Manager", "iter_element_types": ["ВариантИспользовании"]}
            ],
            "methods": [
                {"id": 1, "type_name": "TagNDEF", "name": "Прочесть", "english_name": "Read"},
                {
                    "id": 2, "type_name": "Manager", "name": "ПолучитьТела", "english_name": "GetTBodies",
                    "return_type": "Строка, ВариантИспользовании",
                    "parameters": [{"name": "ВариантИспользовании", "param_type": "ВариантИспользовании"}],
                    "documentation": {"syntax": "ПолучитьТела(<ВариантИспользовании>)"}
                }
            ],
            "global_functions": [],
            "constructors": [{"id": 1, "type_name": "TagNDEF"}],
            "properties": [
                {"id": 7, "type_name": "Manager", "name": "Выбор", "english_name": "Multiselect"}
            ]
        })
    }

    fn overlays(elements: Value, english_names: Value) -> String {
        json!({
            "element_name_corrections": [
                {"elements": elements, "evidence_source": "a run", "rationale": "a wrong name"}
            ],
            "property_name_aliases": [{
                "type": "Manager", "russian_name": "Выбор", "english_names": english_names,
                "evidence_source": "a run", "rationale": "two names"
            }]
        })
        .to_string()
    }

    fn corrected(elements: Value) -> Value {
        let mut data = corpus();
        apply(&mut data, &overlays(elements, json!(["Multiselect", "MultipleChoice"]))).unwrap();
        data
    }

    #[test]
    fn a_type_takes_its_members_and_references_along() {
        let data = corrected(json!([
            {"russian_name": "МеткаNDEF", "english_name": "TagNDEF", "platform_english_name": "NDEFTag"},
            {
                "russian_name": "ВариантИспользовании", "english_name": "UseVariant",
                "platform_russian_name": "ВариантИспользования"
            }
        ]));
        assert_eq!(data["types"][0]["english_name"], "NDEFTag");
        assert_eq!(data["methods"][0]["type_name"], "NDEFTag");
        assert_eq!(data["constructors"][0]["type_name"], "NDEFTag");
        assert_eq!(data["types"][1]["name"], "ВариантИспользования");
        assert_eq!(data["types"][2]["iter_element_types"], json!(["ВариантИспользования"]));
        assert_eq!(data["methods"][1]["return_type"], "Строка, ВариантИспользования");
        // The name of a parameter is not the name of its type.
        let parameter =
            json!({"name": "ВариантИспользовании", "param_type": "ВариантИспользования"});
        assert_eq!(data["methods"][1]["parameters"], json!([parameter]));
    }

    #[test]
    fn a_member_is_found_by_both_names_and_its_syntax_follows() {
        let data = corrected(json!([
            {
                "russian_name": "ПолучитьТела", "english_name": "GetTBodies",
                "platform_russian_name": "ПолучитьТело"
            },
            {"russian_name": "Прочесть", "english_name": "Load", "platform_english_name": "Get"}
        ]));
        assert_eq!(data["methods"][1]["name"], "ПолучитьТело");
        assert_eq!(
            data["methods"][1]["documentation"]["syntax"],
            "ПолучитьТело(<ВариантИспользовании>)"
        );
        assert_eq!(data["methods"][0]["english_name"], "Read", "another pair is another element");
    }

    #[test]
    fn a_type_does_not_take_the_name_of_another_one() {
        let data = corrected(json!([
            {"russian_name": "МеткаNDEF", "english_name": "TagNDEF", "platform_english_name": "Manager"}
        ]));
        assert_eq!(data["types"], corpus()["types"]);
        assert_eq!(data["methods"][0]["type_name"], "TagNDEF");
    }

    #[test]
    fn a_property_gets_the_names_it_lacks() {
        let data = corrected(json!([
            {"russian_name": "Нет", "english_name": "None", "platform_english_name": "No"}
        ]));
        let expected = json!([
            {"id": 7, "type_name": "Manager", "name": "Выбор", "english_name": "Multiselect"},
            {"id": 8, "type_name": "Manager", "name": "Выбор", "english_name": "MultipleChoice"}
        ]);
        assert_eq!(data["properties"], expected);
    }

    #[test]
    fn entries_that_state_nothing_are_refused() {
        let pair = json!({"russian_name": "А", "english_name": "A", "platform_english_name": "B"});
        let names = json!(["A", "B"]);
        for (elements, english_names, message) in [
            (
                json!([]),
                names.clone(),
                "element name correction 0 elements must be a non-empty array",
            ),
            (
                json!([{"russian_name": "А", "english_name": "A"}]),
                names.clone(),
                "element name correction 0 changes nothing in A",
            ),
            (json!([pair, pair]), names, "element name correction 0 repeats А"),
            (
                json!([pair]),
                json!(["A"]),
                "property name alias 0 english_names must be two or more strings",
            ),
        ] {
            let error = apply(&mut corpus(), &overlays(elements, english_names)).unwrap_err();
            assert_eq!(error.to_string(), message);
        }
    }
}
