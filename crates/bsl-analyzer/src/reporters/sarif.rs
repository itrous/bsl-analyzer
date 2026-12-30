use std::collections::BTreeSet;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::str::FromStr;

use serde::ser::{Serialize, SerializeSeq, Serializer};

use super::{AnalysisResults, Reporter};

const SARIF_SCHEMA: &str = "https://json.schemastore.org/sarif-2.1.0.json";

pub struct SarifReporter;

impl Reporter for SarifReporter {
    fn key(&self) -> &'static str {
        "sarif"
    }

    fn report(&self, results: &AnalysisResults, output_dir: &Path) -> anyhow::Result<()> {
        let output_file = output_dir.join("bsl-analyzer.sarif");
        let file = std::fs::File::create(&output_file)?;
        let mut writer = BufWriter::new(file);
        serde_json::to_writer(&mut writer, &SarifDocument { results })?;
        writer.flush()?;

        tracing::info!("SARIF report written to {:?}", output_file);
        Ok(())
    }
}

/// Streams the SARIF document straight to the output writer.
///
/// Findings are serialized element-by-element instead of being materialized as
/// a `serde_json::Value` tree and a pretty-printed `String`. On full-config runs
/// (millions of findings) those two intermediate copies dominated peak RSS; the
/// streaming form keeps only the already-resident `AnalysisResults` plus the I/O
/// buffer.
struct SarifDocument<'a> {
    results: &'a AnalysisResults,
}

impl Serialize for SarifDocument<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut doc = serializer.serialize_struct("sarif", 3)?;
        doc.serialize_field("$schema", SARIF_SCHEMA)?;
        doc.serialize_field("version", "2.1.0")?;
        doc.serialize_field("runs", &[Run { results: self.results }])?;
        doc.end()
    }
}

struct Run<'a> {
    results: &'a AnalysisResults,
}

impl Serialize for Run<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut run = serializer.serialize_struct("run", 3)?;
        run.serialize_field("tool", &Tool { results: self.results })?;
        run.serialize_field("results", &ResultsSeq { results: self.results })?;
        let mut properties = serde_json::json!({ "baseline": self.results.baseline });
        if !self.results.failed_files.is_empty() {
            let mut failed: Vec<_> = self.results.failed_files.iter().collect();
            failed.sort_by_key(|failed| sarif_uri(&failed.relative_path));
            properties["failed_files"] = serde_json::json!(failed
                .into_iter()
                .map(|failed| serde_json::json!({
                    "file": sarif_uri(&failed.relative_path),
                    "error": failed.error,
                }))
                .collect::<Vec<_>>());
        }
        run.serialize_field("properties", &properties)?;
        run.end()
    }
}

struct Tool<'a> {
    results: &'a AnalysisResults,
}

impl Serialize for Tool<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut tool = serializer.serialize_struct("tool", 1)?;
        tool.serialize_field("driver", &Driver { results: self.results })?;
        tool.end()
    }
}

struct Driver<'a> {
    results: &'a AnalysisResults,
}

impl Serialize for Driver<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut driver = serializer.serialize_struct("driver", 3)?;
        driver.serialize_field("name", "bsl-analyzer")?;
        driver.serialize_field("semanticVersion", env!("CARGO_PKG_VERSION"))?;
        driver.serialize_field("rules", &RulesSeq { results: self.results })?;
        driver.end()
    }
}

/// Unique rule descriptors. The rule set is bounded by the number of diagnostic
/// codes (~hundreds), so collecting it into a `BTreeSet` is cheap and keeps the
/// output deterministically ordered.
struct RulesSeq<'a> {
    results: &'a AnalysisResults,
}

impl Serialize for RulesSeq<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let codes: BTreeSet<&str> = self
            .results
            .diagnostics
            .iter()
            .flat_map(|file| file.diagnostics.iter())
            .chain(
                self.results.suppressed.iter().flatten().flat_map(|file| file.diagnostics.iter()),
            )
            .map(|d| d.code.as_str())
            .collect();

        let mut seq = serializer.serialize_seq(Some(codes.len()))?;
        for code in codes {
            seq.serialize_element(&Rule { code })?;
        }
        seq.end()
    }
}

struct Rule<'a> {
    code: &'a str,
}

impl Rule<'_> {
    /// Адрес требования, которое проверяет правило.
    ///
    /// Код приходит строкой, потому что дальше по конвейеру диагностика уже
    /// сериализована; разбор обратно в [`ide::DiagnosticCode`] — единственный
    /// способ добраться до таблицы стандартов, и неизвестный код просто остаётся
    /// без ссылки.
    fn help_uri(&self) -> Option<String> {
        let code = ide::DiagnosticCode::from_str(self.code).ok()?;
        let primary = *ide::standards(code).first()?;
        Some(ide::standard_url(primary))
    }
}

impl Serialize for Rule<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let help_uri = self.help_uri();
        let mut rule = serializer.serialize_struct("rule", 3 + usize::from(help_uri.is_some()))?;
        rule.serialize_field("id", self.code)?;
        rule.serialize_field("name", self.code)?;
        rule.serialize_field("shortDescription", &Text { text: self.code })?;
        if let Some(help_uri) = &help_uri {
            rule.serialize_field("helpUri", help_uri)?;
        }
        rule.end()
    }
}

/// Streams every finding without holding the full result array in memory.
///
/// Emission follows a canonical order — files by URI, findings within a file by
/// (position, ruleId, message) — so two runs over the same tree produce
/// byte-identical documents even if an upstream producer yields files or
/// findings in a run-dependent order. Only vectors of references are sorted;
/// the streaming form (no materialized JSON tree) is preserved. Findings hidden by
/// in-code directives follow the active findings of their file.
struct ResultsSeq<'a> {
    results: &'a AnalysisResults,
}

impl Serialize for ResultsSeq<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut files: Vec<_> = self
            .results
            .diagnostics
            .iter()
            .map(|file| (sarif_uri(&file.relative_path), false, &file.diagnostics))
            .chain(
                self.results
                    .suppressed
                    .iter()
                    .flatten()
                    .map(|file| (sarif_uri(&file.relative_path), true, &file.diagnostics)),
            )
            .collect();
        files.sort_by(|(a, a_suppressed, _), (b, b_suppressed, _)| {
            (a, a_suppressed).cmp(&(b, b_suppressed))
        });
        // SARIF wants `suppressions` on every result of the run or on none.
        let reports_suppressions = self.results.suppressed.is_some();

        let mut seq = serializer.serialize_seq(None)?;
        for (uri, suppressed, findings) in &files {
            let mut diagnostics: Vec<_> = findings.iter().collect();
            diagnostics.sort_by(|a, b| {
                (a.start_line, a.start_column, a.end_line, a.end_column, &a.code, &a.message).cmp(
                    &(b.start_line, b.start_column, b.end_line, b.end_column, &b.code, &b.message),
                )
            });
            for diagnostic in diagnostics {
                seq.serialize_element(&ResultElem {
                    rule_id: &diagnostic.code,
                    level: sarif_level(&diagnostic.severity),
                    message: &diagnostic.message,
                    uri,
                    start_line: diagnostic.start_line + 1,
                    start_column: diagnostic.start_column + 1,
                    end_line: diagnostic.end_line + 1,
                    end_column: diagnostic.end_column + 1,
                    suppressed: reports_suppressions.then_some(*suppressed),
                })?;
            }
        }
        seq.end()
    }
}

struct ResultElem<'a> {
    rule_id: &'a str,
    level: &'static str,
    message: &'a str,
    uri: &'a str,
    start_line: usize,
    start_column: usize,
    end_line: usize,
    end_column: usize,
    /// `None` when the run says nothing about suppression.
    suppressed: Option<bool>,
}

impl Serialize for ResultElem<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut result =
            serializer.serialize_struct("result", 4 + usize::from(self.suppressed.is_some()))?;
        result.serialize_field("ruleId", self.rule_id)?;
        result.serialize_field("level", self.level)?;
        result.serialize_field("message", &Text { text: self.message })?;
        result.serialize_field(
            "locations",
            &[Location {
                uri: self.uri,
                start_line: self.start_line,
                start_column: self.start_column,
                end_line: self.end_line,
                end_column: self.end_column,
            }],
        )?;
        if let Some(suppressed) = self.suppressed {
            const IN_SOURCE: [Suppression; 1] = [Suppression { kind: "inSource" }];
            let suppressions: &[Suppression] = if suppressed { &IN_SOURCE } else { &[] };
            result.serialize_field("suppressions", suppressions)?;
        }
        result.end()
    }
}

struct Suppression {
    kind: &'static str,
}

impl Serialize for Suppression {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut suppression = serializer.serialize_struct("suppression", 1)?;
        suppression.serialize_field("kind", self.kind)?;
        suppression.end()
    }
}

struct Location<'a> {
    uri: &'a str,
    start_line: usize,
    start_column: usize,
    end_line: usize,
    end_column: usize,
}

impl Serialize for Location<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut location = serializer.serialize_struct("location", 1)?;
        location.serialize_field(
            "physicalLocation",
            &PhysicalLocation {
                uri: self.uri,
                start_line: self.start_line,
                start_column: self.start_column,
                end_line: self.end_line,
                end_column: self.end_column,
            },
        )?;
        location.end()
    }
}

struct PhysicalLocation<'a> {
    uri: &'a str,
    start_line: usize,
    start_column: usize,
    end_line: usize,
    end_column: usize,
}

impl Serialize for PhysicalLocation<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut physical = serializer.serialize_struct("physicalLocation", 2)?;
        physical.serialize_field("artifactLocation", &ArtifactLocation { uri: self.uri })?;
        physical.serialize_field(
            "region",
            &Region {
                start_line: self.start_line,
                start_column: self.start_column,
                end_line: self.end_line,
                end_column: self.end_column,
            },
        )?;
        physical.end()
    }
}

struct ArtifactLocation<'a> {
    uri: &'a str,
}

impl Serialize for ArtifactLocation<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut artifact = serializer.serialize_struct("artifactLocation", 1)?;
        artifact.serialize_field("uri", self.uri)?;
        artifact.end()
    }
}

struct Region {
    start_line: usize,
    start_column: usize,
    end_line: usize,
    end_column: usize,
}

impl Serialize for Region {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut region = serializer.serialize_struct("region", 4)?;
        region.serialize_field("startLine", &self.start_line)?;
        region.serialize_field("startColumn", &self.start_column)?;
        region.serialize_field("endLine", &self.end_line)?;
        region.serialize_field("endColumn", &self.end_column)?;
        region.end()
    }
}

struct Text<'a> {
    text: &'a str,
}

impl Serialize for Text<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut message = serializer.serialize_struct("text", 1)?;
        message.serialize_field("text", self.text)?;
        message.end()
    }
}

fn sarif_uri(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn sarif_level(severity: &str) -> &'static str {
    match severity {
        "Blocker" | "Critical" | "Major" | "Error" => "error",
        "Warning" => "warning",
        "Information" | "Hint" => "note",
        _ => "warning",
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ide::DiagnosticOutput;
    use serde_json::Value;

    use super::*;
    use crate::reporters::{AnalysisResults, FileAnalysis, Reporter};

    #[test]
    fn writes_sarif_document_with_rules_results_and_locations() {
        let temp = stdx::test_temp::tempdir().expect("tempdir");
        let results = sample_results();

        SarifReporter.report(&results, temp.path()).expect("write sarif");

        let sarif: Value = serde_json::from_str(
            &std::fs::read_to_string(temp.path().join("bsl-analyzer.sarif")).expect("sarif report"),
        )
        .expect("valid json");

        assert_eq!(sarif["$schema"], SARIF_SCHEMA);
        assert_eq!(sarif["version"], "2.1.0");

        let driver = &sarif["runs"][0]["tool"]["driver"];
        assert_eq!(driver["name"], "bsl-analyzer");
        assert_eq!(driver["semanticVersion"], env!("CARGO_PKG_VERSION"));
        assert_eq!(driver["rules"][0]["id"], "LineLength");

        let result = &sarif["runs"][0]["results"][0];
        assert_eq!(result["ruleId"], "LineLength");
        assert_eq!(result["message"]["text"], "Line too long");
        assert_eq!(result["level"], "warning");
        assert_eq!(
            result["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
            "CommonModules/Module/Ext/Module.bsl"
        );
        assert_eq!(result["locations"][0]["physicalLocation"]["region"]["startLine"], 3);
        assert_eq!(result["locations"][0]["physicalLocation"]["region"]["startColumn"], 5);
        assert_eq!(result["locations"][0]["physicalLocation"]["region"]["endLine"], 3);
        assert_eq!(result["locations"][0]["physicalLocation"]["region"]["endColumn"], 16);
    }

    #[test]
    fn suppressed_findings_are_marked_and_the_rest_say_they_are_not() {
        let temp = stdx::test_temp::tempdir().expect("tempdir");
        let read = |results: &AnalysisResults| -> Value {
            SarifReporter.report(results, temp.path()).expect("write sarif");
            let text = std::fs::read_to_string(temp.path().join("bsl-analyzer.sarif")).unwrap();
            serde_json::from_str(&text).expect("valid json")
        };
        let mut results = sample_results();
        assert!(read(&results)["runs"][0]["results"][0].get("suppressions").is_none());

        let hidden = |path: &str, code: &str| super::super::SuppressedFindings {
            relative_path: PathBuf::from(path),
            diagnostics: vec![diag_at(code, 0, 0)],
        };
        results.suppressed = Some(vec![
            hidden("Z.bsl", "MagicNumber"),
            hidden("CommonModules/Module/Ext/Module.bsl", "SelfAssign"),
        ]);
        let sarif = read(&results);
        let found: Vec<(&str, usize)> = sarif["runs"][0]["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|result| {
                let suppressions = result["suppressions"].as_array().expect("on every result");
                assert!(suppressions.iter().all(|s| s["kind"] == "inSource"), "{result}");
                (result["ruleId"].as_str().unwrap(), suppressions.len())
            })
            .collect();
        assert_eq!(found, [("LineLength", 0), ("SelfAssign", 1), ("MagicNumber", 1)]);
        let rules = sarif["runs"][0]["tool"]["driver"]["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 3, "a hidden finding brings its rule");
    }

    #[test]
    fn failed_files_are_sorted_and_use_uri_paths() {
        let temp = stdx::test_temp::tempdir().expect("tempdir");
        let mut results = sample_results();
        results.failed_files = vec![
            super::super::FailedFile {
                relative_path: PathBuf::from(r"b\m.bsl"),
                error: "second".to_owned(),
                kind: super::super::FailedFileKind::Read,
            },
            super::super::FailedFile {
                relative_path: PathBuf::from(r"a\m.bsl"),
                error: "first".to_owned(),
                kind: super::super::FailedFileKind::Read,
            },
        ];

        SarifReporter.report(&results, temp.path()).expect("write sarif");
        let sarif: Value = serde_json::from_str(
            &std::fs::read_to_string(temp.path().join("bsl-analyzer.sarif")).expect("sarif report"),
        )
        .expect("valid json");

        let failed =
            sarif["runs"][0]["properties"]["failed_files"].as_array().expect("failed files");
        assert_eq!(failed[0]["file"], "a/m.bsl");
        assert_eq!(failed[1]["file"], "b/m.bsl");
    }

    #[test]
    fn rule_carries_help_uri_only_when_a_standard_backs_it() {
        let temp = stdx::test_temp::tempdir().expect("tempdir");
        // Два входа в одном документе: без второго реализация «писать helpUri
        // всегда» проходит, без первого — «не писать вовсе».
        let mut results = sample_results();
        results.total_diagnostics = 2;
        results.diagnostics[0].diagnostics.push(diag("CognitiveComplexity", "Information"));

        SarifReporter.report(&results, temp.path()).expect("write sarif");
        let sarif: Value = serde_json::from_str(
            &std::fs::read_to_string(temp.path().join("bsl-analyzer.sarif")).expect("sarif report"),
        )
        .expect("valid json");

        let rules = sarif["runs"][0]["tool"]["driver"]["rules"].as_array().expect("rules");
        let by_id = |id: &str| {
            rules.iter().find(|r| r["id"] == id).unwrap_or_else(|| panic!("нет правила {id}"))
        };
        assert!(
            !ide::standards(ide::DiagnosticCode::LineLength).is_empty(),
            "вход потерял стандарт, контроль стал холостым"
        );
        assert_eq!(by_id("LineLength")["helpUri"], "https://v8std.ru/std/456/");
        assert!(
            ide::standards(ide::DiagnosticCode::CognitiveComplexity).is_empty(),
            "вход потерял смысл: у CognitiveComplexity появился стандарт"
        );
        assert!(
            by_id("CognitiveComplexity").get("helpUri").is_none(),
            "ссылка выдумана на пустом месте"
        );
    }

    #[test]
    fn deduplicates_rules_and_streams_every_result() {
        let temp = stdx::test_temp::tempdir().expect("tempdir");
        let results = AnalysisResults {
            files_analyzed: 2,
            files_with_issues: 2,
            total_diagnostics: 3,
            elapsed_secs: 0.1,
            diagnostics: vec![
                FileAnalysis {
                    path: PathBuf::from("a.bsl"),
                    relative_path: PathBuf::from("a.bsl"),
                    diagnostics: vec![
                        diag("LineLength", "Warning"),
                        diag("UnusedLocalVariable", "Information"),
                    ],
                    line_snippets: vec![],
                    occurrences: Vec::new(),
                },
                FileAnalysis {
                    path: PathBuf::from("b.bsl"),
                    relative_path: PathBuf::from("b.bsl"),
                    diagnostics: vec![diag("LineLength", "Warning")],
                    line_snippets: vec![],
                    occurrences: Vec::new(),
                },
            ],
            source_dir: PathBuf::from("."),
            workspace_dir: PathBuf::from("."),
            failed_files: Vec::new(),
            suppressed: None,
            baseline: ide::diagnostics_baseline::DiagnosticsBaselineSummary::disabled(),
        };

        SarifReporter.report(&results, temp.path()).expect("write sarif");
        let sarif: Value = serde_json::from_str(
            &std::fs::read_to_string(temp.path().join("bsl-analyzer.sarif")).expect("sarif report"),
        )
        .expect("valid json");

        let rules = sarif["runs"][0]["tool"]["driver"]["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 2, "duplicate LineLength rule must collapse");

        let emitted = sarif["runs"][0]["results"].as_array().unwrap();
        assert_eq!(emitted.len(), 3, "every finding must be streamed");
    }

    #[test]
    fn orders_results_canonically_regardless_of_input_order() {
        let temp = stdx::test_temp::tempdir().expect("tempdir");
        let results = AnalysisResults {
            files_analyzed: 2,
            files_with_issues: 2,
            total_diagnostics: 4,
            elapsed_secs: 0.1,
            diagnostics: vec![
                FileAnalysis {
                    path: PathBuf::from("b.bsl"),
                    relative_path: PathBuf::from("b.bsl"),
                    diagnostics: vec![diag_at("LineLength", 0, 0)],
                    line_snippets: vec![],
                    occurrences: Vec::new(),
                },
                FileAnalysis {
                    path: PathBuf::from("a.bsl"),
                    relative_path: PathBuf::from("a.bsl"),
                    diagnostics: vec![
                        diag_at("UnusedLocalVariable", 5, 2),
                        diag_at("MagicNumber", 5, 2),
                        diag_at("LineLength", 1, 0),
                    ],
                    line_snippets: vec![],
                    occurrences: Vec::new(),
                },
            ],
            source_dir: PathBuf::from("."),
            workspace_dir: PathBuf::from("."),
            failed_files: Vec::new(),
            suppressed: None,
            baseline: ide::diagnostics_baseline::DiagnosticsBaselineSummary::disabled(),
        };

        SarifReporter.report(&results, temp.path()).expect("write sarif");
        let sarif: Value = serde_json::from_str(
            &std::fs::read_to_string(temp.path().join("bsl-analyzer.sarif")).expect("sarif report"),
        )
        .expect("valid json");

        let emitted = sarif["runs"][0]["results"].as_array().unwrap();
        let keys: Vec<(String, u64, String)> = emitted
            .iter()
            .map(|r| {
                let location = &r["locations"][0]["physicalLocation"];
                (
                    location["artifactLocation"]["uri"].as_str().unwrap().to_string(),
                    location["region"]["startLine"].as_u64().unwrap(),
                    r["ruleId"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(
            keys,
            vec![
                ("a.bsl".to_string(), 2, "LineLength".to_string()),
                ("a.bsl".to_string(), 6, "MagicNumber".to_string()),
                ("a.bsl".to_string(), 6, "UnusedLocalVariable".to_string()),
                ("b.bsl".to_string(), 1, "LineLength".to_string()),
            ]
        );
    }

    #[test]
    fn maps_diagnostic_severity_to_sarif_level() {
        assert_eq!(sarif_level("Blocker"), "error");
        assert_eq!(sarif_level("Critical"), "error");
        assert_eq!(sarif_level("Major"), "error");
        assert_eq!(sarif_level("Error"), "error");
        assert_eq!(sarif_level("Warning"), "warning");
        assert_eq!(sarif_level("Information"), "note");
        assert_eq!(sarif_level("Hint"), "note");
    }

    #[test]
    fn sarif_baseline_summary_lives_in_run_properties_only() {
        let temp = stdx::test_temp::tempdir().unwrap();
        let mut results = sample_results();
        for state in [
            ide::diagnostics_baseline::DiagnosticsBaselineState::Disabled,
            ide::diagnostics_baseline::DiagnosticsBaselineState::Full,
            ide::diagnostics_baseline::DiagnosticsBaselineState::Partial,
        ] {
            results.baseline = if state
                == ide::diagnostics_baseline::DiagnosticsBaselineState::Disabled
            {
                ide::diagnostics_baseline::DiagnosticsBaselineSummary::disabled()
            } else {
                ide::diagnostics_baseline::DiagnosticsBaselineSummary {
                    state,
                    selection: None,
                    partitions_enabled: None,
                    partitions_unsuppressed: None,
                    unsuppressed: None,
                    new: Some(1),
                    known: Some(2),
                    resolved: Some(3),
                    path: Some("baseline.json".to_owned()),
                    schema_version: Some(1),
                    manifest_schema_version: None,
                    complete: state == ide::diagnostics_baseline::DiagnosticsBaselineState::Full,
                    error_code: None,
                    detail: None,
                    partitions: vec![],
                    errors: vec![],
                }
            };
            SarifReporter.report(&results, temp.path()).unwrap();
            let sarif: Value = serde_json::from_slice(
                &std::fs::read(temp.path().join("bsl-analyzer.sarif")).unwrap(),
            )
            .unwrap();
            assert!(sarif["runs"][0]["properties"]["baseline"]["state"].is_string());
            assert!(sarif["runs"][0]["results"][0].get("baselineState").is_none());
        }
    }

    #[test]
    fn normalizes_windows_path_separators_in_uri() {
        assert_eq!(
            sarif_uri(Path::new(r"CommonModules\Module\Ext\Module.bsl")),
            "CommonModules/Module/Ext/Module.bsl"
        );
    }

    fn diag(code: &str, severity: &str) -> DiagnosticOutput {
        DiagnosticOutput {
            code: code.to_string(),
            message: "msg".to_string(),
            severity: severity.to_string(),
            start_line: 0,
            start_line_platform: None,
            start_column: 0,
            end_line: 0,
            end_column: 0,
            tags: vec![],
        }
    }

    fn diag_at(code: &str, start_line: usize, start_column: usize) -> DiagnosticOutput {
        DiagnosticOutput {
            start_line,
            start_line_platform: None,
            start_column,
            end_line: start_line,
            end_column: start_column + 1,
            ..diag(code, "Warning")
        }
    }

    fn sample_results() -> AnalysisResults {
        AnalysisResults {
            files_analyzed: 1,
            files_with_issues: 1,
            total_diagnostics: 1,
            elapsed_secs: 0.1,
            diagnostics: vec![FileAnalysis {
                path: PathBuf::from("CommonModules/Module/Ext/Module.bsl"),
                relative_path: PathBuf::from("CommonModules/Module/Ext/Module.bsl"),
                diagnostics: vec![DiagnosticOutput {
                    code: "LineLength".to_string(),
                    message: "Line too long".to_string(),
                    severity: "Warning".to_string(),
                    start_line: 2,
                    start_line_platform: None,
                    start_column: 4,
                    end_line: 2,
                    end_column: 15,
                    tags: vec![],
                }],
                line_snippets: vec![],
                occurrences: Vec::new(),
            }],
            source_dir: PathBuf::from("."),
            workspace_dir: PathBuf::from("."),
            failed_files: Vec::new(),
            suppressed: None,
            baseline: ide::diagnostics_baseline::DiagnosticsBaselineSummary::disabled(),
        }
    }
}
