use crate::define_metadata;
use crate::metadata::*;
use crate::AnalysisContext;
use crate::{Diagnostic, DiagnosticCode};
use hir::LocalRange;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Critical,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 30,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Lockinos],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "warning",
    clean_code_attribute: CleanCodeAttribute::Adaptable,
};

pub fn from_hir(
    type_name: &str,
    range: LocalRange,
    ctx: &AnalysisContext,
) -> Option<Diagnostic<LocalRange>> {
    let code = DiagnosticCode::UsingObjectNotAvailableUnix;

    if ctx.is_disabled_with_metadata(code) {
        return None;
    }

    Some(Diagnostic {
        code,
        message: format!(
            "Проверить, что задействованы аналоги \"{}\" при работе в Unix-клиенте.",
            type_name
        ),
        severity: ctx.severity(code),
        range,
        tags: ctx.tags(code),
        fixes: vec![],
    })
}

#[cfg(test)]
mod tests {
    use crate::test_utils::check_diagnostics_snapshot_for;
    use crate::DiagnosticCode;
    use expect_test::expect;

    #[test]
    fn test_comprehensive() {
        let code = r#"Функция MD5(стрИсх) Экспорт

	МагическоеЧисло = 16;
	objUTF8 = Новый COMОбъект("System.Text.UTF8Encoding");
	objHash = Новый COMОбъект("System.Security.Cryptography.MD5CryptoServiceProvider");
	hash = objHash.ComputeHash_2(objUTF8.GetBytes_4(стрИсх));

	Результат = "";
	Для Каждого hashvalue Из hash Цикл
		Результат = Результат +
			Сред("0123456789abcdef", Цел(hashvalue / МагическоеЧисло) + 1, 1) +
			Сред("0123456789abcdef", hashvalue % МагическоеЧисло + 1, 1);
	КонецЦикла;

	Возврат Результат;

КонецФункции

Функция НоваяПочта()

	Почта = Новый Почта;
	Почта.Подключиться("Outlook");
	Возврат Почта;

КонецФункции

Процедура ПроверкаВсегоИВся()

	Перем Почта;
	СистемнаяИнформация = Новый СистемнаяИнформация();
	Если Не СистемнаяИнформация.ТипПлатформы = ТипПлатформы.Linux_x86 Или ТипПлатформы.Linux_x86_64 Тогда
		Почта = Новый Почта;
	КонецЕсли;

	Если Не СистемнаяИнформация.ТипПлатформы = ТипПлатформы.Linux_x86 Тогда
		Если Истина Тогда
			Почта = Новый Почта;
		КонецЕсли;
	КонецЕсли;

	Если Почта = Неопределено Тогда

		Сообщение = Новый СообщениеПользователю;
		Сообщение.Текст = "Почта не поддерживается";
		Сообщение.Сообщить();

	КонецЕсли;

	Если СистемнаяИнформация.ТипПлатформы = ТипПлатформы.Windows_x86
        Или СистемнаяИнформация.ТипПлатформы = ТипПлатформы.Windows_x86_64 Тогда

        Почта = Новый Почта;

    КонецЕсли;

    Если ОбщегоНазначения.ЭтоWindowsСервер() Тогда

        Почта = Новый Почта;

    КонецЕсли;

    #Если Не ВебКлиент Тогда
    Если ОбщегоНазначенияКлиент.ЭтоWindowsКлиент() Тогда

        Почта = Новый Почта;

    КонецЕсли;
    #КонецЕсли

    Если СистемнаяИнформация.ТипПлатформы = ТипПлатформы.MacOS_x86 Тогда

    	Почта = Новый Почта;

    КонецЕсли;

КонецПроцедуры

Функция НоваяИнтернетПочта()
    // срабатывания не должно быть
    Почта = Новый ИнтернетПочта();
    Возврат Почта;
КонецФункции"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingObjectNotAvailableUnix,
            expect![[r#"
                UsingObjectNotAvailableUnix @ 4:12..4:55
                  message: Проверить, что задействованы аналоги "COMОбъект" при работе в Unix-клиенте.
                  severity: Warning
                UsingObjectNotAvailableUnix @ 5:12..5:84
                  message: Проверить, что задействованы аналоги "COMОбъект" при работе в Unix-клиенте.
                  severity: Warning
                UsingObjectNotAvailableUnix @ 21:10..21:21
                  message: Проверить, что задействованы аналоги "Почта" при работе в Unix-клиенте.
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_com_object_without_guard() {
        let code = r#"
Процедура Тест()
    obj = Новый COMОбъект("test");
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingObjectNotAvailableUnix,
            expect![[r#"
                UsingObjectNotAvailableUnix @ 3:11..3:34
                  message: Проверить, что задействованы аналоги "COMОбъект" при работе в Unix-клиенте.
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_mail_without_guard() {
        let code = r#"
Процедура Тест()
    Почта = Новый Почта;
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingObjectNotAvailableUnix,
            expect![[r#"
                UsingObjectNotAvailableUnix @ 3:13..3:24
                  message: Проверить, что задействованы аналоги "Почта" при работе в Unix-клиенте.
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_with_linux_guard() {
        let code = r#"
Процедура Тест()
    Если СистемнаяИнформация.ТипПлатформы = ТипПлатформы.Linux_x86 Тогда
        Почта = Новый Почта;
    КонецЕсли;
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingObjectNotAvailableUnix,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_with_windows_guard() {
        let code = r#"
Процедура Тест()
    Если СистемнаяИнформация.ТипПлатформы = ТипПлатформы.Windows_x86 Тогда
        Почта = Новый Почта;
    КонецЕсли;
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingObjectNotAvailableUnix,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_with_macos_guard() {
        let code = r#"
Процедура Тест()
    Если СистемнаяИнформация.ТипПлатформы = ТипПлатформы.MacOS_x86 Тогда
        Почта = Новый Почта;
    КонецЕсли;
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingObjectNotAvailableUnix,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_nested_if_with_guard() {
        let code = r#"
Процедура Тест()
    Если Не СистемнаяИнформация.ТипПлатформы = ТипПлатформы.Linux_x86 Тогда
        Если Истина Тогда
            Почта = Новый Почта;
        КонецЕсли;
    КонецЕсли;
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingObjectNotAvailableUnix,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_internet_mail_not_triggered() {
        let code = r#"
Процедура Тест()
    Почта = Новый ИнтернетПочта();
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingObjectNotAvailableUnix,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_english_mail() {
        let code = r#"
Процедура Тест()
    m = New Mail;
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingObjectNotAvailableUnix,
            expect![[r#"
                UsingObjectNotAvailableUnix @ 3:9..3:17
                  message: Проверить, что задействованы аналоги "Mail" при работе в Unix-клиенте.
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_english_com_object() {
        let code = r#"
Процедура Тест()
    obj = New COMObject("test");
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingObjectNotAvailableUnix,
            expect![[r#"
                UsingObjectNotAvailableUnix @ 3:11..3:32
                  message: Проверить, что задействованы аналоги "COMObject" при работе в Unix-клиенте.
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_with_platform_guard() {
        let code = r#"
Процедура Тест()
    Если ТипПлатформы.Windows Тогда
        obj = Новый COMОбъект("test");
    КонецЕсли;
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingObjectNotAvailableUnix,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_new_with_type_ctor() {
        let code = r#"
Процедура Тест()
    А = Новый(Тип("Почта"));
    Б = New(Type("Mail"));
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingObjectNotAvailableUnix,
            expect![[r#"
                UsingObjectNotAvailableUnix @ 3:9..3:28
                  message: Проверить, что задействованы аналоги "Почта" при работе в Unix-клиенте.
                  severity: Warning
                UsingObjectNotAvailableUnix @ 4:9..4:26
                  message: Проверить, что задействованы аналоги "Mail" при работе в Unix-клиенте.
                  severity: Warning"#]],
        );
    }

    #[test]
    fn type_ctor_shadowed_only_in_disjoint_preproc_still_reports() {
        let disjoint = r#"#Если Сервер Тогда
Функция Тип(Имя)
    Возврат Имя;
КонецФункции
#КонецЕсли
#Если Не Сервер Тогда
Процедура Тест()
    П = Новый(Тип("Почта"));
КонецПроцедуры
#КонецЕсли"#;
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                disjoint,
                DiagnosticCode::UsingObjectNotAvailableUnix,
            )
            .len(),
            1
        );

        let shadowed = r#"Функция Тип(Имя)
    Возврат Имя;
КонецФункции
Процедура Тест()
    П = Новый(Тип("Почта"));
КонецПроцедуры"#;
        assert!(crate::test_utils::check_diagnostics_for(
            shadowed,
            DiagnosticCode::UsingObjectNotAvailableUnix,
        )
        .is_empty());
    }

    #[test]
    fn type_ctor_shadowed_by_multiple_app_module_exports_is_silent() {
        let fixture = test_fixture::CfeFixtureBuilder::new("").build();
        for file in ["ManagedApplicationModule.bsl", "OrdinaryApplicationModule.bsl"] {
            let p = fixture.root().join("Ext").join(file);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "Функция Тип(Имя) Экспорт\nВозврат ТипЗнч(0);\nКонецФункции")
                .unwrap();
        }
        let ds = crate::test_utils::check_with_cfe(
            "Процедура Тест()\nП = Новый(Тип(\"Почта\"));\nКонецПроцедуры",
            fixture,
        );
        assert!(!ds.iter().any(|d| d.code == DiagnosticCode::UsingObjectNotAvailableUnix));

        let disjoint_app = test_fixture::CfeFixtureBuilder::new("").build();
        let p = disjoint_app.root().join("Ext/ManagedApplicationModule.bsl");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(
            p,
            "#Если ВебКлиент Тогда\nФункция Тип(Имя) Экспорт\nВозврат ТипЗнч(0);\nКонецФункции\n#КонецЕсли",
        )
        .unwrap();
        let ds_disjoint = crate::test_utils::check_with_cfe(
            "Процедура Тест()\n#Если ТонкийКлиент Тогда\nП = Новый(Тип(\"Почта\"));\n#КонецЕсли\nКонецПроцедуры",
            disjoint_app,
        );
        assert_eq!(
            ds_disjoint
                .iter()
                .filter(|d| d.code == DiagnosticCode::UsingObjectNotAvailableUnix)
                .count(),
            1
        );

        let multi_branch_app = test_fixture::CfeFixtureBuilder::new("").build();
        let p2 = multi_branch_app.root().join("Ext/ManagedApplicationModule.bsl");
        std::fs::create_dir_all(p2.parent().unwrap()).unwrap();
        std::fs::write(
            p2,
            "#Если ВебКлиент Тогда\nФункция Тип(Имя) Экспорт\nВозврат ТипЗнч(0);\nКонецФункции\n#ИначеЕсли ТонкийКлиент Тогда\nФункция Тип(Имя) Экспорт\nВозврат ТипЗнч(0);\nКонецФункции\n#КонецЕсли",
        )
        .unwrap();
        let ds_multi = crate::test_utils::check_with_cfe(
            "Процедура Тест()\n#Если ТонкийКлиент Тогда\nП = Новый(Тип(\"Почта\"));\n#КонецЕсли\nКонецПроцедуры",
            multi_branch_app,
        );
        assert!(!ds_multi.iter().any(|d| d.code == DiagnosticCode::UsingObjectNotAvailableUnix));

        let default_param = "Процедура Тест(Знач П = Новый(Тип(\"Почта\")))\nКонецПроцедуры";
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                default_param,
                DiagnosticCode::UsingObjectNotAvailableUnix,
            )
            .len(),
            1
        );

        let mut unspliced_b = test_fixture::CfeFixtureBuilder::new("");
        unspliced_b
            .add_base_module("Caller", "Процедура Другая() Экспорт\nКонецПроцедуры")
            .add_extension("Own", "");
        let unspliced_src = "&ИзменениеИКонтроль(\"Цель\")\n\
                             Процедура Расш_Цель()\n\
                             П = Новый(Тип(\"Почта\"));\n\
                             КонецПроцедуры";
        let ds_unspliced = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            unspliced_src,
            unspliced_b.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert_eq!(
            ds_unspliced
                .iter()
                .filter(|d| d.code == DiagnosticCode::UsingObjectNotAvailableUnix)
                .count(),
            1
        );

        let mut dead_mode_b = test_fixture::CfeFixtureBuilder::new("");
        dead_mode_b.add_base_module_global(
            "Глобальный",
            "Функция Тип(Имя) Экспорт\nВозврат ТипЗнч(0);\nКонецФункции",
        );
        let ds_dead_mode = crate::test_utils::check_cfe_at_with_db(
            "Ext/OrdinaryApplicationModule.bsl",
            "Процедура Тест()\n#Если Сервер Тогда\n#Если Не Сервер Тогда\nП = Новый(Тип(\"Почта\"));\n#КонецЕсли\n#КонецЕсли\nКонецПроцедуры",
            dead_mode_b.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |_| {},
            |_, ctx| crate::diagnostics(ctx),
        );
        assert_eq!(
            ds_dead_mode
                .iter()
                .filter(|d| d.code == DiagnosticCode::UsingObjectNotAvailableUnix)
                .count(),
            0
        );

        let mut dead_mixed_b = test_fixture::CfeFixtureBuilder::new("");
        dead_mixed_b.add_base_module_global(
            "Глобальный",
            "Функция Тип(Имя) Экспорт\nВозврат ТипЗнч(0);\nКонецФункции",
        );
        let ds_dead_mixed = crate::test_utils::check_cfe_at_with_db(
            "Ext/OrdinaryApplicationModule.bsl",
            "Процедура Тест()\n#Если Сервер Тогда\n#Если Не Сервер Или МобильноеПриложениеСервер Тогда\nП = Новый(Тип(\"Почта\"));\n#КонецЕсли\n#КонецЕсли\nКонецПроцедуры",
            dead_mixed_b.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |_| {},
            |_, ctx| crate::diagnostics(ctx),
        );
        assert_eq!(
            ds_dead_mixed
                .iter()
                .filter(|d| d.code == DiagnosticCode::UsingObjectNotAvailableUnix)
                .count(),
            0
        );

        let mut app_behind_cm = test_fixture::CfeFixtureBuilder::new("");
        app_behind_cm.add_base_module_global(
            "Глобальный",
            "#Если Сервер Тогда\nФункция Тип(Имя) Экспорт\nВозврат ТипЗнч(0);\nКонецФункции\n#КонецЕсли",
        );
        let f_cm_app = app_behind_cm.build();
        let p_app = f_cm_app.root().join("Ext/ManagedApplicationModule.bsl");
        std::fs::create_dir_all(p_app.parent().unwrap()).unwrap();
        std::fs::write(
            p_app,
            "#Если ТонкийКлиент Тогда\nФункция Тип(Имя) Экспорт\nВозврат ТипЗнч(0);\nКонецФункции\n#КонецЕсли",
        )
        .unwrap();
        let ds_cm_app = crate::test_utils::check_with_cfe(
            "Процедура Тест()\n#Если ТонкийКлиент Тогда\nП = Новый(Тип(\"Почта\"));\n#КонецЕсли\nКонецПроцедуры",
            f_cm_app,
        );
        assert_eq!(
            ds_cm_app
                .iter()
                .filter(|d| d.code == DiagnosticCode::UsingObjectNotAvailableUnix)
                .count(),
            0
        );

        let mut weave_mob = test_fixture::CfeFixtureBuilder::new("");
        weave_mob
            .add_base_module(
                "Caller",
                "#Если МобильноеПриложениеСервер Тогда\nПроцедура Test() Экспорт\nКонецПроцедуры\n#КонецЕсли",
            )
            .add_extension("Own", "");
        let ds_weave_mob = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            "&После(\"Test\")\nПроцедура Changed()\n#Если Не МобильноеПриложениеСервер Тогда\nП = Новый(Тип(\"Почта\"));\n#КонецЕсли\nКонецПроцедуры",
            weave_mob.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |_| {},
            |db, ctx| {
                assert!(ide_db::weaving_target(db, ctx.file_id).is_some());
                crate::file_diagnostics(db, ctx.file_id, ctx.config)
            },
        );
        assert_eq!(
            ds_weave_mob
                .iter()
                .filter(|d| d.code == DiagnosticCode::UsingObjectNotAvailableUnix)
                .count(),
            0
        );
    }

    #[test]
    fn variable_name_platform_guard_vs_numeric_comparison() {
        let boolean_guard = r#"Процедура Тест(IsWindows)
    Если IsWindows Тогда
        Почта = Новый Почта;
    КонецЕсли;
КонецПроцедуры"#;
        assert!(crate::test_utils::check_diagnostics_for(
            boolean_guard,
            DiagnosticCode::UsingObjectNotAvailableUnix,
        )
        .is_empty());

        let numeric_cmp = r#"Процедура Тест(WindowsВерсия)
    Если WindowsВерсия > 0 Тогда
        Почта = Новый Почта;
    КонецЕсли;
КонецПроцедуры"#;
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                numeric_cmp,
                DiagnosticCode::UsingObjectNotAvailableUnix,
            )
            .len(),
            1
        );

        let ternary_guard = "Процедура Тест(ЭтоWindows, Версия)\nЕсли ?(ЭтоWindows, Версия, 0) >= 10 Тогда\nП = Новый Почта;\nКонецЕсли;\nКонецПроцедуры";
        assert!(
            crate::test_utils::check_diagnostics_for(
                ternary_guard,
                DiagnosticCode::UsingObjectNotAvailableUnix,
            )
            .is_empty(),
            "boolean OS flag in ternary condition inside >= comparison must keep platform guard"
        );
    }

    #[test]
    fn type_ctor_shadowing_respects_in_body_preproc_and_weaving_base() {
        let in_body_preproc = r#"#Если Сервер Тогда
Функция Тип(Имя)
    Возврат ТипЗнч(0);
КонецФункции
#КонецЕсли
Процедура Тест()
#Если Не Сервер Тогда
    П = Новый(Тип("Почта"));
#КонецЕсли
КонецПроцедуры"#;
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                in_body_preproc,
                DiagnosticCode::UsingObjectNotAvailableUnix,
            )
            .len(),
            1
        );

        let mut f = test_fixture::CfeFixtureBuilder::new("");
        f.add_base_module(
            "Caller",
            "Процедура Test() Экспорт\nКонецПроцедуры\nФункция Тип(Имя)\nВозврат ТипЗнч(0);\nКонецФункции",
        )
        .add_extension("Own", "");
        let ds = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            "&После(\"Test\")\nПроцедура Changed()\nП = Новый(Тип(\"Почта\"));\nКонецПроцедуры",
            f.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |_| {},
            |db, ctx| {
                assert!(ide_db::weaving_target(db, ctx.file_id).is_some());
                crate::file_diagnostics(db, ctx.file_id, ctx.config)
            },
        );
        assert!(!ds.iter().any(|d| d.code == DiagnosticCode::UsingObjectNotAvailableUnix));
    }

    #[test]
    fn string_os_guard_suppresses_and_plain_platform_type_null_check_does_not() {
        let src = "Процедура Тест(ИмяОС, Инфо)\nЕсли ИмяОС = \"Windows\" Тогда\nП = Новый Почта;\nКонецЕсли;\nЕсли Инфо.ТипПлатформы <> Неопределено Тогда\nК = Новый COMОбъект(\"Excel.Application\");\nКонецЕсли;\nКонецПроцедуры";
        let ds = crate::test_utils::check_diagnostics_for(
            src,
            DiagnosticCode::UsingObjectNotAvailableUnix,
        );
        assert_eq!(
            ds.iter().map(|d| &src[d.range]).collect::<Vec<_>>(),
            vec!["Новый COMОбъект(\"Excel.Application\")"]
        );

        let local_predicate = r#"Функция РаботаПодWindows()
    Инфо = Новый СистемнаяИнформация;
    Возврат Инфо.ТипПлатформы = ТипПлатформы.Windows_x86_64;
КонецФункции
Процедура Тест()
    Если РаботаПодWindows() Тогда
        П = Новый Почта;
    КонецЕсли;
КонецПроцедуры"#;
        assert!(crate::test_utils::check_diagnostics_for(
            local_predicate,
            DiagnosticCode::UsingObjectNotAvailableUnix,
        )
        .is_empty());

        let field_guard = r#"Процедура Тест(Настройки)
    Если Настройки.UseWindows Тогда
        Почта = Новый Почта;
    КонецЕсли;
КонецПроцедуры"#;
        assert!(crate::test_utils::check_diagnostics_for(
            field_guard,
            DiagnosticCode::UsingObjectNotAvailableUnix,
        )
        .is_empty());

        let field_numeric = r#"Процедура Тест(Настройки)
    Если Настройки.WindowsВерсия > 0 Тогда
        Почта = Новый Почта;
    КонецЕсли;
КонецПроцедуры"#;
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                field_numeric,
                DiagnosticCode::UsingObjectNotAvailableUnix,
            )
            .len(),
            1
        );
    }

    #[test]
    fn extension_added_client_env_and_multi_body_app_module_shadowing() {
        let ext_client_splice_src = "&ИзменениеИКонтроль(\"База\")\nПроцедура Расш_База()\n#Вставка\n#Если Клиент Тогда\n    П = Новый(Тип(\"Почта\"));\n#КонецЕсли\n#КонецВставки\nКонецПроцедуры\n";
        let mut ext_client_builder = test_fixture::CfeFixtureBuilder::new("");
        ext_client_builder
            .add_base_module("Caller", "Процедура База() Экспорт\nКонецПроцедуры\n")
            .add_extension("Расш", "")
            .add_extension_module("Расш", "Caller", ext_client_splice_src);
        let d = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            ext_client_splice_src,
            ext_client_builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                let path = fixture.extensions()[0].root().join("CommonModules/Caller.xml");
                let xml = std::fs::read_to_string(&path).unwrap().replace(
                    "<ClientManagedApplication>false</ClientManagedApplication>",
                    "<ClientManagedApplication>true</ClientManagedApplication>",
                );
                std::fs::write(path, xml).unwrap();
            },
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::UsingObjectNotAvailableUnix).count(),
            1,
            "extension overlay adding ClientManagedApplication must keep #Если Клиент live in #Вставка: {d:?}"
        );

        let mut b = test_fixture::CfeFixtureBuilder::new("");
        b.add_extension("Own", "");
        let f = b.build();
        for (root, cond) in [(f.root(), "ВебКлиент"), (f.extensions()[0].root(), "ТонкийКлиент")]
        {
            let p = root.join("Ext/ManagedApplicationModule.bsl");
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(
                p,
                format!(
                    "#Если {cond} Тогда\nФункция Тип(Имя) Экспорт\nВозврат ТипЗнч(0);\nКонецФункции\n#КонецЕсли"
                ),
            )
            .unwrap();
        }
        let ds = crate::test_utils::check_with_cfe(
            "Процедура Тест()\n#Если ТонкийКлиент Тогда\nП = Новый(Тип(\"Почта\"));\n#КонецЕсли\nКонецПроцедуры",
            f,
        );
        assert!(
            !ds.iter().any(|d| d.code == DiagnosticCode::UsingObjectNotAvailableUnix),
            "extension ManagedApplicationModule export must shadow Тип in ТонкийКлиент: {ds:?}"
        );

        let app_path = "Ext/ManagedApplicationModule.bsl";
        let app_src = "#Если Сервер И Не Клиент Тогда\n&НаСервере\nФункция Тип(Имя)\nВозврат ТипЗнч(0);\nКонецФункции\n#КонецЕсли\nПроцедура Тест()\n#Если ТонкийКлиент Тогда\nП = Новый(Тип(\"Почта\"));\n#КонецЕсли\nКонецПроцедуры";
        let app_ds = crate::test_utils::check_config_files(
            &[
                (
                    "Configuration.xml",
                    "<MetaDataObject><Configuration><Properties><Name>Тест</Name></Properties><ChildObjects/></Configuration></MetaDataObject>",
                ),
                (app_path, app_src),
            ],
            app_path,
        );
        assert_eq!(
            app_ds.iter().filter(|d| d.code == DiagnosticCode::UsingObjectNotAvailableUnix).count(),
            1,
            "client-only ManagedApplicationModule must not treat server-only local Тип as reachable: {app_ds:?}"
        );

        let mut unreadable_b = test_fixture::CfeFixtureBuilder::new("");
        unreadable_b
            .add_base_module_global(
                "Глоб",
                "Функция Тип(Имя) Экспорт\nВозврат ТипЗнч(0);\nКонецФункции",
            )
            .add_extension("Расш", "");
        let unreadable_ds = crate::test_utils::check_with_cfe_unreadable(
            "Процедура Тест()\nП = Новый(Тип(\"Почта\"));\nКонецПроцедуры",
            unreadable_b.build(),
            &["CommonModules/Глоб/Ext/Module.bsl"],
        );
        assert!(
            !unreadable_ds.iter().any(|d| d.code == DiagnosticCode::UsingObjectNotAvailableUnix),
            "unreadable global module must prevent proving platform Тип: {unreadable_ds:?}"
        );

        let torn_src = "#Если ВнешнееСоединение Тогда\nФункция Другая(Имя)\n#Иначе\nФункция Тип(Имя)\n#КонецЕсли\nВозврат ТипЗнч(Новый Массив);\nКонецФункции\nПроцедура Проба()\nП = Новый(Тип(\"Почта\"));\nКонецПроцедуры";
        let torn_ds = crate::test_utils::check_config_files(
            &[
                (
                    "Configuration.xml",
                    "<MetaDataObject><Configuration><Properties><Name>Тест</Name></Properties><ChildObjects/></Configuration></MetaDataObject>",
                ),
                (app_path, torn_src),
            ],
            app_path,
        );
        assert_eq!(
            torn_ds.iter().filter(|d| d.code == DiagnosticCode::UsingObjectNotAvailableUnix).count(),
            0,
            "torn local header defining Тип in #Иначе must prevent proving platform Тип: {torn_ds:?}"
        );
    }
}
