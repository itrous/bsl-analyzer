use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use bsl_metadata::{MdoType, ModuleType, ObjectBelonging};
use hir::ModuleMetadata;
use ide_db::TextRange;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Minor,
    scope: DiagnosticScope::Bsl,
    modules: &[ModuleType::ObjectModule],
    minutes_to_fix: 1,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Design],
    can_locate_on_project: true,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

/// Characters of the module that carry a finding about the object as a whole.
const MARKED_CHARS: usize = 9;

pub fn from_metadata(metadata: &ModuleMetadata, ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::DocumentRealTimePostingOfCalculations;
    if ctx.is_disabled_with_metadata(code) || metadata.module_type != ModuleType::ObjectModule {
        return Vec::new();
    }
    // An adopted document is reported in the module of the configuration that owns it.
    let Some(document) = metadata.mdo.as_ref().filter(|object| {
        object.mdo_type == MdoType::Document && object.object_belonging == ObjectBelonging::Own
    }) else {
        return Vec::new();
    };
    let posting = document.document_posting;
    if posting.allowed != Some(true) || posting.real_time != Some(true) {
        return Vec::new();
    }
    let Some((_, register)) =
        document.register_records.iter().find(|(kind, _)| *kind == MdoType::CalculationRegister)
    else {
        return Vec::new();
    };

    let end: usize = ctx.file_text().chars().take(MARKED_CHARS).map(char::len_utf8).sum();
    vec![Diagnostic {
        code,
        message: format!(
            "Документ «{}» делает движения по регистру расчёта «{register}», а оперативное \
             проведение у него разрешено. Установите свойство «Оперативное проведение» в \
             «Запретить»",
            document.name
        ),
        severity: ctx.severity(code),
        range: TextRange::new(0.into(), (end as u32).into()),
        tags: ctx.tags(code),
        fixes: vec![],
    }]
}

#[cfg(test)]
mod tests {
    use crate::test_utils::check_config_files;
    use crate::{Diagnostic, DiagnosticCode};

    const MODULE: &str = "Documents/Движение/Ext/ObjectModule.bsl";

    fn check(posting: &str, real_time: &str, register: &str) -> Vec<Diagnostic> {
        let document = format!(
            r#"<MetaDataObject xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><Document uuid="10000000-0000-0000-0000-000000000001"><Properties><Name>Движение</Name><Posting>{posting}</Posting>{real_time}<RegisterRecords><xr:Item xsi:type="xr:MDObjectRef">{register}</xr:Item></RegisterRecords></Properties><ChildObjects/></Document></MetaDataObject>"#
        );
        let header = "<MetaDataObject><Configuration><Properties><Name>Тест</Name></Properties>\
                      <ChildObjects><Document>Движение</Document></ChildObjects>\
                      </Configuration></MetaDataObject>";
        check_config_files(
            &[
                ("Configuration.xml", header),
                ("Documents/Движение.xml", &document),
                (MODULE, "Процедура ОбработкаПроведения(Отказ, Режим)\nКонецПроцедуры\n"),
            ],
            MODULE,
        )
        .into_iter()
        .filter(|d| d.code == DiagnosticCode::DocumentRealTimePostingOfCalculations)
        .collect()
    }

    const ALLOW: &str = "<RealTimePosting>Allow</RealTimePosting>";

    #[test]
    fn reports_real_time_posting_of_a_document_that_writes_a_calculation_register() {
        let found = check("Allow", ALLOW, "CalculationRegister.Начисления");
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(found[0].message.contains("«Начисления»"), "{}", found[0].message);
        assert_eq!(u32::from(found[0].range.end()), 18, "nine letters of two bytes");
    }

    #[test]
    fn stays_silent_without_real_time_posting_or_a_calculation_register() {
        for (posting, real_time, register) in [
            ("Allow", "<RealTimePosting>Deny</RealTimePosting>", "CalculationRegister.Начисления"),
            ("Allow", "", "CalculationRegister.Начисления"),
            ("Deny", ALLOW, "CalculationRegister.Начисления"),
            ("Allow", ALLOW, "AccumulationRegister.Начисления"),
        ] {
            let found = check(posting, real_time, register);
            assert!(found.is_empty(), "{posting} {real_time} {register}: {found:#?}");
        }
    }
}
