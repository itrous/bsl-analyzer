use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use ide_db::{BorrowedObjectProblem, TextRange};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 10,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Error],
    can_locate_on_project: true,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

/// Characters of the module that carry a finding about a metadata object.
const MARKED_CHARS: usize = 14;

/// Report the borrowed objects, attributes and other children the base configuration no longer
/// declares as the extension recorded them. The platform refuses to apply such an extension,
/// whether or not its code reads the object.
pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::BorrowedObjectMismatch;
    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }
    let Some(borrowed) = ctx.borrowed_objects() else {
        return Vec::new();
    };
    borrowed
        .mismatches
        .iter()
        .filter(|mismatch| mismatch.module == Some(ctx.file_id))
        .map(|mismatch| {
            let name = &mismatch.full_name;
            let problem = match &mismatch.problem {
                BorrowedObjectProblem::Missing { renamed_to: None } => {
                    format!("В расширяемой конфигурации нет заимствованного объекта «{name}»")
                }
                BorrowedObjectProblem::Missing { renamed_to: Some(base) } => format!(
                    "В расширяемой конфигурации нет заимствованного объекта «{name}»: \
                     он переименован в «{base}»"
                ),
                BorrowedObjectProblem::AnotherObject => format!(
                    "В расширяемой конфигурации под именем «{name}» другой объект: \
                     его идентификатор не совпадает с ExtendedConfigurationObject"
                ),
                BorrowedObjectProblem::LetterCase { base_name } => format!(
                    "Имя заимствованного объекта «{name}» отличается регистром букв \
                     от имени в расширяемой конфигурации: «{base_name}»"
                ),
            };
            let end: usize = ctx.file_text().chars().take(MARKED_CHARS).map(char::len_utf8).sum();
            Diagnostic {
                code,
                message: format!("{problem}. Описание в расширении: {}", mismatch.descriptor),
                severity: ctx.severity(code),
                range: TextRange::new(0.into(), (end as u32).into()),
                tags: ctx.tags(code),
                fixes: vec![],
            }
        })
        .collect()
}
