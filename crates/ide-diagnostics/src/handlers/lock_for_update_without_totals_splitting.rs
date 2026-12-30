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
    }

    #[test]
    fn extension_change_and_validate_sees_base_and_inserted_assignments() {
        use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
        use ide_db::RootDatabaseImpl;
        use vfs::{FileId, FileSet, VfsPath};

        let run_pair = |base_text: &str, ext_text: &str| {
            let temp = stdx::test_temp::tempdir().unwrap();
            let main_root = temp.path().join("src/cf");
            let ext_root = temp.path().join("src/cfe/Расш");
            std::fs::create_dir_all(main_root.join("CommonModules/Учет/Ext")).unwrap();
            std::fs::create_dir_all(main_root.join("AccumulationRegisters")).unwrap();
            std::fs::create_dir_all(ext_root.join("CommonModules/Учет/Ext")).unwrap();

            std::fs::write(
                main_root.join("Configuration.xml"),
                "<MetaDataObject><Configuration><Properties><Name>База</Name></Properties>\
                 <ChildObjects><AccumulationRegister>Партии</AccumulationRegister>\
                 <CommonModule>Учет</CommonModule></ChildObjects></Configuration></MetaDataObject>",
            )
            .unwrap();
            std::fs::write(
                main_root.join("AccumulationRegisters/Партии.xml"),
                r#"<MetaDataObject><AccumulationRegister uuid="10000000-0000-0000-0000-000000000051"><Properties><Name>Партии</Name><RegisterType>Balance</RegisterType><EnableTotalsSplitting>false</EnableTotalsSplitting></Properties><ChildObjects/></AccumulationRegister></MetaDataObject>"#,
            )
            .unwrap();
            std::fs::write(
                main_root.join("CommonModules/Учет.xml"),
                "<MetaDataObject><CommonModule><Properties><Name>Учет</Name><Server>true</Server></Properties></CommonModule></MetaDataObject>",
            )
            .unwrap();
            std::fs::write(
                ext_root.join("Configuration.xml"),
                "<MetaDataObject><Configuration><Properties><Name>Расш</Name></Properties>\
                 <ChildObjects><CommonModule>Учет</CommonModule></ChildObjects></Configuration></MetaDataObject>",
            )
            .unwrap();
            std::fs::write(
                ext_root.join("CommonModules/Учет.xml"),
                "<MetaDataObject><CommonModule><Properties><Name>Учет</Name><ObjectBelonging>Adopted</ObjectBelonging><Server>true</Server></Properties></CommonModule></MetaDataObject>",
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
                    main_root.join("CommonModules/Учет/Ext/Module.bsl").to_string_lossy().as_ref(),
                ),
            );
            file_set.insert(
                ext_file,
                VfsPath::new(
                    ext_root.join("CommonModules/Учет/Ext/Module.bsl").to_string_lossy().as_ref(),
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

            crate::file_diagnostics(&db, ext_file, &DiagnosticsConfig::all_enabled())
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::LockForUpdateWithoutTotalsSplitting)
                .collect::<Vec<_>>()
        };

        // Extension replaces the local with a structure before the lock -> must not report.
        let overwritten = run_pair(
            "Процедура Провести() Экспорт\n\
                 Набор = РегистрыНакопления.Партии.СоздатьНаборЗаписей();\n\
                 Набор.БлокироватьДляИзменения = Истина;\n\
             КонецПроцедуры\n",
            "&ИзменениеИКонтроль(\"Провести\")\n\
             Процедура Расш_Провести()\n\
                 Набор = РегистрыНакопления.Партии.СоздатьНаборЗаписей();\n\
                 #Вставка\n\
                 Набор = Новый Структура(\"БлокироватьДляИзменения\");\n\
                 #КонецВставки\n\
                 Набор.БлокироватьДляИзменения = Истина;\n\
             КонецПроцедуры\n",
        );
        assert!(overwritten.is_empty(), "extension #Вставка replaced receiver:\n{overwritten:#?}");

        // Extension inserts the lock on the base's record set -> must report.
        let inserted = run_pair(
            "Процедура Провести() Экспорт\n\
                 Набор = РегистрыНакопления.Партии.СоздатьНаборЗаписей();\n\
             КонецПроцедуры\n",
            "&ИзменениеИКонтроль(\"Провести\")\n\
             Процедура Расш_Провести()\n\
                 Набор = РегистрыНакопления.Партии.СоздатьНаборЗаписей();\n\
                 #Вставка\n\
                 Набор.БлокироватьДляИзменения = Истина;\n\
                 #КонецВставки\n\
             КонецПроцедуры\n",
        );
        assert_eq!(inserted.len(), 1, "inserted lock on non-splitting register:\n{inserted:#?}");
    }
}
