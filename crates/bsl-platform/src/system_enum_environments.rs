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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Environment {
    ThinClient,
    Server,
}

/// The corrected environments by the folded name of the enumeration, as the entry spells it.
#[derive(Debug, Default)]
pub(crate) struct SystemEnumEnvironments {
    by_name: FxHashMap<SmolStr, Vec<(Environment, bool)>>,
}

impl SystemEnumEnvironments {
    pub(crate) fn parse(overlays: &str) -> Result<Self, OverlayError> {
        let mut parsed = Self::default();
        for (index, entry) in system_enum_environment_entries(overlays)?.iter().enumerate() {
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
                let corrections = parsed.by_name.entry(name.fold_lower().into()).or_default();
                if corrections.iter().any(|(known, _)| *known == environment) {
                    return Err(invalid(&format!("repeats {name} for one environment")));
                }
                corrections.push((environment, available));
            }
        }
        Ok(parsed)
    }

    /// Corrects the availability of the enumeration known by either of the two names.
    pub(crate) fn apply(&self, russian: &str, english: &str, context: &mut ContextAvailability) {
        for name in [russian, english] {
            let corrections = self.by_name.get(name.fold_lower().as_str());
            for (environment, available) in corrections.into_iter().flatten() {
                match environment {
                    Environment::ThinClient => context.thin_client = *available,
                    Environment::Server => context.server = *available,
                }
            }
        }
    }

    /// Corrects the type records of a corpus. A record without a list of its own stays
    /// without it, and a name the corpus lacks changes nothing.
    pub(crate) fn apply_to_types(&self, types: &mut [PlatformType]) {
        for ty in types {
            if let Some(context) = &mut ty.context {
                self.apply(&ty.name, &ty.english_name, context);
            }
        }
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
        corrections.apply("РежимБлокировкиДанных", "DATALOCKMODE", &mut context);
        assert_eq!(context, ContextAvailability { thin_client: true, ..NOWHERE });

        let mut context = ContextAvailability::UNRESTRICTED;
        corrections.apply("ТипИнтернетСоединения", "InternetConnectionType", &mut context);
        assert_eq!(
            context,
            ContextAvailability { server: false, ..ContextAvailability::UNRESTRICTED }
        );

        let mut context = NOWHERE;
        corrections.apply("РежимДиалогаВопрос", "QuestionDialogMode", &mut context);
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
        corrections.apply("РежимБлокировкиДанных", "DataLockMode", &mut context);
        assert_eq!(context, ContextAvailability { thin_client: true, server: true, ..NOWHERE });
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
