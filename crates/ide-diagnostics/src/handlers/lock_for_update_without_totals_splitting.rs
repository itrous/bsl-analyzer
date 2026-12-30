use std::sync::Arc;

use bsl_metadata::{MdoType, ModuleType, Register};
use hir::{Body, Expr, ExprId, ExprIdx, IdConversion, Literal, LocalRange, Stmt};
use stdx::case::eq_ignore_case;

use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Lockinos],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

/// Reports `БлокироватьДляИзменения = Истина` of a record set whose register does not split its
/// totals (#std664). A register that cannot be found, or does not state the property, is silent.
pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::LockForUpdateWithoutTotalsSplitting;
    if ctx.is_disabled_with_metadata(code) {
        return;
    }
    let body = ctx.body();
    for (_, stmt) in body.stmts_iter() {
        let Stmt::Assign { target, value } = stmt else { continue };
        if !matches!(body.expr_idx(*value), Expr::Literal(Literal::Bool(true))) {
            continue;
        }
        let register = match body.expr_idx(*target) {
            Expr::Field { base, field } if is_the_property(field.as_str()) => {
                register_of(ctx, body, *base)
            }
            Expr::Path(name) if is_the_property(name.as_str()) => own_register(ctx, name.as_str()),
            _ => continue,
        };
        let Some(register) = register.filter(|it| it.enable_totals_splitting() == Some(false))
        else {
            continue;
        };
        let Some(range) = ctx.source_map().expr_range(ExprId::from_idx(*target)) else {
            continue;
        };
        acc.push(Diagnostic {
            code,
            message: format!(
                "«БлокироватьДляИзменения» рассчитано на регистр с разделением итогов, а у \
                 регистра «{}» оно выключено (#std664). Разрешите разделение итогов или \
                 установите блокировку объектом `БлокировкаДанных`",
                register.name()
            ),
            severity: ctx.severity(code),
            range,
            tags: ctx.tags(code),
            fixes: vec![],
        });
    }
}

fn is_the_property(name: &str) -> bool {
    eq_ignore_case(name, "БлокироватьДляИзменения") || eq_ignore_case(name, "LockForUpdate")
}

fn is_register_records(name: &str) -> bool {
    eq_ignore_case(name, "Движения") || eq_ignore_case(name, "RegisterRecords")
}

/// The name is declared in the body, so it is not the member of the module's own object.
fn is_declared(ctx: &BodyContext, name: &str) -> bool {
    ctx.body().bindings_iter().any(|(_, binding)| eq_ignore_case(binding.name.as_str(), name))
}

/// The register of the record set module the body belongs to, unless `name` is declared here.
fn own_register(ctx: &BodyContext, name: &str) -> Option<Arc<Register>> {
    let metadata = ctx.module_metadata();
    if metadata.module_type != ModuleType::RecordSetModule || is_declared(ctx, name) {
        return None;
    }
    let own = metadata.register.as_ref()?;
    ctx.resolve_register(own.mdo_type(), own.name())
}

fn register_of(ctx: &BodyContext, body: &Body, record_set: ExprIdx) -> Option<Arc<Register>> {
    let typed = ctx
        .infer()
        .type_id_of_expr(ExprId::from_idx(record_set))
        .and_then(|ty| ctx.record_set_register(ty));
    if typed.is_some() {
        return typed;
    }
    match body.expr_idx(record_set) {
        Expr::Path(name) if is_this_object(name.as_str()) => own_register(ctx, name.as_str()),
        Expr::Field { base, field } if is_own_register_records(ctx, body, *base) => {
            written_register(ctx, field.as_str())
        }
        _ => None,
    }
}

fn is_this_object(name: &str) -> bool {
    eq_ignore_case(name, "ЭтотОбъект") || eq_ignore_case(name, "ThisObject")
}

/// `Движения` or `ЭтотОбъект.Движения` of the document whose object module this is.
fn is_own_register_records(ctx: &BodyContext, body: &Body, expr: ExprIdx) -> bool {
    match body.expr_idx(expr) {
        Expr::Path(name) => is_register_records(name.as_str()) && !is_declared(ctx, name.as_str()),
        Expr::Field { base, field } if is_register_records(field.as_str()) => {
            matches!(body.expr_idx(*base), Expr::Path(name) if is_this_object(name.as_str()))
        }
        _ => false,
    }
}

/// The register named `name` among those that the document of this object module writes.
fn written_register(ctx: &BodyContext, name: &str) -> Option<Arc<Register>> {
    let metadata = ctx.module_metadata();
    if metadata.module_type != ModuleType::ObjectModule {
        return None;
    }
    let document = metadata.mdo.as_ref().filter(|it| it.mdo_type == MdoType::Document)?;
    let mut kinds = document
        .register_records
        .iter()
        .filter(|(_, register)| eq_ignore_case(register, name))
        .map(|(kind, _)| *kind);
    let kind = kinds.next()?;
    // Registers of two kinds may share a name; the collection then does not say which is meant.
    if kinds.next().is_some() {
        return None;
    }
    ctx.resolve_register(kind, name)
}

#[cfg(test)]
mod tests {
    use crate::test_utils::check_config_files;
    use crate::{Diagnostic, DiagnosticCode};

    const DOCUMENT_MODULE: &str = "Documents/Поступление/Ext/ObjectModule.bsl";
    const SET_MODULE: &str = "AccumulationRegisters/Партии/Ext/RecordSetModule.bsl";
    const COMMON_MODULE: &str = "CommonModules/Учет/Ext/Module.bsl";

    /// Findings of `module` with the text `code`, for a register that states `splitting`.
    fn check(module: &str, code: &str, splitting: &str) -> Vec<Diagnostic> {
        let header = "<MetaDataObject><Configuration><Properties><Name>Тест</Name></Properties>\
             <ChildObjects><Document>Поступление</Document>\
             <AccumulationRegister>Партии</AccumulationRegister>\
             <CommonModule>Учет</CommonModule></ChildObjects></Configuration></MetaDataObject>";
        let document = r#"<MetaDataObject xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><Document uuid="10000000-0000-0000-0000-000000000001"><Properties><Name>Поступление</Name><RegisterRecords><xr:Item xsi:type="xr:MDObjectRef">AccumulationRegister.Партии</xr:Item></RegisterRecords></Properties><ChildObjects/></Document></MetaDataObject>"#;
        let register = format!(
            r#"<MetaDataObject><AccumulationRegister uuid="10000000-0000-0000-0000-000000000002"><Properties><Name>Партии</Name><RegisterType>Balance</RegisterType>{splitting}</Properties><ChildObjects/></AccumulationRegister></MetaDataObject>"#
        );
        let common = "<MetaDataObject><CommonModule><Properties><Name>Учет</Name>\
             <Server>true</Server></Properties></CommonModule></MetaDataObject>";
        check_config_files(
            &[
                ("Configuration.xml", header),
                ("Documents/Поступление.xml", document),
                ("AccumulationRegisters/Партии.xml", &register),
                ("CommonModules/Учет.xml", common),
                (module, code),
            ],
            module,
        )
        .into_iter()
        .filter(|d| d.code == DiagnosticCode::LockForUpdateWithoutTotalsSplitting)
        .collect()
    }

    const OFF: &str = "<EnableTotalsSplitting>false</EnableTotalsSplitting>";

    #[test]
    fn reports_the_lock_of_a_register_that_does_not_split_its_totals() {
        for (module, line) in [
            (DOCUMENT_MODULE, "Движения.Партии.БлокироватьДляИзменения = Истина;"),
            (DOCUMENT_MODULE, "ЭтотОбъект.Движения.партии.БлокироватьДляИзменения = Истина;"),
            (DOCUMENT_MODULE, "RegisterRecords.Партии.LockForUpdate = True;"),
            (SET_MODULE, "БлокироватьДляИзменения = Истина;"),
            (SET_MODULE, "ЭтотОбъект.БлокироватьДляИзменения = Истина;"),
            (
                COMMON_MODULE,
                "Набор = РегистрыНакопления.Партии.СоздатьНаборЗаписей();\n\
                 Набор.БлокироватьДляИзменения = Истина;",
            ),
        ] {
            let code = format!("Процедура Провести() Экспорт\n{line}\nКонецПроцедуры\n");
            let found = check(module, &code, OFF);
            assert_eq!(found.len(), 1, "{line}\n{found:#?}");
            assert!(found[0].message.contains("«Партии»"), "{}", found[0].message);
        }
    }

    #[test]
    fn stays_silent_when_totals_are_split_or_nothing_proves_the_register() {
        let line = "Движения.Партии.БлокироватьДляИзменения = Истина;";
        for (module, line, splitting) in [
            (DOCUMENT_MODULE, line, "<EnableTotalsSplitting>true</EnableTotalsSplitting>"),
            (DOCUMENT_MODULE, line, ""),
            (DOCUMENT_MODULE, "Движения.Партии.БлокироватьДляИзменения = Ложь;", OFF),
            (DOCUMENT_MODULE, "Движения.Прочее.БлокироватьДляИзменения = Истина;", OFF),
            (DOCUMENT_MODULE, "БлокироватьДляИзменения = Истина;", OFF),
            (COMMON_MODULE, line, OFF),
        ] {
            let code = format!("Процедура Провести() Экспорт\n{line}\nКонецПроцедуры\n");
            let found = check(module, &code, splitting);
            assert!(found.is_empty(), "{line} {splitting}\n{found:#?}");
        }
        let shadowed = format!("Процедура Провести(Движения) Экспорт\n{line}\nКонецПроцедуры\n");
        assert!(check(DOCUMENT_MODULE, &shadowed, OFF).is_empty());
    }
}
