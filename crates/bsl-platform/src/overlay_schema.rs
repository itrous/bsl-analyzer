use crate::types::ParamPassing;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::fmt;
use stdx::case::CaseExt;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct OverlayError(pub(crate) String);

impl fmt::Display for OverlayError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for OverlayError {}

#[derive(Debug)]
pub(crate) struct MethodParameterOverride {
    /// The owning type of a method; `None` for a global-context function.
    pub(crate) canonical_type: Option<String>,
    pub(crate) russian_name: String,
    pub(crate) english_name: String,
    pub(crate) min_version: Option<Vec<u32>>,
    pub(crate) max_version: Option<Vec<u32>>,
    pub(crate) parameter_index: usize,
    /// `Some` replaces the whole extracted type list, `None` leaves it as extracted.
    pub(crate) replacement_type_list: Option<Vec<String>>,
    /// How the parameter is passed; `None` states nothing about it.
    pub(crate) passing: Option<ParamPassing>,
    /// `Some` states that the call's result is the text of this argument, or text derived from it
    /// by a transformation that preserves what the text says; `None` states nothing.
    pub(crate) result_follows_argument_text: Option<bool>,
    /// `Some` states the platform release in which the parameter first appeared. Not the corpus
    /// scope of the record: that is `min_version` / `max_version`.
    pub(crate) parameter_min_version: Option<String>,
    /// Whether a call may leave the parameter out; `None` leaves the extracted flag.
    pub(crate) is_optional: Option<bool>,
}

impl MethodParameterOverride {
    /// `Type.Method` for a method, `Function` for a global-context function.
    pub(crate) fn target(&self) -> String {
        match &self.canonical_type {
            Some(canonical_type) => format!("{canonical_type}.{}", self.english_name),
            None => self.english_name.clone(),
        }
    }
}

/// A standard property the extracted help archive omits or files under a
/// misleading name (e.g. the managed-form `РежимОткрытияОкна`, whose help page
/// is stored as the enum type `FormWindowOpeningMode`). The addition attaches
/// the property to `canonical_type` so name resolution and the unused-local
/// check recognise it.
#[derive(Debug)]
pub(crate) struct TypePropertyAddition {
    pub(crate) canonical_type: String,
    pub(crate) russian_name: String,
    pub(crate) english_name: String,
    pub(crate) property_types: Vec<String>,
    pub(crate) is_readonly: bool,
    pub(crate) min_version: Option<String>,
}

/// A correction to a property the extract already carries, but with a wrong
/// fact — the help page omits the read-only mark, so the extracted record says
/// the property is writable and the analyzer accepts a write the runtime
/// refuses. Unlike [`TypePropertyAddition`] this never invents a property: the
/// target must exist in the corpus, and a corpus of another platform release
/// that lacks it is left alone (the same overlay serves every source).
#[derive(Debug)]
pub(crate) struct TypePropertyCorrection {
    /// The owning type, by its Russian or English spelling.
    pub(crate) type_name: String,
    /// The property, by its Russian or English spelling.
    pub(crate) property_name: String,
    /// `Some` replaces the extracted flag, `None` leaves it as extracted.
    pub(crate) is_readonly: Option<bool>,
    /// `Some` replaces the whole extracted value-type list.
    pub(crate) property_types: Option<Vec<String>>,
}

/// A correction to the return type of a method the extract already carries.
/// The help page of a method with several call variants documents one return
/// type for all of them, and the extract keeps it: `ФабрикаXDTO.Создать`
/// returns an `ОбъектXDTO` for an object type and a `ЗначениеXDTO` for a value
/// type, while the record says `ЗначениеXDTO` alone. Like
/// [`TypePropertyCorrection`] it never declares a method: a corpus that lacks
/// the target is left alone.
#[derive(Debug)]
pub(crate) struct MethodReturnTypeCorrection {
    /// The owning type, by its Russian or English spelling.
    pub(crate) type_name: String,
    /// The method, by its Russian or English spelling.
    pub(crate) method_name: String,
    /// Replaces the whole extracted return-type list.
    pub(crate) return_types: Vec<String>,
}

/// A correction to the `min_version` of a platform type the extract already
/// carries, for a type whose help page is dated later than the release that
/// really introduced it. Like [`TypePropertyCorrection`] it never declares a
/// type: a corpus that lacks the target is left alone. It dates the type
/// record only; the members of the type keep their own dates.
#[derive(Debug)]
pub(crate) struct TypeVersionCorrection {
    /// The type, by its Russian or English spelling.
    pub(crate) type_name: String,
    /// Replaces the extracted `min_version` of the type.
    pub(crate) min_version: String,
}

/// A correction to the `min_version` of a property or method the extract
/// already carries, for a member whose help page is dated later than the
/// release that really introduced it. A name that is both a property and a
/// method of the type resolves to neither, so the record stays as extracted.
#[derive(Debug)]
pub(crate) struct MemberVersionCorrection {
    /// The owning type, by its Russian or English spelling.
    pub(crate) type_name: String,
    /// The property or method, by its Russian or English spelling.
    pub(crate) member_name: String,
    /// Replaces the extracted `min_version` of the member.
    pub(crate) min_version: String,
}

/// A platform type whose extracted member surface — every method and property —
/// is attested as complete for the named platform release. A miss on such a
/// receiver is a defect of the checked code rather than a gap in the extract,
/// which is what lets the absent-member checks judge a platform type at all:
/// for the types without an attestation the extract is not known to be
/// exhaustive, and a miss there proves nothing.
#[derive(Debug)]
pub(crate) struct TypeMemberSurfaceAttestation {
    /// The attested type, by its Russian or English spelling.
    pub(crate) type_name: String,
    /// The platform release the surface was verified against, `8.3.27` — the
    /// check runs only where the served corpus is of that version or newer.
    pub(crate) verified_against_version: String,
    /// The surfaces the attestation covers: `verified_surface`, both when absent.
    pub(crate) surfaces: crate::snapshot::AttestedSurfaces,
    /// The exact served member set the attestation is bound to: `members`, no
    /// binding when absent.
    pub(crate) members: Option<AttestedMemberSet>,
    /// The folded bare kind names (Russian and English) of a type the resolver matched
    /// by the single-prefix rule (see `bare_prefix_type`): a receiver is looked up by
    /// its bare kind name, so they are indexed next to the corpus spellings. Empty for
    /// an entry that matched a corpus name exactly.
    pub(crate) bare_aliases: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct AttestedMemberSet {
    pub(crate) methods: Vec<String>,
    pub(crate) properties: Vec<String>,
}

/// Attests that a platform parameter of `scope` with no `passing` record is passed by value,
/// which is what turns the silence of the overlay into a statement rather than a gap; a
/// scope without an attestation leaves such a parameter unknown. `unverified_functions` is
/// the honest hole in the claim: the extract documents fewer parameters of those functions
/// than they declare, so a consumer must treat their arguments as unknown, not by value.
#[derive(Debug)]
pub(crate) struct ParameterPassingAttestation {
    /// `global_context` for the global functions, otherwise a platform type by
    /// its Russian or English spelling.
    pub(crate) scope: String,
    pub(crate) verified_against_version: String,
    /// The functions of the scope whose parameter surface the sweep could not
    /// judge, because the extract documents fewer parameters than it declares.
    pub(crate) unverified_functions: Vec<String>,
}

const OVERLAY_ROOT_FIELDS: &[&str] = &[
    "schema_version",
    "method_parameter_overrides",
    "global_function_parameter_overrides",
    "type_property_additions",
    "type_property_corrections",
    "method_return_type_corrections",
    "type_version_corrections",
    "member_version_corrections",
    "type_member_surface_attestations",
    "parameter_passing_attestations",
    "call_value_effects",
    "removed_members",
    "system_enum_environment_corrections",
    "element_name_corrections",
    "property_name_aliases",
];

#[derive(Debug)]
pub(crate) struct RemovedMemberOverlay {
    pub(crate) kind: String,
    pub(crate) canonical_type: Option<String>,
    pub(crate) russian_name: String,
    pub(crate) english_name: String,
    pub(crate) return_type: Option<String>,
    pub(crate) property_types: Vec<String>,
    pub(crate) is_readonly: bool,
    pub(crate) parameters: Vec<Value>,
    pub(crate) min_version: Option<String>,
    pub(crate) removed_in: String,
    pub(crate) context: Option<Value>,
}

pub(crate) fn parse_removed_members(
    overlay_source: &str,
) -> Result<Vec<RemovedMemberOverlay>, OverlayError> {
    let root: Value = serde_json::from_str(overlay_source)
        .map_err(|error| OverlayError(format!("malformed overlay JSON: {error}")))?;
    let object = root
        .as_object()
        .ok_or_else(|| OverlayError("overlay root must be an object".to_owned()))?;
    require_only_fields(object, OVERLAY_ROOT_FIELDS, "overlay root")?;
    validate_schema_version(object)?;
    let entries = match object.get("removed_members") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(value) => value
            .as_array()
            .ok_or_else(|| OverlayError("overlay removed_members must be an array".to_owned()))?,
    };
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let obj = entry.as_object().ok_or_else(|| {
                OverlayError(format!("removed_members[{index}] must be an object"))
            })?;
            let kind = required_string(obj, "kind", index)?;
            let russian_name = required_string(obj, "russian_name", index)?;
            let english_name = required_string(obj, "english_name", index)?;
            let removed_in = required_string(obj, "removed_in", index)?;
            if crate::PlatformVersion::parse_release(&removed_in).is_none() {
                return Err(OverlayError(format!(
                    "removed_members[{index}] removed_in must be a platform version, got {removed_in}"
                )));
            }
            required_string(obj, "evidence_source", index)?;
            let canonical_type =
                obj.get("canonical_type").and_then(Value::as_str).map(str::to_owned);
            let return_type = obj.get("return_type").and_then(Value::as_str).map(str::to_owned);
            let property_types = obj
                .get("property_types")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let is_readonly =
                obj.get("is_readonly").and_then(Value::as_bool).unwrap_or(false);
            let parameters = obj
                .get("parameters")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let min_version = obj.get("min_version").and_then(Value::as_str).map(str::to_owned);
            let context = obj.get("context").filter(|v| !v.is_null()).cloned();
            Ok(RemovedMemberOverlay {
                kind,
                canonical_type,
                russian_name,
                english_name,
                return_type,
                property_types,
                is_readonly,
                parameters,
                min_version,
                removed_in,
                context,
            })
        })
        .collect()
}

pub(crate) fn call_value_effect_entries(overlay_source: &str) -> Result<Vec<Value>, OverlayError> {
    section_entries(overlay_source, "call_value_effects")
}

pub(crate) fn system_enum_environment_entries(
    overlay_source: &str,
) -> Result<Vec<Value>, OverlayError> {
    section_entries(overlay_source, "system_enum_environment_corrections")
}

pub(crate) fn element_name_correction_entries(
    overlay_source: &str,
) -> Result<Vec<Value>, OverlayError> {
    section_entries(overlay_source, "element_name_corrections")
}

pub(crate) fn property_name_alias_entries(
    overlay_source: &str,
) -> Result<Vec<Value>, OverlayError> {
    section_entries(overlay_source, "property_name_aliases")
}

fn section_entries(overlay_source: &str, section: &str) -> Result<Vec<Value>, OverlayError> {
    let mut root: Value = serde_json::from_str(overlay_source)
        .map_err(|error| OverlayError(format!("malformed overlay JSON: {error}")))?;
    let object = root
        .as_object_mut()
        .ok_or_else(|| OverlayError("overlay root must be an object".to_owned()))?;
    match object.remove(section) {
        None => Ok(Vec::new()),
        Some(Value::Array(entries)) => Ok(entries),
        _ => Err(OverlayError(format!("overlay {section} must be an array"))),
    }
}

pub(crate) fn parse_overrides(
    overlay_source: &str,
) -> Result<Vec<MethodParameterOverride>, OverlayError> {
    let root: Value = serde_json::from_str(overlay_source)
        .map_err(|error| OverlayError(format!("malformed overlay JSON: {error}")))?;
    let object = root
        .as_object()
        .ok_or_else(|| OverlayError("overlay root must be an object".to_owned()))?;
    require_only_fields(object, OVERLAY_ROOT_FIELDS, "overlay root")?;
    validate_schema_version(object)?;
    let entries =
        object.get("method_parameter_overrides").and_then(Value::as_array).ok_or_else(|| {
            OverlayError("overlay method_parameter_overrides must be an array".to_owned())
        })?;

    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| parse_override(index, entry, OverrideTarget::TypeMethod))
        .collect()
}

/// Parses the optional `global_function_parameter_overrides` section: the same
/// entry shape as a method override, without `canonical_type`. An absent section
/// yields no overrides.
pub(crate) fn parse_global_function_overrides(
    overlay_source: &str,
) -> Result<Vec<MethodParameterOverride>, OverlayError> {
    let root: Value = serde_json::from_str(overlay_source)
        .map_err(|error| OverlayError(format!("malformed overlay JSON: {error}")))?;
    let object = root
        .as_object()
        .ok_or_else(|| OverlayError("overlay root must be an object".to_owned()))?;
    require_only_fields(object, OVERLAY_ROOT_FIELDS, "overlay root")?;
    validate_schema_version(object)?;
    let entries = match object.get("global_function_parameter_overrides") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(value) => value.as_array().ok_or_else(|| {
            OverlayError("overlay global_function_parameter_overrides must be an array".to_owned())
        })?,
    };

    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| parse_override(index, entry, OverrideTarget::GlobalFunction))
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OverrideTarget {
    TypeMethod,
    GlobalFunction,
}

/// Parses the optional `type_property_additions` section. An absent section
/// yields no additions; the root schema is validated the same way as
/// [`parse_overrides`].
pub(crate) fn parse_property_additions(
    overlay_source: &str,
) -> Result<Vec<TypePropertyAddition>, OverlayError> {
    let root: Value = serde_json::from_str(overlay_source)
        .map_err(|error| OverlayError(format!("malformed overlay JSON: {error}")))?;
    let object = root
        .as_object()
        .ok_or_else(|| OverlayError("overlay root must be an object".to_owned()))?;
    require_only_fields(object, OVERLAY_ROOT_FIELDS, "overlay root")?;
    validate_schema_version(object)?;
    let entries = match object.get("type_property_additions") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(value) => value.as_array().ok_or_else(|| {
            OverlayError("overlay type_property_additions must be an array".to_owned())
        })?,
    };

    entries.iter().enumerate().map(|(index, entry)| parse_property_addition(index, entry)).collect()
}

/// Parses the optional `type_property_corrections` section. An absent section
/// yields no corrections; the root schema is validated the same way as
/// [`parse_overrides`].
pub(crate) fn parse_property_corrections(
    overlay_source: &str,
) -> Result<Vec<TypePropertyCorrection>, OverlayError> {
    let root: Value = serde_json::from_str(overlay_source)
        .map_err(|error| OverlayError(format!("malformed overlay JSON: {error}")))?;
    let object = root
        .as_object()
        .ok_or_else(|| OverlayError("overlay root must be an object".to_owned()))?;
    require_only_fields(object, OVERLAY_ROOT_FIELDS, "overlay root")?;
    validate_schema_version(object)?;
    let entries = match object.get("type_property_corrections") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(value) => value.as_array().ok_or_else(|| {
            OverlayError("overlay type_property_corrections must be an array".to_owned())
        })?,
    };

    let corrections: Vec<TypePropertyCorrection> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| parse_property_correction(index, entry))
        .collect::<Result<_, _>>()?;
    // Two corrections of one property would fight over the same record; the
    // loser's correction would silently not apply, so refuse the document.
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for correction in &corrections {
        let key = (correction.type_name.to_lowercase(), correction.property_name.to_lowercase());
        if !seen.insert(key) {
            return Err(OverlayError(format!(
                "duplicate type property correction for {}.{}",
                correction.type_name, correction.property_name
            )));
        }
    }
    Ok(corrections)
}

/// Parses the optional `method_return_type_corrections` section. An absent
/// section yields no corrections; the root schema is validated the same way as
/// [`parse_overrides`].
pub(crate) fn parse_method_return_type_corrections(
    overlay_source: &str,
) -> Result<Vec<MethodReturnTypeCorrection>, OverlayError> {
    let root: Value = serde_json::from_str(overlay_source)
        .map_err(|error| OverlayError(format!("malformed overlay JSON: {error}")))?;
    let object = root
        .as_object()
        .ok_or_else(|| OverlayError("overlay root must be an object".to_owned()))?;
    require_only_fields(object, OVERLAY_ROOT_FIELDS, "overlay root")?;
    validate_schema_version(object)?;
    let entries = match object.get("method_return_type_corrections") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(value) => value.as_array().ok_or_else(|| {
            OverlayError("overlay method_return_type_corrections must be an array".to_owned())
        })?,
    };

    let corrections: Vec<MethodReturnTypeCorrection> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| parse_method_return_type_correction(index, entry))
        .collect::<Result<_, _>>()?;
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for correction in &corrections {
        let key = (correction.type_name.to_lowercase(), correction.method_name.to_lowercase());
        if !seen.insert(key) {
            return Err(OverlayError(format!(
                "duplicate method return type correction for {}.{}",
                correction.type_name, correction.method_name
            )));
        }
    }
    Ok(corrections)
}

/// Parses the optional `type_version_corrections` section. An absent section
/// yields no corrections; the root schema is validated the same way as
/// [`parse_overrides`].
pub(crate) fn parse_type_version_corrections(
    overlay_source: &str,
) -> Result<Vec<TypeVersionCorrection>, OverlayError> {
    let root: Value = serde_json::from_str(overlay_source)
        .map_err(|error| OverlayError(format!("malformed overlay JSON: {error}")))?;
    let object = root
        .as_object()
        .ok_or_else(|| OverlayError("overlay root must be an object".to_owned()))?;
    require_only_fields(object, OVERLAY_ROOT_FIELDS, "overlay root")?;
    validate_schema_version(object)?;
    let entries = match object.get("type_version_corrections") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(value) => value.as_array().ok_or_else(|| {
            OverlayError("overlay type_version_corrections must be an array".to_owned())
        })?,
    };

    let corrections: Vec<TypeVersionCorrection> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| parse_type_version_correction(index, entry))
        .collect::<Result<_, _>>()?;
    let mut seen: HashSet<String> = HashSet::new();
    for correction in &corrections {
        if !seen.insert(correction.type_name.fold_lower()) {
            return Err(OverlayError(format!(
                "duplicate type version correction for {}",
                correction.type_name
            )));
        }
    }
    Ok(corrections)
}

/// Parses the optional `member_version_corrections` section. An absent section
/// yields no corrections; the root schema is validated the same way as
/// [`parse_overrides`].
pub(crate) fn parse_member_version_corrections(
    overlay_source: &str,
) -> Result<Vec<MemberVersionCorrection>, OverlayError> {
    let root: Value = serde_json::from_str(overlay_source)
        .map_err(|error| OverlayError(format!("malformed overlay JSON: {error}")))?;
    let object = root
        .as_object()
        .ok_or_else(|| OverlayError("overlay root must be an object".to_owned()))?;
    require_only_fields(object, OVERLAY_ROOT_FIELDS, "overlay root")?;
    validate_schema_version(object)?;
    let entries = match object.get("member_version_corrections") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(value) => value.as_array().ok_or_else(|| {
            OverlayError("overlay member_version_corrections must be an array".to_owned())
        })?,
    };

    let corrections: Vec<MemberVersionCorrection> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| parse_member_version_correction(index, entry))
        .collect::<Result<_, _>>()?;
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for correction in &corrections {
        let key = (correction.type_name.fold_lower(), correction.member_name.fold_lower());
        if !seen.insert(key) {
            return Err(OverlayError(format!(
                "duplicate member version correction for {}.{}",
                correction.type_name, correction.member_name
            )));
        }
    }
    Ok(corrections)
}

/// Parses the optional `type_member_surface_attestations` section. An absent
/// section yields no attestations; the root schema is validated the same way as
/// [`parse_overrides`].
pub(crate) fn parse_member_surface_attestations(
    overlay_source: &str,
) -> Result<Vec<TypeMemberSurfaceAttestation>, OverlayError> {
    let root: Value = serde_json::from_str(overlay_source)
        .map_err(|error| OverlayError(format!("malformed overlay JSON: {error}")))?;
    let object = root
        .as_object()
        .ok_or_else(|| OverlayError("overlay root must be an object".to_owned()))?;
    require_only_fields(object, OVERLAY_ROOT_FIELDS, "overlay root")?;
    validate_schema_version(object)?;
    let entries = match object.get("type_member_surface_attestations") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(value) => value.as_array().ok_or_else(|| {
            OverlayError("overlay type_member_surface_attestations must be an array".to_owned())
        })?,
    };

    let attestations: Vec<TypeMemberSurfaceAttestation> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| parse_member_surface_attestation(index, entry))
        .collect::<Result<_, _>>()?;
    let mut seen: HashSet<String> = HashSet::new();
    for attestation in &attestations {
        if !seen.insert(attestation.type_name.to_lowercase()) {
            return Err(OverlayError(format!(
                "duplicate type member surface attestation for {}",
                attestation.type_name
            )));
        }
    }
    Ok(attestations)
}

/// Parses the optional `parameter_passing_attestations` section. An absent
/// section yields no attestations; the root schema is validated the same way as
/// [`parse_overrides`].
pub(crate) fn parse_parameter_passing_attestations(
    overlay_source: &str,
) -> Result<Vec<ParameterPassingAttestation>, OverlayError> {
    let root: Value = serde_json::from_str(overlay_source)
        .map_err(|error| OverlayError(format!("malformed overlay JSON: {error}")))?;
    let object = root
        .as_object()
        .ok_or_else(|| OverlayError("overlay root must be an object".to_owned()))?;
    require_only_fields(object, OVERLAY_ROOT_FIELDS, "overlay root")?;
    validate_schema_version(object)?;
    let entries = match object.get("parameter_passing_attestations") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(value) => value.as_array().ok_or_else(|| {
            OverlayError("overlay parameter_passing_attestations must be an array".to_owned())
        })?,
    };

    let attestations: Vec<ParameterPassingAttestation> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| parse_parameter_passing_attestation(index, entry))
        .collect::<Result<_, _>>()?;
    let mut seen: HashSet<String> = HashSet::new();
    for attestation in &attestations {
        if !seen.insert(attestation.scope.to_lowercase()) {
            return Err(OverlayError(format!(
                "duplicate parameter passing attestation for {}",
                attestation.scope
            )));
        }
    }
    Ok(attestations)
}

fn parse_parameter_passing_attestation(
    index: usize,
    entry: &Value,
) -> Result<ParameterPassingAttestation, OverlayError> {
    let context = format!("parameter passing attestation {index}");
    let object =
        entry.as_object().ok_or_else(|| OverlayError(format!("{context} must be an object")))?;
    require_only_fields(
        object,
        &[
            "scope",
            "verified_against_version",
            "unverified_functions",
            "evidence_source",
            "rationale",
        ],
        &context,
    )?;
    let scope = required_string(object, "scope", index)?;
    let verified_against_version = required_string(object, "verified_against_version", index)?;
    match parse_version(&verified_against_version) {
        // Same rule as the member surface attestation: a version line would stand for
        // every release of it, so the attestation names at least major.minor.patch.
        Some(components) if components.len() >= 3 => {}
        Some(_) => {
            return Err(OverlayError(format!(
                "{context} verified_against_version must be at least major.minor.patch"
            )))
        }
        None => {
            return Err(OverlayError(format!(
                "{context} verified_against_version must be a dotted numeric version"
            )))
        }
    }
    let unverified_functions = match object.get("unverified_functions") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => {
            let names = value
                .as_array()
                .ok_or_else(|| {
                    OverlayError(format!("{context} unverified_functions must be an array"))
                })?
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .filter(|name| !name.trim().is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| {
                            OverlayError(format!(
                                "{context} unverified_functions must contain non-empty strings"
                            ))
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            if names.is_empty() {
                return Err(OverlayError(format!(
                    "{context} unverified_functions must not be empty: omit it when the scope is judged in full"
                )));
            }
            let unique: HashSet<_> = names.iter().map(|name| name.fold_lower()).collect();
            if unique.len() != names.len() {
                return Err(OverlayError(format!(
                    "{context} unverified_functions contains duplicate functions"
                )));
            }
            names
        }
    };
    required_string(object, "evidence_source", index)?;
    required_string(object, "rationale", index)?;

    Ok(ParameterPassingAttestation { scope, verified_against_version, unverified_functions })
}

fn parse_property_correction(
    index: usize,
    entry: &Value,
) -> Result<TypePropertyCorrection, OverlayError> {
    let context = format!("type property correction {index}");
    let object =
        entry.as_object().ok_or_else(|| OverlayError(format!("{context} must be an object")))?;
    require_only_fields(
        object,
        &["type", "name", "is_readonly", "property_types", "evidence_source", "rationale"],
        &context,
    )?;
    let type_name = required_string(object, "type", index)?;
    let property_name = required_string(object, "name", index)?;
    let is_readonly = match object.get("is_readonly") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_bool()
                .ok_or_else(|| OverlayError(format!("{context} is_readonly must be a boolean")))?,
        ),
    };
    let property_types = match object.get("property_types") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let types = value
                .as_array()
                .ok_or_else(|| OverlayError(format!("{context} property_types must be an array")))?
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .filter(|name| !name.trim().is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| {
                            OverlayError(format!(
                                "{context} property_types must contain non-empty strings"
                            ))
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            if types.is_empty() {
                return Err(OverlayError(format!("{context} property_types must not be empty")));
            }
            let unique: HashSet<&str> = types.iter().map(String::as_str).collect();
            if unique.len() != types.len() {
                return Err(OverlayError(format!(
                    "{context} property_types contains duplicate types"
                )));
            }
            Some(types)
        }
    };
    if is_readonly.is_none() && property_types.is_none() {
        return Err(OverlayError(format!(
            "{context} changes nothing: it needs is_readonly or property_types"
        )));
    }
    required_string(object, "evidence_source", index)?;
    required_string(object, "rationale", index)?;

    Ok(TypePropertyCorrection { type_name, property_name, is_readonly, property_types })
}

fn parse_method_return_type_correction(
    index: usize,
    entry: &Value,
) -> Result<MethodReturnTypeCorrection, OverlayError> {
    let context = format!("method return type correction {index}");
    let object =
        entry.as_object().ok_or_else(|| OverlayError(format!("{context} must be an object")))?;
    require_only_fields(
        object,
        &["type", "name", "return_types", "evidence_source", "rationale"],
        &context,
    )?;
    let type_name = required_string(object, "type", index)?;
    let method_name = required_string(object, "name", index)?;
    let return_types = object
        .get("return_types")
        .and_then(Value::as_array)
        .ok_or_else(|| OverlayError(format!("{context} return_types must be an array")))?
        .iter()
        .map(|value| {
            value.as_str().filter(|name| !name.trim().is_empty()).map(str::to_owned).ok_or_else(
                || OverlayError(format!("{context} return_types must contain non-empty strings")),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    if return_types.is_empty() {
        return Err(OverlayError(format!("{context} return_types must not be empty")));
    }
    let unique: HashSet<_> = return_types.iter().map(|name| name.fold_lower()).collect();
    if unique.len() != return_types.len() {
        return Err(OverlayError(format!("{context} return_types contains duplicate types")));
    }
    required_string(object, "evidence_source", index)?;
    required_string(object, "rationale", index)?;

    Ok(MethodReturnTypeCorrection { type_name, method_name, return_types })
}

fn parse_type_version_correction(
    index: usize,
    entry: &Value,
) -> Result<TypeVersionCorrection, OverlayError> {
    let context = format!("type version correction {index}");
    let object =
        entry.as_object().ok_or_else(|| OverlayError(format!("{context} must be an object")))?;
    require_only_fields(
        object,
        &["type", "min_version", "evidence_source", "rationale"],
        &context,
    )?;
    let type_name = required_string(object, "type", index)?;
    let min_version = required_string(object, "min_version", index)?;
    if parse_version(&min_version).is_none() {
        return Err(OverlayError(format!("{context} min_version must be a platform version")));
    }
    required_string(object, "evidence_source", index)?;
    required_string(object, "rationale", index)?;

    Ok(TypeVersionCorrection { type_name, min_version })
}

fn parse_member_version_correction(
    index: usize,
    entry: &Value,
) -> Result<MemberVersionCorrection, OverlayError> {
    let context = format!("member version correction {index}");
    let object =
        entry.as_object().ok_or_else(|| OverlayError(format!("{context} must be an object")))?;
    require_only_fields(
        object,
        &["type", "name", "min_version", "evidence_source", "rationale"],
        &context,
    )?;
    let type_name = required_string(object, "type", index)?;
    let member_name = required_string(object, "name", index)?;
    let min_version = required_string(object, "min_version", index)?;
    if parse_version(&min_version).is_none() {
        return Err(OverlayError(format!("{context} min_version must be a platform version")));
    }
    required_string(object, "evidence_source", index)?;
    required_string(object, "rationale", index)?;

    Ok(MemberVersionCorrection { type_name, member_name, min_version })
}

fn parse_member_surface_attestation(
    index: usize,
    entry: &Value,
) -> Result<TypeMemberSurfaceAttestation, OverlayError> {
    let context = format!("type member surface attestation {index}");
    let object =
        entry.as_object().ok_or_else(|| OverlayError(format!("{context} must be an object")))?;
    require_only_fields(
        object,
        &[
            "type",
            "verified_against_version",
            "verified_surface",
            "members",
            "evidence_source",
            "rationale",
        ],
        &context,
    )?;
    let type_name = required_string(object, "type", index)?;
    let surfaces = parse_verified_surface(object, &type_name, &context)?;
    let verified_against_version = required_string(object, "verified_against_version", index)?;
    match parse_version(&verified_against_version) {
        // A release, not a version line: `8` or `8.3` would stand for every
        // release of that line and open the check on each of them, so the
        // attestation has to name at least major.minor.patch.
        Some(components) if components.len() >= 3 => {}
        Some(_) => {
            return Err(OverlayError(format!(
                "{context} verified_against_version must be at least major.minor.patch"
            )))
        }
        None => {
            return Err(OverlayError(format!(
                "{context} verified_against_version must be a dotted numeric version"
            )))
        }
    }
    required_string(object, "evidence_source", index)?;
    required_string(object, "rationale", index)?;

    let members = match object.get("members") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_member_surface(value, &context)?),
    };
    Ok(TypeMemberSurfaceAttestation {
        type_name,
        verified_against_version,
        surfaces,
        members,
        bare_aliases: Vec::new(),
    })
}

fn parse_member_surface(value: &Value, context: &str) -> Result<AttestedMemberSet, OverlayError> {
    let context = format!("{context} members");
    let object =
        value.as_object().ok_or_else(|| OverlayError(format!("{context} must be an object")))?;
    require_only_fields(object, &["methods", "properties"], &context)?;
    let names = |section: &str| -> Result<Vec<String>, OverlayError> {
        let array = object
            .get(section)
            .and_then(Value::as_array)
            .ok_or_else(|| OverlayError(format!("{context}.{section} must be an array")))?;
        let names: Vec<String> = array
            .iter()
            .map(|value| {
                value.as_str().filter(|name| !name.trim().is_empty()).map(str::to_owned).ok_or_else(
                    || OverlayError(format!("{context}.{section} must contain non-empty strings")),
                )
            })
            .collect::<Result<_, _>>()?;
        let unique: HashSet<String> = names.iter().map(|name| name.fold_lower()).collect();
        if unique.len() != names.len() {
            return Err(OverlayError(format!("{context}.{section} contains duplicate names")));
        }
        Ok(names)
    };
    Ok(AttestedMemberSet { methods: names("methods")?, properties: names("properties")? })
}

/// The optional `verified_surface`: a non-empty list of `"methods"` and
/// `"fields"`, each at most once. Absent, both surfaces are attested, which
/// keeps the entries written before the field existed as they were.
fn parse_verified_surface(
    object: &Map<String, Value>,
    type_name: &str,
    context: &str,
) -> Result<crate::snapshot::AttestedSurfaces, OverlayError> {
    let Some(value) = object.get("verified_surface") else {
        return Ok(crate::snapshot::AttestedSurfaces::BOTH);
    };
    let items = value.as_array().ok_or_else(|| {
        OverlayError(format!(
            "{context} ({type_name}) verified_surface must be an array of \"methods\" and \"fields\", got {value}"
        ))
    })?;
    if items.is_empty() {
        return Err(OverlayError(format!(
            "{context} ({type_name}) verified_surface must not be empty: omit it to attest both surfaces"
        )));
    }
    let (mut methods, mut fields) = (false, false);
    for item in items {
        let seen = match item.as_str() {
            Some("methods") => &mut methods,
            Some("fields") => &mut fields,
            _ => {
                return Err(OverlayError(format!(
                    "{context} ({type_name}) verified_surface has an unknown value {item}, expected \"methods\" or \"fields\""
                )))
            }
        };
        if std::mem::replace(seen, true) {
            return Err(OverlayError(format!(
                "{context} ({type_name}) verified_surface lists {item} more than once"
            )));
        }
    }
    Ok(crate::snapshot::AttestedSurfaces::from_flags(methods, fields))
}

fn validate_schema_version(object: &Map<String, Value>) -> Result<(), OverlayError> {
    let schema_version = object
        .get("schema_version")
        .and_then(Value::as_u64)
        .ok_or_else(|| OverlayError("overlay schema_version must be the number 1".to_owned()))?;
    if schema_version != 1 {
        return Err(OverlayError(format!(
            "unsupported overlay schema_version {schema_version}; expected 1"
        )));
    }
    Ok(())
}

fn parse_property_addition(
    index: usize,
    entry: &Value,
) -> Result<TypePropertyAddition, OverlayError> {
    let object = entry
        .as_object()
        .ok_or_else(|| OverlayError(format!("type property addition {index} must be an object")))?;
    require_only_fields(
        object,
        &[
            "canonical_type",
            "russian_name",
            "english_name",
            "property_types",
            "is_readonly",
            "min_version",
            "evidence_source",
            "rationale",
        ],
        &format!("type property addition {index}"),
    )?;
    let canonical_type = required_string(object, "canonical_type", index)?;
    let russian_name = required_string(object, "russian_name", index)?;
    let english_name = required_string(object, "english_name", index)?;
    let property_types = object
        .get("property_types")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            OverlayError(format!("type property addition {index} property_types must be an array"))
        })?
        .iter()
        .map(|value| {
            value.as_str().filter(|name| !name.trim().is_empty()).map(str::to_owned).ok_or_else(
                || {
                    OverlayError(format!(
                        "type property addition {index} property_types must contain non-empty strings"
                    ))
                },
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    if property_types.is_empty() {
        return Err(OverlayError(format!(
            "type property addition {index} property_types must not be empty"
        )));
    }
    let unique_types: HashSet<&str> = property_types.iter().map(String::as_str).collect();
    if unique_types.len() != property_types.len() {
        return Err(OverlayError(format!(
            "type property addition {index} property_types contains duplicate types"
        )));
    }
    let is_readonly = match object.get("is_readonly") {
        None | Some(Value::Null) => false,
        Some(value) => value.as_bool().ok_or_else(|| {
            OverlayError(format!("type property addition {index} is_readonly must be a boolean"))
        })?,
    };
    let min_version = match object.get("min_version") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => {
            if parse_version(value).is_none() {
                return Err(OverlayError(format!(
                    "type property addition {index} min_version must be a dotted numeric version"
                )));
            }
            Some(value.clone())
        }
        Some(_) => {
            return Err(OverlayError(format!(
            "type property addition {index} min_version must be a dotted numeric version or null"
        )))
        }
    };
    required_string(object, "evidence_source", index)?;
    required_string(object, "rationale", index)?;

    Ok(TypePropertyAddition {
        canonical_type,
        russian_name,
        english_name,
        property_types,
        is_readonly,
        min_version,
    })
}

pub(crate) fn validate_version_bounds(
    method: &Value,
    overlay: &MethodParameterOverride,
) -> Result<(), OverlayError> {
    if overlay.min_version.is_none() && overlay.max_version.is_none() {
        return Ok(());
    }
    let target_version =
        method.get("min_version").and_then(Value::as_str).and_then(parse_version).ok_or_else(
            || {
                OverlayError(format!(
                    "overlay target {} has no valid minimum version",
                    overlay.target()
                ))
            },
        )?;
    let below_minimum =
        overlay.min_version.as_ref().is_some_and(|min_version| target_version < *min_version);
    let above_maximum =
        overlay.max_version.as_ref().is_some_and(|max_version| target_version > *max_version);
    if below_minimum || above_maximum {
        return Err(OverlayError(format!(
            "overlay target {} version is outside its declared bounds",
            overlay.target()
        )));
    }
    Ok(())
}

fn parse_override(
    index: usize,
    entry: &Value,
    target: OverrideTarget,
) -> Result<MethodParameterOverride, OverlayError> {
    let object = entry
        .as_object()
        .ok_or_else(|| OverlayError(format!("overlay entry {index} must be an object")))?;
    const ENTRY_FIELDS: &[&str] = &[
        "russian_name",
        "english_name",
        "min_version",
        "max_version",
        "parameter_index",
        "replacement_type_list",
        "passing",
        "result_follows_argument_text",
        "parameter_min_version",
        "is_optional",
        "evidence_source",
        "rationale",
    ];
    let allowed_fields = match target {
        OverrideTarget::TypeMethod => [&["canonical_type"], ENTRY_FIELDS].concat(),
        OverrideTarget::GlobalFunction => ENTRY_FIELDS.to_vec(),
    };
    require_only_fields(object, &allowed_fields, &format!("overlay entry {index}"))?;
    let canonical_type = match target {
        OverrideTarget::TypeMethod => Some(required_string(object, "canonical_type", index)?),
        OverrideTarget::GlobalFunction => None,
    };
    let russian_name = required_string(object, "russian_name", index)?;
    let english_name = required_string(object, "english_name", index)?;
    let min_version = optional_version(object, "min_version", index)?;
    let max_version = optional_version(object, "max_version", index)?;
    if min_version.as_ref().zip(max_version.as_ref()).is_some_and(|(min, max)| min > max) {
        return Err(OverlayError(format!(
            "overlay entry {index} has min_version after max_version"
        )));
    }
    let parameter_index = object
        .get("parameter_index")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| {
            OverlayError(format!("overlay entry {index} parameter_index must be an integer"))
        })?;
    let replacement_type_list = match object.get("replacement_type_list") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let types = value
                .as_array()
                .ok_or_else(|| {
                    OverlayError(format!(
                        "overlay entry {index} replacement_type_list must be an array"
                    ))
                })?
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .filter(|name| !name.trim().is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| {
                            OverlayError(format!(
                                "overlay entry {index} replacement_type_list must contain non-empty strings"
                            ))
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            if types.is_empty() {
                return Err(OverlayError(format!(
                    "overlay entry {index} replacement_type_list must not be empty"
                )));
            }
            let unique_types: HashSet<&str> = types.iter().map(String::as_str).collect();
            if unique_types.len() != types.len() {
                return Err(OverlayError(format!(
                    "overlay entry {index} replacement_type_list contains duplicate types"
                )));
            }
            Some(types)
        }
    };
    let passing = match object.get("passing") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value == "by_value" => Some(ParamPassing::ByVal),
        Some(Value::String(value)) if value == "by_ref" => Some(ParamPassing::ByRef),
        Some(value) => {
            return Err(OverlayError(format!(
                "overlay entry {index} passing must be \"by_value\" or \"by_ref\", got {value}"
            )))
        }
    };
    let result_follows_argument_text =
        optional_bool(object, "result_follows_argument_text", index)?;
    let is_optional = optional_bool(object, "is_optional", index)?;
    let parameter_min_version = match object.get("parameter_min_version") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => {
            if parse_version(value).is_none()
                || crate::PlatformVersion::parse_release(value).is_none()
            {
                return Err(OverlayError(format!(
                    "overlay entry {index} parameter_min_version must be a dotted numeric version"
                )));
            }
            Some(value.clone())
        }
        Some(value) => {
            return Err(OverlayError(format!(
                "overlay entry {index} parameter_min_version must be a dotted numeric version, got {value}"
            )))
        }
    };
    // `false` is what a parameter nobody recorded reads as, so alone it states nothing.
    if replacement_type_list.is_none()
        && parameter_min_version.is_none()
        && passing.is_none()
        && result_follows_argument_text != Some(true)
        && is_optional.is_none()
    {
        return Err(OverlayError(format!(
            "overlay entry {index} changes nothing: it needs replacement_type_list, parameter_min_version, passing, result_follows_argument_text or is_optional"
        )));
    }
    required_string(object, "evidence_source", index)?;
    required_string(object, "rationale", index)?;

    Ok(MethodParameterOverride {
        canonical_type,
        russian_name,
        english_name,
        min_version,
        max_version,
        parameter_index,
        replacement_type_list,
        passing,
        result_follows_argument_text,
        parameter_min_version,
        is_optional,
    })
}

pub(crate) fn require_only_fields(
    object: &Map<String, Value>,
    allowed_fields: &[&str],
    context: &str,
) -> Result<(), OverlayError> {
    if let Some(field) = object.keys().find(|field| !allowed_fields.contains(&field.as_str())) {
        return Err(OverlayError(format!("{context} has unknown field {field}")));
    }
    Ok(())
}

pub(crate) fn required_string(
    object: &Map<String, Value>,
    field: &str,
    entry_index: usize,
) -> Result<String, OverlayError> {
    object
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            OverlayError(format!("overlay entry {entry_index} {field} must be a non-empty string"))
        })
}

fn optional_bool(
    object: &Map<String, Value>,
    field: &str,
    entry_index: usize,
) -> Result<Option<bool>, OverlayError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(value) => Err(OverlayError(format!(
            "overlay entry {entry_index} {field} must be a boolean, got {value}"
        ))),
    }
}

fn optional_version(
    object: &Map<String, Value>,
    field: &str,
    entry_index: usize,
) -> Result<Option<Vec<u32>>, OverlayError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => parse_version(value).map(Some).ok_or_else(|| {
            OverlayError(format!(
                "overlay entry {entry_index} {field} must be a dotted numeric version"
            ))
        }),
        Some(_) => Err(OverlayError(format!(
            "overlay entry {entry_index} {field} must be a dotted numeric version or null"
        ))),
    }
}

/// A dotted numeric version (`8.3.27.2214`) as comparable components. Components
/// are plain decimal digits: `u32`'s own parser would accept a sign, and
/// `+8.3.27` is no release spelling.
pub(crate) fn parse_version(value: &str) -> Option<Vec<u32>> {
    let components = value
        .split('.')
        .map(|component| {
            if component.is_empty() || !component.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            component.parse::<u32>().ok()
        })
        .collect::<Option<Vec<u32>>>()?;
    (!components.is_empty()).then_some(components)
}
