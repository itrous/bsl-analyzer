//! What a rule takes under `[diagnostics.parameters.<Code>]`.
//!
//! A rule declares its parameters in its `METADATA`, next to the code that reads them. The
//! declaration is what a project config is checked against, and a debug build refuses to read
//! a parameter that is not declared or is declared as something else.

use crate::{handlers, DiagnosticCode};

/// A parameter of a rule: its name in a project config and the values it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleParameter {
    pub name: &'static str,
    pub kind: ParameterKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParameterKind {
    Boolean,
    NonNegative,
    Text,
    TextList,
    /// A regular expression. One that does not compile is not applied.
    Pattern,
}

impl RuleParameter {
    pub const fn boolean(name: &'static str) -> Self {
        Self { name, kind: ParameterKind::Boolean }
    }

    pub const fn non_negative(name: &'static str) -> Self {
        Self { name, kind: ParameterKind::NonNegative }
    }

    pub const fn text(name: &'static str) -> Self {
        Self { name, kind: ParameterKind::Text }
    }

    pub const fn text_list(name: &'static str) -> Self {
        Self { name, kind: ParameterKind::TextList }
    }

    pub const fn pattern(name: &'static str) -> Self {
        Self { name, kind: ParameterKind::Pattern }
    }
}

/// The value as a limit or a count. The rules narrow it to types down to `i32`, so a number
/// that `i32` does not hold or one below zero is not taken.
pub(crate) fn count(value: &serde_json::Value) -> Option<i64> {
    value.as_i64().filter(|number| (0..=i64::from(i32::MAX)).contains(number))
}

impl ParameterKind {
    fn takes(self, value: &serde_json::Value) -> bool {
        match self {
            Self::Boolean => value.is_boolean(),
            Self::NonNegative => count(value).is_some(),
            Self::Text => value.is_string(),
            Self::TextList => {
                value.as_array().is_some_and(|items| items.iter().all(serde_json::Value::is_string))
            }
            Self::Pattern => value.as_str().is_some_and(|text| {
                crate::utils::regex_cache::compile_full_match_ci(text).is_some()
            }),
        }
    }

    /// What `value` should have been and what becomes of it.
    fn refusal(self, value: &serde_json::Value) -> &'static str {
        match self {
            Self::Boolean => {
                "expected true or false; the value is ignored and the parameter keeps its default"
            }
            Self::NonNegative => {
                "expected an integer from 0 to 2147483647; the value is ignored and the parameter \
                 keeps its default"
            }
            Self::Text => {
                "expected a string; the value is ignored and the parameter keeps its default"
            }
            Self::TextList if value.is_array() => {
                "expected an array of strings; the other items are ignored"
            }
            Self::TextList => {
                "expected an array of strings; the value is ignored and the parameter keeps its \
                 default"
            }
            Self::Pattern => {
                "expected a string with a valid regular expression; the value is ignored and the \
                 parameter keeps its default"
            }
        }
    }
}

/// The parameters of a rule; none for a code without metadata.
pub fn parameters_of(code: DiagnosticCode) -> &'static [RuleParameter] {
    handlers::get_metadata(code).map_or(&[], |metadata| metadata.parameters)
}

/// Why an entry of a rule's table does nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParameterProblem {
    /// The rule has no such parameter; the names it has follow.
    UnknownName(Vec<&'static str>),
    InvalidValue(&'static str),
}

/// The entries of the `[diagnostics.parameters.<Code>]` tables that a rule cannot apply, as
/// the rule's code, the key and the problem. Unknown codes are reported elsewhere, and so are
/// the values of `DeprecatedPlatformApi.exclude`, whose names are checked one by one.
pub(crate) fn parameter_problems(
    diagnostics: &serde_json::Value,
) -> Vec<(DiagnosticCode, &str, ParameterProblem)> {
    let mut problems = Vec::new();
    let tables = diagnostics.get("parameters").and_then(serde_json::Value::as_object);
    for (code, table) in tables.into_iter().flatten() {
        let (Ok(code), Some(table)) = (code.parse::<DiagnosticCode>(), table.as_object()) else {
            continue;
        };
        let declared = parameters_of(code);
        for (name, value) in table {
            let problem = match declared.iter().find(|parameter| parameter.name == name) {
                None => ParameterProblem::UnknownName(
                    declared.iter().map(|parameter| parameter.name).collect(),
                ),
                Some(parameter)
                    if !parameter.kind.takes(value)
                        && code != DiagnosticCode::DeprecatedPlatformApi =>
                {
                    ParameterProblem::InvalidValue(parameter.kind.refusal(value))
                }
                Some(_) => continue,
            };
            problems.push((code, name.as_str(), problem));
        }
    }
    problems
}

/// Refuses, in a debug build, to read a parameter the rule does not declare: a project that
/// sets it would be told that it does not exist.
#[track_caller]
pub(crate) fn assert_declared(code: DiagnosticCode, name: &str, kind: ParameterKind) {
    debug_assert!(
        parameters_of(code)
            .iter()
            .any(|parameter| parameter.name == name && parameter.kind == kind),
        "`{name}` is read as {kind:?}, and the METADATA of {code:?} does not declare it so"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;
    use std::path::Path;
    use strum::IntoEnumIterator;

    fn problems(parameters: serde_json::Value) -> Vec<(String, String, ParameterProblem)> {
        parameter_problems(&json!({ "parameters": parameters }))
            .into_iter()
            .map(|(code, name, problem)| (code.as_str().to_owned(), name.to_owned(), problem))
            .collect()
    }

    #[test]
    fn a_misspelt_parameter_is_reported_with_the_names_the_rule_has() {
        let found = problems(json!({ "MethodSize": { "maxMethodSise": 5 } }));
        assert_eq!(
            found,
            [(
                "MethodSize".to_owned(),
                "maxMethodSise".to_owned(),
                ParameterProblem::UnknownName(vec!["maxMethodSize"])
            )]
        );
        let found = problems(json!({ "SelfAssign": { "any": 5 } }));
        assert!(
            matches!(&found[..], [(_, _, ParameterProblem::UnknownName(names))] if names.is_empty())
        );
    }

    #[test]
    fn a_value_of_another_type_is_reported() {
        for (code, name, value) in [
            ("LineLength", "maxLineLength", json!("сто")),
            ("LineLength", "maxLineLength", json!(100.5)),
            ("LineLength", "maxLineLength", json!(-5)),
            ("LineLength", "maxLineLength", json!(2_147_483_648_u32)),
            ("LineLength", "maxLineLength", json!(u64::MAX)),
            ("LineLength", "checkMethodDescription", json!("true")),
            ("BadWords", "badWords", json!(["слово"])),
            ("ReservedParameterNames", "reservedWords", json!("слово")),
            ("ReservedParameterNames", "reservedWords", json!(["слово", 1])),
            ("UnusedLocalVariable", "excludeNames", json!(["Шаблон_.*"])),
            ("UnusedLocalVariable", "excludeNames", json!("Шаблон_(")),
            ("UnusedLocalVariable", "excludeNames", json!("a)b(c")),
            ("UnusedLocalVariable", "excludeNames", json!(r"Шаблон_\")),
        ] {
            let found = problems(json!({ code: { name: value } }));
            assert!(
                matches!(&found[..], [(_, _, ParameterProblem::InvalidValue(_))]),
                "{code}.{name} = {value}: {found:?}"
            );
        }
    }

    #[test]
    fn what_a_rule_takes_and_what_is_reported_elsewhere_is_silent() {
        let found = problems(json!({
            "LineLength": { "maxLineLength": 5, "checkMethodDescription": false },
            "NumberOfParams": { "maxParamsCount": 0 },
            "BadWords": { "badWords": "слово" },
            "ReservedParameterNames": { "reservedWords": ["слово"] },
            "UnusedLocalVariable": { "excludeNames": "^Шаблон_.*$" },
            "TooManyReturns": true,
            "MethodSize": 5,
            "LineLenght": { "maxLineLength": 5 },
            "DeprecatedPlatformApi": { "exclude": "не список" },
        }));
        assert_eq!(found, []);
    }

    #[test]
    fn no_rule_reads_a_number_its_type_does_not_hold() {
        for code in DiagnosticCode::iter() {
            for parameter in parameters_of(code) {
                if parameter.kind != ParameterKind::NonNegative {
                    continue;
                }
                for (number, expected) in [
                    (-5, None),
                    (0, Some(0)),
                    (2_147_483_647, Some(2_147_483_647)),
                    (2_147_483_648, None),
                    (4_294_967_296_i64, None),
                ] {
                    let mut config = crate::DiagnosticsConfig::default();
                    config.parameters.insert(code, json!({ parameter.name: number }));
                    assert_eq!(config.get_int(code, parameter.name), expected, "{code:?}");
                }
            }
        }
    }

    /// Every read of a parameter in a source file, as the rule, the name and the kind.
    ///
    /// A rule that no test configures would otherwise read an undeclared parameter unnoticed.
    fn read_in(source: &str) -> BTreeSet<(String, String, String)> {
        let source = test_utils::production_source::production_source(source);
        let read = regex::Regex::new(
            r#"\b(?:get|config)_(bool|int|string|string_param|string_array|pattern)\(\s*([\w:]+),\s*(?:"(\w+)"|([\w:]+))"#,
        )
        .unwrap();
        let rule = regex::Regex::new(r"let code = DiagnosticCode::(\w+)").unwrap();
        read.captures_iter(&source)
            .flat_map(|found| {
                let kind = match &found[1] {
                    "bool" => ParameterKind::Boolean,
                    "int" => ParameterKind::NonNegative,
                    "string_array" => ParameterKind::TextList,
                    "pattern" => ParameterKind::Pattern,
                    _ => ParameterKind::Text,
                };
                let name = match found.get(3) {
                    Some(name) => name.as_str().to_owned(),
                    None => constant(&source, found[4].rsplit("::").next().unwrap()),
                };
                let before = &source[..found.get(0).unwrap().start()];
                let rules = match found[2].strip_prefix("DiagnosticCode::") {
                    Some(rule) => vec![rule.to_owned()],
                    None => match rule.captures_iter(before).last() {
                        Some(rule) => vec![rule[1].to_owned()],
                        None => rules_passed_in(&name),
                    },
                };
                rules.into_iter().map(move |rule| (rule, name.clone(), format!("{kind:?}")))
            })
            .collect()
    }

    /// The rules of a read whose code comes from the caller.
    fn rules_passed_in(name: &str) -> Vec<String> {
        let rules: &[DiagnosticCode] = match name {
            "declaredLanguages" => &[
                DiagnosticCode::MultilingualStringHasAllDeclaredLanguages,
                DiagnosticCode::MultilingualStringUsingWithTemplate,
            ],
            "isAllowedMethodADD" => &[DiagnosticCode::DuplicatedInsertionIntoCollection],
            _ => panic!("name the rules that read `{name}`"),
        };
        rules.iter().map(|rule| rule.as_str().to_owned()).collect()
    }

    /// The value of a string constant, looked for in the file that reads it and then in the
    /// rule it belongs to.
    fn constant(source: &str, name: &str) -> String {
        let declared = regex::Regex::new(&format!(r#"const {name}: &str = "(\w+)""#)).unwrap();
        let rule = include_str!("handlers/calculation_register_virtual_table_without_recorder.rs");
        [source, rule]
            .iter()
            .find_map(|source| declared.captures(source))
            .unwrap_or_else(|| panic!("no constant {name}"))[1]
            .to_owned()
    }

    fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                out.push(path);
            }
        }
    }

    #[test]
    fn read_in_keeps_reads_after_a_test_module() {
        let source = concat!(
            "#[cfg(test)]\r\n",
            "mod tests {\r\n",
            "    fn f(c: &crate::DiagnosticsConfig) { let _ = c.get_bool(DiagnosticCode::LineLength, \"inTest\"); }\r\n",
            "}\r\n",
            "fn limit(c: &crate::DiagnosticsConfig) -> Option<i64> {\r\n",
            "    c.get_int(DiagnosticCode::LineLength, \"afterTests\")\r\n",
            "}\r\n",
        );
        assert_eq!(
            read_in(source),
            BTreeSet::from([(
                "LineLength".to_owned(),
                "afterTests".to_owned(),
                "NonNegative".to_owned(),
            )])
        );
    }

    #[test]
    fn the_rules_declare_exactly_what_the_code_reads() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_files(&src, &mut files);
        let mut read = BTreeSet::new();
        for file in files {
            // The readers themselves, not the reads.
            if ["config.rs", "context.rs", "parameters.rs"]
                .iter()
                .any(|name| file == src.join(name))
            {
                continue;
            }
            read.extend(read_in(&std::fs::read_to_string(&file).unwrap()));
        }
        let declared: BTreeSet<_> = DiagnosticCode::iter()
            .flat_map(|code| parameters_of(code).iter().map(move |parameter| (code, parameter)))
            .map(|(code, parameter)| {
                let kind = format!("{:?}", parameter.kind);
                (code.as_str().to_owned(), parameter.name.to_owned(), kind)
            })
            .collect();
        assert!(read.len() > 50, "the reads are not found: {read:?}");
        assert_eq!(read, declared);
    }

    #[test]
    fn the_documentation_lists_every_parameter() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/configuration/DIAGNOSTICS.md");
        let document = std::fs::read_to_string(path).unwrap();
        let row = regex::Regex::new(r"(?m)^\| `(\w+)` \| `(\w+)` \| \S").unwrap();
        let documented: Vec<_> = row
            .captures_iter(&document)
            .map(|row| (row[1].to_owned(), row[2].to_owned()))
            .collect();
        let mut declared: Vec<_> = DiagnosticCode::iter()
            .flat_map(|code| {
                parameters_of(code)
                    .iter()
                    .map(move |parameter| (code.as_str().to_owned(), parameter.name.to_owned()))
            })
            .collect();
        declared.sort();
        assert_eq!(documented, declared, "one row a parameter, sorted by rule and name");
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "the METADATA of LineLength does not declare it so")]
    fn reading_an_undeclared_parameter_fails_a_debug_build() {
        crate::DiagnosticsConfig::default().get_bool(DiagnosticCode::LineLength, "maxLineLength");
    }
}
