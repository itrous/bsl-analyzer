use bsl_metadata::MdoType;
use hir::{LocalRange, Name};

use crate::define_metadata;
use crate::metadata::*;
use crate::{AnalysisContext, Diagnostic, DiagnosticCode};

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

/// Formats `БлокироватьДляИзменения = Истина` on a record set whose register(s) disable totals
/// splitting (`#std664` for accumulation registers, `#std663` for accounting registers).
pub fn from_hir(
    registers: &[(MdoType, Name)],
    range: LocalRange,
    ctx: &AnalysisContext,
) -> Option<Diagnostic<LocalRange>> {
    let code = DiagnosticCode::LockForUpdateWithoutTotalsSplitting;
    if ctx.is_disabled_with_metadata(code) || registers.is_empty() {
        return None;
    }

    let has_accum = registers.iter().any(|(kind, _)| *kind == MdoType::AccumulationRegister);
    let has_acct = registers.iter().any(|(kind, _)| *kind == MdoType::AccountingRegister);
    let std_ref = match (has_accum, has_acct) {
        (true, true) => "#std664, #std663",
        (false, true) => "#std663",
        _ => "#std664",
    };

    let message = if registers.len() == 1 {
        format!(
            "«БлокироватьДляИзменения» рассчитано на регистр с разделением итогов, а у \
             регистра «{}» оно выключено ({std_ref}). Разрешите разделение итогов или \
             установите блокировку объектом `БлокировкаДанных`",
            registers[0].1.as_str()
        )
    } else {
        let names = registers
            .iter()
            .map(|(_, name)| format!("«{}»", name.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "«БлокироватьДляИзменения» рассчитано на регистр с разделением итогов, а у \
             регистров {names} оно выключено ({std_ref}). Разрешите разделение итогов или \
             установите блокировку объектом `БлокировкаДанных`"
        )
    };

    crate::simple_hir_diagnostic(code, message, range, ctx)
}

#[cfg(test)]
mod tests {
    use crate::test_utils::check_config_files;
    use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig};

    const DOCUMENT_MODULE: &str = "Documents/Поступление/Ext/ObjectModule.bsl";
    const SET_MODULE: &str = "AccumulationRegisters/Партии/Ext/RecordSetModule.bsl";
    const ACCT_SET_MODULE: &str = "AccountingRegisters/Хозрасчетный/Ext/RecordSetModule.bsl";
    const COMMON_MODULE: &str = "CommonModules/Учет/Ext/Module.bsl";

    const OFF: &str = "<EnableTotalsSplitting>false</EnableTotalsSplitting>";
    const ON: &str = "<EnableTotalsSplitting>true</EnableTotalsSplitting>";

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

    #[test]
    fn reports_the_lock_of_a_register_that_does_not_split_its_totals() {
        for (module, line) in [
            (DOCUMENT_MODULE, "Движения.Партии.БлокироватьДляИзменения = Истина;"),
            (DOCUMENT_MODULE, "ЭтотОбъект.Движения.партии.БлокироватьДляИзменения = Истина;"),
            (DOCUMENT_MODULE, "RegisterRecords.Партии.LockForUpdate = True;"),
            (DOCUMENT_MODULE, "Набор = Движения.Партии;\nНабор.БлокироватьДляИзменения = Истина;"),
            (SET_MODULE, "БлокироватьДляИзменения = Истина;"),
            (SET_MODULE, "ЭтотОбъект.БлокироватьДляИзменения = Истина;"),
            (
                COMMON_MODULE,
                "Набор = РегистрыНакопления.Партии.СоздатьНаборЗаписей();\n\
                 Набор.БлокироватьДляИзменения = Истина;",
            ),
            (
                COMMON_MODULE,
                "Док = Документы.Поступление.СоздатьДокумент();\n\
                 Док.Движения.Партии.БлокироватьДляИзменения = Истина;",
            ),
        ] {
            let code = format!("Процедура Провести() Экспорт\n{line}\nКонецПроцедуры\n");
            let found = check(module, &code, OFF);
            assert_eq!(found.len(), 1, "{line}\n{found:#?}");
            assert!(found[0].message.contains("«Партии»"), "{}", found[0].message);
            assert!(found[0].message.contains("#std664"), "{}", found[0].message);
        }
    }

    #[test]
    fn reports_accounting_register_with_std663() {
        let header = "<MetaDataObject><Configuration><Properties><Name>Тест</Name></Properties>\
             <ChildObjects><Document>Операция</Document>\
             <AccountingRegister>Хозрасчетный</AccountingRegister>\
             <CommonModule>Учет</CommonModule></ChildObjects></Configuration></MetaDataObject>";
        let document = r#"<MetaDataObject xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><Document uuid="10000000-0000-0000-0000-000000000011"><Properties><Name>Операция</Name><RegisterRecords><xr:Item xsi:type="xr:MDObjectRef">AccountingRegister.Хозрасчетный</xr:Item></RegisterRecords></Properties><ChildObjects/></Document></MetaDataObject>"#;
        let register = r#"<MetaDataObject><AccountingRegister uuid="10000000-0000-0000-0000-000000000012"><Properties><Name>Хозрасчетный</Name><EnableTotalsSplitting>false</EnableTotalsSplitting></Properties><ChildObjects/></AccountingRegister></MetaDataObject>"#;
        let common = "<MetaDataObject><CommonModule><Properties><Name>Учет</Name>\
             <Server>true</Server></Properties></CommonModule></MetaDataObject>";

        for (module, line) in [
            (
                "Documents/Операция/Ext/ObjectModule.bsl",
                "Движения.Хозрасчетный.БлокироватьДляИзменения = Истина;",
            ),
            (ACCT_SET_MODULE, "БлокироватьДляИзменения = Истина;"),
            (
                COMMON_MODULE,
                "Набор = РегистрыБухгалтерии.Хозрасчетный.СоздатьНаборЗаписей();\n\
                 Набор.БлокироватьДляИзменения = Истина;",
            ),
        ] {
            let code = format!("Процедура Провести() Экспорт\n{line}\nКонецПроцедуры\n");
            let found: Vec<_> = check_config_files(
                &[
                    ("Configuration.xml", header),
                    ("Documents/Операция.xml", document),
                    ("AccountingRegisters/Хозрасчетный.xml", register),
                    ("CommonModules/Учет.xml", common),
                    (module, &code),
                ],
                module,
            )
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::LockForUpdateWithoutTotalsSplitting)
            .collect();
            assert_eq!(found.len(), 1, "{line}\n{found:#?}");
            assert!(found[0].message.contains("«Хозрасчетный»"), "{}", found[0].message);
            assert!(found[0].message.contains("#std663"), "{}", found[0].message);
        }
    }

    #[test]
    fn stays_silent_when_totals_are_split_or_nothing_proves_the_register() {
        let line = "Движения.Партии.БлокироватьДляИзменения = Истина;";
        for (module, line, splitting) in [
            (DOCUMENT_MODULE, line, ON),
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
    }

    #[test]
    fn respects_shadowing_of_this_object_register_records_and_property_name() {
        for (module, code) in [
            (
                DOCUMENT_MODULE,
                "Процедура Провести(Движения) Экспорт\n\
                     Движения.Партии.БлокироватьДляИзменения = Истина;\n\
                 КонецПроцедуры\n",
            ),
            (
                DOCUMENT_MODULE,
                "Процедура Провести(ЭтотОбъект) Экспорт\n\
                     ЭтотОбъект.Движения.Партии.БлокироватьДляИзменения = Истина;\n\
                 КонецПроцедуры\n",
            ),
            (
                DOCUMENT_MODULE,
                "Процедура Провести(ЧужойДок) Экспорт\n\
                     Движения = ЧужойДок.Движения;\n\
                     Движения.Партии.БлокироватьДляИзменения = Истина;\n\
                 КонецПроцедуры\n",
            ),
            (
                SET_MODULE,
                "Перем БлокироватьДляИзменения;\n\
                 Процедура П() Экспорт\n\
                     БлокироватьДляИзменения = Истина;\n\
                 КонецПроцедуры\n",
            ),
            (
                SET_MODULE,
                "Процедура П() Экспорт\n\
                     Перем БлокироватьДляИзменения;\n\
                     БлокироватьДляИзменения = Истина;\n\
                 КонецПроцедуры\n",
            ),
            (
                SET_MODULE,
                "Процедура П(ЭтотОбъект) Экспорт\n\
                     ЭтотОбъект.БлокироватьДляИзменения = Истина;\n\
                 КонецПроцедуры\n",
            ),
        ] {
            let found = check(module, code, OFF);
            assert!(found.is_empty(), "shadowed name must not fire:\n{code}\n{found:#?}");
        }
    }

    #[test]
    fn flow_sensitive_paths_and_early_return_do_not_false_positive() {
        let early_return = "\
Процедура П(Флаг) Экспорт
    Набор = Новый Структура(\"БлокироватьДляИзменения\");
    Если Флаг Тогда
        Набор = РегистрыНакопления.Партии.СоздатьНаборЗаписей();
        Возврат;
    КонецЕсли;
    Набор.БлокироватьДляИзменения = Истина;
КонецПроцедуры
";
        assert!(
            check(COMMON_MODULE, early_return, OFF).is_empty(),
            "dead branch before return must not poison post-if write"
        );

        let mixed_branches = "\
Процедура П(Флаг) Экспорт
    Если Флаг Тогда
        Набор = РегистрыНакопления.Партии.СоздатьНаборЗаписей();
    Иначе
        Набор = Новый Структура(\"БлокироватьДляИзменения\");
    КонецЕсли;
    Набор.БлокироватьДляИзменения = Истина;
КонецПроцедуры
";
        assert!(
            check(COMMON_MODULE, mixed_branches, OFF).is_empty(),
            "branch with non-register value must keep the check silent"
        );

        let possible_rebind = "\
Процедура Подменить(Значение)
    Значение = Новый Структура(\"БлокироватьДляИзменения\");
КонецПроцедуры

Процедура П() Экспорт
    Набор = РегистрыНакопления.Партии.СоздатьНаборЗаписей();
    Подменить(Набор);
    Набор.БлокироватьДляИзменения = Истина;
КонецПроцедуры
";
        assert!(
            check(COMMON_MODULE, possible_rebind, OFF).is_empty(),
            "by-ref call may rebind the local before the lock"
        );

        let aliased_by_ref_params = "\
Процедура Подготовить(Первый, Второй)
    Первый = Движения.Партии;
    Второй = Новый Структура(\"БлокироватьДляИзменения\");
    Первый.БлокироватьДляИзменения = Истина;
КонецПроцедуры
Процедура П() Экспорт
    Х = Неопределено;
    Подготовить(Х, Х);
КонецПроцедуры
";
        assert!(
            check(DOCUMENT_MODULE, aliased_by_ref_params, OFF).is_empty(),
            "aliased by-ref parameters may overwrite the receiver through the other parameter"
        );

        let user_fn_dead_branch_return = "\
Функция ПолучитьЦель(Знач Флаг)
    Рез = Новый Структура(\"БлокироватьДляИзменения\");
    Если Флаг Тогда
        Рез = Движения.Партии;
        ВызватьИсключение \"Отказ\";
    КонецЕсли;
    Возврат Рез;
КонецФункции
Процедура П() Экспорт
    Цель = ПолучитьЦель(Ложь);
    Цель.БлокироватьДляИзменения = Истина;
КонецПроцедуры
";
        assert!(
            check(DOCUMENT_MODULE, user_fn_dead_branch_return, OFF).is_empty(),
            "user function return type is not flow-proved across throwing branches"
        );
    }

    #[test]
    fn unreachable_register_records_member_does_not_trigger_readonly_assignment() {
        let header = "<MetaDataObject><Configuration><Properties><Name>Тест</Name></Properties>\
             <ChildObjects><Document>Поступление</Document>\
             <AccumulationRegister>Партии</AccumulationRegister></ChildObjects></Configuration></MetaDataObject>";
        let document = r#"<MetaDataObject xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><Document uuid="10000000-0000-0000-0000-000000000001"><Properties><Name>Поступление</Name><RegisterRecords><xr:Item xsi:type="xr:MDObjectRef">AccumulationRegister.Партии</xr:Item></RegisterRecords></Properties><ChildObjects/></Document></MetaDataObject>"#;
        let register = r#"<MetaDataObject><AccumulationRegister uuid="10000000-0000-0000-0000-000000000002"><Properties><Name>Партии</Name><RegisterType>Balance</RegisterType><EnableTotalsSplitting>false</EnableTotalsSplitting></Properties><ChildObjects/></AccumulationRegister></MetaDataObject>"#;

        let readonly_in = |code: &str| {
            check_config_files(
                &[
                    ("Configuration.xml", header),
                    ("Documents/Поступление.xml", document),
                    ("AccumulationRegisters/Партии.xml", register),
                    (DOCUMENT_MODULE, code),
                ],
                DOCUMENT_MODULE,
            )
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::ReadOnlyPropertyAssignment)
            .collect::<Vec<_>>()
        };

        for (label, code) in [
            (
                "direct structure before dead return branch",
                "Процедура П(Флаг) Экспорт\n\
                     Цель = Новый Структура(\"Отбор\");\n\
                     Если Флаг Тогда\n\
                         Цель = Движения.Партии;\n\
                         Возврат;\n\
                     КонецЕсли;\n\
                     Цель.Отбор = Истина;\n\
                 КонецПроцедуры\n",
            ),
            (
                "ternary structure before dead return branch",
                "Процедура П(Флаг, ВыборПервого) Экспорт\n\
                     Цель = ?(ВыборПервого, Новый Структура(\"Отбор\", 1), Новый Структура(\"Отбор\", 2));\n\
                     Если Флаг Тогда\n\
                         Цель = Движения.Партии;\n\
                         Возврат;\n\
                     КонецЕсли;\n\
                     Цель.Отбор = Истина;\n\
                 КонецПроцедуры\n",
            ),
            (
                "undocumented parameter before dead return branch",
                "Процедура П(Цель, Флаг) Экспорт\n\
                     Если Флаг Тогда\n\
                         Цель = Движения.Партии;\n\
                         Возврат;\n\
                     КонецЕсли;\n\
                     Цель.Отбор = Истина;\n\
                 КонецПроцедуры\n",
            ),
            (
                "copied local after dead return branch",
                "Процедура П(Флаг) Экспорт\n\
                     Цель = Новый Структура(\"Отбор\");\n\
                     Если Флаг Тогда\n\
                         Цель = Движения.Партии;\n\
                         Возврат;\n\
                     КонецЕсли;\n\
                     Копия = Цель;\n\
                     Копия.Отбор = Истина;\n\
                 КонецПроцедуры\n",
            ),
            (
                "Structure.Property structure before dead return branch",
                "Процедура П(Флаг) Экспорт\n\
                     Пакет = Новый Структура(\"Ключ\", Новый Структура(\"Отбор\"));\n\
                     Цель = Неопределено;\n\
                     Пакет.Свойство(\"Ключ\", Цель);\n\
                     Если Флаг Тогда\n\
                         Цель = Движения.Партии;\n\
                         Возврат;\n\
                     КонецЕсли;\n\
                     Цель.Отбор = Истина;\n\
                 КонецПроцедуры\n",
            ),
            (
                "loop back-edge structure write with dead return branch",
                "Процедура П(Флаг) Экспорт\n\
                     Цель = Неопределено;\n\
                     Для Инд = 1 По 2 Цикл\n\
                         Если Флаг Тогда\n\
                             Цель = Движения.Партии;\n\
                             Возврат;\n\
                         КонецЕсли;\n\
                         Если Цель <> Неопределено Тогда\n\
                             Цель.Отбор = Истина;\n\
                         КонецЕсли;\n\
                         Цель = Новый Структура(\"Отбор\");\n\
                     КонецЦикла;\n\
                 КонецПроцедуры\n",
            ),
        ] {
            let found = readonly_in(code);
            assert!(
                found.is_empty(),
                "{label} must not trigger ReadOnlyPropertyAssignment:\n{found:#?}"
            );
        }

        // Guarded conditional assignment keeps reporting read-only property writes.
        let guarded_undefined = "\
Процедура П(Флаг) Экспорт
    Набор = Неопределено;
    Если Флаг Тогда
        Набор = РегистрыНакопления.Партии.СоздатьНаборЗаписей();
    КонецЕсли;
    Если Набор <> Неопределено Тогда
        Набор.Отбор = Истина;
    КонецЕсли;
КонецПроцедуры
";
        assert_eq!(
            readonly_in(guarded_undefined).len(),
            1,
            "guarded non-Undefined write to read-only property must still report"
        );

        // Out-argument assignment via `Структура.Свойство` keeps reporting read-only writes
        // regardless of the previous value of the variable.
        let property_out_arg = "\
Процедура П() Экспорт
    Пакет = Новый Структура(\"ОбъектЗапроса\", Новый Запрос);
    Зап = Неопределено;
    Пакет.Свойство(\"ОбъектЗапроса\", Зап);
    Зап.Параметры = Новый Структура;
КонецПроцедуры
";
        assert_eq!(
            readonly_in(property_out_arg).len(),
            1,
            "Structure.Property out-argument write to read-only property must still report"
        );
        assert_eq!(
            readonly_in(&property_out_arg.replace("Зап = Неопределено;", "Зап = 0;")).len(),
            1,
            "Structure.Property out-argument write after non-empty init must still report"
        );

        // Chained read-only write through a refined root keeps reporting.
        let refined_query = "\
Процедура П() Экспорт
    Зап = Новый Запрос;
    Зап.Текст = \"ВЫБРАТЬ 1 КАК Число\";
    Зап.Выполнить().Колонки = Неопределено;
КонецПроцедуры
";
        assert_eq!(
            readonly_in(refined_query).len(),
            1,
            "refined Query root chain must keep reporting ReadOnlyPropertyAssignment"
        );
    }

    #[test]
    fn for_each_over_register_records_requires_every_register_to_disable_splitting() {
        let check_two = |second_splitting: &str| {
            let header = "<MetaDataObject><Configuration><Properties><Name>Тест</Name></Properties>\
                 <ChildObjects><Document>Поступление</Document>\
                 <AccumulationRegister>Партии</AccumulationRegister>\
                 <AccumulationRegister>Резервы</AccumulationRegister></ChildObjects></Configuration></MetaDataObject>";
            let document = r#"<MetaDataObject xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><Document uuid="10000000-0000-0000-0000-000000000021"><Properties><Name>Поступление</Name><RegisterRecords><xr:Item xsi:type="xr:MDObjectRef">AccumulationRegister.Партии</xr:Item><xr:Item xsi:type="xr:MDObjectRef">AccumulationRegister.Резервы</xr:Item></RegisterRecords></Properties><ChildObjects/></Document></MetaDataObject>"#;
            let reg1 = r#"<MetaDataObject><AccumulationRegister uuid="10000000-0000-0000-0000-000000000022"><Properties><Name>Партии</Name><RegisterType>Balance</RegisterType><EnableTotalsSplitting>false</EnableTotalsSplitting></Properties><ChildObjects/></AccumulationRegister></MetaDataObject>"#;
            let reg2 = format!(
                r#"<MetaDataObject><AccumulationRegister uuid="10000000-0000-0000-0000-000000000023"><Properties><Name>Резервы</Name><RegisterType>Balance</RegisterType>{second_splitting}</Properties><ChildObjects/></AccumulationRegister></MetaDataObject>"#
            );
            let code = "\
Процедура Провести() Экспорт
    Для Каждого Набор Из Движения Цикл
        Набор.БлокироватьДляИзменения = Истина;
    КонецЦикла;
КонецПроцедуры
";
            check_config_files(
                &[
                    ("Configuration.xml", header),
                    ("Documents/Поступление.xml", document),
                    ("AccumulationRegisters/Партии.xml", reg1),
                    ("AccumulationRegisters/Резервы.xml", &reg2),
                    (DOCUMENT_MODULE, code),
                ],
                DOCUMENT_MODULE,
            )
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::LockForUpdateWithoutTotalsSplitting)
            .collect::<Vec<_>>()
        };

        let both_off = check_two(OFF);
        assert_eq!(both_off.len(), 1, "{both_off:#?}");
        assert!(both_off[0].message.contains("«Партии»"), "{}", both_off[0].message);
        assert!(both_off[0].message.contains("«Резервы»"), "{}", both_off[0].message);

        assert!(
            check_two(ON).is_empty(),
            "when one register splits totals, a loop over all record sets must stay silent"
        );

        let check_overwritten = |second_splitting: &str| {
            let header = "<MetaDataObject><Configuration><Properties><Name>Тест</Name></Properties>\
                 <ChildObjects><Document>Поступление</Document>\
                 <AccumulationRegister>Партии</AccumulationRegister>\
                 <AccumulationRegister>Резервы</AccumulationRegister></ChildObjects></Configuration></MetaDataObject>";
            let document = r#"<MetaDataObject xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><Document uuid="10000000-0000-0000-0000-000000000021"><Properties><Name>Поступление</Name><RegisterRecords><xr:Item xsi:type="xr:MDObjectRef">AccumulationRegister.Партии</xr:Item><xr:Item xsi:type="xr:MDObjectRef">AccumulationRegister.Резервы</xr:Item></RegisterRecords></Properties><ChildObjects/></Document></MetaDataObject>"#;
            let reg1 = r#"<MetaDataObject><AccumulationRegister uuid="10000000-0000-0000-0000-000000000022"><Properties><Name>Партии</Name><RegisterType>Balance</RegisterType><EnableTotalsSplitting>false</EnableTotalsSplitting></Properties><ChildObjects/></AccumulationRegister></MetaDataObject>"#;
            let reg2 = format!(
                r#"<MetaDataObject><AccumulationRegister uuid="10000000-0000-0000-0000-000000000023"><Properties><Name>Резервы</Name><RegisterType>Balance</RegisterType>{second_splitting}</Properties><ChildObjects/></AccumulationRegister></MetaDataObject>"#
            );
            let code = "\
Процедура Провести() Экспорт
    Для Каждого Набор Из Движения Цикл
        Набор = Движения.Партии;
        Набор.БлокироватьДляИзменения = Истина;
    КонецЦикла;
КонецПроцедуры
";
            check_config_files(
                &[
                    ("Configuration.xml", header),
                    ("Documents/Поступление.xml", document),
                    ("AccumulationRegisters/Партии.xml", reg1),
                    ("AccumulationRegisters/Резервы.xml", &reg2),
                    (DOCUMENT_MODULE, code),
                ],
                DOCUMENT_MODULE,
            )
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::LockForUpdateWithoutTotalsSplitting)
            .collect::<Vec<_>>()
        };

        let overwritten_off = check_overwritten(OFF);
        assert_eq!(overwritten_off.len(), 1, "{overwritten_off:#?}");
        assert!(overwritten_off[0].message.contains("«Партии»"), "{}", overwritten_off[0].message);
        assert!(
            !overwritten_off[0].message.contains("Резервы"),
            "overwritten loop variable must not include killed loop element: {}",
            overwritten_off[0].message
        );
        let overwritten_on = check_overwritten(ON);
        assert_eq!(
            overwritten_on.len(),
            1,
            "unconditional overwrite to Партии must still report when Резервы splits totals:\n{overwritten_on:#?}"
        );
    }

    #[test]
    fn extension_merge_uses_base_module_declarations_unreachable_standalone() {
        use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
        use ide_db::RootDatabaseImpl;
        use vfs::{FileId, FileSet, VfsPath};

        let run_pair = |base_text: &str, ext_text: &str| {
            let temp = stdx::test_temp::tempdir().unwrap();
            let main_root = temp.path().join("src/cf");
            let ext_root = temp.path().join("src/cfe/Расш");
            std::fs::create_dir_all(main_root.join("AccumulationRegisters/Партии/Ext")).unwrap();
            std::fs::create_dir_all(ext_root.join("AccumulationRegisters/Партии/Ext")).unwrap();

            std::fs::write(
                main_root.join("Configuration.xml"),
                "<MetaDataObject><Configuration><Properties><Name>База</Name></Properties>\
                 <ChildObjects><AccumulationRegister>Партии</AccumulationRegister></ChildObjects></Configuration></MetaDataObject>",
            )
            .unwrap();
            std::fs::write(
                main_root.join("AccumulationRegisters/Партии.xml"),
                r#"<MetaDataObject><AccumulationRegister uuid="10000000-0000-0000-0000-000000000051"><Properties><Name>Партии</Name><RegisterType>Balance</RegisterType><EnableTotalsSplitting>false</EnableTotalsSplitting></Properties><ChildObjects/></AccumulationRegister></MetaDataObject>"#,
            )
            .unwrap();
            std::fs::write(
                ext_root.join("Configuration.xml"),
                "<MetaDataObject><Configuration><Properties><Name>Расш</Name></Properties>\
                 <ChildObjects><AccumulationRegister>Партии</AccumulationRegister></ChildObjects></Configuration></MetaDataObject>",
            )
            .unwrap();
            std::fs::write(
                ext_root.join("AccumulationRegisters/Партии.xml"),
                r#"<MetaDataObject><AccumulationRegister uuid="10000000-0000-0000-0000-000000000052"><Properties><Name>Партии</Name><ObjectBelonging>Adopted</ObjectBelonging><ExtendedConfigurationObject>10000000-0000-0000-0000-000000000051</ExtendedConfigurationObject></Properties><ChildObjects/></AccumulationRegister></MetaDataObject>"#,
            )
            .unwrap();

            let mut db = RootDatabaseImpl::new();
            db.set_all_config_paths(
                vec![(None, main_root.clone()), (Some("Расш".to_string()), ext_root.clone())],
                Some(bsl_metadata::ExtensionScope::InfoBase),
            );

            let main_file = FileId(0);
            let ext_file = FileId(1);
            let mut file_set = FileSet::new();
            file_set.insert(
                main_file,
                VfsPath::new(
                    main_root
                        .join("AccumulationRegisters/Партии/Ext/RecordSetModule.bsl")
                        .to_string_lossy()
                        .as_ref(),
                ),
            );
            file_set.insert(
                ext_file,
                VfsPath::new(
                    ext_root
                        .join("AccumulationRegisters/Партии/Ext/RecordSetModule.bsl")
                        .to_string_lossy()
                        .as_ref(),
                ),
            );
            db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
            db.set_file_source_root(main_file, SourceRootId(0));
            db.set_file_source_root(ext_file, SourceRootId(0));
            db.set_file_text(main_file, base_text);
            db.set_file_text(ext_file, ext_text);
            assert!(
                ide_db::weaving_target(&db, ext_file).is_some(),
                "fixture must pair extension module to base module"
            );

            let cfg = DiagnosticsConfig::all_enabled();
            let config_path_input = ide_db::configuration_path_for_file(&db, ext_file);
            let provider = ide_db::SalsaProvider::new(&db, config_path_input);
            let standalone_ctx = crate::DiagnosticsContext::new(&cfg, ext_file, &provider);
            let standalone: Vec<_> = crate::diagnostics(&standalone_ctx)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::LockForUpdateWithoutTotalsSplitting)
                .collect();
            let merged: Vec<_> = crate::file_diagnostics(&db, ext_file, &cfg)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::LockForUpdateWithoutTotalsSplitting)
                .collect();
            (standalone, merged)
        };

        // Effective pass (`&ИзменениеИКонтроль` + `#Вставка`): standalone keeps `#Вставка` raw
        // (0 findings), while the merged effective pass splices it and reports the lock (1).
        let (standalone_insert, merged_insert) = run_pair(
            "Процедура Провести() Экспорт\n\
                 Сообщить(1);\n\
             КонецПроцедуры\n",
            "&ИзменениеИКонтроль(\"Провести\")\n\
             Процедура Расш_Провести()\n\
                 #Вставка\n\
                 БлокироватьДляИзменения = Истина;\n\
                 #КонецВставки\n\
                 Сообщить(1);\n\
             КонецПроцедуры\n",
        );
        assert!(
            standalone_insert.is_empty(),
            "standalone does not lower #Вставка:\n{standalone_insert:#?}"
        );
        assert_eq!(
            merged_insert.len(),
            1,
            "effective pass must report inserted lock:\n{merged_insert:#?}"
        );

        // Effective pass with base `Перем БлокироватьДляИзменения;`: base variable shadows the
        // record-set property inside `#Вставка`, suppressing the finding that fired above.
        let (_, merged_insert_shadowed) = run_pair(
            "Перем БлокироватьДляИзменения;\n\
             Процедура Провести() Экспорт\n\
                 Сообщить(1);\n\
             КонецПроцедуры\n",
            "&ИзменениеИКонтроль(\"Провести\")\n\
             Процедура Расш_Провести()\n\
                 #Вставка\n\
                 БлокироватьДляИзменения = Истина;\n\
                 #КонецВставки\n\
                 Сообщить(1);\n\
             КонецПроцедуры\n",
        );
        assert!(
            merged_insert_shadowed.is_empty(),
            "effective pass must see base module variable:\n{merged_insert_shadowed:#?}"
        );

        // Weaving pass (`&Вместо`): standalone does not see base `Перем БлокироватьДляИзменения;`
        // (reports 1), while extension weaving suppresses it using the base declaration (0).
        let (standalone_instead, merged_instead) = run_pair(
            "Перем БлокироватьДляИзменения;\n\
             Процедура Провести() Экспорт\n\
                 Сообщить(1);\n\
             КонецПроцедуры\n",
            "&Вместо(\"Провести\")\n\
             Процедура Расш_Провести()\n\
                 БлокироватьДляИзменения = Истина;\n\
             КонецПроцедуры\n",
        );
        assert_eq!(
            standalone_instead.len(),
            1,
            "standalone &Вместо must report without base var:\n{standalone_instead:#?}"
        );
        assert!(
            merged_instead.is_empty(),
            "weaving pass must suppress using base module variable:\n{merged_instead:#?}"
        );
    }
}
