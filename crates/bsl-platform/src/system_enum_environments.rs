//! Corrections of where a system enumeration is available, the
//! `system_enum_environment_corrections` section of the curated overlays.
//!
//! The EDT model lists an environment the platform lacks, or leaves one out, both in
//! `global_catalog.json` and in `platform_facts.json`, and the installed help repeats a
//! part of it. One section therefore corrects the global catalog and the type record.

use rustc_hash::FxHashMap;
use serde_json::Value;
use smol_str::SmolStr;
use stdx::case::CaseExt;

use crate::overlays::{
    require_only_fields, required_string, system_enum_environment_entries, OverlayError,
};
use crate::{ContextAvailability, PlatformType};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Environment {
    ThinClient,
    Server,
}

impl Environment {
    fn as_str(self) -> &'static str {
        match self {
            Self::ThinClient => "thin_client",
            Self::Server => "server",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::ThinClient => 0,
            Self::Server => 1,
        }
    }
}

#[derive(Debug)]
struct EnvironmentCorrection {
    environment: Environment,
    available: bool,
    written: SmolStr,
}

/// The corrected environments by the folded name of the enumeration, as the entry spells it.
#[derive(Debug, Default)]
pub(crate) struct SystemEnumEnvironments {
    by_name: FxHashMap<SmolStr, Vec<EnvironmentCorrection>>,
    order: Vec<SmolStr>,
    entry_count: usize,
}

impl SystemEnumEnvironments {
    pub(crate) fn parse(overlays: &str) -> Result<Self, OverlayError> {
        let mut parsed = Self::default();
        for (index, entry) in system_enum_environment_entries(overlays)?.iter().enumerate() {
            parsed.entry_count += 1;
            let context = format!("system enum environment correction {index}");
            let invalid = |message: &str| OverlayError(format!("{context} {message}"));
            let entry = entry.as_object().ok_or_else(|| invalid("must be an object"))?;
            require_only_fields(
                entry,
                &["environment", "available", "enumerations", "evidence_source", "rationale"],
                &context,
            )?;
            required_string(entry, "evidence_source", index)?;
            required_string(entry, "rationale", index)?;
            // Only the environments a runtime probe has covered: a new one is a new claim.
            let environment = match required_string(entry, "environment", index)?.as_str() {
                "thin_client" => Environment::ThinClient,
                "server" => Environment::Server,
                _ => return Err(invalid("environment must be thin_client or server")),
            };
            let available = entry
                .get("available")
                .and_then(Value::as_bool)
                .ok_or_else(|| invalid("available must be a boolean"))?;
            let names = entry
                .get("enumerations")
                .and_then(Value::as_array)
                .filter(|names| !names.is_empty())
                .ok_or_else(|| invalid("enumerations must be a non-empty array"))?;
            for name in names {
                let name = name
                    .as_str()
                    .filter(|name| !name.trim().is_empty())
                    .ok_or_else(|| invalid("enumerations must be non-empty strings"))?;
                let folded: SmolStr = name.fold_lower().into();
                let corrections = parsed.by_name.entry(folded.clone()).or_insert_with(|| {
                    parsed.order.push(folded);
                    Vec::new()
                });
                if corrections.iter().any(|known| known.environment == environment) {
                    return Err(invalid(&format!("repeats {name} for one environment")));
                }
                corrections.push(EnvironmentCorrection {
                    environment,
                    available,
                    written: name.into(),
                });
            }
        }
        Ok(parsed)
    }

    pub(crate) fn entry_count(&self) -> usize {
        self.entry_count
    }

    /// Corrects the availability of the enumeration known by either of the two names.
    /// Two entries naming the same enumeration via its Russian and English spellings for
    /// one environment are refused rather than ordered by language.
    pub(crate) fn apply(
        &self,
        russian: &str,
        english: &str,
        context: &mut ContextAvailability,
    ) -> Result<(), OverlayError> {
        let ru = russian.fold_lower();
        let en = english.fold_lower();
        let keys: [&str; 2] = if ru == en { [ru.as_str(), ""] } else { [ru.as_str(), en.as_str()] };
        let mut pending: [Option<(bool, &str)>; 2] = [None; 2];
        for key in keys.into_iter().filter(|key| !key.is_empty()) {
            for correction in self.by_name.get(key).into_iter().flatten() {
                let slot = &mut pending[correction.environment.index()];
                if let Some((_, previous)) = *slot {
                    return Err(OverlayError(format!(
                        "system enum environment corrections {previous} and {} resolve to the same enumeration for {}",
                        correction.written,
                        correction.environment.as_str()
                    )));
                }
                *slot = Some((correction.available, correction.written.as_str()));
            }
        }
        if let Some((available, _)) = pending[Environment::ThinClient.index()] {
            context.thin_client = available;
        }
        if let Some((available, _)) = pending[Environment::Server.index()] {
            context.server = available;
        }
        Ok(())
    }

    /// Corrects the type records of a corpus.
    ///
    /// A name that does not uniquely identify one type record in the corpus is skipped so
    /// a homonym cannot modify an arbitrary record. Two entries resolving to the same type
    /// for one environment (for example via its Russian and English names) are refused. A
    /// type without explicit availability is unrestricted by contract, so a correction that
    /// restricts an environment materializes its `ContextAvailability` from `UNRESTRICTED`.
    pub(crate) fn apply_to_types(&self, types: &mut [PlatformType]) -> Result<(), OverlayError> {
        let mut unique_type_index: FxHashMap<SmolStr, Option<usize>> = FxHashMap::default();
        for (idx, ty) in types.iter().enumerate() {
            let ru = ty.name.fold_lower();
            let en = ty.english_name.fold_lower();
            let keys: [&str; 2] =
                if ru == en { [ru.as_str(), ""] } else { [ru.as_str(), en.as_str()] };
            for key in keys.into_iter().filter(|key| !key.is_empty()) {
                unique_type_index
                    .entry(key.into())
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(idx));
            }
        }

        let mut seen: FxHashMap<(usize, Environment), &str> = FxHashMap::default();
        let mut pending: Vec<(usize, Environment, bool)> = Vec::new();
        for key in &self.order {
            let Some(Some(idx)) = unique_type_index.get(key).copied() else {
                continue;
            };
            for correction in &self.by_name[key] {
                if let Some(previous) =
                    seen.insert((idx, correction.environment), correction.written.as_str())
                {
                    let target = if types[idx].english_name.is_empty() {
                        types[idx].name.as_str()
                    } else {
                        types[idx].english_name.as_str()
                    };
                    return Err(OverlayError(format!(
                        "system enum environment corrections {previous} and {} resolve to the same type {target} for {}",
                        correction.written,
                        correction.environment.as_str()
                    )));
                }
                pending.push((idx, correction.environment, correction.available));
            }
        }

        for (idx, environment, available) in pending {
            let ty = &mut types[idx];
            let mut context = ContextAvailability::effective(ty.context.as_ref());
            match environment {
                Environment::ThinClient => context.thin_client = available,
                Environment::Server => context.server = available,
            }
            if ty.context.is_some() || context != ContextAvailability::UNRESTRICTED {
                ty.context = Some(context);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOWHERE: ContextAvailability = ContextAvailability {
        thick_client: false,
        thin_client: false,
        web_client: false,
        server: false,
        mobile_client: false,
        external_connection: false,
    };

    fn entry(environment: &str, available: bool, enumerations: &[&str]) -> Value {
        json!({
            "environment": environment,
            "available": available,
            "enumerations": enumerations,
            "evidence_source": "a runtime probe",
            "rationale": "the model disagrees with the platform"
        })
    }

    fn overlay(entries: Value) -> String {
        json!({
            "schema_version": 1,
            "method_parameter_overrides": [],
            "system_enum_environment_corrections": entries
        })
        .to_string()
    }

    fn refusal(entries: Value) -> String {
        SystemEnumEnvironments::parse(&overlay(entries)).unwrap_err().to_string()
    }

    #[test]
    fn a_correction_changes_its_environment_only_and_takes_either_name() {
        let corrections = SystemEnumEnvironments::parse(&overlay(json!([
            entry("thin_client", true, &["DataLockMode"]),
            entry("server", false, &["ТипИнтернетСоединения"])
        ])))
        .unwrap();

        let mut context = NOWHERE;
        corrections.apply("РежимБлокировкиДанных", "DATALOCKMODE", &mut context).unwrap();
        assert_eq!(context, ContextAvailability { thin_client: true, ..NOWHERE });

        let mut context = ContextAvailability::UNRESTRICTED;
        corrections.apply("ТипИнтернетСоединения", "InternetConnectionType", &mut context).unwrap();
        assert_eq!(
            context,
            ContextAvailability { server: false, ..ContextAvailability::UNRESTRICTED }
        );

        let mut context = NOWHERE;
        corrections.apply("РежимДиалогаВопрос", "QuestionDialogMode", &mut context).unwrap();
        assert_eq!(context, NOWHERE, "a name no entry lists keeps what the model says");
    }

    #[test]
    fn one_enumeration_may_be_corrected_for_two_environments() {
        let corrections = SystemEnumEnvironments::parse(&overlay(json!([
            entry("thin_client", true, &["DataLockMode"]),
            entry("server", true, &["DataLockMode"])
        ])))
        .unwrap();
        let mut context = NOWHERE;
        corrections.apply("РежимБлокировкиДанных", "DataLockMode", &mut context).unwrap();
        assert_eq!(context, ContextAvailability { thin_client: true, server: true, ..NOWHERE });
    }

    #[test]
    fn bilingual_duplicate_for_one_environment_is_refused() {
        let doc = overlay(json!([
            entry("thin_client", true, &["РежимБлокировкиДанных"]),
            entry("thin_client", false, &["DataLockMode"])
        ]));
        let corrections = SystemEnumEnvironments::parse(&doc).unwrap();
        let mut context = NOWHERE;
        let error =
            corrections.apply("РежимБлокировкиДанных", "DataLockMode", &mut context).unwrap_err();
        assert!(error.to_string().contains("resolve to the same enumeration"), "{error}");
        assert_eq!(context, NOWHERE, "a refused correction must not mutate availability");

        let corpus = json!({
            "types": [{
                "name": "РежимБлокировкиДанных",
                "english_name": "DataLockMode",
                "context": {
                    "thick_client": true,
                    "thin_client": true,
                    "web_client": true,
                    "server": true,
                    "mobile_client": true,
                    "external_connection": true
                }
            }]
        });
        let error = crate::PlatformSnapshot::from_corpus_json_with_overlays(
            corpus.to_string().as_bytes(),
            &doc,
        )
        .unwrap_err();
        assert!(error.to_string().contains("resolve to the same type"), "{error}");

        let single_entry_doc = overlay(json!([entry(
            "thin_client",
            false,
            &["DataLockMode", "РежимБлокировкиДанных"]
        )]));
        let error = crate::PlatformSnapshot::from_corpus_json_with_overlays(
            corpus.to_string().as_bytes(),
            &single_entry_doc,
        )
        .unwrap_err();
        assert!(error.to_string().contains("resolve to the same type"), "{error}");
    }

    #[test]
    fn identical_russian_and_english_names_apply_once() {
        let corrections =
            SystemEnumEnvironments::parse(&overlay(json!([entry("server", false, &["HTTPMode"])])))
                .unwrap();
        let mut context = ContextAvailability::UNRESTRICTED;
        corrections.apply("HTTPMode", "HTTPMode", &mut context).unwrap();
        assert!(!context.server);
    }

    #[test]
    fn ambiguous_corpus_type_name_is_skipped() {
        let doc = overlay(json!([entry("thin_client", false, &["ЭлементыФормы"])]));
        let corpus = json!({
            "types": [
                {
                    "name": "ЭлементыФормы",
                    "english_name": "FormItems",
                    "context": {
                        "thick_client": true,
                        "thin_client": true,
                        "web_client": true,
                        "server": true,
                        "mobile_client": true,
                        "external_connection": true
                    }
                },
                {
                    "name": "ЭлементыФормы",
                    "english_name": "Controls",
                    "context": {
                        "thick_client": true,
                        "thin_client": true,
                        "web_client": true,
                        "server": true,
                        "mobile_client": true,
                        "external_connection": true
                    }
                }
            ]
        });
        let snapshot = crate::PlatformSnapshot::from_corpus_json_with_overlays(
            corpus.to_string().as_bytes(),
            &doc,
        )
        .unwrap();
        assert!(snapshot.types.iter().all(|ty| ty.context.unwrap().thin_client));
    }

    #[test]
    fn unmarked_type_materializes_only_when_restricted() {
        let doc = overlay(json!([
            entry("thin_client", false, &["InternetConnectionType"]),
            entry("server", false, &["InternetConnectionType"]),
            entry("thin_client", true, &["DataLockMode"])
        ]));
        let corpus = json!({
            "types": [
                {
                    "name": "ТипИнтернетСоединения",
                    "english_name": "InternetConnectionType"
                },
                {
                    "name": "РежимБлокировкиДанных",
                    "english_name": "DataLockMode"
                }
            ]
        });
        let snapshot = crate::PlatformSnapshot::from_corpus_json_with_overlays(
            corpus.to_string().as_bytes(),
            &doc,
        )
        .unwrap();

        let restricted =
            snapshot.types.iter().find(|ty| ty.english_name == "InternetConnectionType").unwrap();
        let availability = ContextAvailability::effective(restricted.context.as_ref());
        assert_eq!(
            availability,
            ContextAvailability {
                thin_client: false,
                server: false,
                ..ContextAvailability::UNRESTRICTED
            }
        );

        let unrestricted =
            snapshot.types.iter().find(|ty| ty.english_name == "DataLockMode").unwrap();
        assert_eq!(unrestricted.context, None);
        assert_eq!(
            ContextAvailability::effective(unrestricted.context.as_ref()),
            ContextAvailability::UNRESTRICTED
        );
    }

    #[test]
    fn a_malformed_correction_is_refused() {
        assert!(refusal(json!([entry("web_client", true, &["DataLockMode"])]))
            .contains("environment must be thin_client or server"));
        assert!(refusal(json!([entry("server", true, &[])])).contains("non-empty array"));
        assert!(refusal(json!([entry("server", true, &["DataLockMode", "datalockmode"])]))
            .contains("repeats datalockmode"));
        assert!(refusal(json!([
            entry("server", true, &["DataLockMode"]),
            entry("server", false, &["DataLockMode"])
        ]))
        .contains("repeats DataLockMode"));
        for field in ["environment", "available", "enumerations", "evidence_source", "rationale"] {
            let mut entry = entry("server", true, &["DataLockMode"]);
            entry.as_object_mut().unwrap().remove(field);
            assert!(refusal(json!([entry])).contains(field), "{field} is required");
        }
    }
}
