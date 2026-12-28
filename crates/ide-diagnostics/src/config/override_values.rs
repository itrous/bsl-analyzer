//! The values a metadata override accepts, by any spelling of their names.

use crate::metadata::{DiagnosticSeverityLevel, DiagnosticType, MetadataTag};
use stdx::case::CaseExt;

fn compact_name(s: &str) -> String {
    s.fold_lower().chars().filter(|c| *c != '_').collect()
}

pub(super) fn parse_diagnostic_type(s: &str) -> Option<DiagnosticType> {
    match compact_name(s).as_str() {
        "error" => Some(DiagnosticType::Error),
        "codesmell" => Some(DiagnosticType::CodeSmell),
        "vulnerability" => Some(DiagnosticType::Vulnerability),
        "securityhotspot" => Some(DiagnosticType::SecurityHotspot),
        _ => None,
    }
}

pub(super) fn parse_severity_level(s: &str) -> Option<DiagnosticSeverityLevel> {
    match compact_name(s).as_str() {
        "info" => Some(DiagnosticSeverityLevel::Info),
        "minor" => Some(DiagnosticSeverityLevel::Minor),
        "major" => Some(DiagnosticSeverityLevel::Major),
        "critical" => Some(DiagnosticSeverityLevel::Critical),
        "blocker" => Some(DiagnosticSeverityLevel::Blocker),
        _ => None,
    }
}

pub(super) fn parse_metadata_tag(s: &str) -> Option<MetadataTag> {
    match compact_name(s).as_str() {
        "standard" => Some(MetadataTag::Standard),
        "lockinos" => Some(MetadataTag::Lockinos),
        "sql" => Some(MetadataTag::Sql),
        "performance" => Some(MetadataTag::Performance),
        "brainoverload" => Some(MetadataTag::Brainoverload),
        "badpractice" => Some(MetadataTag::Badpractice),
        "clumsy" => Some(MetadataTag::Clumsy),
        "design" => Some(MetadataTag::Design),
        "suspicious" => Some(MetadataTag::Suspicious),
        "unpredictable" => Some(MetadataTag::Unpredictable),
        "deprecated" => Some(MetadataTag::Deprecated),
        "unused" => Some(MetadataTag::Unused),
        "error" => Some(MetadataTag::Error),
        "localize" => Some(MetadataTag::Localize),
        _ => None,
    }
}
