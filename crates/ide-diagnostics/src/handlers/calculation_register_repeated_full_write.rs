use bsl_metadata::ModuleType;

use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};

#[cfg(test)]
mod tests;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Bsl,
    modules: &[ModuleType::ObjectModule],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Performance],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

/// Reports a write of the document's calculation register records that rebuilds the table of the
/// actual action period although only the resources changed since the previous such write.
///
/// The interprocedural CFG flow runs in `hir-ty`; this handler projects the resulting sites to
/// diagnostics.
pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::CalculationRegisterRepeatedFullWrite;
    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }
    let writes = ctx.calculation_register_repeated_full_writes();
    if writes.is_empty() {
        return Vec::new();
    }
    let bodies = ctx.module_bodies();
    writes
        .into_iter()
        .filter_map(|write| {
            let range = bodies.source_map(write.method)?.expr_range(write.call)?;
            let name = &write.register_name;
            crate::simple_hir_diagnostic(
                code,
                format!(
                    "Набор записей регистра расчёта «{name}» уже записан, и с тех пор изменились \
                     только ресурсы. Повторная запись без `ТолькоЗапись` заново рассчитывает \
                     фактический период действия. Используйте `Записать(, Истина)`"
                ),
                range,
                ctx.analysis(),
            )
        })
        .collect()
}
