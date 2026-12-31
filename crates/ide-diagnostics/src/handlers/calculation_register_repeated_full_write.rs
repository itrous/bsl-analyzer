use std::sync::Arc;

use bsl_metadata::{MdoType, ModuleType, Register};
use hir::ModuleMetadata;
use stdx::case::eq_ignore_case;

use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};

mod flow;
mod state;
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
/// The records are followed through the local methods of the module, so the calculation and either
/// write may stand in different methods. Whatever cannot be followed keeps the rule silent.
pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::CalculationRegisterRepeatedFullWrite;
    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }
    let registers = registers_with_action_period(&ctx.module_metadata(), ctx);
    if registers.is_empty() {
        return Vec::new();
    }
    let bodies = ctx.module_bodies();
    flow::repeated_full_writes(ctx, &bodies, &registers)
        .into_iter()
        .filter_map(|write| {
            let range = bodies.source_map(write.method)?.expr_range(write.call)?;
            let name = registers[write.register].name();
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

/// The calculation registers with an action period among those the document of this object module
/// writes. A name shared with a register of another kind does not say which one is meant.
fn registers_with_action_period(
    metadata: &ModuleMetadata,
    ctx: &DiagnosticsContext,
) -> Vec<Arc<Register>> {
    if metadata.module_type != ModuleType::ObjectModule {
        return Vec::new();
    }
    let Some(document) = metadata.mdo.as_ref().filter(|it| it.mdo_type == MdoType::Document) else {
        return Vec::new();
    };
    let records = document.register_records();
    records
        .iter()
        .filter(|(kind, name)| {
            *kind == MdoType::CalculationRegister
                && records.iter().filter(|(_, other)| eq_ignore_case(other, name)).count() == 1
        })
        .filter_map(|(kind, name)| ctx.resolve_register(*kind, name))
        .filter(|register| register.action_period() == Some(true))
        .collect()
}
