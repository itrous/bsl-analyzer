//! The corpus compiled into the analyzer holds interface facts only. The check
//! is structural: every key of every record is on an allow-list kept here,
//! independently of the generator script, so a text field of any name — a
//! description, a parameter note, an example — fails the build's tests rather
//! than entering the binary.

use bsl_platform::{
    MemberSurface, PlatformData, PlatformGlobalCatalog, PlatformGlobalKind, PlatformHelp,
    PlatformHelpRequest, PlatformHelpSourceKind, PlatformHelpStatus, BUNDLED_PLATFORM_VERSION,
};
use serde_json::Value;

const FACTS: &str = include_str!("../data/platform_facts.json");

/// The type the first curated member-surface attestation names.
const RANGE_TYPE: &str = "ОбластьЯчеекТабличногоДокумента";
const RANGE_EN: &str = "SpreadsheetDocumentRange";

/// What the gate answers for the methods and for the fields of `name`, each
/// asked on its own.
fn surfaces_of(data: &PlatformData, name: &str) -> (bool, bool) {
    (
        data.platform_type_member_surface_verified(name, MemberSurface::Methods),
        data.platform_type_member_surface_verified(name, MemberSurface::Fields),
    )
}

const BOTH: (bool, bool) = (true, true);
const NEITHER: (bool, bool) = (false, false);
const METHODS_ONLY: (bool, bool) = (true, false);
const FIELDS_ONLY: (bool, bool) = (false, true);

const RECORD_KEYS: &[(&str, &[&str])] = &[
    (
        "types",
        &[
            "name",
            "english_name",
            "min_version",
            "removed_in",
            "context",
            "iter_element_types",
            "xdto_name",
        ],
    ),
    (
        "methods",
        &[
            "id",
            "type_name",
            "name",
            "english_name",
            "return_type",
            "parameters",
            "variants",
            "min_version",
            "removed_in",
            "context",
            "documentation",
        ],
    ),
    (
        "global_functions",
        &[
            "id",
            "name",
            "english_name",
            "return_type",
            "parameters",
            "variants",
            "min_version",
            "removed_in",
            "context",
            "documentation",
        ],
    ),
    (
        "constructors",
        &[
            "id",
            "type_name",
            "variant_name",
            "parameters",
            "min_version",
            "context",
            "documentation",
        ],
    ),
    (
        "properties",
        &[
            "id",
            "type_name",
            "name",
            "english_name",
            "property_types",
            "is_readonly",
            "min_version",
            "removed_in",
            "context",
            "documentation",
        ],
    ),
];
const DOCUMENTATION_KEYS: &[&str] = &["syntax"];
const PARAMETER_KEYS: &[&str] = &["name", "param_type", "is_optional", "is_variadic"];
const VARIANT_KEYS: &[&str] = &["variant_name", "parameters"];
const CONTEXT_KEYS: &[&str] = &[
    "thick_client",
    "thin_client",
    "web_client",
    "server",
    "mobile_client",
    "external_connection",
];

fn only_keys(where_: &str, value: &Value, allowed: &[&str], problems: &mut Vec<String>) {
    let Some(object) = value.as_object() else {
        problems.push(format!("{where_} must be an object"));
        return;
    };
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            problems.push(format!("{where_}.{key} is not an interface fact"));
        }
    }
}

fn parameters(where_: &str, value: Option<&Value>, problems: &mut Vec<String>) {
    for (index, parameter) in value.and_then(Value::as_array).into_iter().flatten().enumerate() {
        only_keys(&format!("{where_}.parameters[{index}]"), parameter, PARAMETER_KEYS, problems);
    }
}

#[test]
fn the_built_in_corpus_holds_interface_facts_and_no_texts() {
    let facts: Value = serde_json::from_str(FACTS).expect("the built-in corpus is JSON");
    let root = facts.as_object().expect("the corpus root is an object");
    let mut problems = Vec::new();
    for section in root.keys() {
        if !RECORD_KEYS.iter().any(|(name, _)| name == section) {
            problems.push(format!("unexpected section {section}"));
        }
    }
    for (section, allowed) in RECORD_KEYS {
        let records = root.get(*section).and_then(Value::as_array);
        let records = records.unwrap_or_else(|| panic!("section {section} is an array"));
        assert!(!records.is_empty(), "section {section} is not empty");
        for (index, record) in records.iter().enumerate() {
            let where_ = format!("{section}[{index}]");
            only_keys(&where_, record, allowed, &mut problems);
            if *section == "methods" {
                let ru = record.get("name").and_then(Value::as_str).unwrap_or_default();
                let en = record.get("english_name").and_then(Value::as_str).unwrap_or_default();
                if ru.starts_with("&lt;") || ru.starts_with('<') {
                    problems.push(format!("{where_}.name carries a template placeholder: {ru}"));
                }
                if en.contains('.') || en.starts_with("&lt;") || en.starts_with('<') {
                    problems.push(format!("{where_}.english_name is not a bare method name: {en}"));
                }
            }
            // `$String$Promise` and bare `Promise` are EDT model names, not platform names.
            for field in ["return_type", "property_types", "parameters", "variants"] {
                if let Some(value) = record.get(field) {
                    check_no_edt_promise_names(&format!("{where_}.{field}"), value, &mut problems);
                }
            }
            if let Some(documentation) = record.get("documentation") {
                only_keys(
                    &format!("{where_}.documentation"),
                    documentation,
                    DOCUMENTATION_KEYS,
                    &mut problems,
                );
                if !documentation.get("syntax").is_some_and(Value::is_string) {
                    problems.push(format!("{where_}.documentation.syntax must be a string"));
                }
            }
            if let Some(context) = record.get("context").filter(|c| !c.is_null()) {
                only_keys(&format!("{where_}.context"), context, CONTEXT_KEYS, &mut problems);
            }
            parameters(&where_, record.get("parameters"), &mut problems);
            for (variant_index, variant) in
                record.get("variants").and_then(Value::as_array).into_iter().flatten().enumerate()
            {
                let variant_where = format!("{where_}.variants[{variant_index}]");
                only_keys(&variant_where, variant, VARIANT_KEYS, &mut problems);
                parameters(&variant_where, variant.get("parameters"), &mut problems);
            }
        }
    }
    assert!(
        problems.is_empty(),
        "{} problem(s), first: {:#?}",
        problems.len(),
        &problems[..problems.len().min(10)]
    );
}

#[test]
fn every_corrected_name_is_a_misspelt_name_of_the_built_in_facts() {
    let overlays: Value =
        serde_json::from_str(include_str!("../data/platform_overlays.json")).expect("overlay JSON");
    let facts: Value = serde_json::from_str(FACTS).expect("the built-in corpus is JSON");
    let data =
        PlatformData::from_help(PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap());
    let mut served = std::collections::HashSet::new();
    served.extend(data.all_types().iter().map(|ty| (&*ty.name, &*ty.english_name)));
    served.extend(data.all_methods().iter().map(|m| (&*m.name, &*m.english_name)));
    served.extend(data.all_properties().iter().map(|p| (&*p.name, &*p.english_name)));
    served.extend(data.all_global_functions().iter().map(|f| (&*f.name, &*f.english_name)));
    let mut checked = 0;
    for element in overlays["element_name_corrections"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|entry| entry["elements"].as_array().unwrap())
    {
        let (russian, english) =
            (element["russian_name"].as_str().unwrap(), element["english_name"].as_str().unwrap());
        let extracted = ["types", "methods", "global_functions", "properties"].iter().any(|name| {
            facts[*name]
                .as_array()
                .unwrap()
                .iter()
                .any(|record| record["name"] == russian && record["english_name"] == english)
        });
        assert!(extracted, "{russian} / {english} is not in the facts: delete the correction");
        let right = (
            element["platform_russian_name"].as_str().unwrap_or(russian),
            element["platform_english_name"].as_str().unwrap_or(english),
        );
        assert!(!served.contains(&(russian, english)), "{russian} / {english} is still served");
        assert!(served.contains(&right), "{right:?} is not served");
        checked += 1;
    }
    assert!(checked > 40, "only {checked} corrections were checked");
}

#[test]
fn the_corrected_names_resolve_in_the_built_in_facts() {
    let data =
        PlatformData::from_help(PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap());
    assert!(data.get_method("SpreadsheetDocument", "ConvertToCompactDocument").is_some());
    assert!(data.get_method("SpreadsheetDocument", "ConvertToCompactMode").is_none());
    assert_eq!(data.get_type("NDEFMessage").unwrap().name, "СообщениеNDEF");
    assert!(data.get_type("MessageNDEF").is_none());
    assert!(!data.get_type_properties("AddInAttachmentType").is_empty());
    for name in ["Multiselect", "MultipleChoice", "CheckFileExist", "CheckFileExistence"] {
        assert!(data.get_property("FileDialog", name).is_some(), "{name}");
    }
    assert_eq!(
        data.get_property("FileDialog", "Multiselect").unwrap().id,
        data.get_property("FileDialog", "MultipleChoice").unwrap().id,
        "alias must resolve to the same canonical property record"
    );
    let catalog = bsl_platform::PlatformGlobalCatalog::instance();
    assert!(
        catalog.lookup("ReduceEventLog").is_none(),
        "ReduceEventLog must not remain in PlatformGlobalCatalog after element_name_corrections"
    );
    assert!(catalog.lookup("TruncateEventLog").is_some());
}

/// What the EDT model says otherwise than the platform help, and what it does not know yet.
#[test]
fn the_built_in_facts_keep_what_the_edt_model_loses() {
    let data =
        PlatformData::from_help(PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap());

    let managers = data.get_constructors("МенеджерКриптографии");
    assert!(
        managers.iter().any(|c| c.parameters.iter().all(|parameter| parameter.is_optional)),
        "`Новый МенеджерКриптографии` takes no arguments: {managers:?}"
    );
    let caption = data.get_global_function("УстановитьКраткийЗаголовокПриложения").unwrap();
    assert!(caption.parameters[0].is_optional);

    let input = data.get_global_function("ВвестиСтрокуАсинх").unwrap();
    assert_eq!(input.return_type.as_deref(), Some("Обещание"));
    let sign = data.get_method("ТокенДоступа", "ПодписатьАсинх").unwrap();
    assert_eq!(sign.return_type.as_deref(), Some("Обещание"));
    let secure_get =
        data.get_method("МенеджерБезопасногоХранилища", "ПолучитьДанныеАсинх").unwrap();
    assert_eq!(secure_get.return_type.as_deref(), Some("Обещание, Неопределено"));

    let checksum = data.get_global_function("ПолучитьКонтрольнуюСуммуКонфигурации").unwrap();
    assert_eq!(checksum.min_version.as_deref(), Some("8.5.4"));
    assert!(data.get_type("МенеджерАктуализацииРазмещенияДвоичныхДанных").is_some());

    let mut seen_props = std::collections::HashSet::new();
    for prop in data.all_properties() {
        assert!(
            seen_props.insert((
                prop.type_name.to_lowercase(),
                prop.name.to_lowercase(),
                prop.english_name.to_lowercase(),
            )),
            "duplicate property in built-in facts: {}.{} ({})",
            prop.type_name,
            prop.name,
            prop.english_name
        );
    }
}

fn check_no_edt_promise_names(where_: &str, value: &Value, problems: &mut Vec<String>) {
    match value {
        Value::String(text) => {
            if text.contains('$')
                || text.split([',', ';']).any(|token| token.trim().eq_ignore_ascii_case("Promise"))
            {
                problems.push(format!("{where_} carries an EDT name: {text}"));
            }
        }
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                check_no_edt_promise_names(&format!("{where_}[{idx}]"), item, problems);
            }
        }
        Value::Object(map) => {
            if let Some(param_type) = map.get("param_type") {
                check_no_edt_promise_names(&format!("{where_}.param_type"), param_type, problems);
            }
            if let Some(params) = map.get("parameters") {
                check_no_edt_promise_names(&format!("{where_}.parameters"), params, problems);
            }
        }
        _ => {}
    }
}

/// The allow-list is what rejects a text: a record with a description must fail it.
#[test]
fn the_structural_check_rejects_a_description() {
    let mut problems = Vec::new();
    let record = serde_json::json!({
        "id": 1, "type_name": "Array", "name": "Добавить", "english_name": "Add",
        "documentation": {"syntax": "Добавить(<Значение>)", "description": "Adds."}
    });
    let (_, allowed) = RECORD_KEYS.iter().find(|(name, _)| *name == "methods").unwrap();
    only_keys("methods[0]", &record, allowed, &mut problems);
    only_keys(
        "methods[0].documentation",
        &record["documentation"],
        DOCUMENTATION_KEYS,
        &mut problems,
    );
    assert_eq!(problems, vec!["methods[0].documentation.description is not an interface fact"]);
}

#[test]
fn runtime_hbk_8_5_4_corpus_loads_cleanly_with_shipped_overlays() {
    use bsl_platform::{PlatformHelpOrigin, PlatformSnapshot};

    let snapshot = PlatformSnapshot::from_corpus_json(FACTS.as_bytes())
        .expect("runtime 8.5.4 HBK-shaped corpus must decode with shipped overlays");
    let data = PlatformData::from_help(PlatformHelp::loaded(
        PlatformHelpRequest::ExternalPath("hbk-8.5.4.json".into()),
        snapshot,
        PlatformHelpOrigin {
            source: PlatformHelpSourceKind::External,
            location: Some("hbk-8.5.4.json".into()),
            platform_version: Some("8.5.4.2072".into()),
            digest: None,
        },
    ));
    assert_eq!(data.help_status_for_target(Some("8.3.27")), PlatformHelpStatus::Available);
    assert_eq!(data.help_status_for_target(Some("8.5.4")), PlatformHelpStatus::Available);
    assert!(data.get_global_function("ПолучитьКонтрольнуюСуммуКонфигурации").is_some());
    assert!(!data.get_property("SpreadsheetDocumentRange", "Значение").unwrap().is_readonly);
    let removed = data.get_property("SpreadsheetDocument", "ЦветФонаГруппировки").unwrap();
    assert!(removed.is_removed_in(Some("8.5.4")));
    assert!(!removed.is_removed_in(Some("8.3.27")));
}

/// Writable properties the help of an installed platform marks «Только чтение»
/// while the built-in facts carry them right. The overlay is applied to both
/// corpora, so these entries correct nothing here and are still needed there.
const READONLY_MARKS_WRONG_IN_THE_HELP_ONLY: &[(&str, &str)] = &[
    ("FormButton", "СочетаниеКлавиш"),
    ("FormTable", "АвтоОтметкаНезаполненного"),
    ("ColorChooseDialog", "Цвет"),
    ("PlannerItem", "ЗначенияИзмерений"),
    ("ConfigurationExtension", "ЗащитаОтОпасныхДействий"),
    ("ConfigurationExtension", "ИспользоватьОсновныеРолиДляВсехПользователей"),
];

/// Methods that return `Число` and whose help page names no result, again with
/// the built-in facts right.
const RESULTS_MISSING_IN_THE_HELP_ONLY: &[(&str, &str)] = &[
    ("ClientApplicationWindows", "Количество"),
    ("QuerySchemaOperators", "Индекс"),
    ("DataSourceDescriptionColumns", "Индекс"),
    ("ConditionalAppearance", "Индекс"),
    ("AdditionalIndexes", "Количество"),
];

/// The one record of `section` that describes `type_name.name`.
fn the_record<'a>(
    corpus: &'a mut Value,
    section: &str,
    type_name: &str,
    name: &str,
) -> &'a mut serde_json::Map<String, Value> {
    let mut found = corpus[section]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .filter(|record| record["type_name"] == type_name && record["name"] == name);
    let record = found.next().unwrap_or_else(|| panic!("{type_name}.{name} is in {section}"));
    assert!(found.next().is_none(), "{type_name}.{name} is one record of {section}");
    record.as_object_mut().unwrap()
}

/// With `source = "auto"` an installed platform's own help is served instead of
/// the built-in facts, and it still has the defects the EDT model does not have.
/// They are put back here, as they read in the help of 8.3.27.2214: without the
/// entries every user with a platform installed gets false reports on these
/// members, while a run on the built-in facts stays clean.
#[test]
fn the_shipped_corrections_reach_the_help_of_an_installed_platform() {
    use bsl_platform::{PlatformHelpOrigin, PlatformSnapshot};

    let mut corpus: Value = serde_json::from_str(FACTS).expect("bundled facts JSON");
    for (type_name, name) in READONLY_MARKS_WRONG_IN_THE_HELP_ONLY {
        let previous = the_record(&mut corpus, "properties", type_name, name)
            .insert("is_readonly".to_owned(), Value::Bool(true));
        assert_ne!(previous, Some(Value::Bool(true)), "{type_name}.{name} is right in the facts");
    }
    for (type_name, name) in RESULTS_MISSING_IN_THE_HELP_ONLY {
        let previous = the_record(&mut corpus, "methods", type_name, name).remove("return_type");
        assert_eq!(
            previous,
            Some(Value::from("Число")),
            "{type_name}.{name} is right in the facts"
        );
    }
    // Control: the same mark on a property no entry names has to survive.
    the_record(&mut corpus, "properties", "ConfigurationExtension", "БезопасныйРежим")
        .insert("is_readonly".to_owned(), Value::Bool(true));

    let snapshot = PlatformSnapshot::from_corpus_json(&serde_json::to_vec(&corpus).unwrap())
        .expect("the corpus must decode with the shipped overlays");
    let data = PlatformData::from_help(PlatformHelp::loaded(
        PlatformHelpRequest::ExternalPath("hbk-8.3.27.json".into()),
        snapshot,
        PlatformHelpOrigin {
            source: PlatformHelpSourceKind::External,
            location: Some("hbk-8.3.27.json".into()),
            platform_version: Some("8.3.27.2214".into()),
            digest: None,
        },
    ));

    for (type_name, name) in READONLY_MARKS_WRONG_IN_THE_HELP_ONLY {
        assert!(!data.get_property(type_name, name).unwrap().is_readonly, "{type_name}.{name}");
    }
    for (type_name, name) in RESULTS_MISSING_IN_THE_HELP_ONLY {
        assert_eq!(
            data.get_method(type_name, name).unwrap().return_type.as_deref(),
            Some("Число"),
            "{type_name}.{name}"
        );
    }
    assert!(data.get_property("ConfigurationExtension", "БезопасныйРежим").unwrap().is_readonly);
    assert_eq!(data.get_method("UserWorkFavorites", "Количество").unwrap().return_type, None);
}

#[test]
fn the_built_in_facts_serve_signatures_without_texts() {
    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap();
    let origin = help.origin.clone().unwrap_or_else(|| panic!("{:?}", help.missing_reason));
    assert_eq!(origin.source, PlatformHelpSourceKind::Bundled);
    assert_eq!(origin.platform_version.as_deref(), Some(BUNDLED_PLATFORM_VERSION));
    assert!(help.missing_reason.is_none());
    let data = PlatformData::from_help(help);
    assert_eq!(data.help_status_for_target(Some("8.3.27")), PlatformHelpStatus::Available);
    assert_eq!(data.help_status_for_target(Some("8.5.1")), PlatformHelpStatus::Available);
    assert_eq!(data.help_status_for_target(Some("8.5.4")), PlatformHelpStatus::UnsupportedTarget);
    assert_eq!(data.help_status_for_target(Some("8.5.5")), PlatformHelpStatus::UnsupportedTarget);

    // Facts: names in both languages, signature, parameters, return type,
    // version and context, and the curated overlays on top.
    let add = data.get_method("Массив", "Добавить").expect("RU lookup");
    assert_eq!(data.get_method("Array", "Add").map(|m| m.id), Some(add.id));
    assert_eq!(add.parameters.len(), 1);
    assert_eq!(add.parameters[0].name, "Значение");
    assert!(add.min_version.is_some() && add.context.is_some());
    let docs = data.get_method_docs(add.id).expect("the signature line is kept");
    assert!(docs.syntax.starts_with("Добавить("), "{}", docs.syntax);
    assert!(docs.description.is_empty() && docs.params.is_empty() && docs.examples.is_empty());
    assert!(docs.notes.is_none() && docs.see_also.is_empty());

    let strlen = data.get_global_function("СтрДлина").expect("global function");
    assert_eq!(strlen.english_name, "StrLen");
    assert_eq!(strlen.return_type.as_deref(), Some("Число"));
    let ctor = data.get_constructors("Массив");
    assert!(!ctor.is_empty(), "constructors are facts");
    let count = data.get_property("Массив", "Количество");
    assert!(count.is_none(), "a method is not a property");
    assert!(data.get_type("ТаблицаЗначений").is_some() && data.get_type("ValueTable").is_some());

    // Texts of every record kind are empty, not just the method above.
    assert!(data.all_methods().iter().all(|m| data.get_method_docs(m.id).is_none_or(|d| d
        .description
        .is_empty()
        && d.params.is_empty()
        && d.examples.is_empty())));
    assert!(data.all_properties().iter().all(|p| data
        .get_property_docs(p.id)
        .is_none_or(|d| d.description.is_empty() && d.notes.is_none())));
    assert!(data.all_constructors().iter().all(|c| data
        .get_constructor_docs(c.id)
        .is_none_or(|d| d.description.is_empty() && d.params.is_empty() && d.examples.is_empty())));
}

/// A value of a system enumeration has no availability of its own: it is there wherever
/// the enumeration is. A collection of other values keeps the lists of its members.
#[test]
fn system_enum_values_carry_no_availability_of_their_own() {
    let data = PlatformData::from_help(
        PlatformHelp::without_io(&PlatformHelpRequest::Bundled).expect("built-in facts"),
    );
    let enums: std::collections::HashSet<&str> = PlatformGlobalCatalog::instance()
        .symbols()
        .iter()
        .filter(|symbol| symbol.kind == PlatformGlobalKind::SystemEnum)
        .map(|symbol| symbol.canonical_en.as_str())
        .collect();
    let mut values = 0;
    for value in data.all_properties() {
        let Some(ty) = data.get_type(&value.type_name) else { continue };
        if enums.contains(ty.english_name.as_str()) && value.property_types.contains(&ty.name) {
            assert_eq!(value.context, None, "{}.{}", ty.name, value.name);
            values += 1;
        }
    }
    assert!(values > 2500, "only {values} values were checked");

    for (collection, member) in
        [("БиблиотекаКартинок", "Документ"), ("WebЦвета", "Белый"), ("ЦветаПалитры", "Синий")]
    {
        let member = data.get_property(collection, member).expect("member must exist");
        assert!(member.context.is_some(), "{collection}.{}", member.name);
    }
}

/// Every curated correction of where a system enumeration is available names an
/// enumeration of the catalog, still disagrees with the EDT model in each of its releases,
/// and is what both the catalog and the type record serve. A correction the regenerated
/// catalog already agrees with has nothing left to correct.
#[test]
fn every_system_enum_environment_correction_is_needed_and_served() {
    let overlays: Value =
        serde_json::from_str(include_str!("../data/platform_overlays.json")).unwrap();
    let model: Value = serde_json::from_str(include_str!("../data/global_catalog.json")).unwrap();
    let data = PlatformData::from_help(
        PlatformHelp::without_io(&PlatformHelpRequest::Bundled).expect("built-in facts"),
    );
    let catalog = PlatformGlobalCatalog::instance();

    let mut checked = 0;
    for entry in overlays["system_enum_environment_corrections"].as_array().unwrap() {
        let environment = entry["environment"].as_str().unwrap();
        let available = entry["available"].as_bool().unwrap();
        let served = |context: Option<bsl_platform::ContextAvailability>| {
            let context = context.expect("an enumeration carries its availability");
            match environment {
                "thin_client" => context.thin_client,
                "server" => context.server,
                other => panic!("no such environment: {other}"),
            }
        };
        for name in entry["enumerations"].as_array().unwrap() {
            let name = name.as_str().unwrap();
            for release in model["releases"].as_array().unwrap() {
                let source = &release["source"];
                let version = source["platform_version"].as_str().unwrap();
                let bit = source["environment_mask_bits"][environment].as_u64().unwrap();
                let symbol = release["symbols"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|symbol| {
                        symbol["kind"] == "system_enum"
                            && ["en", "ru"].iter().any(|field| {
                                symbol[*field].as_str().is_some_and(|candidate| {
                                    stdx::case::eq_ignore_case(candidate, name)
                                })
                            })
                    })
                    .unwrap_or_else(|| panic!("{name} is no system enumeration of {version}"));
                assert_ne!(
                    symbol["environment_mask"].as_u64().unwrap() & bit != 0,
                    available,
                    "{name}, {environment}: the model of {version} needs no correction"
                );
                let symbol = catalog.lookup_for_target(Some(version), name).unwrap();
                assert_eq!(served(symbol.context), available, "{name}, {environment}, {version}");
            }
            let symbol = catalog.lookup(name).unwrap();
            assert_eq!(symbol.kind, PlatformGlobalKind::SystemEnum, "{name}");
            assert_eq!(served(symbol.context), available, "{name}, {environment}");
            let ty = data.get_type(name).unwrap_or_else(|| panic!("{name} is a built-in type"));
            assert_eq!(served(ty.context), available, "{name}, {environment}: the type record");
            checked += 1;
        }
    }
    assert_eq!(checked, 105);
}

/// The curated corrections and attestations of `platform_overlays.json` are
/// authored against the built-in facts, and a typo in either would leave them
/// silently unapplied — the overlay skips a target its corpus does not have.
/// Every fact here is therefore asserted against the built-in corpus: the
/// targets exist, and the values the entries name are the ones that come out.
#[test]
fn the_curated_overlays_reach_the_built_in_facts() {
    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap();
    let data = PlatformData::from_help(help);

    // The range value is writable depending on the state of the cell: the platform
    // refuses the write until `СодержитЗначение` is set, and accepts it at once for a
    // cell that already holds a value. No static flag fits both, so no correction
    // marks it read-only and the record keeps the extracted `is_readonly: false`.
    let value = data
        .get_property("SpreadsheetDocumentRange", "Значение")
        .expect("the range value must exist in the built-in facts");
    assert_eq!(value.id, 12229);
    assert!(!value.is_readonly, "ОбластьЯчеекТабличногоДокумента.Значение must stay writable");
    assert_eq!(
        data.get_property("ОбластьЯчеекТабличногоДокумента", "Value").map(|p| p.id),
        Some(12229)
    );

    // The neighbours and the identically named property of the drawing keep their
    // extracted flags too.
    assert!(!data.get_property("SpreadsheetDocumentRange", "Текст").unwrap().is_readonly);
    assert!(
        !data.get_property("SpreadsheetDocumentDrawing", "Значение").unwrap().is_readonly,
        "the drawing's Значение is writable as extracted"
    );

    // The attested surfaces, under both spellings of their names.
    for name in [RANGE_TYPE, RANGE_EN] {
        assert!(
            surfaces_of(&data, name) == BOTH,
            "{name} is attested and the built-in facts are of the attested release"
        );
    }
    for name in ["ОбъектМетаданных: Реквизит", "MetadataObject: Attribute"]
    {
        assert!(surfaces_of(&data, name) == BOTH, "{name} is attested");
    }
    for name in ["ЗаписьJSON", "JSONWriter", "ТаблицаЗначений", "ValueTable"] {
        assert!(surfaces_of(&data, name) == BOTH, "{name} is attested");
    }
    for name in [
        "Массив",
        "Array",
        "Соответствие",
        "Map",
        "СписокЗначений",
        "ValueList",
        "ТекстовыйДокумент",
        "TextDocument",
        "ДеревоЗначений",
        "ValueTree",
        "Запрос",
        "Query",
        "СообщениеПользователю",
        "UserMessage",
    ] {
        assert!(surfaces_of(&data, name) == BOTH, "{name} is attested");
    }
    // A structure's keys ARE its properties, so only its methods are attested.
    for name in ["Структура", "Structure"] {
        assert!(
            surfaces_of(&data, name) == METHODS_ONLY,
            "{name} is attested for its methods and not for its properties"
        );
    }
    for name in ["Цвет", "Color"] {
        assert!(surfaces_of(&data, name) == BOTH, "{name} is attested");
    }
    // A qualifier's method surface is deliberately unattested: only its properties are.
    for name in [
        "КвалификаторыЧисла",
        "NumberQualifiers",
        "КвалификаторыСтроки",
        "StringQualifiers",
        "КвалификаторыДаты",
        "DateQualifiers",
    ] {
        assert!(
            surfaces_of(&data, name) == FIELDS_ONLY,
            "{name} is attested for its properties and not for its methods"
        );
    }
    for name in ["ОписаниеТипов", "TypeDescription", "ТабличныйДокумент", "SpreadsheetDocument"]
    {
        assert!(surfaces_of(&data, name) == BOTH, "{name} is attested");
    }
    // A callback description has no methods, so only its properties are attested.
    for name in ["ОписаниеОповещения", "CallbackDescription"] {
        assert!(
            surfaces_of(&data, name) == FIELDS_ONLY,
            "{name} is attested for its properties and not for its methods"
        );
    }
    // A value storage has no properties, so only its method is attested.
    for name in ["ХранилищеЗначения", "ValueStorage"] {
        assert!(
            surfaces_of(&data, name) == METHODS_ONLY,
            "{name} is attested for its methods and not for its properties"
        );
    }
    // An ordinary-form table box is widened by its per-owner table box extensions,
    // so only its own method surface is attested.
    for name in ["ТабличноеПоле", "TableBox"] {
        assert!(
            surfaces_of(&data, name) == METHODS_ONLY,
            "{name} is attested for its methods and not for its properties"
        );
    }
    assert_eq!(data.get_type_methods("TypeDescription").len(), 3);
    assert_eq!(data.get_type_properties("TypeDescription").len(), 4);
    assert!(data.get_type_methods("CallbackDescription").is_empty());
    assert_eq!(data.get_type_properties("CallbackDescription").len(), 5);
    assert_eq!(data.get_type_methods("ValueStorage").len(), 1);
    assert!(data.get_type_properties("ValueStorage").is_empty());
    assert_eq!(data.get_type_methods("SpreadsheetDocument").len(), 45);
    assert_eq!(data.get_type_properties("SpreadsheetDocument").len(), 63);
    // Ten more types attested from the cross-build oracle: both surfaces, or the one that has members.
    for name in [
        "МенеджерВременныхТаблиц",
        "TempTablesManager",
        "Файл",
        "File",
        "Шрифт",
        "Font",
        "ДиалогВыбораФайла",
        "FileDialog",
        "ЧтениеXML",
        "XMLReader",
        "ЗаписьXML",
        "XMLWriter",
        "Картинка",
        "Picture",
        "НастройкаПериода",
        "PeriodSettings",
    ] {
        assert!(surfaces_of(&data, name) == BOTH, "{name} is attested");
    }
    // Keys of a fixed structure are properties, and the other two have no properties at all.
    for name in [
        "БлокировкаДанных",
        "DataLock",
        "ФиксированныйМассив",
        "FixedArray",
        "ФиксированнаяСтруктура",
        "FixedStructure",
        "ДвоичныеДанные",
        "BinaryData",
        "ФиксированноеСоответствие",
        "FixedMap",
        "КомпоновщикМакетаКомпоновкиДанных",
        "DataCompositionTemplateComposer",
        "ПроцессорКомпоновкиДанных",
        "DataCompositionProcessor",
        "КомпоновщикНастроекКомпоновкиДанных",
        "DataCompositionSettingsComposer",
    ] {
        assert!(
            surfaces_of(&data, name) == METHODS_ONLY,
            "{name} is attested for its methods and not for its properties"
        );
    }
    for name in [
        "Линия",
        "Line",
        "Граница",
        "Boundary",
        "СистемнаяИнформация",
        "SystemInfo",
        "СтандартныйПериод",
        "StandardPeriod",
        "РеквизитФормы",
        "FormAttribute",
    ] {
        assert!(
            surfaces_of(&data, name) == FIELDS_ONLY,
            "{name} is attested for its properties and not for its methods"
        );
    }
    // `ChoiceParameter` is spelled the same as the XDTO alias of `DataCompositionChoiceParameter`, so the English
    // name is ambiguous and the verdict refuses it; the Russian name, which code uses, is attested.
    assert!(surfaces_of(&data, "ПараметрВыбора") == FIELDS_ONLY, "ПараметрВыбора is attested");
    assert!(data.is_ambiguous_type_name("ChoiceParameter"));
    assert!(surfaces_of(&data, "ChoiceParameter") == NEITHER);
    for (name, methods, properties) in [
        ("TempTablesManager", 1, 1),
        ("File", 42, 5),
        ("DataLock", 4, 0),
        ("Line", 0, 3),
        ("FixedArray", 4, 0),
        ("FixedStructure", 2, 0),
        ("Boundary", 0, 2),
        ("Font", 1, 8),
        ("ChoiceParameter", 0, 2),
        ("BinaryData", 5, 0),
        ("FileDialog", 3, 13),
        ("XMLReader", 20, 24),
        ("FixedMap", 2, 0),
        ("DataCompositionTemplateComposer", 1, 0),
        ("XMLWriter", 20, 3),
        ("DataCompositionProcessor", 3, 0),
        ("Picture", 13, 2),
        ("PeriodSettings", 4, 11),
        ("SystemInfo", 0, 8),
        ("DataCompositionSettingsComposer", 8, 3),
        ("StandardPeriod", 0, 3),
        ("FormAttribute", 0, 5),
    ] {
        assert_eq!(data.get_type_methods(name).len(), methods, "{name} methods");
        assert_eq!(data.get_type_properties(name).len(), properties, "{name} properties");
    }
    // The collections that address their elements by name are attested for the
    // methods alone: an element name is answered as a property, so the property
    // surface stays open.
    for name in [
        "SpreadsheetDocumentDrawingCollection",
        "КоллекцияРисунковТабличногоДокумента",
        "StandardAttributeDescriptions",
        "ОписанияСтандартныхРеквизитов",
    ] {
        assert!(
            surfaces_of(&data, name) == METHODS_ONLY,
            "{name} is attested for its methods and not for its properties"
        );
    }
    assert_eq!(data.get_type_methods("SpreadsheetDocumentDrawingCollection").len(), 6);
    assert!(data.get_type_properties("SpreadsheetDocumentDrawingCollection").is_empty());
    assert_eq!(data.get_type_methods("StandardAttributeDescriptions").len(), 1);
    assert!(data.get_type_properties("StandardAttributeDescriptions").is_empty());
    // ...and the types nobody attested stay open, however complete they look.
    assert!(surfaces_of(&data, "ЧтениеJSON") == NEITHER);
    assert!(surfaces_of(&data, "JSONReader") == NEITHER);
    assert!(surfaces_of(&data, "ЗаписьJSONНеТакой") == NEITHER);

    // The members the attestation covers are the ones the positive tests call
    // absent: were the corpus to gain them, those tests would have to change.
    assert_eq!(
        data.get_type_methods("JSONWriter").len(),
        11,
        "the attested surface is the 8.3 one"
    );
    assert_eq!(data.get_type_properties("SpreadsheetDocumentRange").len(), 65);
    assert!(data.get_property("SpreadsheetDocumentRange", "ТекущаяОбласть").is_none());
    assert!(data.get_method("JSONWriter", "ЗаписатьНачалоТаблицы").is_none());
    assert_eq!(data.get_type_methods("Array").len(), 9);
    assert_eq!(data.get_type_methods("Structure").len(), 5);
    assert!(data.get_type_properties("Structure").is_empty());
    assert_eq!(data.get_type_methods("ValueTable").len(), 19);
    assert_eq!(data.get_type_properties("ValueTable").len(), 2);
    assert!(data.get_method("ТаблицаЗначений", "Прочитать").is_none());

    // Methods whose record carries `Число` in the EDT model and no result in the help.
    for (id, english, russian, method) in [
        (932, "ClientApplicationWindows", "ОкнаКлиентскогоПриложения", "Количество"),
        (5491, "QuerySchemaOperators", "ОператорыСхемыЗапроса", "Индекс"),
        (2096, "DataSourceDescriptionColumns", "КолонкиОписанияИсточникаДанных", "Индекс"),
        (1141, "ConditionalAppearance", "УсловноеОформление", "Индекс"),
        (141, "AdditionalIndexes", "ДополнительныеИндексы", "Количество"),
    ] {
        for type_name in [english, russian] {
            let found = data
                .get_method(type_name, method)
                .unwrap_or_else(|| panic!("{type_name}.{method} must resolve"));
            assert_eq!(found.id, id, "{type_name}.{method}");
            assert_eq!(found.return_type.as_deref(), Some("Число"), "{type_name}.{method}");
        }
    }
    // Control: UserWorkFavorites.Количество still has no declared return type.
    let favorites = data.get_method("UserWorkFavorites", "Количество").expect("the control exists");
    assert_eq!(favorites.id, 6403);
    assert_eq!(favorites.return_type, None);
}

/// The curated return-type correction reaches the built-in facts under both
/// spellings of its target, keeps the record's identity, and leaves the
/// neighbouring factory methods as extracted.
#[test]
fn the_curated_return_type_correction_reaches_the_built_in_facts() {
    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap();
    let data = PlatformData::from_help(help);

    let create = data
        .get_method("ФабрикаXDTO", "Создать")
        .expect("the correction's target must exist in the built-in facts");
    assert_eq!(create.id, 6594);
    assert_eq!(create.return_type.as_deref(), Some("ОбъектXDTO, ЗначениеXDTO"));
    assert_eq!(data.get_method("XDTOFactory", "Create").map(|m| m.id), Some(6594));

    assert_eq!(
        data.get_method("XDTOFactory", "ПрочитатьJSON").and_then(|m| m.return_type.as_deref()),
        Some("ОбъектXDTO"),
        "only the named method moved"
    );
}

/// Lowercased alphanumeric words of a type name: `Form extension for a HTML document
/// field` is five words, `ConfigurationExtension` is one.
fn name_words(name: &str) -> Vec<String> {
    name.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

fn normalized(name: &str) -> String {
    name.to_lowercase().chars().filter(|c| !c.is_whitespace()).collect()
}

/// The data-composition family is extended by a configuration in the same way, but it has
/// 257 types and no extension type points at them one by one, so it is carried by name. The
/// corpus spells it both with and without a space (`DataComposition…`, `…КомпоновкиДанных`),
/// so the comparison drops whitespace on both sides.
fn is_data_composition_type(ty: &bsl_platform::PlatformType) -> bool {
    [ty.name.as_str(), ty.english_name.as_str()].iter().any(|alias| {
        let folded = normalized(alias);
        folded.contains("datacomposition") || folded.contains("компоновкаданных")
    })
}

/// Whether the extract can call the property surface of `ty` complete: an extension type
/// is a surface a configuration widens, the data-composition family is extended by a
/// configuration, and a listed target ([`bsl_platform::FORM_EXTENSION_TARGETS`]) is the
/// type an extension family widens. None of those may be attested for properties.
fn properties_stay_open(ty: &bsl_platform::PlatformType) -> bool {
    ty.is_extension_type() || is_data_composition_type(ty) || ty.is_extension_target()
}

/// The corpus type an attested name denotes: the single type in `facts` of exactly
/// that name (`name` or `english_name`), or, failing any exact match, the single type
/// whose name has it before the first dot (the object kinds the corpus spells with a
/// placeholder suffix, `СправочникОбъект.<Имя справочника>`). Matching against `facts`
/// directly (rather than `data.get_type`, which also indexes `xdto_name` and homonyms)
/// mirrors the overlay resolver's uniqueness rules.
fn attested_type_in_facts<'a>(
    data: &'a PlatformData,
    facts: &Value,
    name: &str,
) -> Option<&'a bsl_platform::PlatformType> {
    let types = facts["types"].as_array().expect("types");
    let wanted = name.to_lowercase();
    let exact: Vec<&Value> = types
        .iter()
        .filter(|ty| {
            ["name", "english_name"]
                .iter()
                .any(|field| ty[*field].as_str().is_some_and(|raw| raw.to_lowercase() == wanted))
        })
        .collect();
    if !exact.is_empty() {
        return match exact.as_slice() {
            [only] => data.get_type(only["english_name"].as_str()?),
            _ => None,
        };
    }
    let matches: Vec<&Value> = types
        .iter()
        .filter(|ty| {
            ["name", "english_name"].iter().any(|field| {
                ty[*field]
                    .as_str()
                    .and_then(|full| full.split_once('.'))
                    .is_some_and(|(head, _)| !head.is_empty() && head.to_lowercase() == wanted)
            })
        })
        .collect();
    match matches.as_slice() {
        [only] => data.get_type(only["english_name"].as_str()?),
        _ => None,
    }
}

#[test]
fn an_attested_name_that_is_no_corpus_type_is_still_rejected() {
    // The control of the relaxed "must exist" check: a made-up name is neither a type by
    // exact name nor the single-prefix of one, and a prefix shared by two types in the
    // facts is rejected as ambiguous rather than picking one (in both RU and EN).
    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap();
    let data = PlatformData::from_help(help);
    let facts: Value = serde_json::from_str(FACTS).expect("facts JSON");
    assert!(
        attested_type_in_facts(&data, &facts, "СправочникОбъект").is_some(),
        "the single-prefix rule resolves"
    );
    assert!(
        attested_type_in_facts(&data, &facts, "CatalogObject").is_some(),
        "the English single-prefix rule resolves"
    );
    assert!(attested_type_in_facts(&data, &facts, "ВыдуманныйТипОбъект").is_none());
    assert!(attested_type_in_facts(&data, &facts, "ВнешнийИсточникДанных").is_none());

    let ambiguous_facts = serde_json::json!({
        "types": [
            {"name": "СправочникОбъект.<Имя справочника>", "english_name": "CatalogObject.<Catalog name>"},
            {"name": "СправочникОбъект.<Другой справочник>", "english_name": "CatalogObject.<Other catalog>"}
        ]
    });
    for name in ["СправочникОбъект", "CatalogObject"] {
        assert!(
            attested_type_in_facts(&data, &ambiguous_facts, name).is_none(),
            "a prefix heading two types must be rejected as ambiguous: {name}"
        );
    }
}

#[test]
fn the_object_kinds_are_attested_for_both_surfaces() {
    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap();
    let data = PlatformData::from_help(help);
    for kind in [
        "СправочникОбъект",
        "ДокументОбъект",
        "ПланВидовХарактеристикОбъект",
        "ПланСчетовОбъект",
        "ПланВидовРасчетаОбъект",
        "ПланОбменаОбъект",
        "БизнесПроцессОбъект",
        "ЗадачаОбъект",
    ] {
        // The extract's method records carry the truncated placeholder in `name`, but the
        // loader restores the real name from the documentation syntax before indexing, so
        // the method surface is a complete list and is attested with the properties.
        assert_eq!(surfaces_of(&data, kind), BOTH, "{kind}");
    }
    // The checker's receiver gate asks for the English kind name, not the Russian one.
    for kind in ["CatalogObject", "DocumentObject", "BusinessProcessObject", "TaskObject"] {
        assert_eq!(surfaces_of(&data, kind), BOTH, "{kind}");
    }
    for kind in [
        "ОбработкаОбъект",
        "ОтчетОбъект",
        "DataProcessorObject",
        "ReportObject",
        "ВнешняяОбработка",
        "ExternalDataProcessor",
        "ВнешнийОтчет",
        "ExternalReport",
        "КонстантаМенеджерЗначения",
        "ConstantValueManager",
        "РегистрСведенийНаборЗаписей",
        "InformationRegisterRecordSet",
        "РегистрНакопленияНаборЗаписей",
        "AccumulationRegisterRecordSet",
        "РегистрБухгалтерииНаборЗаписей",
        "AccountingRegisterRecordSet",
        "РегистрРасчетаНаборЗаписей",
        "CalculationRegisterRecordSet",
    ] {
        assert_eq!(surfaces_of(&data, kind), BOTH, "{kind}");
    }
    for manager in [
        "ДокументМенеджер",
        "DocumentManager",
        "СправочникМенеджер",
        "CatalogManager",
        "ОбработкаМенеджер",
        "DataProcessorManager",
        "ОтчетМенеджер",
        "ReportManager",
        "РегистрСведенийМенеджер",
        "InformationRegisterManager",
        "РегистрНакопленияМенеджер",
        "AccumulationRegisterManager",
        "РегистрБухгалтерииМенеджер",
        "AccountingRegisterManager",
        "РегистрРасчетаМенеджер",
        "CalculationRegisterManager",
        "ПланВидовХарактеристикМенеджер",
        "ChartOfCharacteristicTypesManager",
        "ПланСчетовМенеджер",
        "ChartOfAccountsManager",
        "ПланВидовРасчетаМенеджер",
        "ChartOfCalculationTypesManager",
        "ПланОбменаМенеджер",
        "ExchangePlanManager",
        "БизнесПроцессМенеджер",
        "BusinessProcessManager",
        "ЗадачаМенеджер",
        "TaskManager",
        "ПеречислениеМенеджер",
        "EnumManager",
        "КонстантаМенеджер",
        "ConstantManager",
    ] {
        assert_eq!(surfaces_of(&data, manager), METHODS_ONLY, "{manager}");
    }
}

/// The control the attestation above rests on: the method names it claims really resolve.
/// Before the loader restored them, every method record of these types carried the
/// truncated placeholder `<Имя`, and a lookup by a real name found nothing - which is why
/// the method surface was once left unattested.
#[test]
fn the_attested_object_kind_methods_resolve_under_their_real_names() {
    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap();
    let data = PlatformData::from_help(help);
    let _ = &data;
    for (prefix, method) in [
        ("CatalogObject", "Записать"),
        ("DocumentObject", "УстановитьНовыйНомер"),
        ("ChartOfCharacteristicTypesObject", "ПроверитьЗаполнение"),
        ("ChartOfAccountsObject", "ПолучитьПорядокКода"),
        ("ChartOfCalculationTypesObject", "Прочитать"),
        ("ExchangePlanObject", "УстановитьНовыйКод"),
        ("BusinessProcessObject", "Старт"),
        ("TaskObject", "ВыполнитьЗадачу"),
        ("DataProcessorObject", "ПолучитьМакет"),
        ("ReportObject", "СкомпоноватьРезультат"),
    ] {
        assert!(
            !bsl_platform::find_prefixed_methods(prefix, method).is_empty(),
            "{prefix}.{method} must resolve by its real name"
        );
    }
    // The negative half: a name no documented method of the kind carries stays unresolved,
    // so the lookup above is not answering yes to everything.
    assert!(bsl_platform::find_prefixed_methods("DataProcessorObject", "Записать").is_empty());
}

/// The curating rule of an attestation, held by a test rather than by prose in
/// `OVERLAYS.md`, and it is a rule about surfaces. A type whose extract had to
/// be patched has no surface the extract may call complete, so it is not
/// attested at all. A type that is extended at run time and a type that addresses
/// its elements by name keep their properties open; their own extracted methods
/// may still be attested (`["methods"]` only) for composite checks (such as an
/// implicit form receiver that unions the form with its extensions), while
/// standalone `PlatformObject` checks keep extension targets and extension types
/// open because extensions and form module exports add methods at run time.
///
/// "A configuration extends" is three things, none of them a substring guess at a
/// name. A type that IS an extension type (the corpus names it so, see
/// [`bsl_platform::PlatformType::is_extension_type`]) widens another type and has no complete surface of its own.
/// A type an extension type WIDENS is listed in [`bsl_platform::FORM_EXTENSION_TARGETS`]
/// with the family that widens it: a managed form gains properties from its
/// per-MDO extensions (`form_extension_property_names` in `crates/bsl-platform/src/db.rs`),
/// and the extract knows nothing of them. The data-composition family is the third and is
/// carried by name ([`is_data_composition_type`]). Neither a bare `form` in a name nor a
/// type no extension family names is extended: a form button is a type of its own that no
/// extension widens, so it may be attested for both surfaces.
///
/// The ceiling of this rule is the corpus: an extension no page describes would still slip
/// through, which is why [`bsl_platform::FORM_EXTENSION_TARGETS`] is a hand-kept list and not a
/// proof, and why the corpus numbers behind it are pinned by
/// [`the_form_extension_families_of_the_corpus_are_pinned`].
///
/// The name-addressed collections are a second ceiling of the same kind: the corpus
/// does not say that `КоллекцияРисунковТабличногоДокумента` answers
/// `Рисунки.<имя рисунка>` as a property, a live run does, so the names are kept here by
/// hand. Each entry carries the type's English canonical name.
#[test]
fn curated_attestations_stay_off_types_the_extract_cannot_complete() {
    const ELEMENTS_ADDRESSED_BY_NAME: &[&str] = &[
        "QueryResultSelection",
        "SpreadsheetDocumentDrawingCollection",
        "StandardAttributeDescriptions",
    ];

    let document: Value =
        serde_json::from_str(include_str!("../data/platform_overlays.json")).expect("overlay JSON");
    let entries = document["type_member_surface_attestations"]
        .as_array()
        .expect("the curated document carries the attestations");
    assert!(!entries.is_empty(), "the rule would be vacuous without curated attestations");

    let synthesized = bsl_platform::docs_gap_synthesized_member_types();
    assert!(
        !synthesized.is_empty(),
        "an empty synthesis list would let this check pass on any attestation"
    );

    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap();
    let data = PlatformData::from_help(help);
    let facts: Value = serde_json::from_str(FACTS).expect("facts JSON");
    for name in ELEMENTS_ADDRESSED_BY_NAME {
        assert!(
            data.get_type(name).is_some(),
            "{name} of the name-addressed list must exist in the built-in facts"
        );
    }
    for entry in entries {
        let name = entry["type"].as_str().expect("an attested type is named");
        let ty = attested_type_in_facts(&data, &facts, name)
            .unwrap_or_else(|| panic!("attested type {name} must exist in the built-in facts"));
        assert!(
            !synthesized.iter().any(|patched| *patched == ty.english_name.as_str()),
            "{name} is a type whose member list the docs-gap overlays synthesize: \
             its extract is patched, so it has no attested surface of either kind"
        );
        let surfaces: Option<Vec<&str>> = entry.get("verified_surface").map(|value| {
            value
                .as_array()
                .expect("verified_surface is a list")
                .iter()
                .map(|surface| surface.as_str().expect("a surface is named by a string"))
                .collect()
        });
        let addressed_by_name = ELEMENTS_ADDRESSED_BY_NAME.contains(&ty.english_name.as_str());
        if properties_stay_open(ty) || addressed_by_name {
            assert_eq!(
                surfaces.as_deref(),
                Some(&["methods"][..]),
                "{name} is extended by a configuration or addresses its elements by name, so \
                 its properties are open: it may be attested for [\"methods\"] only"
            );
        }
    }
}

/// The ordinary-form family of the thick client: `Форма` and the 31 `<owner> form
/// extension` types a main attribute mixes into it. The family is attested for its
/// methods alone, and the counts are part of the claim: each entry binds its
/// attestation to the served member set (`members`), so a built-in corpus whose
/// member list for one of these types moved would drop that attestation and leave
/// the type open — which is what this test would then report as `NEITHER`.
#[test]
fn the_ordinary_form_family_is_attested_for_its_methods_only() {
    /// Each row: the English canonical name, the Russian one, and the member counts
    /// of the built-in facts the attestation of that type is bound to.
    const ORDINARY_FORM_FAMILY: &[(&str, &str, usize, usize)] = &[
        ("Form", "Форма", 20, 37),
        ("Catalog item form extension", "Расширение формы элемента справочника", 1, 4),
        ("Catalog list form extension", "Расширение формы списка справочника", 0, 4),
        ("Enumeration list form extension", "Расширение формы списка перечисления", 0, 1),
        ("Constant form extension", "Расширение формы констант", 1, 0),
        ("Data processor form extension", "Расширение формы обработки", 0, 1),
        ("Document form extension", "Расширение формы документа", 1, 6),
        ("Document list form extension", "Расширение формы списка документов", 0, 1),
        ("Document journal form extension", "Расширение формы журнала документов", 0, 1),
        (
            "Information register record form extension",
            "Расширение формы записи регистра сведений",
            1,
            1,
        ),
        (
            "Information register record list form extension",
            "Расширение формы списка записей регистра сведений",
            0,
            3,
        ),
        (
            "Information register record set form extension",
            "Расширение формы набора записей регистра сведений",
            1,
            0,
        ),
        ("Filter criterion form extension", "Расширение формы критерия отбора", 0, 1),
        (
            "Accumulation register record list form extension",
            "Расширение формы списка записей регистра накопления",
            0,
            2,
        ),
        (
            "Accumulation register record set form extension",
            "Расширение формы набора записей регистра накопления",
            1,
            0,
        ),
        ("Report form extension", "Расширение формы отчета", 0, 3),
        (
            "Characteristic type item form extension",
            "Расширение формы элемента вида характеристик",
            1,
            4,
        ),
        (
            "Characteristic type list form extension",
            "Расширение формы списка видов характеристик",
            0,
            2,
        ),
        ("Chart of accounts item form extension", "Расширение формы элемента плана счетов", 1, 2),
        ("Chart of accounts list form extension", "Расширение формы списка плана счетов", 0, 1),
        (
            "Accounting register record list form extension",
            "Расширение формы списка записей регистра бухгалтерии",
            0,
            2,
        ),
        (
            "Accounting register record set form extension",
            "Расширение формы набора записей регистра бухгалтерии",
            2,
            0,
        ),
        ("Calculation type form extension", "Расширение формы вида расчета", 1, 2),
        ("Calculation type list form extension", "Расширение формы списка видов расчета", 0, 1),
        (
            "Calculation register record list form extension",
            "Расширение формы списка записей регистра расчета",
            0,
            2,
        ),
        (
            "Calculation register record set form extension",
            "Расширение формы набора записей регистра расчета",
            1,
            0,
        ),
        ("Node form extension", "Расширение формы узла", 1, 2),
        ("Node list form extension", "Расширение формы списка узлов", 0, 1),
        ("Business process list form extension", "Расширение формы списка бизнес-процессов", 0, 1),
        ("Business process object form extension", "Расширение формы объекта бизнес-процесс", 1, 3),
        ("Task form extension", "Расширение формы задачи", 1, 3),
        ("Task list form extension", "Расширение формы списка задач", 0, 1),
    ];

    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap();
    let data = PlatformData::from_help(help);
    assert_eq!(ORDINARY_FORM_FAMILY.len(), 32, "the form itself and its 31 extensions");

    for (english, russian, methods, properties) in ORDINARY_FORM_FAMILY {
        assert_eq!(
            surfaces_of(&data, russian),
            METHODS_ONLY,
            "{russian} is attested for its methods, and its properties stay open"
        );
        // The English spelling answers for every type of the family but the form
        // itself: `Form` is also the XDTO name of `ФормаXML` / `XMLForm`, so the
        // loader holds it as an ambiguous key and refuses the lookup. That costs
        // nothing — an ordinary form module names its receiver `Форма` — and it is
        // the cautious direction, so it is pinned rather than worked around.
        let english_surfaces = if *english == "Form" { NEITHER } else { METHODS_ONLY };
        assert_eq!(
            surfaces_of(&data, english),
            english_surfaces,
            "{english} answers for the attested methods unless its spelling is ambiguous"
        );
        assert!(data.is_ambiguous_type_name(english) == (*english == "Form"));
        assert_eq!(
            data.get_type_methods(english).len(),
            *methods,
            "{english} carries the attested method count"
        );
        assert_eq!(
            data.get_type_properties(english).len(),
            *properties,
            "{english} carries the attested property count"
        );
    }

    // The managed form and all 13 of its main-attribute extensions are attested for
    // their methods only: their properties stay open per `properties_stay_open`.
    for name in [
        "ClientApplicationForm",
        "ФормаКлиентскогоПриложения",
        "Расширение формы клиентского приложения для справочника",
        "Расширение формы клиентского приложения для документа",
        "Client application form extension for documents",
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
    ] {
        assert_eq!(
            surfaces_of(&data, name),
            METHODS_ONLY,
            "{name} is attested for its methods only"
        );
    }
}
/// The extension rules are only worth their names if they catch the corpus spellings and
/// leave the types they must not touch alone. They are exercised on the corpus's own names,
/// not on invented ones, and the controls are types that are NOT extended.
#[test]
fn the_extension_rules_catch_the_corpus_spellings() {
    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap();
    let data = PlatformData::from_help(help);

    // The data-composition family is the biggest extended one, and its names are written
    // without a space.
    let composition = data.all_types().iter().filter(|ty| is_data_composition_type(ty)).count();
    assert!(
        composition > 250,
        "the corpus names a whole data-composition family, found {composition}"
    );

    for name in [
        "DataCompositionSettings",
        "НастройкиКомпоновкиДанных",
        "Расширение табличного поля отбора",
        "Filter table box extension",
        "Client application form extension for documents",
        "Form field extension for a text box",
        "Form group extension for a command bar",
        "Form extension for a HTML document field",
    ] {
        let ty = data.get_type(name).unwrap_or_else(|| {
            panic!("{name} must exist in the built-in facts for this check to mean anything")
        });
        assert!(
            properties_stay_open(ty),
            "{name} must be recognized as a type a configuration extends"
        );
    }

    // Every listed target is a type of the corpus and is named by its English canonical
    // spelling, so a Russian spelling or a typo cannot silently stop matching.
    for (target, family) in bsl_platform::FORM_EXTENSION_TARGETS {
        let ty = data
            .get_type(target)
            .unwrap_or_else(|| panic!("target {target} must exist in the built-in facts"));
        assert_eq!(ty.english_name.as_str(), *target, "{target} is not the canonical spelling");
        assert!(properties_stay_open(ty), "{target} must stay open for properties");
        assert!(!family.is_empty(), "{target} names the family that widens it");
    }
    let mut seen = std::collections::HashSet::new();
    assert!(
        bsl_platform::FORM_EXTENSION_TARGETS
            .iter()
            .all(|(target, _)| seen.insert(target.to_lowercase())),
        "a target is listed once"
    );

    // The controls: a type that merely has `form` in its name, a type no extension family
    // widens and a type that has `extension` only inside a longer word are not extended.
    for name in
        ["FormButton", "JSONWriter", "ConfigurationExtension", "ConfigurationExtensionsManager"]
    {
        let ty = data.get_type(name).unwrap_or_else(|| panic!("{name} must exist"));
        assert!(
            !properties_stay_open(ty),
            "{name} is not extended by a configuration and must stay attestable"
        );
    }
}

/// The numbers the form-button attestation rests on, pinned so that a corpus that grows a
/// button extension (or a field extension) breaks this test instead of silently widening
/// what the attestation claims. `Form extension for a … field` is the family that widens a
/// single element, so it is counted on its own.
#[test]
fn the_form_extension_families_of_the_corpus_are_pinned() {
    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap();
    let data = PlatformData::from_help(help);
    let spaced = |ty: &bsl_platform::PlatformType| {
        ty.english_name.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let has_properties = |ty: &bsl_platform::PlatformType| {
        data.all_properties().iter().any(|prop| prop.type_name == ty.english_name)
    };

    let form_extensions: Vec<_> =
        data.all_types().iter().filter(|ty| spaced(ty).contains("form extension")).collect();
    assert_eq!(form_extensions.len(), 47, "`form extension` types of the corpus");
    assert_eq!(
        form_extensions.iter().filter(|ty| has_properties(ty)).count(),
        37,
        "`form extension` types that carry properties"
    );
    let field_family: Vec<_> = form_extensions
        .iter()
        .filter(|ty| {
            spaced(ty).starts_with("form extension for a ") && spaced(ty).ends_with(" field")
        })
        .map(|ty| ty.english_name.as_str())
        .collect();
    assert_eq!(
        field_family,
        [
            "Form extension for a HTML document field",
            "Form extension for a PDF document field",
            "Form extension for a Representable document field",
        ],
        "the `Form extension for a … field` family"
    );

    // No extension type of the corpus is a form button's: the only extension types that
    // mention a button belong to a radio button field and to a button group.
    let mut button_extensions: Vec<_> = data
        .all_types()
        .iter()
        .filter(|ty| ty.is_extension_type())
        .filter(|ty| name_words(&ty.english_name).iter().any(|word| word == "button"))
        .map(|ty| ty.english_name.as_str())
        .collect();
    button_extensions.sort_unstable();
    assert_eq!(
        button_extensions,
        [
            "Form field extension for a radio button field",
            "Form group extension for a button group",
            "Tested form field extension for a radio button field",
        ],
        "an extension type that names a form button would widen the attested surface"
    );
}

/// Every read-only correction must hit exactly one property of the built-in facts
/// whose extracted flag it changes: a correction of an absent property is skipped
/// at load time (older corpora lack newer properties), so a misspelt or stale entry
/// would otherwise go unnoticed, and an entry restating the extracted flag would
/// correct nothing - unless it is there for the help of an installed platform, which
/// [`READONLY_MARKS_WRONG_IN_THE_HELP_ONLY`] says by name.
#[test]
fn every_readonly_correction_changes_a_built_in_property_or_is_listed_for_the_help() {
    let overlays: Value =
        serde_json::from_str(include_str!("../data/platform_overlays.json")).unwrap();
    let facts: Value = serde_json::from_str(FACTS).unwrap();
    let properties = facts["properties"].as_array().unwrap();
    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap();
    let data = PlatformData::from_help(help);
    let corrections: Vec<&Value> = overlays["type_property_corrections"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|correction| correction.get("is_readonly").is_some())
        .collect();
    assert!(corrections.iter().any(|correction| correction["is_readonly"] == false));
    for correction in corrections {
        let type_name = correction["type"].as_str().unwrap();
        let property_name = correction["name"].as_str().unwrap();
        let corrected = correction["is_readonly"].as_bool().unwrap();
        let canonical_type = data
            .get_type(type_name)
            .unwrap_or_else(|| panic!("{type_name} is a built-in type"))
            .english_name
            .clone();
        let extracted: Vec<&Value> = properties
            .iter()
            .filter(|prop| {
                prop["type_name"] == canonical_type.as_str()
                    && (prop["name"] == property_name || prop["english_name"] == property_name)
            })
            .collect();
        assert_eq!(extracted.len(), 1, "{type_name}.{property_name}: one extracted property");
        let help_only = READONLY_MARKS_WRONG_IN_THE_HELP_ONLY.contains(&(type_name, property_name));
        assert_eq!(
            extracted[0]["is_readonly"].as_bool().unwrap_or(false),
            if help_only { corrected } else { !corrected },
            "{type_name}.{property_name}: the entry corrects the built-in flag, or is listed as needed by the help only"
        );
        for name in [&extracted[0]["name"], &extracted[0]["english_name"]] {
            let name = name.as_str().unwrap();
            let served = data
                .get_property(&canonical_type, name)
                .unwrap_or_else(|| panic!("{canonical_type}.{name} is served"));
            assert_eq!(served.is_readonly, corrected, "{canonical_type}.{name}");
        }
    }
}

/// Every method parameter override must name one method of the built-in facts: an
/// override of an absent type is skipped at load time (older corpora lack newer
/// types), so a misspelt or stale entry would otherwise go unnoticed.
#[test]
fn every_method_parameter_override_names_a_built_in_method() {
    let overlays: Value =
        serde_json::from_str(include_str!("../data/platform_overlays.json")).unwrap();
    let facts: Value = serde_json::from_str(FACTS).unwrap();
    let methods = facts["methods"].as_array().unwrap();
    for entry in overlays["method_parameter_overrides"].as_array().unwrap() {
        let named = methods
            .iter()
            .filter(|method| {
                method["type_name"] == entry["canonical_type"]
                    && method["name"] == entry["russian_name"]
                    && method["english_name"] == entry["english_name"]
            })
            .count();
        assert_eq!(named, 1, "{}.{}", entry["canonical_type"], entry["english_name"]);
    }
}

/// Names a parameter may state that the extract does not list as types: the
/// analyzer knows them itself.
const TYPES_OUTSIDE_THE_EXTRACT: &[&str] = &["ЛюбаяСсылка"];

/// The entries of `replacement_type_list` that name no type of `facts`, each with
/// the correction it stands in. A `Семейство: *` entry is resolved at load time.
fn unknown_replacement_types(facts: &Value, overlays: &Value) -> Vec<String> {
    let known: std::collections::HashSet<&str> = facts["types"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|ty| [&ty["name"], &ty["english_name"]])
        .filter_map(Value::as_str)
        .chain(TYPES_OUTSIDE_THE_EXTRACT.iter().copied())
        .collect();
    let mut unknown = Vec::new();
    for section in ["method_parameter_overrides", "global_function_parameter_overrides"] {
        for entry in overlays[section].as_array().unwrap() {
            let owner = entry["canonical_type"].as_str().unwrap_or("Global context");
            let method = entry["english_name"].as_str().unwrap();
            let index = &entry["parameter_index"];
            for name in entry["replacement_type_list"].as_array().into_iter().flatten() {
                let name = name.as_str().unwrap();
                if !name.ends_with(": *") && !known.contains(name) {
                    unknown.push(format!("{owner}.{method} parameter {index}: {name}"));
                }
            }
        }
    }
    unknown
}

/// A misspelt type name makes the analyzer skip the check of that parameter, or
/// compare arguments with a type that does not exist. Loading cannot refuse it: the
/// help of an older platform lacks the types added later, so the names are held to
/// the built-in facts here.
#[test]
fn every_replacement_type_is_a_built_in_type() {
    let facts: Value = serde_json::from_str(FACTS).unwrap();
    let overlays: Value =
        serde_json::from_str(include_str!("../data/platform_overlays.json")).unwrap();
    let unknown = unknown_replacement_types(&facts, &overlays);
    assert!(
        unknown.is_empty(),
        "replacement_type_list names no built-in type:\n{}",
        unknown.join("\n")
    );
}

#[test]
fn a_misspelt_replacement_type_is_reported_with_its_target() {
    let facts: Value = serde_json::from_str(FACTS).unwrap();
    let mut overlays: Value =
        serde_json::from_str(include_str!("../data/platform_overlays.json")).unwrap();
    for (section, owner, target) in [
        ("method_parameter_overrides", Some("DOMDocument"), "AppendChild"),
        ("global_function_parameter_overrides", None, "WriteLogEvent"),
    ] {
        let entry = overlays[section]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|entry| {
                entry["canonical_type"].as_str() == owner && entry["english_name"] == target
            })
            .unwrap();
        entry["parameter_index"] = 0.into();
        entry["replacement_type_list"] = serde_json::json!(["ЭлемнетHTML", "ЭлементHTML"]);
    }
    assert_eq!(
        unknown_replacement_types(&facts, &overlays),
        [
            "DOMDocument.AppendChild parameter 0: ЭлемнетHTML",
            "Global context.WriteLogEvent parameter 0: ЭлемнетHTML",
        ]
    );
}

/// The EDT model describes a build of 8.3.27 that does not have the two functions yet.
#[test]
fn the_unsafe_action_protection_functions_are_known() {
    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap();
    let data = PlatformData::from_help(help);

    for (russian, english, returns, parameters) in [
        (
            "ПолучитьОтключениеЗащитыОтОпасныхДействий",
            "GetUnsafeActionProtectionDisabled",
            Some("Булево"),
            0,
        ),
        (
            "УстановитьОтключениеЗащитыОтОпасныхДействий",
            "SetUnsafeActionProtectionDisabled",
            None,
            1,
        ),
    ] {
        let function = data.get_global_function(russian).unwrap();
        assert_eq!(function.english_name, english);
        assert_eq!(data.get_global_function(english).map(|found| found.id), Some(function.id));
        assert_eq!(function.return_type.as_deref(), returns);
        assert_eq!(function.parameters.len(), parameters);
        assert!(function.parameters.iter().all(|parameter| !parameter.is_optional));
        assert_eq!(function.min_version.as_deref(), Some("8.3.27"));
        let context = function.context.as_ref().unwrap();
        assert!(context.server && context.thick_client && context.external_connection);
        assert!(!context.thin_client && !context.web_client && !context.mobile_client);
    }
}

/// Every version correction must resolve to a record of the built-in facts that
/// is served with the date the entry names: a correction of an absent target is
/// skipped at load time, so a misspelt or stale entry would otherwise go unnoticed.
///
/// On the built-in 8.3.27 corpus the `ColumnEditMode` entry restates what the
/// extract already says (the type is dated 8.0 there), so this test proves that
/// the target resolves and that the served date is the entry's, not that the
/// correction fires: the firing is proved against a corpus that dates the type
/// 8.5.1 by `a_type_version_correction_redates_the_type_and_only_the_type` in
/// `overlays_tests.rs`.
#[test]
fn every_version_correction_resolves_to_a_built_in_record_served_with_its_date() {
    let overlays: Value =
        serde_json::from_str(include_str!("../data/platform_overlays.json")).unwrap();
    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap();
    let data = PlatformData::from_help(help);

    let type_corrections = overlays["type_version_corrections"].as_array().unwrap();
    assert!(!type_corrections.is_empty());
    for correction in type_corrections {
        let type_name = correction["type"].as_str().unwrap();
        let min_version = correction["min_version"].as_str().unwrap();
        let record =
            data.get_type(type_name).unwrap_or_else(|| panic!("{type_name} is a built-in type"));
        for name in [record.name.as_str(), record.english_name.as_str()] {
            assert_eq!(
                data.get_type(name).and_then(|ty| ty.min_version.as_deref()),
                Some(min_version),
                "{name}: the served date of the type"
            );
        }
    }

    let member_corrections = overlays["member_version_corrections"].as_array().unwrap();
    assert!(!member_corrections.is_empty());
    for correction in member_corrections {
        let type_name = correction["type"].as_str().unwrap();
        let member_name = correction["name"].as_str().unwrap();
        let min_version = correction["min_version"].as_str().unwrap();
        let canonical_type = data
            .get_type(type_name)
            .unwrap_or_else(|| panic!("{type_name} is a built-in type"))
            .english_name
            .clone();
        let property = data.get_property(&canonical_type, member_name);
        let method = data.get_method(&canonical_type, member_name);
        assert!(
            property.is_some() != method.is_some(),
            "{type_name}.{member_name}: the name must be exactly one of a property and a method"
        );
        let (russian, english) = match (property, method) {
            (Some(property), _) => (property.name.clone(), property.english_name.clone()),
            (_, Some(method)) => (method.name.clone(), method.english_name.clone()),
            (None, None) => unreachable!("asserted above"),
        };
        for owner in [&canonical_type, type_name] {
            for name in [&russian, &english] {
                let version = if property.is_some() {
                    data.get_property(owner, name).and_then(|p| p.min_version.clone())
                } else {
                    data.get_method(owner, name).and_then(|m| m.min_version.clone())
                };
                assert_eq!(
                    version.as_deref(),
                    Some(min_version),
                    "{owner}.{name}: the served date of the member"
                );
            }
        }
    }
}

/// The archives the facts are built from start at 8.3.8 and know `УправляемаяФорма` until
/// 8.3.14, so these dates come from the platform help.
#[test]
fn dates_the_archives_do_not_know_come_from_the_platform_help() {
    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap();
    let data = PlatformData::from_help(help);
    let type_date = |name: &str| data.get_type(name).unwrap().min_version.clone();
    let form_date =
        |name: &str| data.get_method("ClientApplicationForm", name).unwrap().min_version.clone();

    assert_eq!(type_date("Массив").as_deref(), Some("8.0"));
    assert_eq!(type_date("ФормаКлиентскогоПриложения").as_deref(), Some("8.2"));
    assert_eq!(form_date("Закрыть").as_deref(), Some("8.2"));
    assert_eq!(form_date("ПоказатьВыборИзСписка").as_deref(), Some("8.3.3"));
    let function = data.get_global_function("СтрНайти").unwrap();
    assert_eq!(function.min_version.as_deref(), Some("8.3.6"));

    // The control: the archives date what is really new, and nothing dates `Произвольный`.
    assert_eq!(type_date("ТокенДоступа").as_deref(), Some("8.3.21"));
    assert_eq!(form_date("ВыбратьИзСпискаАсинх").as_deref(), Some("8.3.18"));
    assert_eq!(type_date("Произвольный"), None);
}

/// The folded names of the functions the shipped passing attestation leaves out.
fn shipped_unverified_functions() -> std::collections::BTreeSet<String> {
    use stdx::case::CaseExt;
    let document: Value =
        serde_json::from_str(include_str!("../data/platform_overlays.json")).expect("overlay JSON");
    let attestations = document["parameter_passing_attestations"]
        .as_array()
        .expect("the curated document carries the passing attestation");
    assert_eq!(attestations.len(), 1, "the guards below are written for one global attestation");
    attestations[0]["unverified_functions"]
        .as_array()
        .expect("the attestation lists its unverified functions")
        .iter()
        .map(|name| name.as_str().expect("a function is named").fold_lower())
        .collect()
}

/// The exclusion list must be exactly the functions that carry call variants. The extract
/// flattens a function's variants into one parameter list and leaves the merged ones
/// undescribed, so a function that gains variants later must be added to the list, or the
/// attestation would start claiming "by value" for parameters nothing ever verified.
#[test]
fn the_unverified_functions_are_exactly_the_global_functions_with_call_variants() {
    use stdx::case::CaseExt;
    let facts: Value = serde_json::from_str(FACTS).expect("the built-in corpus is JSON");
    let with_variants: std::collections::BTreeSet<String> = facts["global_functions"]
        .as_array()
        .expect("global functions are an array")
        .iter()
        .filter(|function| {
            function["variants"].as_array().is_some_and(|variants| !variants.is_empty())
        })
        .map(|function| function["name"].as_str().expect("a function is named").fold_lower())
        .collect();
    let listed = shipped_unverified_functions();
    assert!(!listed.is_empty(), "the guard would be vacuous without listed functions");

    let missing: Vec<_> = with_variants.difference(&listed).collect();
    let superfluous: Vec<_> = listed.difference(&with_variants).collect();
    assert!(
        missing.is_empty() && superfluous.is_empty(),
        "the extract flattens a function's call variants into one parameter list and leaves the \
         merged ones undescribed, so every global function with variants must be listed in \
         unverified_functions, or the attestation would claim \"by value\" for parameters \
         nothing ever verified. With variants but not listed: {missing:?}; listed but without \
         variants: {superfluous:?}"
    );
}

/// The attestation's effect on the shipped corpus, computed from the data: outside the list
/// every parameter has a verdict, inside it none has.
#[test]
fn the_passing_attestation_covers_every_parameter_outside_its_exclusion_list() {
    use stdx::case::CaseExt;
    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap();
    let data = PlatformData::from_help(help);
    let listed = shipped_unverified_functions();

    let mut attested = 0;
    for function in data.all_global_functions() {
        let excluded = listed.contains(&function.name.fold_lower());
        for parameter in &function.parameters {
            if excluded {
                assert_eq!(
                    parameter.passing, None,
                    "{}: parameter {} of an unverified function must stay unknown",
                    function.name, parameter.name
                );
            } else {
                attested += 1;
                assert!(
                    parameter.passing.is_some(),
                    "{}: parameter {} has no passing verdict although the function is attested",
                    function.name,
                    parameter.name
                );
            }
        }
    }
    assert!(attested > 0, "the guard would be vacuous without attested parameters");
}

#[test]
fn curated_parameter_min_version_reaches_attach_add_in_and_its_variant() {
    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap();
    let data = PlatformData::from_help(help);
    let attach = data.get_global_function("AttachAddIn").expect("AttachAddIn in bundled facts");
    assert_eq!(attach.parameters[4].name, "ТипПодключения");
    assert_eq!(attach.parameters[4].min_version.as_deref(), Some("8.3.21"));
    assert_eq!(attach.variants[1].parameters[3].name, "ТипПодключения");
    assert_eq!(attach.variants[1].parameters[3].min_version.as_deref(), Some("8.3.21"));
}
