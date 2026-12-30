use crate::define_metadata;
use crate::metadata::*;
use crate::AnalysisContext;
use crate::{Diagnostic, DiagnosticCode};
use hir::LocalRange;
use hir::Name;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Suspicious],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn from_hir(
    name: &Name,
    range: LocalRange,
    ctx: &AnalysisContext,
) -> Option<Diagnostic<LocalRange>> {
    let message = match ctx.locale() {
        base_db::Locale::Ru => format!("Имя '{}' не определено", name.as_str()),
        base_db::Locale::En => format!("Name '{}' is not defined", name.as_str()),
    };
    crate::simple_hir_diagnostic(DiagnosticCode::UnresolvedName, message, range, ctx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_common_module_with_env_options(
        source: &str,
        checked_environments: Option<hir::execution_env::EnvFlags>,
    ) -> Vec<Diagnostic> {
        use crate::test_utils::check_cfe_at_with_db_setup;
        use hir::execution_env::EnvOptions;

        let mut builder = test_fixture::CfeFixtureBuilder::new("");
        builder.add_extension("ClientExtension", "");
        builder.add_extension_module("ClientExtension", "Caller", source);
        let fixture = builder.build();
        check_cfe_at_with_db_setup(
            "CommonModules/Caller/Ext/Module.bsl",
            source,
            fixture,
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                let extension = &fixture.extensions()[0];
                let module_metadata = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
<CommonModule uuid="00000000-0000-0000-0000-000000000001"><Properties>
<Name>Caller</Name><Global>false</Global><ClientManagedApplication>true</ClientManagedApplication>
<ClientOrdinaryApplication>true</ClientOrdinaryApplication><Server>true</Server>
<ExternalConnection>true</ExternalConnection><ServerCall>false</ServerCall>
<Privileged>false</Privileged><ReturnValuesReuse>DontUse</ReturnValuesReuse>
</Properties></CommonModule></MetaDataObject>"#;
                std::fs::write(extension.root().join("CommonModules/Caller.xml"), module_metadata)
                    .unwrap();
            },
            |db| {
                if let Some(checked_environments) = checked_environments {
                    db.set_env_options(EnvOptions {
                        checked_environments,
                        ..EnvOptions::default()
                    });
                }
            },
            |_, ctx| crate::diagnostics(ctx),
        )
    }

    #[test]
    fn complete_surfaces_report_issue_185_roots_once() {
        use crate::test_utils::check_with_cfe;

        let source = r#"
Процедура Тест()
    Результат = ГоризонтальноеПоложениеТабличногоДокумента.Право;
    Результат = РасположениеПолейКомпоновкиДанных.Вместе;
    Результат = ГоризонтальноеПоложение.Право;
    Результат = РасположениеПоляКомпоновкиДанных.Вместе;
    Локальная = СовершенноНеизвестноеИмя;
КонецПроцедуры
"#;
        let fixture = test_fixture::CfeFixtureBuilder::new("").build();
        let diagnostics = check_with_cfe(source, fixture);
        let unresolved = diagnostics
            .iter()
            .filter(|diag| diag.code == DiagnosticCode::UnresolvedName)
            .collect::<Vec<_>>();
        assert_eq!(
            unresolved.len(),
            3,
            "two issue roots and the unknown RHS must be reported exactly once: {diagnostics:?}"
        );
        for name in [
            "ГоризонтальноеПоложениеТабличногоДокумента",
            "РасположениеПолейКомпоновкиДанных",
            "СовершенноНеизвестноеИмя",
        ] {
            assert!(
                unresolved.iter().any(|diag| diag.message.contains(name)),
                "missing diagnostic for {name}: {unresolved:?}"
            );
        }
        assert!(
            unresolved.iter().all(|diag| {
                let text = &source[usize::from(diag.range.start())..usize::from(diag.range.end())];
                !text.contains('.')
            }),
            "diagnostics must cover only root tokens: {unresolved:?}"
        );
    }

    #[test]
    fn module_code_loop_backedge_declares_implicit_local() {
        use crate::test_utils::check_with_cfe;

        let source = r#"
Контроль = СовсемНеизвестноеИмя;
Пока Истина Цикл
    Чтение = ПоздняяВЦикле;
    ПоздняяВЦикле = 1;
КонецЦикла;
"#;
        let diagnostics = check_with_cfe(source, test_fixture::CfeFixtureBuilder::new("").build());
        let unresolved = diagnostics
            .iter()
            .filter(|diag| diag.code == DiagnosticCode::UnresolvedName)
            .map(|diag| diag.message.as_str())
            .collect::<Vec<_>>();
        assert_eq!(unresolved.len(), 1, "only the unrelated control miss remains: {diagnostics:?}");
        assert!(unresolved[0].contains("СовсемНеизвестноеИмя"));
    }

    #[test]
    fn assignment_and_read_in_same_preprocessor_branch_are_local() {
        let source = r#"
Процедура Тест()
#Если ТонкийКлиент Тогда
    ТонкаяЛокальная = 1;
    ЧтениеТонкойЛокальной = ТонкаяЛокальная;
#КонецЕсли
#Если МобильныйКлиент Тогда
    Оболочка = 1;
    ЧтениеОболочки = Оболочка;
    ДочернийПроцесс = 2;
    ЧтениеПроцесса = ДочернийПроцесс;
    ЧтениеПроцесса2 = ДочернийПроцесс;
    Сообщение = 3;
    ЧтениеСообщения = Сообщение;
    ЧтениеСообщения2 = Сообщение;
#КонецЕсли
#Если ТонкийКлиент Или ВебКлиент Тогда
    Результат = 4;
    ЧтениеРезультата = Результат;
#КонецЕсли
#Если ТонкийКлиент Тогда
    ОбщаяЛокальная = 5;
    ЧтениеОбщейЛокальной = ОбщаяЛокальная;
#Иначе
    ОбщаяЛокальная = 6;
    ЧтениеОбщейЛокальной2 = ОбщаяЛокальная;
#КонецЕсли
#Если ТонкийКлиент Тогда
    ТолькоТонкийКлиент = 7;
#КонецЕсли
#Если Сервер Тогда
    КонтрольДругойСреды = ТолькоТонкийКлиент;
#КонецЕсли
#Если Сервер И Не Сервер Тогда
    НевозможнаяЛокальная = 8;
    ЧтениеНевозможнойЛокальной = НевозможнаяЛокальная;
    ВеткаНеСобирается = НеизвестноеВозможноеИмя;
#КонецЕсли
    КонтрольНевозможной = НевозможнаяЛокальная;
#Если НеизвестныйСимвол Тогда
    КонтрольЧастичнойСреды = НеизвестноеИмяВозможнойВетки;
#КонецЕсли
    Контроль = СовершенноНесуществующееИмя;
КонецПроцедуры
"#;
        let diagnostics = check_common_module_with_env_options(source, None);
        let unresolved = diagnostics
            .iter()
            .filter(|diag| diag.code == DiagnosticCode::UnresolvedName)
            .collect::<Vec<_>>();
        assert_eq!(
            unresolved.len(),
            4,
            "dead branches and same-branch locals are silent; different and partial environments remain checked: {diagnostics:?}"
        );
        for name in [
            "ТолькоТонкийКлиент",
            "НевозможнаяЛокальная",
            "НеизвестноеИмяВозможнойВетки",
            "СовершенноНесуществующееИмя",
        ] {
            assert!(
                unresolved.iter().any(|diag| diag.message.contains(name)),
                "expected unresolved diagnostic for {name}: {unresolved:?}"
            );
        }
        for name in [
            "Оболочка",
            "ДочернийПроцесс",
            "Сообщение",
            "Результат",
            "ОбщаяЛокальная",
            "ТонкаяЛокальная",
            "НеизвестноеВозможноеИмя",
        ] {
            assert!(
                unresolved.iter().all(|diag| !diag.message.contains(name)),
                "unexpected unresolved diagnostic for {name}: {unresolved:?}"
            );
        }
    }

    #[test]
    fn impossible_preprocessor_branch_does_not_bind_outside_and_is_independent_of_checked_envs() {
        use hir::execution_env::EnvFlags;

        let source = r#"
Процедура Тест()
#Если Сервер И Не Сервер Тогда
    НевозможнаяЛокальная = 1;
    ЧтениеВНевозможнойВетви = НевозможнаяЛокальная;
#КонецЕсли
    ЧтениеПослеВетки = НевозможнаяЛокальная;
#Если ТонкийКлиент Тогда
    ДостижимаяЛокальная = 2;
    ЧтениеДостижимойВетки = ДостижимаяЛокальная;
#КонецЕсли
КонецПроцедуры
"#;
        let diagnostics_for = |checked_environments| {
            check_common_module_with_env_options(source, Some(checked_environments))
        };

        let unresolved_for = |checked| {
            diagnostics_for(checked)
                .into_iter()
                .filter(|diag| diag.code == DiagnosticCode::UnresolvedName)
                .map(|diag| diag.message)
                .collect::<Vec<_>>()
        };
        for checked in [EnvFlags::SERVER, EnvFlags::THIN_CLIENT] {
            let unresolved = unresolved_for(checked);
            assert_eq!(
                unresolved,
                ["Имя 'НевозможнаяЛокальная' не определено"],
                "the impossible branch is ignored, its assignment does not escape, the live branch is local, and checking other environments must not change ownership"
            );
        }
    }

    #[test]
    fn module_code_loop_backedge_reports_first_iteration_read() {
        use crate::test_utils::check_with_cfe;

        let source = r#"
Контроль = СовсемНеизвестноеИмя;
Пока Истина Цикл
    Чтение = ПоздняяВЦикле;
    ПоздняяВЦикле = 1;
КонецЦикла;
"#;
        let diagnostics = check_with_cfe(source, test_fixture::CfeFixtureBuilder::new("").build());
        let uninitialized = diagnostics
            .iter()
            .filter(|diag| diag.code == DiagnosticCode::UninitializedLocalVariable)
            .map(|diag| diag.message.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            uninitialized,
            ["Переменная 'ПоздняяВЦикле' может быть не инициализирована: на первой итерации цикла значение ей ещё не присвоено, присваивание в цикле действует только на следующих итерациях"],
            "{diagnostics:?}"
        );
    }

    #[test]
    fn unknown_typed_assignment_still_declares_an_implicit_local() {
        use crate::test_utils::check_with_cfe;

        let source = r#"
Процедура Тест(Параметр)
    Локальная = Параметр;
    Результат = Локальная;
КонецПроцедуры
"#;
        let diagnostics = check_with_cfe(source, test_fixture::CfeFixtureBuilder::new("").build());
        assert!(
            diagnostics.iter().all(|diag| diag.code != DiagnosticCode::UnresolvedName),
            "an Unknown type is still a resolved flow-local binding: {diagnostics:?}"
        );
    }

    #[test]
    fn module_variable_shadows_same_named_platform_function_on_read() {
        use crate::test_utils::check_with_cfe;

        let source = r#"
Перем Формат;
Процедура Тест()
    Результат = Формат;
КонецПроцедуры
"#;
        let diagnostics = check_with_cfe(source, test_fixture::CfeFixtureBuilder::new("").build());
        assert!(
            diagnostics.iter().all(|diag| diag.code != DiagnosticCode::UnresolvedName),
            "a declared module variable must win over a same-named platform function: {diagnostics:?}"
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn same_named_module_method_is_not_a_value_of_platform_function() {
        use crate::test_utils::check_with_cfe;

        let source = r#"
Процедура Формат()
КонецПроцедуры
Процедура Тест()
    Результат = Формат;
КонецПроцедуры
"#;
        let diagnostics = check_with_cfe(source, test_fixture::CfeFixtureBuilder::new("").build());
        let unresolved = diagnostics
            .iter()
            .filter(|diag| diag.code == DiagnosticCode::UnresolvedName)
            .collect::<Vec<_>>();
        assert_eq!(
            unresolved.len(),
            1,
            "only the non-first-class method read is unresolved: {diagnostics:?}"
        );
        assert!(unresolved[0].message.contains("Формат"));
    }

    #[test]
    fn indexed_assignment_declares_its_base_implicit_local() {
        use crate::test_utils::check_with_cfe;

        let source = "Таблица[0] = 1;\nРезультат = Таблица;";
        let diagnostics = check_with_cfe(source, test_fixture::CfeFixtureBuilder::new("").build());
        let unresolved = diagnostics
            .iter()
            .filter(|diag| diag.code == DiagnosticCode::UnresolvedName)
            .collect::<Vec<_>>();
        assert_eq!(
            unresolved.len(),
            1,
            "the indexed target keeps its pre-existing target-base diagnostic, but the later read must resolve: {diagnostics:?}"
        );
        assert_eq!(
            unresolved[0].range.start(),
            0.into(),
            "only the indexed assignment target may remain diagnosed"
        );
    }

    #[test]
    fn catalog_property_without_hbk_type_is_still_a_known_value() {
        use crate::test_utils::check_with_cfe;

        let source = r#"
Процедура Тест()
    Результат = СредстваПередачиДанныхНаУстройстве;
КонецПроцедуры
"#;
        let diagnostics = check_with_cfe(source, test_fixture::CfeFixtureBuilder::new("").build());
        assert!(
            diagnostics.iter().all(|diag| diag.code != DiagnosticCode::UnresolvedName),
            "exact catalog membership must not depend on an HBK value type: {diagnostics:?}"
        );
    }

    #[test]
    fn qualified_call_has_one_root_owner() {
        use crate::test_utils::check_with_cfe;

        let source = r#"
Процедура Тест()
    НесуществующийКорень.Метод();
    НесуществующийВызов();
КонецПроцедуры
"#;
        let diagnostics = check_with_cfe(source, test_fixture::CfeFixtureBuilder::new("").build());
        assert_eq!(
            diagnostics.iter().filter(|diag| diag.code == DiagnosticCode::UnresolvedName).count(),
            2,
            "each absent root is owned once: {diagnostics:?}"
        );
        assert!(
            diagnostics.iter().all(|diag| diag.code != DiagnosticCode::UnresolvedMethodCall),
            "ReceiverNotResolved must not duplicate UnresolvedName: {diagnostics:?}"
        );
    }

    #[test]
    fn default_off_rule_keeps_the_legacy_qualified_call_fallback() {
        use crate::test_utils::check_with_cfe_config;

        let source = r#"
Процедура Тест()
    НесуществующийКорень.Метод();
КонецПроцедуры
"#;
        let diagnostics = check_with_cfe_config(
            source,
            test_fixture::CfeFixtureBuilder::new("").build(),
            crate::DiagnosticsConfig::default(),
        );
        assert_eq!(
            diagnostics
                .iter()
                .filter(|diag| diag.code == DiagnosticCode::UnresolvedMethodCall)
                .count(),
            1,
            "default-off UnresolvedName must not create a diagnostic hole: {diagnostics:?}"
        );
        assert!(diagnostics.iter().all(|diag| diag.code != DiagnosticCode::UnresolvedName));
    }

    #[test]
    fn call_and_value_capabilities_match_the_edt_probe() {
        use crate::test_utils::check_with_cfe;

        let mut builder = test_fixture::CfeFixtureBuilder::new("");
        builder.add_base_module_global(
            "Глобальный",
            "Процедура ЭкспортнаяПроцедура() Экспорт КонецПроцедуры",
        );
        let fixture = builder.build();
        let app_path = fixture.root().join("Ext/ManagedApplicationModule.bsl");
        std::fs::create_dir_all(app_path.parent().unwrap()).unwrap();
        std::fs::write(
            &app_path,
            "Перем ПеременнаяПриложения Экспорт;\n\
             Процедура ПроцедураПриложения() Экспорт КонецПроцедуры",
        )
        .unwrap();
        let source = r#"
Процедура Тест()
    Результат = СтрДлина;
    Результат = СтрДлина("x");
    ЭкспортнаяПроцедура();
    Результат = ЭкспортнаяПроцедура;
    ПроцедураПриложения();
    Результат = ПроцедураПриложения;
    Результат = ПеременнаяПриложения;
КонецПроцедуры
"#;
        let diagnostics = check_with_cfe(source, fixture);
        let unresolved = diagnostics
            .iter()
            .filter(|diag| diag.code == DiagnosticCode::UnresolvedName)
            .collect::<Vec<_>>();
        assert_eq!(unresolved.len(), 3, "only callable-as-value forms fail: {diagnostics:?}");
        for name in ["СтрДлина", "ЭкспортнаяПроцедура", "ПроцедураПриложения"]
        {
            assert!(unresolved.iter().any(|diag| diag.message.contains(name)));
        }
        assert!(!unresolved.iter().any(|diag| diag.message.contains("ПеременнаяПриложения")));
    }

    #[test]
    fn duplicate_application_host_exports_do_not_use_one_hosts_signature() {
        use crate::test_utils::check_with_cfe;

        let fixture = test_fixture::CfeFixtureBuilder::new("").build();
        for (file, body) in [
            (
                "ManagedApplicationModule.bsl",
                "Процедура ОбщаяПроцедура(Обязательный) Экспорт КонецПроцедуры",
            ),
            ("OrdinaryApplicationModule.bsl", "Процедура ОбщаяПроцедура() Экспорт КонецПроцедуры"),
        ] {
            let path = fixture.root().join("Ext").join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let source = "Процедура Тест()\nОбщаяПроцедура();\nКонецПроцедуры";
        let diagnostics = check_with_cfe(source, fixture);
        assert!(
            diagnostics.iter().all(|diag| {
                !matches!(
                    diag.code,
                    DiagnosticCode::MissedRequiredParameter
                        | DiagnosticCode::MismatchedArgCount
                        | DiagnosticCode::UnresolvedName
                )
            }),
            "a call available through multiple application hosts must not inherit one host's incompatible signature: {diagnostics:?}"
        );
    }

    /// Messages of `UnresolvedName` for `body` as a procedure body, in a module of
    /// unknown environment (`Caller`) or in a server common module (`Проба`).
    fn unresolved_in(server_module: bool, body: &str) -> Vec<String> {
        use crate::test_utils::{check_cfe_at_with_unreadable, check_with_cfe};

        let source = format!("Процедура Тест()\n{body}КонецПроцедуры\n");
        let diagnostics = if server_module {
            let mut builder = test_fixture::CfeFixtureBuilder::new("");
            builder.add_base_module("Проба", &source);
            check_cfe_at_with_unreadable(
                "CommonModules/Проба/Ext/Module.bsl",
                &source,
                builder.build(),
                &[],
                crate::diagnostics,
            )
        } else {
            check_with_cfe(&source, test_fixture::CfeFixtureBuilder::new("").build())
        };
        diagnostics
            .into_iter()
            .filter(|diag| diag.code == DiagnosticCode::UnresolvedName)
            .map(|diag| diag.message)
            .collect()
    }

    /// The platform never compiles `#Если Сервер И Не Сервер` (the idiom that gives the
    /// editor a type hint), so a name read there is never looked up. The pair differs in
    /// the directive lines alone; a branch some environment compiles and the plain body
    /// keep the verdict.
    #[test]
    fn a_name_in_a_branch_no_valuation_compiles_is_not_reported() {
        for server_module in [false, true] {
            let plain = unresolved_in(server_module, "    Х = НетТакогоИмени;\n");
            assert_eq!(plain.len(), 1, "control (server={server_module}): {plain:?}");

            let dead = unresolved_in(
                server_module,
                "#Если Сервер И Не Сервер Тогда\n    Х = НетТакогоИмени;\n#КонецЕсли\n",
            );
            assert!(dead.is_empty(), "dead branch (server={server_module}): {dead:?}");

            let satisfiable = unresolved_in(
                server_module,
                "#Если Сервер Тогда\n    Х = НетТакогоИмени;\n#КонецЕсли\n",
            );
            assert_eq!(
                satisfiable.len(),
                1,
                "satisfiable (server={server_module}): {satisfiable:?}"
            );

            // Only the branch is silent.
            let after = unresolved_in(
                server_module,
                "#Если Сервер И Не Сервер Тогда\n    Х = НетТакогоИмени;\n#КонецЕсли\n    Х = ДругоеНет;\n",
            );
            assert_eq!(after.len(), 1, "after the branch (server={server_module}): {after:?}");
            assert!(after[0].contains("ДругоеНет"), "{after:?}");
        }
    }

    /// `#Иначе` of a dropped branch is compiled: it takes everything the branch did not.
    /// A dropped `#ИначеЕсли` is silent like the dropped `#Если`.
    #[test]
    fn the_else_of_a_dropped_branch_is_live() {
        for server_module in [false, true] {
            let in_else = unresolved_in(
                server_module,
                "#Если Сервер И Не Сервер Тогда\n    А = Скрыто;\n#Иначе\n    Х = НетТакогоИмени;\n#КонецЕсли\n",
            );
            assert_eq!(in_else.len(), 1, "#Иначе (server={server_module}): {in_else:?}");
            assert!(in_else[0].contains("НетТакогоИмени"), "{in_else:?}");

            let in_elsif = unresolved_in(
                server_module,
                "#Если Сервер Тогда\n    Х = 1;\n#ИначеЕсли Клиент И Не Клиент Тогда\n    А = Скрыто;\n#КонецЕсли\n",
            );
            assert!(in_elsif.is_empty(), "#ИначеЕсли (server={server_module}): {in_elsif:?}");
        }
    }

    /// A condition with a symbol nothing is known about is not a contradiction unless a
    /// recognised operand already forces it.
    #[test]
    fn an_undecided_condition_keeps_the_verdict() {
        let unknown = unresolved_in(
            false,
            "#Если Линукс И Не Сервер Тогда\n    Х = НетТакогоИмени;\n#КонецЕсли\n",
        );
        assert_eq!(unknown.len(), 1, "{unknown:?}");
        let forced = unresolved_in(
            false,
            "#Если Линукс И Сервер И Не Сервер Тогда\n    Х = НетТакогоИмени;\n#КонецЕсли\n",
        );
        assert!(forced.is_empty(), "{forced:?}");
    }

    /// An assignment inside a contradictory `#Если` does not bind a local variable
    /// after `#КонецЕсли`, even when the enclosing module's environment is unknown.
    #[test]
    fn contradiction_assignment_does_not_bind_outside_in_unknown_env_module() {
        for server_module in [false, true] {
            let messages = unresolved_in(
                server_module,
                "#Если Сервер И Не Сервер Тогда\n    ТолькоВМертвой = 1;\n    Внутри = ТолькоВМертвой;\n#КонецЕсли\n    Снаружи = ТолькоВМертвой;\n",
            );
            assert_eq!(
                messages,
                ["Имя 'ТолькоВМертвой' не определено"],
                "assignment in contradiction branch must not escape (server={server_module}): {messages:?}"
            );
        }
    }

    /// A module-level contradictory `#Если` silences methods wrapped inside it even when
    /// the module's environment is unknown, while `#Иначе` remains live.
    #[test]
    fn module_level_contradiction_silences_method_in_unknown_env_module() {
        use crate::test_utils::check_with_cfe;

        let source = r#"
#Если Сервер И Не Сервер Тогда
Процедура Мертвая()
    Х = СкрытоеИмя;
КонецПроцедуры
#Иначе
Процедура Живая()
    Х = ЖивоеНетИмени;
КонецПроцедуры
#КонецЕсли
"#;
        let unresolved: Vec<String> =
            check_with_cfe(source, test_fixture::CfeFixtureBuilder::new("").build())
                .into_iter()
                .filter(|diag| diag.code == DiagnosticCode::UnresolvedName)
                .map(|diag| diag.message)
                .collect();
        assert_eq!(unresolved, ["Имя 'ЖивоеНетИмени' не определено"], "{unresolved:?}");
    }

    /// Distinct mobile runtime symbols are independent booleans: combining one with the
    /// negation of another is satisfiable, not a contradiction.
    #[test]
    fn distinct_mobile_runtime_symbols_are_not_a_contradiction() {
        let messages = unresolved_in(
            false,
            "#Если МобильноеПриложениеКлиент И Не МобильноеПриложениеСервер Тогда\n    Х = НетТакогоИмени;\n#КонецЕсли\n",
        );
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(messages[0].contains("НетТакогоИмени"), "{messages:?}");
    }

    /// A qualified call on an absent receiver inside a dead branch emits neither
    /// `UnresolvedName` nor `UnresolvedMethodCall`.
    #[test]
    fn dead_branch_qualified_call_suppresses_unresolved_receiver_diagnostics() {
        use crate::test_utils::{check_cfe_at_with_unreadable, check_with_cfe};

        let source = "Процедура Тест()\n#Если Сервер И Не Сервер Тогда\n    НетТакогоМодуля.Метод();\n#КонецЕсли\nКонецПроцедуры\n";
        let unknown_env = check_with_cfe(source, test_fixture::CfeFixtureBuilder::new("").build());
        let mut builder = test_fixture::CfeFixtureBuilder::new("");
        builder.add_base_module("Проба", source);
        let server_env = check_cfe_at_with_unreadable(
            "CommonModules/Проба/Ext/Module.bsl",
            source,
            builder.build(),
            &[],
            crate::diagnostics,
        );
        for (label, diagnostics) in [("unknown", unknown_env), ("server", server_env)] {
            let matching: Vec<_> = diagnostics
                .into_iter()
                .filter(|diag| {
                    matches!(
                        diag.code,
                        DiagnosticCode::UnresolvedName | DiagnosticCode::UnresolvedMethodCall
                    )
                })
                .collect();
            assert!(matching.is_empty(), "{label}: {matching:?}");
        }
    }

    /// Reads of typed locals inside a dead `#Если` branch stay indeterminate, so field
    /// checks on a closed structure do not fire `UnresolvedField` in code nothing compiles.
    #[test]
    fn dead_branch_typed_local_read_does_not_emit_unresolved_field() {
        use crate::test_utils::{check_cfe_at_with_unreadable, check_with_cfe};

        let server_source = "Процедура Тест()\n    Данные = Новый Структура(\"А\", 1);\n#Если Клиент Тогда\n    Х = Данные.Несуществующее;\n#КонецЕсли\nКонецПроцедуры\n";
        let mut builder = test_fixture::CfeFixtureBuilder::new("");
        builder.add_base_module("Проба", server_source);
        let server_fields: Vec<_> = check_cfe_at_with_unreadable(
            "CommonModules/Проба/Ext/Module.bsl",
            server_source,
            builder.build(),
            &[],
            crate::diagnostics,
        )
        .into_iter()
        .filter(|diag| diag.code == DiagnosticCode::UnresolvedField)
        .collect();
        assert!(server_fields.is_empty(), "server dead branch: {server_fields:?}");

        let unknown_source = "Процедура Тест()\n    Данные = Новый Структура(\"А\", 1);\n#Если Сервер И Не Сервер Тогда\n    Х = Данные.Несуществующее;\n#КонецЕсли\nКонецПроцедуры\n";
        let unknown_fields: Vec<_> =
            check_with_cfe(unknown_source, test_fixture::CfeFixtureBuilder::new("").build())
                .into_iter()
                .filter(|diag| diag.code == DiagnosticCode::UnresolvedField)
                .collect();
        assert!(unknown_fields.is_empty(), "unknown contradiction branch: {unknown_fields:?}");
    }

    #[test]
    fn unread_application_module_keeps_unknown_name_indeterminate() {
        use crate::test_utils::check_with_cfe_unreadable;

        let fixture = test_fixture::CfeFixtureBuilder::new("").build();
        let app_path = fixture.root().join("Ext/ManagedApplicationModule.bsl");
        std::fs::create_dir_all(app_path.parent().unwrap()).unwrap();
        std::fs::write(&app_path, "Процедура МожетБытьЗдесь() Экспорт КонецПроцедуры").unwrap();
        let source = r#"
Процедура Тест()
    Результат = СовершенноНеизвестноеИмя;
КонецПроцедуры
"#;
        let diagnostics =
            check_with_cfe_unreadable(source, fixture, &["Ext/ManagedApplicationModule.bsl"]);
        assert!(
            diagnostics.iter().all(|diag| diag.code != DiagnosticCode::UnresolvedName),
            "an unread application global surface cannot prove absence: {diagnostics:?}"
        );
    }

    /// A method of the implicit object, as the call channel already recognises
    /// it, must not be `UnresolvedName` when read as a bare callee. The kinds'
    /// method surface is attested, so a call of a name the kind has no method for
    /// is a proven miss. A separate common-module control below has no implicit
    /// receiver and still diagnoses a truly absent call.
    struct ObjectKind {
        collection: &'static str,
        element: &'static str,
        methods: &'static [&'static str],
        absent_calls: &'static [&'static str],
        attributes: &'static [&'static str],
    }

    fn object_kinds() -> Vec<ObjectKind> {
        vec![
            ObjectKind {
                collection: "Documents",
                element: "Document",
                methods: &[
                    "ЭтоНовый",
                    "IsNew",
                    "УстановитьНовыйНомер",
                    "ПроверитьЗаполнение",
                    "ПолучитьМакет",
                    "Записать",
                    "Заполнить",
                    "Модифицированность",
                    "УстановитьСсылкуНового",
                    "ПолучитьСсылкуНового",
                    "МоментВремени",
                ],
                absent_calls: &["УстановитьНовыйКод", "ЭтоГруппа", "СовсемНеизвестныйВызов"],
                attributes: &["Сумма", "Ссылка", "ОбменДанными"],
            },
            ObjectKind {
                collection: "Catalogs",
                element: "Catalog",
                methods: &[
                    "ЭтоНовый",
                    "УстановитьНовыйКод",
                    "ПроверитьЗаполнение",
                    "ПолучитьМакет",
                    "Записать",
                    "Заполнить",
                    "Модифицированность",
                    "УстановитьСсылкуНового",
                    "ПолучитьСсылкуНового",
                ],
                absent_calls: &[
                    "УстановитьНовыйНомер",
                    "МоментВремени",
                    "ЭтоГруппа",
                    "СовсемНеизвестныйВызов",
                ],
                attributes: &["Сумма", "Ссылка", "ОбменДанными"],
            },
            ObjectKind {
                collection: "ExchangePlans",
                element: "ExchangePlan",
                methods: &["ЭтоНовый", "УстановитьНовыйКод", "ПроверитьЗаполнение", "Записать"],
                absent_calls: &["УстановитьНовыйНомер", "МоментВремени", "СовсемНеизвестныйВызов"],
                attributes: &["Сумма", "Ссылка", "ОбменДанными"],
            },
            ObjectKind {
                collection: "ChartsOfAccounts",
                element: "ChartOfAccounts",
                methods: &["ЭтоНовый", "ПроверитьЗаполнение", "ПолучитьМакет", "Записать"],
                absent_calls: &[
                    "УстановитьНовыйНомер",
                    "УстановитьНовыйКод",
                    "МоментВремени",
                    "СовсемНеизвестныйВызов",
                ],
                attributes: &["Сумма", "Ссылка", "ОбменДанными"],
            },
            ObjectKind {
                collection: "Tasks",
                element: "Task",
                methods: &[
                    "ЭтоНовый",
                    "УстановитьНовыйНомер",
                    "ПроверитьЗаполнение",
                    "Модифицированность",
                ],
                absent_calls: &["УстановитьНовыйКод", "МоментВремени", "СовсемНеизвестныйВызов"],
                attributes: &["Сумма", "Ссылка", "ОбменДанными"],
            },
            ObjectKind {
                collection: "BusinessProcesses",
                element: "BusinessProcess",
                methods: &["ЭтоНовый", "УстановитьНовыйНомер", "ПроверитьЗаполнение", "Записать"],
                absent_calls: &["УстановитьНовыйКод", "МоментВремени", "СовсемНеизвестныйВызов"],
                attributes: &["Сумма", "Ссылка", "ОбменДанными"],
            },
            ObjectKind {
                collection: "ChartsOfCharacteristicTypes",
                element: "ChartOfCharacteristicTypes",
                methods: &["ЭтоНовый", "УстановитьНовыйКод", "ПроверитьЗаполнение", "Записать"],
                absent_calls: &[
                    "ПолучитьМакет",
                    "МоментВремени",
                    "ЭтоГруппа",
                    "СовсемНеизвестныйВызов",
                ],
                attributes: &["Сумма", "Ссылка", "ОбменДанными"],
            },
            ObjectKind {
                collection: "ChartsOfCalculationTypes",
                element: "ChartOfCalculationTypes",
                methods: &["ЭтоНовый", "ПроверитьЗаполнение", "ПолучитьМакет", "Записать"],
                absent_calls: &[
                    "УстановитьНовыйНомер",
                    "УстановитьНовыйКод",
                    "МоментВремени",
                    "СовсемНеизвестныйВызов",
                ],
                attributes: &["Сумма", "Ссылка", "ОбменДанными"],
            },
            ObjectKind {
                collection: "DataProcessors",
                element: "DataProcessor",
                methods: &["ПроверитьЗаполнение", "ПолучитьМакет"],
                absent_calls: &["ЭтоНовый", "Записать", "МоментВремени", "СовсемНеизвестныйВызов"],
                attributes: &["Сумма"],
            },
            ObjectKind {
                collection: "Reports",
                element: "Report",
                methods: &["ПроверитьЗаполнение", "ПолучитьМакет"],
                absent_calls: &["ЭтоНовый", "Записать", "МоментВремени", "СовсемНеизвестныйВызов"],
                attributes: &["Сумма"],
            },
        ]
    }

    fn object_module_source(kind: &ObjectKind) -> String {
        let mut body = String::from("Процедура Тест()\n");
        for method in kind.methods {
            body.push_str(&format!("    {method}();\n"));
        }
        if kind.methods.contains(&"ЭтоНовый") {
            body.push_str("    ЭтотОбъект.ЭтоНовый();\n");
        }
        for attribute in kind.attributes {
            body.push_str(&format!("    Значение = {attribute};\n"));
        }
        // A method is not a value: the same spelling read, not called, stays absent.
        body.push_str("    Значение = ЭтоНовый;\n");
        for call in kind.absent_calls {
            body.push_str(&format!("    {call}();\n"));
        }
        body.push_str("КонецПроцедуры\n");
        body
    }

    fn write_object_xml(root: &std::path::Path, kind: &ObjectKind, name: &str) {
        let dir = root.join(kind.collection);
        std::fs::create_dir_all(&dir).expect("create collection directory");
        let xml = format!(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
<{element} uuid="aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"><Properties><Name>{name}</Name></Properties><ChildObjects>
<Attribute uuid="aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeef"><Properties><Name>Сумма</Name><Type/></Properties></Attribute>
</ChildObjects></{element}></MetaDataObject>"#,
            element = kind.element,
        );
        std::fs::write(dir.join(format!("{name}.xml")), xml).expect("write object metadata");
    }

    fn write_catalog_xml(root: &std::path::Path, name: &str, properties: &str) {
        let dir = root.join("Catalogs");
        std::fs::create_dir_all(&dir).expect("create collection directory");
        let xml = format!(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
<Catalog uuid="aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"><Properties><Name>{name}</Name>{properties}</Properties></Catalog></MetaDataObject>"#,
        );
        std::fs::write(dir.join(format!("{name}.xml")), xml).expect("write catalog metadata");
    }

    fn tokens(
        source: &str,
        diagnostics: &[crate::Diagnostic],
        code: DiagnosticCode,
    ) -> Vec<String> {
        diagnostics
            .iter()
            .filter(|diag| diag.code == code)
            .map(|diag| {
                source[usize::from(diag.range.start())..usize::from(diag.range.end())].to_string()
            })
            .collect()
    }

    fn diagnosed_token<'a>(source: &'a str, diag: &crate::Diagnostic) -> (&'a str, &'a str) {
        let end = usize::from(diag.range.end());
        (&source[usize::from(diag.range.start())..end], source[end..].trim_start())
    }

    fn is_call_callee(
        source: &str,
        diagnostics: &[crate::Diagnostic],
        code: DiagnosticCode,
        name: &str,
    ) -> bool {
        diagnostics.iter().filter(|diag| diag.code == code).any(|diag| {
            let (token, after) = diagnosed_token(source, diag);
            token == name && after.starts_with('(')
        })
    }

    fn value_read_is_unresolved(
        source: &str,
        diagnostics: &[crate::Diagnostic],
        name: &str,
    ) -> bool {
        diagnostics.iter().filter(|diag| diag.code == DiagnosticCode::UnresolvedName).any(|diag| {
            let (token, after) = diagnosed_token(source, diag);
            token == name && !after.starts_with('(')
        })
    }

    #[test]
    fn object_module_bare_method_is_not_an_unresolved_name() {
        for kind in object_kinds() {
            let name = "Объект";
            let source = object_module_source(&kind);
            let fixture = test_fixture::CfeFixtureBuilder::new("").build();
            write_object_xml(fixture.root(), &kind, name);
            let relative = format!("{}/{name}/Ext/ObjectModule.bsl", kind.collection);
            let diagnostics = crate::test_utils::check_cfe_at_with_unreadable(
                &relative,
                &source,
                fixture,
                &[],
                crate::diagnostics,
            );
            let unresolved = tokens(&source, &diagnostics, DiagnosticCode::UnresolvedName);
            let bare = tokens(&source, &diagnostics, DiagnosticCode::UnresolvedBareCall);
            assert!(
                bare.is_empty(),
                "{}: UnresolvedName owns the token when it is on: bare={bare:?} unresolved={unresolved:?}",
                kind.collection
            );
            for method in kind.methods {
                assert!(
                    !is_call_callee(&source, &diagnostics, DiagnosticCode::UnresolvedName, method),
                    "{}: bare {method}() is a method of the implicit object: {unresolved:?}",
                    kind.collection
                );
            }
            for attribute in kind.attributes {
                assert!(
                    !unresolved.iter().any(|token| token == attribute),
                    "{}: attribute {attribute} must stay resolved: {unresolved:?}",
                    kind.collection
                );
            }
            // The kinds' method surface is attested, so a call of a name no method of the
            // kind owns - and the object module does not export - is a proven miss. This
            // holds for the data processor and the report too: their method surface is the
            // platform's own even though their properties are the configuration's. A name
            // that is a conditional standard ATTRIBUTE of the kind (`ЭтоГруппа`) is
            // reported here as well: a call asks the method surface, which no attribute
            // answers in any presence state.
            for call in kind.absent_calls {
                assert!(
                    is_call_callee(&source, &diagnostics, DiagnosticCode::UnresolvedName, call),
                    "{}: the attested implicit receiver surface proves {call}() absent: {unresolved:?}",
                    kind.collection
                );
            }
            assert!(
                value_read_is_unresolved(&source, &diagnostics, "ЭтоНовый"),
                "{}: bare value read of a method spelling is unresolved once Fields are attested: {unresolved:?}",
                kind.collection
            );
            if kind.methods.contains(&"ЭтоНовый") {
                assert!(
                    !is_call_callee(
                        &source,
                        &diagnostics,
                        DiagnosticCode::UnresolvedName,
                        "ЭтоНовый"
                    ),
                    "{}: the value-read diagnostic must not land on the call: {unresolved:?}",
                    kind.collection
                );
            }
        }
    }

    #[test]
    fn a_local_of_the_method_name_still_binds_the_value() {
        let source = r#"
Процедура Тест(ЭтоНовый)
    Значение = ЭтоНовый;
    ЭтоНовый();
    СовсемНеизвестныйВызов();
КонецПроцедуры
"#;
        let fixture = test_fixture::CfeFixtureBuilder::new("").build();
        write_object_xml(
            fixture.root(),
            &ObjectKind {
                collection: "Documents",
                element: "Document",
                methods: &[],
                absent_calls: &[],
                attributes: &[],
            },
            "Объект",
        );
        let diagnostics = crate::test_utils::check_cfe_at_with_unreadable(
            "Documents/Объект/Ext/ObjectModule.bsl",
            source,
            fixture,
            &[],
            crate::diagnostics,
        );
        let unresolved = tokens(source, &diagnostics, DiagnosticCode::UnresolvedName);
        assert!(
            !unresolved.iter().any(|name| name == "ЭтоНовый"),
            "the parameter owns the value read: {diagnostics:?}"
        );
        // The parameter owns the value read above, but it does not own a call of a name no
        // method of the kind has: the attested method surface decides that one.
        assert!(
            is_call_callee(
                source,
                &diagnostics,
                DiagnosticCode::UnresolvedName,
                "СовсемНеизвестныйВызов"
            ),
            "the attested implicit receiver proves a call nothing owns absent: {diagnostics:?}"
        );
        assert!(diagnostics.iter().all(|diag| diag.code != DiagnosticCode::UnresolvedBareCall));
    }

    /// An export root has no collection directory. Both `ExternalDataProcessor` and
    /// `ExternalReport` carry attested method and field surfaces, so their own platform
    /// methods, `ИспользуемоеИмяФайла`, and XML attributes stay resolved while unknown
    /// bare calls and unknown bare reads are reported.
    #[test]
    fn external_object_module_bare_method_is_not_an_unresolved_name() {
        for (element, kind) in [
            ("ExternalDataProcessor", bsl_metadata::ExternalObjectKind::DataProcessor),
            ("ExternalReport", bsl_metadata::ExternalObjectKind::Report),
        ] {
            let diagnostics = external_object_diagnostics(element, kind);
            let source = external_object_source();
            let unresolved = tokens(&source, &diagnostics, DiagnosticCode::UnresolvedName);
            assert!(
                diagnostics.iter().all(|diag| diag.code != DiagnosticCode::UnresolvedBareCall),
                "{element}: UnresolvedBareCall must defer: {diagnostics:?}"
            );
            for method in ["ПроверитьЗаполнение", "ПолучитьМакет"] {
                assert!(
                    !is_call_callee(&source, &diagnostics, DiagnosticCode::UnresolvedName, method),
                    "{element}: bare {method}() is a method of the export: {unresolved:?}"
                );
            }
            for prop in ["Сумма", "ИспользуемоеИмяФайла"] {
                assert!(
                    !unresolved.iter().any(|token| token == prop),
                    "{element}: {prop} must stay resolved: {unresolved:?}"
                );
            }
            for call in ["ЭтоНовый", "СовсемНеизвестныйВызов"] {
                assert!(
                    is_call_callee(&source, &diagnostics, DiagnosticCode::UnresolvedName, call),
                    "{element}: attested implicit receiver surface proves {call}() absent: {unresolved:?}"
                );
            }
            assert!(
                value_read_is_unresolved(&source, &diagnostics, "НеизвестноеИмя"),
                "{element}: unknown bare read must be reported: {unresolved:?}"
            );
        }
    }

    fn external_object_source() -> String {
        "\
Процедура Тест()
    ПроверитьЗаполнение();
    ПолучитьМакет();
    Значение = Сумма;
    Файл = ИспользуемоеИмяФайла;
    Промах = НеизвестноеИмя;
    ЭтоНовый();
    СовсемНеизвестныйВызов();
КонецПроцедуры
"
        .to_string()
    }

    fn external_object_diagnostics(
        element: &str,
        kind: bsl_metadata::ExternalObjectKind,
    ) -> Vec<crate::Diagnostic> {
        use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
        use ide_db::metadata::{RootKind, WorkspaceConfigsSnapshot};
        use ide_db::RootDatabaseImpl;
        use vfs::{FileId, FileSet, VfsPath};

        let root = stdx::test_temp::unique_dir("bsl_external_object_bare");
        let _ = std::fs::remove_dir_all(&root);
        let base = root.join("cf");
        let export = root.join("export");
        std::fs::create_dir_all(base.join("CommonModules")).expect("base");
        std::fs::write(base.join("Configuration.xml"), "<MetaDataObject/>").expect("base xml");
        let name = "Внешняя";
        std::fs::create_dir_all(export.join(name).join("Ext")).expect("export module dir");
        let xml = format!(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
<{element} uuid="aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"><Properties><Name>{name}</Name></Properties><ChildObjects>
<Attribute uuid="aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeef"><Properties><Name>Сумма</Name><Type/></Properties></Attribute>
</ChildObjects></{element}></MetaDataObject>"#
        );
        std::fs::write(export.join(format!("{name}.xml")), xml).expect("export xml");

        let mut db = RootDatabaseImpl::new();
        let file_id = FileId(0);
        let module_path = export.join(name).join("Ext/ObjectModule.bsl");
        let mut file_set = FileSet::default();
        file_set.insert(file_id, VfsPath::new(module_path.to_string_lossy().into_owned()));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
        db.set_file_source_root(file_id, SourceRootId(0));
        db.set_file_text(file_id, &external_object_source());

        let paths = vec![(None, base.clone()), (Some("EXPORT".to_string()), export.clone())];
        db.set_workspace_configs_snapshot(WorkspaceConfigsSnapshot {
            walked_paths: Vec::new(),
            external_owners: Vec::new(),
            compilation_overrides: Default::default(),
            extension_scopes: vec![None, None],
            canonical_paths: paths.iter().map(|(_, path)| path.clone()).collect(),
            kinds: vec![RootKind::Base, RootKind::External(kind)],
            paths,
            closures: vec![vec![], vec![]],
            topological_order: vec![0, 1],
            fingerprint: Some(element.to_string()),
            source_exclusions: Default::default(),
        });

        let config_path = export.to_string_lossy();
        let config_path_input = ide_db::metadata::intern_configuration_path(
            &db,
            config_path.as_ref(),
            db.config_root_revision_for_path(std::path::Path::new(config_path.as_ref())),
        );
        let config = crate::DiagnosticsConfig::all_enabled();
        let provider = ide_db::SalsaProvider::new(&db, Some(config_path_input));
        let ctx = crate::DiagnosticsContext::new(&config, file_id, &provider);
        let diagnostics = crate::diagnostics(&ctx);
        let _ = std::fs::remove_dir_all(&root);
        diagnostics
    }

    /// With `UnresolvedName` off, the call channel still owns the token. A known method
    /// stays silent; a call of a name the attested implicit receiver surface does not own
    /// is reported by the call channel.
    #[test]
    fn default_profile_keeps_the_call_channel_for_an_object_module() {
        let source = "\
Процедура Тест()
    ЭтоНовый();
    СовсемНеизвестныйВызов();
КонецПроцедуры
";
        let fixture = test_fixture::CfeFixtureBuilder::new("").build();
        write_object_xml(
            fixture.root(),
            &ObjectKind {
                collection: "Documents",
                element: "Document",
                methods: &[],
                absent_calls: &[],
                attributes: &[],
            },
            "Объект",
        );
        let diagnostics = crate::test_utils::check_cfe_at_with_unreadable_config_and_setup(
            "Documents/Объект/Ext/ObjectModule.bsl",
            source,
            fixture,
            &[],
            crate::DiagnosticsConfig::default(),
            |_| {},
            crate::diagnostics,
        );
        assert!(
            !is_call_callee(source, &diagnostics, DiagnosticCode::UnresolvedBareCall, "ЭтоНовый"),
            "the call channel already recognises ЭтоНовый(): {diagnostics:?}"
        );
        assert!(
            is_call_callee(
                source,
                &diagnostics,
                DiagnosticCode::UnresolvedBareCall,
                "СовсемНеизвестныйВызов",
            ),
            "the call channel reports a call the attested receiver surface does not own: {diagnostics:?}"
        );
        assert!(diagnostics.iter().all(|diag| diag.code != DiagnosticCode::UnresolvedName));
    }

    /// An ordinary form has an unreadable implicit receiver. Neither a bare call nor
    /// a value read can be classified as absent from that unknown surface. A common-
    /// module control proves the same value spelling is still diagnosed when its
    /// receiver surface is complete.
    #[test]
    fn unreadable_form_bare_call_is_not_an_unresolved_name() {
        let source = "\
Процедура Тест()
    Закрыть();
    Значение = Закрыть;
КонецПроцедуры
";
        let diagnostics = crate::test_utils::check_cfe_at_with_unreadable(
            "DataProcessors/Обр/Forms/Форма/Ext/Form/Module.bsl",
            source,
            test_fixture::CfeFixtureBuilder::new("").build(),
            &[],
            crate::diagnostics,
        );
        assert!(
            diagnostics.iter().all(|diag| diag.code != DiagnosticCode::UnresolvedBareCall),
            "the call channel leaves an unreadable receiver alone: {diagnostics:?}"
        );
        assert!(
            !is_call_callee(source, &diagnostics, DiagnosticCode::UnresolvedName, "Закрыть"),
            "a bare call on an unreadable form must not be accused as an undefined name: {diagnostics:?}"
        );
        assert!(
            !value_read_is_unresolved(source, &diagnostics, "Закрыть"),
            "an unreadable form surface cannot prove this value absent: {diagnostics:?}"
        );

        let control_source = "Процедура Тест()\n    Значение = Закрыть;\nКонецПроцедуры\n";
        let control = crate::test_utils::check_with_cfe(
            control_source,
            test_fixture::CfeFixtureBuilder::new("").build(),
        );
        assert!(
            value_read_is_unresolved(control_source, &control, "Закрыть"),
            "the complete common-module control still diagnoses the same value read: {control:?}"
        );
    }

    #[test]
    fn a_common_module_has_no_implicit_object_method() {
        let source = r#"
Процедура Тест()
    ЭтоНовый();
КонецПроцедуры
"#;
        let diagnostics = crate::test_utils::check_with_cfe(
            source,
            test_fixture::CfeFixtureBuilder::new("").build(),
        );
        assert!(
            is_call_callee(source, &diagnostics, DiagnosticCode::UnresolvedName, "ЭтоНовый"),
            "a common module has no implicit object: {diagnostics:?}"
        );
        assert!(diagnostics.iter().all(|diag| diag.code != DiagnosticCode::UnresolvedBareCall));
    }

    /// A standard attribute the object's kind declares conditionally, whose presence
    /// this object's own properties refute (a flat catalog's `ЭтоГруппа`/`Родитель`, a
    /// zero-length code's `Код`), is a proven miss: the configuration metadata decides
    /// it without any platform member-surface attestation. The attestation gate must
    /// keep covering everything else: a present conditional attribute stays resolved, and
    /// an unknown name is reported, as is a bare call of the refuted attribute - a call
    /// asks the kind's attested method surface, and no attribute of it carries the name.
    #[test]
    fn conditional_standard_attribute_absent_by_local_metadata_is_a_proven_miss() {
        let source = "\
Процедура ПередЗаписью(Отказ)
\tЕсли НЕ ЭтоГруппа И НЕ ЗначениеЗаполнено(Код) Тогда
\t\tЗначение = Наименование;
\t\tЗначение2 = СовершенноНеизвестноеИмя;
\tКонецЕсли;
\tЗначение3 = Родитель;
КонецПроцедуры

Процедура Вызовы()
\tЭтоГруппа();
КонецПроцедуры
";
        let fixture = test_fixture::CfeFixtureBuilder::new("").build();
        write_catalog_xml(
            fixture.root(),
            "Плоский",
            "<Hierarchical>false</Hierarchical><CodeLength>0</CodeLength>\
             <DescriptionLength>100</DescriptionLength>",
        );
        let diagnostics = crate::test_utils::check_cfe_at_with_unreadable(
            "Catalogs/Плоский/Ext/ObjectModule.bsl",
            source,
            fixture,
            &[],
            crate::diagnostics,
        );
        let unresolved = tokens(source, &diagnostics, DiagnosticCode::UnresolvedName);
        for name in ["ЭтоГруппа", "Код", "Родитель"] {
            assert!(
                unresolved.iter().any(|token| token == name),
                "{name} is refuted by the object's own properties and must be reported: {unresolved:?}"
            );
        }
        assert!(
            !unresolved.iter().any(|token| token == "Наименование"),
            "a present conditional attribute stays resolved: {unresolved:?}"
        );
        assert!(
            unresolved.iter().any(|token| token == "СовершенноНеизвестноеИмя"),
            "an unknown bare read is reported once the catalog Fields surface is attested: {unresolved:?}"
        );
        assert!(
            is_call_callee(source, &diagnostics, DiagnosticCode::UnresolvedName, "ЭтоГруппа"),
            "a bare call of a refuted attribute is a name no method of the kind owns: {unresolved:?}"
        );
    }

    #[test]
    fn partial_metadata_does_not_turn_missing_conditional_properties_into_proof() {
        let source = "\
Процедура ПередЗаписью(Отказ)\n\tЗначение = ЭтоГруппа;\n\tЗначение2 = Родитель;\n\tЗначение3 = Код;\n\tЗначение4 = СовершенноНеизвестноеИмя;\nКонецПроцедуры\n";
        let fixture = test_fixture::CfeFixtureBuilder::new("").build();
        write_catalog_xml(fixture.root(), "Неполный", "");
        let diagnostics = crate::test_utils::check_cfe_at_with_unreadable(
            "Catalogs/Неполный/Ext/ObjectModule.bsl",
            source,
            fixture,
            &[],
            crate::diagnostics,
        );
        let unresolved = tokens(source, &diagnostics, DiagnosticCode::UnresolvedName);
        for name in ["ЭтоГруппа", "Родитель", "Код"] {
            assert!(
                !unresolved.iter().any(|token| token == name),
                "missing XML property must leave conditional attribute {name} indeterminate: {unresolved:?}"
            );
        }
        assert!(
            unresolved.iter().any(|token| token == "СовершенноНеизвестноеИмя"),
            "a non-standard unknown name is still judged by the attested Fields surface: {unresolved:?}"
        );
    }

    #[test]
    fn hierarchy_of_items_catalog_refutes_is_folder_and_keeps_parent_resolved() {
        let source = "\
Процедура ПередЗаписью(Отказ)
\tЗначение = ЭтоГруппа;
\tЗначение2 = Родитель;
КонецПроцедуры
";
        let fixture = test_fixture::CfeFixtureBuilder::new("").build();
        write_catalog_xml(
            fixture.root(),
            "Партнеры",
            "<Hierarchical>true</Hierarchical><HierarchyType>HierarchyOfItems</HierarchyType>\
             <CodeLength>9</CodeLength><DescriptionLength>25</DescriptionLength>",
        );
        let diagnostics = crate::test_utils::check_cfe_at_with_unreadable(
            "Catalogs/Партнеры/Ext/ObjectModule.bsl",
            source,
            fixture,
            &[],
            crate::diagnostics,
        );
        let unresolved = tokens(source, &diagnostics, DiagnosticCode::UnresolvedName);
        assert_eq!(unresolved, vec!["ЭтоГруппа".to_string()]);
    }

    #[test]
    fn partial_metadata_assignment_to_unknown_conditional_attr_is_not_unused_local() {
        let source = "\
Процедура ПередЗаписью(Отказ)
\tЭтоГруппа = Ложь;
\tМертваяЛокаль = 1;
КонецПроцедуры
";
        let fixture = test_fixture::CfeFixtureBuilder::new("").build();
        write_catalog_xml(fixture.root(), "Неполный", "");
        let diagnostics = crate::test_utils::check_cfe_at_with_unreadable(
            "Catalogs/Неполный/Ext/ObjectModule.bsl",
            source,
            fixture,
            &[],
            crate::diagnostics,
        );
        let unused = tokens(source, &diagnostics, DiagnosticCode::UnusedLocalVariable);
        assert!(
            !unused.iter().any(|token| token == "ЭтоГруппа"),
            "writing an unproven conditional standard attribute must not report UnusedLocalVariable: {unused:?}"
        );
        assert!(
            unused.iter().any(|token| token == "МертваяЛокаль"),
            "writing an unknown name on an attested Fields surface reports UnusedLocalVariable: {unused:?}"
        );
    }

    #[test]
    fn unreadable_common_attribute_keeps_object_module_fields_open() {
        let source = "\
Процедура ПередЗаписью(Отказ)
\tЗначение = СовершенноНеизвестноеИмя;
\tМертваяЛокаль = 1;
КонецПроцедуры
";
        let config_xml = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
<Configuration uuid="00000000-0000-0000-0000-000000000001">
<Properties><Name>TestConfiguration</Name></Properties>
<ChildObjects>
<CommonAttribute>СломанныйОбщийРеквизит</CommonAttribute>
<Catalog>Спр</Catalog>
</ChildObjects>
</Configuration></MetaDataObject>"#;
        let fixture = test_fixture::CfeFixtureBuilder::new(config_xml).build();
        write_catalog_xml(
            fixture.root(),
            "Спр",
            "<Hierarchical>false</Hierarchical><CodeLength>9</CodeLength>\
             <DescriptionLength>25</DescriptionLength><Owners/>",
        );
        let common_dir = fixture.root().join("CommonAttributes");
        std::fs::create_dir_all(&common_dir).expect("create CommonAttributes");
        std::fs::write(common_dir.join("СломанныйОбщийРеквизит.xml"), "<broken")
            .expect("write malformed common attribute xml");
        let diagnostics = crate::test_utils::check_cfe_at_with_unreadable(
            "Catalogs/Спр/Ext/ObjectModule.bsl",
            source,
            fixture,
            &[],
            crate::diagnostics,
        );
        let unresolved = tokens(source, &diagnostics, DiagnosticCode::UnresolvedName);
        let unused = tokens(source, &diagnostics, DiagnosticCode::UnusedLocalVariable);
        assert!(
            unresolved.is_empty(),
            "unreadable common attribute must keep ObjectModule bare reads indeterminate: {unresolved:?}"
        );
        assert!(
            unused.is_empty(),
            "unreadable common attribute must keep ObjectModule bare assignments indeterminate: {unused:?}"
        );
    }

    #[test]
    fn independent_data_separator_resolves_as_bare_object_member() {
        let source = "\
Процедура ПередУдалением(Отказ)
\tРазделитель = ОбластьДанныхОсновныеДанные;
\tЗначение = НесуществующееПоле;
\tОбластьДанныхОсновныеДанные = Разделитель;
КонецПроцедуры
";
        let config_xml = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
<Configuration uuid="00000000-0000-0000-0000-000000000001">
<Properties><Name>TestConfiguration</Name></Properties>
<ChildObjects>
<CommonAttribute>ОбластьДанныхОсновныеДанные</CommonAttribute>
<ExchangePlan>МиграцияПриложений</ExchangePlan>
</ChildObjects>
</Configuration></MetaDataObject>"#;
        let fixture = test_fixture::CfeFixtureBuilder::new(config_xml).build();
        let ep_dir = fixture.root().join("ExchangePlans");
        std::fs::create_dir_all(&ep_dir).expect("create ExchangePlans");
        std::fs::write(
            ep_dir.join("МиграцияПриложений.xml"),
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
<ExchangePlan uuid="aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"><Properties>
<Name>МиграцияПриложений</Name><CodeLength>36</CodeLength><DescriptionLength>250</DescriptionLength>
</Properties><ChildObjects/></ExchangePlan></MetaDataObject>"#,
        )
        .expect("write exchange plan xml");
        let common_dir = fixture.root().join("CommonAttributes");
        std::fs::create_dir_all(&common_dir).expect("create CommonAttributes");
        std::fs::write(
            common_dir.join("ОбластьДанныхОсновныеДанные.xml"),
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xs="http://www.w3.org/2001/XMLSchema" version="2.20">
<CommonAttribute uuid="6df2bb92-558c-4453-9de4-e4176e8f93dc"><Properties>
<Name>ОбластьДанныхОсновныеДанные</Name>
<Type><v8:Type>xs:decimal</v8:Type><v8:NumberQualifiers><v8:Digits>7</v8:Digits><v8:FractionDigits>0</v8:FractionDigits><v8:AllowedSign>Nonnegative</v8:AllowedSign></v8:NumberQualifiers></Type>
<Content/>
<AutoUse>Use</AutoUse>
<DataSeparation>Separate</DataSeparation>
<SeparatedDataUse>Independently</SeparatedDataUse>
</Properties></CommonAttribute></MetaDataObject>"#,
        )
        .expect("write separator xml");
        let diagnostics = crate::test_utils::check_cfe_at_with_unreadable(
            "ExchangePlans/МиграцияПриложений/Ext/ObjectModule.bsl",
            source,
            fixture,
            &[],
            crate::diagnostics,
        );
        let unresolved = tokens(source, &diagnostics, DiagnosticCode::UnresolvedName);
        let unused = tokens(source, &diagnostics, DiagnosticCode::UnusedLocalVariable);
        assert_eq!(unresolved, vec!["НесуществующееПоле".to_string()]);
        assert!(
            !unused.iter().any(|token| token == "ОбластьДанныхОсновныеДанные"),
            "writing an independent separator in ObjectModule must resolve as ObjectMember: {unused:?}"
        );
    }

    #[test]
    fn conditional_standard_attribute_present_stays_resolved() {
        let source = "\
Процедура ПередЗаписью(Отказ)
\tЗначение = ЭтоГруппа;
\tЗначение2 = Код;
\tЗначение3 = Родитель;
\tЗначение4 = Наименование;
КонецПроцедуры
";
        let fixture = test_fixture::CfeFixtureBuilder::new("").build();
        write_catalog_xml(
            fixture.root(),
            "Иерархия",
            "<Hierarchical>true</Hierarchical><CodeLength>9</CodeLength>\
             <DescriptionLength>25</DescriptionLength>",
        );
        let diagnostics = crate::test_utils::check_cfe_at_with_unreadable(
            "Catalogs/Иерархия/Ext/ObjectModule.bsl",
            source,
            fixture,
            &[],
            crate::diagnostics,
        );
        let unresolved = tokens(source, &diagnostics, DiagnosticCode::UnresolvedName);
        assert!(
            unresolved.is_empty(),
            "every satisfied conditional attribute resolves: {unresolved:?}"
        );
    }

    #[test]
    fn metadata_keeps_the_rule_default_off_until_corpus_gates_pass() {
        let metadata = crate::handlers::get_metadata(DiagnosticCode::UnresolvedName).unwrap();
        assert_eq!(metadata.diagnostic_type, DiagnosticType::Error);
        assert_eq!(metadata.severity, DiagnosticSeverityLevel::Major);
        assert!(!metadata.activated_by_default);
        assert!(crate::DiagnosticsConfig::default().is_disabled(DiagnosticCode::UnresolvedName));
        assert!(
            !crate::DiagnosticsConfig::all_enabled().is_disabled(DiagnosticCode::UnresolvedName)
        );
    }

    /// Messages of `UnresolvedName` for `source` as the body of the common module
    /// `Caller` whose metadata carries the given flags.
    fn unresolved_in_flagged_module(
        server_call: bool,
        ordinary: bool,
        ordinary_app_support: bool,
        source: &str,
    ) -> Vec<String> {
        use crate::test_utils::check_with_cfe_config;

        let fixture = test_fixture::CfeFixtureBuilder::new("").build();
        let modules = fixture.root().join("CommonModules");
        let ext = modules.join("Caller/Ext");
        std::fs::create_dir_all(&ext).expect("create CommonModule directory");
        std::fs::write(ext.join("Module.bsl"), source).expect("write CommonModule body");
        std::fs::write(
            modules.join("Caller.xml"),
            format!(
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses">
<CommonModule uuid="52000000-0000-0000-0000-000000000002"><Properties>
<Name>Caller</Name>
<ClientManagedApplication>false</ClientManagedApplication>
<Server>true</Server>
<ExternalConnection>true</ExternalConnection>
<ClientOrdinaryApplication>{ordinary}</ClientOrdinaryApplication>
<ServerCall>{server_call}</ServerCall>
</Properties></CommonModule>
</MetaDataObject>"#
            ),
        )
        .expect("write CommonModule metadata");
        let config = crate::DiagnosticsConfig {
            ordinary_app_support,
            ..crate::DiagnosticsConfig::all_enabled()
        };
        check_with_cfe_config(source, fixture, config)
            .into_iter()
            .filter(|diag| diag.code == DiagnosticCode::UnresolvedName)
            .map(|diag| diag.message)
            .collect()
    }

    /// A `ServerCall` module flagged «Клиент (обычное приложение)» is compiled in the
    /// thick client of the ordinary application, so its `#Если Клиент` block is live
    /// and a name nothing declares there is reported. The pairs differ in one flag.
    #[test]
    fn a_client_block_of_a_server_call_module_with_the_ordinary_client_is_live() {
        let client_block = "#Если Клиент Тогда\nПроцедура Тест()\n    Х = НетТакогоИмени;\nКонецПроцедуры\n#КонецЕсли\n";
        let in_body = "Процедура Тест()\n#Если Клиент Тогда\n    Х = НетТакогоИмени;\n#КонецЕсли\nКонецПроцедуры\n";
        for ordinary_app_support in [false, true] {
            for source in [client_block, in_body] {
                // Control: without `ServerCall` the module has the ordinary client.
                let control =
                    unresolved_in_flagged_module(false, true, ordinary_app_support, source);
                assert_eq!(
                    control.len(),
                    1,
                    "control (support={ordinary_app_support}): {control:?}"
                );

                let live = unresolved_in_flagged_module(true, true, ordinary_app_support, source);
                assert_eq!(
                    live.len(),
                    1,
                    "ServerCall + ordinary (support={ordinary_app_support}): {live:?}"
                );
                assert!(live[0].contains("НетТакогоИмени"), "{live:?}");
            }
        }
    }

    /// The suppression keeps its two intended cases next to the live one above: a
    /// client block of a module no client compiles, and a contradictory condition in a
    /// module that does have the ordinary client.
    #[test]
    fn a_client_block_no_client_compiles_stays_silent() {
        let client_block = "#Если Клиент Тогда\nПроцедура Тест()\n    Х = НетТакогоИмени;\nКонецПроцедуры\n#КонецЕсли\n";
        let in_body = "Процедура Тест()\n#Если Клиент Тогда\n    Х = НетТакогоИмени;\n#КонецЕсли\nКонецПроцедуры\n";
        let contradiction = "Процедура Тест()\n#Если Сервер И Не Сервер Тогда\n    Х = НетТакогоИмени;\n#КонецЕсли\nКонецПроцедуры\n";
        for ordinary_app_support in [false, true] {
            for source in [client_block, in_body] {
                // Server only: no environment of the module is a client.
                let silent =
                    unresolved_in_flagged_module(true, false, ordinary_app_support, source);
                assert!(
                    silent.is_empty(),
                    "server only (support={ordinary_app_support}): {silent:?}"
                );
            }
            let dead =
                unresolved_in_flagged_module(true, true, ordinary_app_support, contradiction);
            assert!(dead.is_empty(), "contradiction (support={ordinary_app_support}): {dead:?}");
        }
    }

    /// Findings of every rule in a base common module with the given flags.
    fn check_base_common_module(source: &str, global: bool, client: bool) -> Vec<Diagnostic> {
        let mut builder = test_fixture::CfeFixtureBuilder::new("");
        if global {
            builder.add_base_module_global("Caller", source);
        } else {
            builder.add_base_module("Caller", source);
        }
        crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            source,
            builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                if client {
                    let path = fixture.root().join("CommonModules/Caller.xml");
                    let xml = std::fs::read_to_string(&path).unwrap();
                    let client_xml = xml.replace(
                        "<ClientManagedApplication>false</ClientManagedApplication>",
                        "<ClientManagedApplication>true</ClientManagedApplication>",
                    );
                    assert_ne!(xml, client_xml, "the fixture must declare the client flag");
                    std::fs::write(path, client_xml).unwrap();
                }
            },
            |_, ctx| crate::diagnostics(ctx),
        )
    }

    fn unresolved_names(diagnostics: &[Diagnostic]) -> Vec<&str> {
        diagnostics
            .iter()
            .filter(|diag| diag.code == DiagnosticCode::UnresolvedName)
            .map(|diag| diag.message.as_str())
            .collect()
    }

    #[test]
    fn this_object_names_a_client_common_module() {
        let source = "Процедура Проверить() Экспорт\n    Контекст = ЭтотОбъект;\n    Контекст = НетТакогоИмени;\nКонецПроцедуры\n";
        let client = check_base_common_module(source, false, true);
        let names = unresolved_names(&client);
        assert_eq!(names.len(), 1, "{client:?}");
        assert!(names[0].contains("НетТакогоИмени"));

        for (global, client) in [(false, false), (true, true)] {
            let diagnostics = check_base_common_module(source, global, client);
            assert_eq!(
                unresolved_names(&diagnostics).len(),
                2,
                "global = {global}, client = {client}: {diagnostics:?}"
            );
        }
    }

    #[test]
    fn a_call_through_this_object_of_a_client_common_module_is_judged_once() {
        let source = "Процедура Проверить() Экспорт\n    ЭтотОбъект.Общая();\n    ЭтотОбъект.Общая(1);\n    ЭтотОбъект.НетТакой();\nКонецПроцедуры\n\nПроцедура Общая(Параметр) Экспорт\n    Сообщить(Параметр);\nКонецПроцедуры\n";
        let diagnostics = check_base_common_module(source, false, true);
        let count = |code| diagnostics.iter().filter(|diag| diag.code == code).count();
        assert_eq!(count(DiagnosticCode::UnresolvedName), 0, "{diagnostics:?}");
        assert_eq!(count(DiagnosticCode::UnresolvedMethodCall), 1, "{diagnostics:?}");
        assert_eq!(count(DiagnosticCode::MissedRequiredParameter), 1, "{diagnostics:?}");
        assert_eq!(count(DiagnosticCode::RedundantAccessToObject), 0, "{diagnostics:?}");
    }

    #[test]
    fn a_client_common_module_registers_its_own_callback() {
        let source = "Процедура Проверить() Экспорт\n    О = Новый ОписаниеОповещения(\"Готово\", ЭтотОбъект);\n    О = Новый ОписаниеОповещения(\"НетОбработчика\", ЭтотОбъект);\n    ПоказатьВопрос(О, \"?\", РежимДиалогаВопрос.ДаНет);\nКонецПроцедуры\n\nПроцедура Готово(Ответ, Параметры) Экспорт\nКонецПроцедуры\n";
        let diagnostics = check_base_common_module(source, false, true);
        let missing: Vec<_> = diagnostics
            .iter()
            .filter(|diag| diag.code == DiagnosticCode::MissingNotifyHandler)
            .collect();
        assert_eq!(missing.len(), 1, "{diagnostics:?}");
        assert!(missing[0].message.contains("НетОбработчика"));
    }

    fn check_base_common_module_flags(
        source: &str,
        server: bool,
        client: bool,
        server_call: bool,
        compat_mode: Option<&str>,
    ) -> Vec<Diagnostic> {
        let mut builder = test_fixture::CfeFixtureBuilder::new("");
        builder.add_base_module("Caller", source);
        let mode_owned = compat_mode.map(str::to_string);
        crate::test_utils::check_cfe_at_with_db_setup(
            "CommonModules/Caller/Ext/Module.bsl",
            source,
            builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                let path = fixture.root().join("CommonModules/Caller.xml");
                let mut xml = std::fs::read_to_string(&path).unwrap();
                if !server {
                    xml = xml.replace("<Server>true</Server>", "<Server>false</Server>");
                }
                if client {
                    xml = xml.replace(
                        "<ClientManagedApplication>false</ClientManagedApplication>",
                        "<ClientManagedApplication>true</ClientManagedApplication>",
                    );
                }
                if server_call {
                    xml = xml
                        .replace("<ServerCall>false</ServerCall>", "<ServerCall>true</ServerCall>");
                }
                std::fs::write(path, xml).unwrap();
                if let Some(ref mode) = mode_owned {
                    let cfg_path = fixture.root().join("Configuration.xml");
                    let cfg_xml = std::fs::read_to_string(&cfg_path).unwrap();
                    let updated = cfg_xml.replace(
                        "</Properties>",
                        &format!(
                            "\t<CompatibilityMode>{mode}</CompatibilityMode>\n\t</Properties>"
                        ),
                    );
                    std::fs::write(cfg_path, updated).unwrap();
                }
            },
            |db| {
                if let Some(ref mode) = mode_owned {
                    db.set_compatibility_mode(Some(mode.clone().into()));
                }
            },
            |_, ctx| crate::diagnostics(ctx),
        )
    }

    #[test]
    fn this_object_respects_hybrid_environments_and_server_call_and_compat_mode() {
        let pure_client = check_base_common_module_flags(
            "Процедура Тест() Экспорт\n    Контекст = ЭтотОбъект;\nКонецПроцедуры\n",
            false,
            true,
            false,
            None,
        );
        assert!(unresolved_names(&pure_client).is_empty(), "{pure_client:?}");
        assert!(
            !pure_client.iter().any(|d| d.code == DiagnosticCode::UnavailableInEnvironment),
            "pure client module must not report UnavailableInEnvironment: {pure_client:?}"
        );

        let hybrid_guarded = check_base_common_module_flags(
            "Процедура Тест() Экспорт\n#Если Клиент Тогда\n    Контекст = ЭтотОбъект;\n#КонецЕсли\nКонецПроцедуры\n",
            true,
            true,
            false,
            None,
        );
        assert!(unresolved_names(&hybrid_guarded).is_empty(), "{hybrid_guarded:?}");
        assert!(
            !hybrid_guarded.iter().any(|d| d.code == DiagnosticCode::UnavailableInEnvironment),
            "#Если Клиент branch must stay clean: {hybrid_guarded:?}"
        );

        let hybrid_unguarded = check_base_common_module_flags(
            "Процедура Тест() Экспорт\n    Контекст = ЭтотОбъект;\nКонецПроцедуры\n",
            true,
            true,
            false,
            None,
        );
        assert!(unresolved_names(&hybrid_unguarded).is_empty(), "{hybrid_unguarded:?}");
        assert!(
            hybrid_unguarded.iter().any(|d| d.code == DiagnosticCode::UnavailableInEnvironment),
            "unguarded read in client+server module must report UnavailableInEnvironment: {hybrid_unguarded:?}"
        );

        for server_only_src in [
            "Процедура Тест() Экспорт\n#Если Сервер Тогда\n    Контекст = ЭтотОбъект;\n#КонецЕсли\nКонецПроцедуры\n",
            "&НаСервере\nПроцедура Тест() Экспорт\n    Контекст = ЭтотОбъект;\nКонецПроцедуры\n",
        ] {
            let d = check_base_common_module_flags(server_only_src, true, true, false, None);
            assert_eq!(
                unresolved_names(&d).len(),
                1,
                "server-only read in hybrid module must report UnresolvedName: {d:?}"
            );
        }

        let server_call = check_base_common_module_flags(
            "Процедура Тест() Экспорт\n    Контекст = ЭтотОбъект;\nКонецПроцедуры\n",
            true,
            true,
            true,
            None,
        );
        assert_eq!(
            unresolved_names(&server_call).len(),
            1,
            "ServerCall module must not resolve ЭтотОбъект: {server_call:?}"
        );

        let pre_833 = check_base_common_module_flags(
            "Процедура Тест() Экспорт\n    Контекст = ЭтотОбъект;\nКонецПроцедуры\n",
            false,
            true,
            false,
            Some("Version8_2_13"),
        );
        assert_eq!(
            unresolved_names(&pre_833).len(),
            1,
            "compatibility mode below 8.3.3 must keep UnresolvedName: {pre_833:?}"
        );
        let at_833 = check_base_common_module_flags(
            "Процедура Тест() Экспорт\n    Контекст = ЭтотОбъект;\nКонецПроцедуры\n",
            false,
            true,
            false,
            Some("Version8_3_3"),
        );
        assert!(
            unresolved_names(&at_833).is_empty(),
            "compatibility mode 8.3.3 must resolve ЭтотОбъект: {at_833:?}"
        );
    }

    #[test]
    fn this_object_calls_pick_reachable_export_handle_parens_and_alternate_branches() {
        let preproc_overload = "#Если Сервер Тогда\nПроцедура Подготовить()\nКонецПроцедуры\n#Иначе\nПроцедура Подготовить() Экспорт\nКонецПроцедуры\nПроцедура Запуск() Экспорт\n    ЭтотОбъект.Подготовить();\nКонецПроцедуры\n#КонецЕсли\n";
        let d = check_base_common_module(preproc_overload, false, true);
        assert!(
            !d.iter().any(|x| x.code == DiagnosticCode::UnresolvedMethodCall),
            "reachable client export must win over unreachable server non-export: {d:?}"
        );

        let non_export = "Процедура Закрытая()\nКонецПроцедуры\nПроцедура Запуск() Экспорт\n    ЭтотОбъект.Закрытая();\nКонецПроцедуры\n";
        let d = check_base_common_module_flags(non_export, false, true, false, None);
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::UnresolvedMethodCall).count(),
            1,
            "non-export sibling via ЭтотОбъект must report MethodNotExport: {d:?}"
        );

        let missing_param = "Процедура Тест() Экспорт\n    Р = ЭтотОбъект.Сумма(1);\nКонецПроцедуры\nФункция Сумма(Левый, Правый) Экспорт\n    Возврат Левый + Правый;\nКонецФункции\n";
        let d = check_base_common_module_flags(missing_param, false, true, false, None);
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::MissedRequiredParameter).count(),
            1,
            "ЭтотОбъект.Сумма(1) must report MissedRequiredParameter once: {d:?}"
        );

        let paren_call = "Процедура Тест() Экспорт\n    Р = (ЭтотОбъект).Сумма(1);\nКонецПроцедуры\nФункция Сумма(Левый, Правый) Экспорт\n    Возврат Левый + Правый;\nКонецФункции\n";
        let d = check_base_common_module_flags(paren_call, false, true, false, None);
        assert!(
            d.iter().any(|x| x.code == DiagnosticCode::PostfixAccessOnExpression),
            "parenthesized (ЭтотОбъект).Сумма(1) is rejected as PostfixAccessOnExpression: {d:?}"
        );

        for branch_src in [
            "Функция Подготовить(ВесьМодуль) Экспорт\n    Цель = Новый Массив;\n    Если ВесьМодуль Тогда\n        Цель = ЭтотОбъект;\n        Возврат Цель;\n    КонецЕсли;\n    Цель.Добавить(1);\n    Возврат Цель;\nКонецФункции\n",
            "Процедура Подготовить(ВесьМодуль) Экспорт\n    Цель = Новый Массив;\n    Если ВесьМодуль Тогда\n        Цель = ЭтотОбъект;\n    КонецЕсли;\n    Цель.Добавить(1);\nКонецПроцедуры\n",
            "Процедура Добавить() Экспорт\nКонецПроцедуры\nПроцедура Тест(Флаг) Экспорт\n    Цель = Новый Массив;\n    Если Флаг Тогда\n        Цель = ЭтотОбъект;\n        Возврат;\n    КонецЕсли;\n    Цель.Добавить(1);\nКонецПроцедуры\n",
            "Процедура Добавить() Экспорт\nКонецПроцедуры\nПроцедура Тест(Флаг) Экспорт\n    Цель = Новый Массив;\n    Если Флаг Тогда\n        Цель = ЭтотОбъект;\n    КонецЕсли;\n    Цель.Добавить(1);\nКонецПроцедуры\n",
        ] {
            let d = check_base_common_module_flags(branch_src, false, true, false, None);
            assert!(
                !d.iter().any(|x| {
                    matches!(
                        x.code,
                        DiagnosticCode::UnresolvedMethodCall | DiagnosticCode::MismatchedArgCount
                    )
                }),
                "alternate Массив assignment must suppress CommonModule miss and stale arity: {d:?}"
            );
        }

        let partial_export = "#Если ТонкийКлиент Тогда\nПроцедура Подготовить()\nКонецПроцедуры\n#Иначе\nПроцедура Подготовить() Экспорт\nКонецПроцедуры\n#КонецЕсли\nПроцедура Запуск() Экспорт\n    ЭтотОбъект.Подготовить();\nКонецПроцедуры\n";
        let d = check_base_common_module_flags(partial_export, false, true, false, None);
        assert!(
            d.iter().any(|x| x.code == DiagnosticCode::UnresolvedMethodCall),
            "non-export declaration on ThinClient must still be reported: {d:?}"
        );

        let split_server_or_thin = "#Если Сервер Или ТонкийКлиент Тогда\nПроцедура Подготовить() Экспорт\nКонецПроцедуры\n#Иначе\nПроцедура Подготовить() Экспорт\nКонецПроцедуры\n#КонецЕсли\nПроцедура Запуск() Экспорт\n    ЭтотОбъект.Подготовить();\nКонецПроцедуры\n";
        let d = check_base_common_module_flags(split_server_or_thin, false, true, false, None);
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::UnavailableInEnvironment).count(),
            0,
            "exhaustive #Если Сервер Или ТонкийКлиент / #Иначе exports cover thick client in both modes: {d:?}"
        );
    }

    #[test]
    fn this_object_in_adopted_cfe_module_checks_base_arity_and_server_branches() {
        let arity_src = "Процедура Расш_Тест() Экспорт\n    ЭтотОбъект.Общая(1);\nКонецПроцедуры\n";
        let mut arity_builder = test_fixture::CfeFixtureBuilder::new("");
        arity_builder
            .add_base_module("Caller", "Процедура Общая() Экспорт\nКонецПроцедуры\n")
            .add_extension("Расш", "")
            .add_extension_module("Расш", "Caller", arity_src);
        let d = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            arity_src,
            arity_builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                for (_, root) in fixture.config_paths() {
                    let path = root.join("CommonModules/Caller.xml");
                    let xml = std::fs::read_to_string(&path)
                        .unwrap()
                        .replace("<Server>true</Server>", "<Server>false</Server>")
                        .replace(
                            "<ClientManagedApplication>false</ClientManagedApplication>",
                            "<ClientManagedApplication>true</ClientManagedApplication>",
                        );
                    std::fs::write(path, xml).unwrap();
                }
            },
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::MismatchedArgCount).count(),
            1,
            "adopted extension call to base export must keep MismatchedArgCount: {d:?}"
        );

        let server_branch_src = "Процедура Расш_Тест() Экспорт\n#Если Сервер И Не Клиент Тогда\n    Контекст = ЭтотОбъект;\n#КонецЕсли\nКонецПроцедуры\n";
        let mut server_builder = test_fixture::CfeFixtureBuilder::new("");
        server_builder
            .add_base_module("Caller", "Процедура База() Экспорт\nКонецПроцедуры\n")
            .add_extension("Расш", "")
            .add_extension_module("Расш", "Caller", server_branch_src);
        let d = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            server_branch_src,
            server_builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                for (_, root) in fixture.config_paths() {
                    let path = root.join("CommonModules/Caller.xml");
                    let xml = std::fs::read_to_string(&path).unwrap().replace(
                        "<ClientManagedApplication>false</ClientManagedApplication>",
                        "<ClientManagedApplication>true</ClientManagedApplication>",
                    );
                    std::fs::write(path, xml).unwrap();
                }
            },
            |db, ctx| {
                assert!(ide_db::weaving_target(db, ctx.file_id).is_some());
                crate::file_diagnostics(db, ctx.file_id, ctx.config)
            },
        );
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::UnresolvedName).count(),
            1,
            "server-only branch in adopted hybrid module must keep UnresolvedName after merge: {d:?}"
        );

        let outer_server_src = "#Если Сервер И Не Клиент Тогда\nПроцедура Расш_Тест() Экспорт\n    Контекст = ЭтотОбъект;\nКонецПроцедуры\n#КонецЕсли\n";
        let mut outer_builder = test_fixture::CfeFixtureBuilder::new("");
        outer_builder
            .add_base_module("Caller", "Процедура База() Экспорт\nКонецПроцедуры\n")
            .add_extension("Расш", "")
            .add_extension_module("Расш", "Caller", outer_server_src);
        let d = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            outer_server_src,
            outer_builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                for (_, root) in fixture.config_paths() {
                    let path = root.join("CommonModules/Caller.xml");
                    let xml = std::fs::read_to_string(&path).unwrap().replace(
                        "<ClientManagedApplication>false</ClientManagedApplication>",
                        "<ClientManagedApplication>true</ClientManagedApplication>",
                    );
                    std::fs::write(path, xml).unwrap();
                }
            },
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::UnresolvedName).count(),
            1,
            "outer #Если Сервер И Не Клиент around procedure in adopted hybrid module must keep UnresolvedName: {d:?}"
        );

        let pure_client_adopted_src = "#Если ТонкийКлиент Тогда\nПроцедура Расш_Пуск()\nКонецПроцедуры\n#Иначе\nПроцедура Расш_Пуск() Экспорт\nКонецПроцедуры\n#КонецЕсли\nПроцедура Расш_Тест() Экспорт\n#Если Сервер И Не Клиент Тогда\n    Контекст = ЭтотОбъект;\n#КонецЕсли\n    ЭтотОбъект.Расш_Пуск();\nКонецПроцедуры\n";
        let mut pure_adopted_builder = test_fixture::CfeFixtureBuilder::new("");
        pure_adopted_builder
            .add_base_module("Caller", "Процедура Общая() Экспорт\nКонецПроцедуры\n")
            .add_extension("Расш", "")
            .add_extension_module("Расш", "Caller", pure_client_adopted_src);
        let d = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            pure_client_adopted_src,
            pure_adopted_builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                for (_, root) in fixture.config_paths() {
                    let path = root.join("CommonModules/Caller.xml");
                    let xml = std::fs::read_to_string(&path)
                        .unwrap()
                        .replace("<Server>true</Server>", "<Server>false</Server>")
                        .replace(
                            "<ClientManagedApplication>false</ClientManagedApplication>",
                            "<ClientManagedApplication>true</ClientManagedApplication>",
                        );
                    std::fs::write(path, xml).unwrap();
                }
            },
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert_eq!(
            (
                d.iter().filter(|x| x.code == DiagnosticCode::UnresolvedName).count(),
                d.iter().filter(|x| x.code == DiagnosticCode::UnresolvedMethodCall).count(),
            ),
            (0, 1),
            "pure client adopted module must skip dead server branch and report non-export ThinClient call: {d:?}"
        );

        let base_cond_src = "Процедура Расш_Тест() Экспорт\n#Если ВебКлиент Тогда\n    ЭтотОбъект.Общая(1);\n#КонецЕсли\nКонецПроцедуры\n";
        let mut base_cond_builder = test_fixture::CfeFixtureBuilder::new("");
        base_cond_builder
            .add_base_module(
                "Caller",
                "#Если ТонкийКлиент Тогда\nПроцедура Общая() Экспорт\nКонецПроцедуры\n#Иначе\nПроцедура Общая(Знач Параметр) Экспорт\nКонецПроцедуры\n#КонецЕсли\n",
            )
            .add_extension("Расш", "")
            .add_extension_module("Расш", "Caller", base_cond_src);
        let d = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            base_cond_src,
            base_cond_builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                for (_, root) in fixture.config_paths() {
                    let path = root.join("CommonModules/Caller.xml");
                    let xml = std::fs::read_to_string(&path)
                        .unwrap()
                        .replace("<Server>true</Server>", "<Server>false</Server>")
                        .replace(
                            "<ClientManagedApplication>false</ClientManagedApplication>",
                            "<ClientManagedApplication>true</ClientManagedApplication>",
                        );
                    std::fs::write(path, xml).unwrap();
                }
            },
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::MismatchedArgCount).count(),
            0,
            "adopted extension call under #Если ВебКлиент must bind to reachable base declaration: {d:?}"
        );

        let splice_server_src = "&ИзменениеИКонтроль(\"База\")\nПроцедура Расш_База()\n#Вставка\n#Если Сервер И Не Клиент Тогда\n    Контекст = ЭтотОбъект;\n#КонецЕсли\n#КонецВставки\nКонецПроцедуры\n";
        let mut splice_builder = test_fixture::CfeFixtureBuilder::new("");
        splice_builder
            .add_base_module("Caller", "Процедура База() Экспорт\nКонецПроцедуры\n")
            .add_extension("Расш", "")
            .add_extension_module("Расш", "Caller", splice_server_src);
        let d = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            splice_server_src,
            splice_builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                for (_, root) in fixture.config_paths() {
                    let path = root.join("CommonModules/Caller.xml");
                    let xml = std::fs::read_to_string(&path).unwrap().replace(
                        "<ClientManagedApplication>false</ClientManagedApplication>",
                        "<ClientManagedApplication>true</ClientManagedApplication>",
                    );
                    std::fs::write(path, xml).unwrap();
                }
            },
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::UnresolvedName).count(),
            1,
            "server-only #Вставка in &ИзменениеИКонтроль must keep UnresolvedName on ЭтотОбъект: {d:?}"
        );

        let interceptor_src = "&Перед(\"База\")\nПроцедура Расш_База()\n    Р = XMLСтрока('20260102');\nКонецПроцедуры\n";
        let mut interceptor_builder = test_fixture::CfeFixtureBuilder::new("");
        interceptor_builder
            .add_base_module(
                "Caller",
                "#Если Сервер И Не Клиент Тогда\nПроцедура База() Экспорт\nКонецПроцедуры\n#КонецЕсли\n",
            )
            .add_extension("Расш", "")
            .add_extension_module("Расш", "Caller", interceptor_src);
        let d = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            interceptor_src,
            interceptor_builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                for (_, root) in fixture.config_paths() {
                    let path = root.join("CommonModules/Caller.xml");
                    let xml = std::fs::read_to_string(&path).unwrap().replace(
                        "<ClientManagedApplication>false</ClientManagedApplication>",
                        "<ClientManagedApplication>true</ClientManagedApplication>",
                    );
                    std::fs::write(path, xml).unwrap();
                }
            },
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert_eq!(
            d.iter()
                .filter(|x| {
                    x.code == DiagnosticCode::UnavailableInEnvironment
                        && x.message.contains("XMLСтрока")
                })
                .count(),
            0,
            "&Перед interceptor in hybrid common module must not get false UnavailableInEnvironment: {d:?}"
        );

        let outer_interceptor_src = "#Если Сервер И Не Клиент Тогда\n&Перед(\"База\")\nПроцедура Расш_База()\n    Контекст = ЭтотОбъект;\nКонецПроцедуры\n#КонецЕсли\n";
        let mut outer_interceptor_builder = test_fixture::CfeFixtureBuilder::new("");
        outer_interceptor_builder
            .add_base_module(
                "Caller",
                "#Если Сервер И Не Клиент Тогда\nПроцедура База() Экспорт\nКонецПроцедуры\n#КонецЕсли\n",
            )
            .add_extension("Расш", "")
            .add_extension_module("Расш", "Caller", outer_interceptor_src);
        let d = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            outer_interceptor_src,
            outer_interceptor_builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                for (_, root) in fixture.config_paths() {
                    let path = root.join("CommonModules/Caller.xml");
                    let xml = std::fs::read_to_string(&path).unwrap().replace(
                        "<ClientManagedApplication>false</ClientManagedApplication>",
                        "<ClientManagedApplication>true</ClientManagedApplication>",
                    );
                    std::fs::write(path, xml).unwrap();
                }
            },
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert_eq!(
            d.iter()
                .filter(|x| {
                    x.code == DiagnosticCode::UnresolvedName && x.message.contains("ЭтотОбъект")
                })
                .count(),
            1,
            "outer #Если Сервер И Не Клиент around &Перед interceptor must keep UnresolvedName on ЭтотОбъект: {d:?}"
        );

        let mut pure_splice_builder = test_fixture::CfeFixtureBuilder::new("");
        pure_splice_builder
            .add_base_module("Caller", "Процедура База() Экспорт\nКонецПроцедуры\n")
            .add_extension("Расш", "")
            .add_extension_module("Расш", "Caller", splice_server_src);
        let d = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            splice_server_src,
            pure_splice_builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                for (_, root) in fixture.config_paths() {
                    let path = root.join("CommonModules/Caller.xml");
                    let xml = std::fs::read_to_string(&path)
                        .unwrap()
                        .replace("<Server>true</Server>", "<Server>false</Server>")
                        .replace(
                            "<ClientManagedApplication>false</ClientManagedApplication>",
                            "<ClientManagedApplication>true</ClientManagedApplication>",
                        );
                    std::fs::write(path, xml).unwrap();
                }
            },
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert_eq!(
            d.iter()
                .filter(|x| {
                    x.code == DiagnosticCode::UnresolvedName && x.message.contains("ЭтотОбъект")
                })
                .count(),
            0,
            "dead server #Вставка in pure-client &ИзменениеИКонтроль must stay silent: {d:?}"
        );

        let ext_client_splice_src = "&ИзменениеИКонтроль(\"База\")\nПроцедура Расш_База()\n#Вставка\n#Если Клиент Тогда\n    Контекст = СовершенноНеизвестноеИмя;\n#КонецЕсли\n#КонецВставки\nКонецПроцедуры\n";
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
            d.iter()
                .filter(|x| {
                    x.code == DiagnosticCode::UnresolvedName
                        && x.message.contains("СовершенноНеизвестноеИмя")
                })
                .count(),
            1,
            "extension overlay adding ClientManagedApplication must keep #Если Клиент live in #Вставка: {d:?}"
        );
    }

    #[test]
    fn this_object_in_client_common_module_yields_to_shadowing_and_works_in_cfe() {
        let shadowed_by_param_and_var = "Процедура ПоПараметру(ЭтотОбъект) Экспорт\n    Контекст = ЭтотОбъект;\n    ЭтотОбъект.ЛюбойМетод();\nКонецПроцедуры\n\nПроцедура ПоПерем() Экспорт\n    Перем ЭтотОбъект;\n    Контекст = ЭтотОбъект;\nКонецПроцедуры\n";
        let d = check_base_common_module_flags(shadowed_by_param_and_var, false, true, false, None);
        assert!(unresolved_names(&d).is_empty(), "{d:?}");
        assert!(
            !d.iter().any(|x| x.code == DiagnosticCode::UnresolvedMethodCall),
            "parameter shadowing ЭтотОбъект must not type as CommonModule: {d:?}"
        );

        let mut same_name_builder = test_fixture::CfeFixtureBuilder::new("");
        same_name_builder.add_base_module(
            "Caller",
            "Процедура Тест() Экспорт\n    ЭтотОбъект.Чужой();\nКонецПроцедуры\n",
        );
        same_name_builder
            .add_base_module("ЭтотОбъект", "Процедура Чужой() Экспорт\nКонецПроцедуры\n");
        let d = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            "Процедура Тест() Экспорт\n    ЭтотОбъект.Чужой();\nКонецПроцедуры\n",
            same_name_builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                let path = fixture.root().join("CommonModules/Caller.xml");
                let xml = std::fs::read_to_string(&path).unwrap();
                std::fs::write(
                    path,
                    xml.replace("<Server>true</Server>", "<Server>false</Server>").replace(
                        "<ClientManagedApplication>false</ClientManagedApplication>",
                        "<ClientManagedApplication>true</ClientManagedApplication>",
                    ),
                )
                .unwrap();
            },
            |_, ctx| crate::diagnostics(ctx),
        );
        assert!(
            !d.iter().any(|x| x.code == DiagnosticCode::UnresolvedMethodCall),
            "same-named common module ЭтотОбъект must win over self property: {d:?}"
        );

        let ext_src = "Процедура Тест() Экспорт\n    Контекст = ЭтотОбъект;\n    ЭтотОбъект.СвойМетод();\nКонецПроцедуры\n\nПроцедура СвойМетод() Экспорт\nКонецПроцедуры\n";
        let mut ext_builder = test_fixture::CfeFixtureBuilder::new("");
        ext_builder.add_extension("Расш1", "");
        ext_builder.add_extension_module("Расш1", "Расш1_Клиент", ext_src);
        let d = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Расш1_Клиент/Ext/Module.bsl",
            ext_src,
            ext_builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                let path = fixture.extensions()[0].root().join("CommonModules/Расш1_Клиент.xml");
                let xml = std::fs::read_to_string(&path).unwrap();
                std::fs::write(
                    path,
                    xml.replace("<Server>true</Server>", "<Server>false</Server>").replace(
                        "<ClientManagedApplication>false</ClientManagedApplication>",
                        "<ClientManagedApplication>true</ClientManagedApplication>",
                    ),
                )
                .unwrap();
            },
            |_, ctx| crate::diagnostics(ctx),
        );
        assert!(unresolved_names(&d).is_empty(), "CFE client module: {d:?}");
        assert!(
            !d.iter().any(|x| {
                matches!(
                    x.code,
                    DiagnosticCode::UnresolvedMethodCall | DiagnosticCode::UnavailableInEnvironment
                )
            }),
            "CFE client module must resolve own export method cleanly: {d:?}"
        );
    }
}
