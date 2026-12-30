use crate::define_metadata;
use crate::metadata::*;
use crate::AnalysisContext;
use crate::{Diagnostic, DiagnosticCode};
use hir::LocalRange;
use hir::{Name, UnresolvedMethodKind};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Suspicious],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn from_hir(
    receiver_name: &Name,
    method_name: &Name,
    kind: UnresolvedMethodKind,
    range: LocalRange,
    ctx: &AnalysisContext,
) -> Option<Diagnostic<LocalRange>> {
    let message = match kind {
        UnresolvedMethodKind::MethodNotFound => {
            format!("Метод '{}' не найден у '{}'", method_name.as_str(), receiver_name.as_str())
        }
        UnresolvedMethodKind::MethodNotExport => {
            format!("Метод '{}.{}' не экспортирован", receiver_name.as_str(), method_name.as_str())
        }
        UnresolvedMethodKind::SelfMethodNotExport => format!(
            "Метод '{}' не экспортный: через '{}' доступны только экспортные методы модуля; \
             вызовите его без квалификатора или объявите Экспорт",
            method_name.as_str(),
            receiver_name.as_str()
        ),
        // Nothing is said about this call. The module's surface is unknown, so any
        // verdict would be a guess, and it would be filed against the calling file —
        // which is not the one with the problem. The unreadable file is reported at
        // its own address, once, by the host that failed to read it.
        UnresolvedMethodKind::BodyUnread => return None,
        UnresolvedMethodKind::ReceiverNotResolved | UnresolvedMethodKind::ReceiverNameAbsent => {
            unresolved_receiver_message(receiver_name, kind)
        }
    };
    crate::simple_hir_diagnostic(DiagnosticCode::UnresolvedMethodCall, message, range, ctx)
}

fn unresolved_receiver_message(receiver_name: &Name, kind: UnresolvedMethodKind) -> String {
    debug_assert!(matches!(
        kind,
        UnresolvedMethodKind::ReceiverNotResolved | UnresolvedMethodKind::ReceiverNameAbsent
    ));
    format!("Не удалось разрешить получателя вызова '{}'", receiver_name.as_str())
}

#[cfg(test)]
mod tests {
    use hir::{Name, UnresolvedMethodKind};

    use super::unresolved_receiver_message;
    use crate::test_utils::check_hir_diagnostic_with_fixtures;
    use crate::DiagnosticCode;

    #[test]
    fn this_object_and_this_form_self_calls_resolve_in_form_module() {
        // `ЭтотОбъект.Метод()` / `ЭтаФорма.Метод()` in a form module are self-references
        // to the current module, not a module named `ЭтотОбъект`/`ЭтаФорма`. Neither may
        // fire the "не удалось разрешить модуль" (ReceiverNotResolved) diagnostic.
        let fixture = r#"
//- /Catalogs/Тест/Forms/Форма/Ext/Form/Module.bsl
Процедура МояПроцедура() Экспорт
КонецПроцедуры

Процедура Обработчик()
    ЭтотОбъект.МояПроцедура();
    ЭтаФорма.МояПроцедура();
КонецПроцедуры
"#;
        let diags = check_hir_diagnostic_with_fixtures(fixture);
        let umc: Vec<_> =
            diags.iter().filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall).collect();
        assert!(
            umc.is_empty(),
            "ЭтотОбъект/ЭтаФорма self-calls must resolve, not fire UnresolvedMethodCall: {umc:?}"
        );
    }

    #[test]
    fn this_object_self_calls_keep_call_checks_in_form_module_without_form_metadata() {
        // Resolving the self receiver must not drop what the managed-form path checks:
        // argument count, the export rule, and silence on unknown platform form members.
        let fixture = r#"
//- /Catalogs/Тест/Forms/Форма/Ext/Form/Module.bsl
Процедура Экспортная(А, Б) Экспорт
КонецПроцедуры

Процедура Закрытая()
КонецПроцедуры

Процедура Обработчик()
    ЭтотОбъект.Экспортная(1);
    ЭтаФорма.Закрытая();
    ЭтаФорма.ОбновитьОтображениеДанных();
КонецПроцедуры
"#;
        let diags = check_hir_diagnostic_with_fixtures(fixture);
        let arg_count: Vec<_> =
            diags.iter().filter(|d| d.code == DiagnosticCode::MismatchedArgCount).collect();
        assert_eq!(arg_count.len(), 1, "expected one MismatchedArgCount, got: {diags:?}");
        let umc: Vec<_> =
            diags.iter().filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall).collect();
        assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
        assert!(umc[0].message.contains("Закрытая"), "expected the non-export call: {umc:?}");
    }

    #[test]
    fn form_module_untyped_receiver_is_silent_not_unresolved_module() {
        // In a form module a bare-identifier receiver that resolves to nothing is almost
        // always a form attribute / element / the main object `Объект`. Half the config's
        // forms are binary (`Form.bin`, no `Form.xml`), so their attribute list cannot be
        // read at all — such a call must not be reported as "не удалось разрешить модуль".
        // (The harness never loads `Form.xml`, so this models exactly the binary-form case.)
        let fixture = r#"
//- /Catalogs/Тест/Forms/ФормаЭлемента/Ext/Form/Module.bsl
Процедура Обработчик()
    Объект.Пустая();
    ТЗВходит.Добавить();
КонецПроцедуры
"#;
        let diags = check_hir_diagnostic_with_fixtures(fixture);
        let umc: Vec<_> =
            diags.iter().filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall).collect();
        assert!(
            umc.is_empty(),
            "untyped form-module receivers must stay silent, not fire UnresolvedMethodCall: {umc:?}"
        );
    }

    #[test]
    fn unresolved_receiver_messages_are_neutral_for_both_reasons() {
        let receiver = Name::new("НеизвестныйПолучатель");
        for kind in
            [UnresolvedMethodKind::ReceiverNotResolved, UnresolvedMethodKind::ReceiverNameAbsent]
        {
            let message = unresolved_receiver_message(&receiver, kind);
            assert_eq!(message, "Не удалось разрешить получателя вызова 'НеизвестныйПолучатель'");
            assert!(!message.contains("модул"));
        }
    }

    #[test]
    fn emits_when_method_not_found_on_existing_module() {
        let fixture = r#"
//- /CommonModules/ОбщийМодуль/Ext/Module.bsl
Процедура СуществующийМетод() Экспорт
КонецПроцедуры

//- /test.bsl
Процедура Тест()
    ОбщийМодуль.НесуществующийМетод();
КонецПроцедуры
"#;
        let diags = check_hir_diagnostic_with_fixtures(fixture);
        let unresolved: Vec<_> =
            diags.iter().filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall).collect();
        assert_eq!(unresolved.len(), 1, "expected one UnresolvedMethodCall, got: {diags:?}");
        assert!(
            unresolved[0].message.contains("НесуществующийМетод"),
            "message must name the missing method, got: {}",
            unresolved[0].message
        );
    }

    #[test]
    fn a_common_module_named_like_a_platform_global_owns_the_call() {
        let fixture = r#"
//- /CommonModules/Метаданные/Ext/Module.bsl
Процедура СвойМетод() Экспорт
КонецПроцедуры

//- /test.bsl
Процедура Тест()
    Метаданные.НайтиПоПолномуИмени("Документ.Таблица");
    Метаданные.СвойМетод();
КонецПроцедуры
"#;
        let diags = check_hir_diagnostic_with_fixtures(fixture);
        let unresolved: Vec<_> =
            diags.iter().filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall).collect();
        assert_eq!(
            unresolved.len(),
            1,
            "the platform's `НайтиПоПолномуИмени` is out of reach: {diags:?}"
        );
        assert!(
            unresolved[0].message.contains("Метаданные")
                && unresolved[0].message.contains("НайтиПоПолномуИмени"),
            "got: {}",
            unresolved[0].message
        );
    }

    /// The body of the callee module could not be read, so its empty text is
    /// ignorance rather than an empty API — and the caller, which did not change,
    /// must not be blamed for a method the unread body may well export.
    ///
    /// The readable half is the positive control: without it the test would pass on
    /// an implementation that never reports an unresolved call at all.
    #[test]
    fn an_unread_callee_body_silences_the_call_where_an_empty_one_reports_it() {
        use crate::test_utils::check_hir_diagnostic_with_unreadable;

        let fixture = r#"
//- /CommonModules/Сервер/Ext/Module.bsl

//- /test.bsl
Процедура Тест()
    Сервер.П();
КонецПроцедуры
"#;

        let readable = check_hir_diagnostic_with_unreadable(fixture, &[]);
        let reported: Vec<_> =
            readable.iter().filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall).collect();
        assert_eq!(
            reported.len(),
            1,
            "an honestly empty module really does lack the method: {readable:?}"
        );

        let unread = check_hir_diagnostic_with_unreadable(
            fixture,
            &["/CommonModules/Сервер/Ext/Module.bsl"],
        );
        let silenced: Vec<_> =
            unread.iter().filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall).collect();
        assert!(silenced.is_empty(), "the caller is not the file with the problem: {silenced:?}");
    }

    /// A common module can have more than one body — the base declaration plus an
    /// extension's adoption of the same name — and the method may live in either. When
    /// one of them cannot be read, the readable one missing the method proves nothing,
    /// even though the candidate list is not empty. This is the input on which a rule
    /// phrased as "refuse once the list is empty" would silently do nothing.
    #[test]
    fn a_readable_body_without_the_method_is_no_verdict_while_a_sibling_body_is_unread() {
        use crate::test_utils::{check_with_cfe, check_with_cfe_unreadable};

        let source = r#"
Процедура Тест() Экспорт
    Сервер.П();
КонецПроцедуры
"#;
        let build = || {
            let mut builder = test_fixture::CfeFixtureBuilder::new("");
            builder.add_base_module("Сервер", "Процедура Другой() Экспорт КонецПроцедуры");
            builder.add_extension("Расш", "");
            builder.add_extension_module("Расш", "Сервер", "Процедура П() Экспорт КонецПроцедуры");
            builder.build()
        };

        // Positive control: both bodies readable and neither exports `П` — the verdict
        // is earned, and the test would be green on "suppress always" without this.
        let mut readable_builder = test_fixture::CfeFixtureBuilder::new("");
        readable_builder.add_base_module("Сервер", "Процедура Другой() Экспорт КонецПроцедуры");
        readable_builder.add_extension("Расш", "");
        readable_builder.add_extension_module(
            "Расш",
            "Сервер",
            "Процедура Третий() Экспорт КонецПроцедуры",
        );
        let control = check_with_cfe(source, readable_builder.build());
        assert!(
            control.iter().any(|d| d.code == DiagnosticCode::UnresolvedMethodCall),
            "with every body readable the method really is missing: {control:?}"
        );

        let unread = check_with_cfe_unreadable(
            source,
            build(),
            &["Extensions/Расш/CommonModules/Сервер/Ext/Module.bsl"],
        );
        assert!(
            !unread.iter().any(|d| d.code == DiagnosticCode::UnresolvedMethodCall),
            "the method may well live in the body nobody could read: {unread:?}"
        );
    }

    /// Priority runs base-before-extension, so a hit in the extension body is the
    /// answer only when the base body was readable and did not have the method. With
    /// the base unread, the extension's non-exported `П` must not produce a verdict:
    /// the base may well export one, and its declaration would have won.
    #[test]
    fn an_unread_base_body_bars_a_verdict_from_the_extension_body_behind_it() {
        use crate::test_utils::{check_with_cfe, check_with_cfe_unreadable};

        let source = r#"
Процедура Тест() Экспорт
    Сервер.П();
КонецПроцедуры
"#;
        let build = || {
            let mut builder = test_fixture::CfeFixtureBuilder::new("");
            builder.add_base_module("Сервер", "Процедура П() Экспорт КонецПроцедуры");
            builder.add_extension("Расш", "");
            builder.add_extension_module("Расш", "Сервер", "Процедура П() КонецПроцедуры");
            builder.build()
        };

        // Control: with the base readable its exported `П` wins and nothing is reported,
        // so the assertion below is about the unread base and not about the fixture.
        let control = check_with_cfe(source, build());
        assert!(
            !control.iter().any(|d| d.code == DiagnosticCode::UnresolvedMethodCall),
            "the base body exports П and has priority: {control:?}"
        );

        let unread =
            check_with_cfe_unreadable(source, build(), &["CommonModules/Сервер/Ext/Module.bsl"]);
        assert!(
            !unread.iter().any(|d| d.code == DiagnosticCode::UnresolvedMethodCall),
            "an unread base body bars the extension from answering for it: {unread:?}"
        );
    }

    /// The route that produced the defect in the first place: with no configuration
    /// root the resolver never asks the substrate at all and takes the candidate
    /// straight from the path-derived module index, which holds the unread body's id
    /// like any other file's.
    #[test]
    fn the_path_index_route_is_the_one_under_test_here() {
        use crate::test_utils::check_hir_diagnostic_with_unreadable;

        let fixture = r#"
//- /CommonModules/Сервер/Ext/Module.bsl

//- /test.bsl
Процедура Тест()
    Сервер.П();
КонецПроцедуры
"#;
        // No `set_all_config_paths` runs in this fixture, so `has_config_root` is
        // false and the substrate branch is unreachable — the assertion below can
        // only be satisfied by the check on the path-index candidate.
        let unread = check_hir_diagnostic_with_unreadable(
            fixture,
            &["/CommonModules/Сервер/Ext/Module.bsl"],
        );
        assert!(
            !unread.iter().any(|d| d.code == DiagnosticCode::UnresolvedMethodCall),
            "path-index candidates must be checked for readability too: {unread:?}"
        );
    }

    /// `Name::missing()` is the lowering placeholder when no method name was parsed: an
    /// incomplete call after a dot, or a call chained directly onto a constructor where
    /// the parser wraps the illegal `.` in an `ERROR` node so field lowering sees no
    /// `DOT` token. Inference must not emit a method-level `UnresolvedMethodCall` with
    /// that placeholder, while a genuinely wrong written method name on the same receiver
    /// type is still reported.
    #[test]
    fn a_call_whose_method_name_the_author_has_not_typed_is_not_reported() {
        let chained = platform_umc(
            "Процедура Тест()
    Новый Запрос(\"ВЫБРАТЬ 1 КАК Поле\").Выполнить().Выгрузить();
КонецПроцедуры",
        );
        assert!(chained.is_empty(), "a placeholder name is not a finding: {chained:?}");

        let control = platform_umc(
            "Процедура Тест()
    З = Новый Запрос(\"ВЫБРАТЬ 1 КАК Поле\");
    З.НетТакогоМетода();
КонецПроцедуры",
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(control.len(), 1, "a written wrong method is still reported: {control:?}");
            assert!(control[0].contains("НетТакогоМетода"), "got: {control:?}");
            assert!(!control[0].contains("<missing>"), "got: {control:?}");
        } else {
            assert!(control.is_empty(), "an unknown platform version keeps the miss silent");
        }
    }

    #[test]
    fn stays_silent_when_method_exists_and_is_exported() {
        let fixture = r#"
//- /CommonModules/ОбщийМодуль/Ext/Module.bsl
Процедура Метод() Экспорт
КонецПроцедуры

//- /test.bsl
Процедура Тест()
    ОбщийМодуль.Метод();
КонецПроцедуры
"#;
        let diags = check_hir_diagnostic_with_fixtures(fixture);
        assert!(
            diags.iter().all(|d| d.code != DiagnosticCode::UnresolvedMethodCall),
            "resolved call must not fire UnresolvedMethodCall: {diags:?}"
        );
    }

    use crate::test_utils::check_hir_diagnostic;

    #[test]
    fn parameter_shadows_qualified_call() {
        let code = r#"
Процедура Тест(М)
    М.КакойТоМетод();
КонецПроцедуры
"#;
        let diagnostics = check_hir_diagnostic(code);
        let umc: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall).collect();
        assert!(
            umc.is_empty(),
            "parameter receiver must not fire UnresolvedMethodCall, got: {umc:?}"
        );
    }

    #[test]
    fn declared_local_var_shadows_qualified_call() {
        let code = r#"
Процедура Тест()
    Перем М;
    М.Метод();
КонецПроцедуры
"#;
        let diagnostics = check_hir_diagnostic(code);
        let umc: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall).collect();
        assert!(
            umc.is_empty(),
            "declared `Перем` receiver must not fire UnresolvedMethodCall, got: {umc:?}"
        );
    }

    #[test]
    fn second_name_of_module_var_decl_shadows_qualified_call() {
        // `Перем а, б;` declares two module variables; a member call on the
        // SECOND name must resolve as a variable, not an unresolved module.
        let code = r#"
Перем Процессы, МассивПакетов;

Процедура Тест()
    МассивПакетов.Добавить(1);
КонецПроцедуры
"#;
        let diagnostics = check_hir_diagnostic(code);
        let umc: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall).collect();
        assert!(
            umc.is_empty(),
            "second name of a multi-name `Перем` must not fire UnresolvedMethodCall, got: {umc:?}"
        );
    }

    // `Перем = ОбщегоНазначения.ОбщийМодуль("Имя")` types `Перем` as the named common module,
    // so member calls resolve against it. Two-file fixtures (the harness analyses the last file
    // by hash order; a self-referential module name keeps it to two files, like the tests above).
    #[test]
    fn common_module_by_name_missing_method_fires() {
        let fixture = r#"
//- /CommonModules/ОбщегоНазначения/Ext/Module.bsl
Функция ОбщийМодуль(Имя) Экспорт
    Возврат Имя;
КонецФункции

//- /test.bsl
Процедура Тест()
    Модуль = ОбщегоНазначения.ОбщийМодуль("ОбщегоНазначения");
    Модуль.НесуществующийМетод();
КонецПроцедуры
"#;
        let diags = check_hir_diagnostic_with_fixtures(fixture);
        let umc: Vec<_> =
            diags.iter().filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall).collect();
        assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {diags:?}");
        assert!(
            umc[0].message.contains("НесуществующийМетод"),
            "message must name the missing method, got: {}",
            umc[0].message
        );
    }

    #[test]
    fn common_module_by_name_existing_method_silent() {
        let fixture = r#"
//- /CommonModules/ОбщегоНазначения/Ext/Module.bsl
Функция ОбщийМодуль(Имя) Экспорт
    Возврат Имя;
КонецФункции

//- /test.bsl
Процедура Тест()
    Модуль = ОбщегоНазначения.ОбщийМодуль("ОбщегоНазначения");
    Модуль.ОбщийМодуль("Прочее");
КонецПроцедуры
"#;
        let diags = check_hir_diagnostic_with_fixtures(fixture);
        assert!(
            diags.iter().all(|d| d.code != DiagnosticCode::UnresolvedMethodCall),
            "resolved common-module method via ОбщийМодуль must stay silent: {diags:?}"
        );
    }

    #[test]
    fn module_comma_var_receiver_under_pre_if_stays_silent() {
        let fixture = r#"
//- /test.bsl
#Если Сервер Тогда
Перем Запрос, Выборка;
#КонецЕсли

Процедура Инициализировать()
    Запрос = Новый Запрос;
    Выборка = Запрос.Выполнить().Выбрать();
КонецПроцедуры

Процедура Использовать()
    Выборка.Сбросить();
КонецПроцедуры
"#;
        let diags = check_hir_diagnostic_with_fixtures(fixture);
        let unresolved: Vec<_> =
            diags.iter().filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall).collect();
        assert!(
            unresolved.is_empty(),
            "declared receiver from comma `Перем` under `#Если Сервер` must stay silent, got: {diags:?}"
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn platform_global_method_call_resolves_silently() {
        let code = r#"
Процедура Тест()
    ОбработкаОшибок.КраткоеПредставлениеОшибки(ИнформацияОбОшибке());
КонецПроцедуры
"#;
        let diagnostics = check_hir_diagnostic(code);
        let umc: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall).collect();
        assert!(
            umc.is_empty(),
            "valid platform-global member call must not fire UnresolvedMethodCall, got: {umc:?}"
        );
    }

    #[test]
    fn unregistered_module_emits_receiver_not_resolved() {
        let code = r#"
Процедура Тест()
    ЗаведомоНесуществующийПрефикс.КакойТоМетод();
КонецПроцедуры
"#;
        let diagnostics = check_hir_diagnostic(code);
        let umc: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall).collect();
        assert_eq!(
            umc.len(),
            1,
            "unresolved receiver must surface exactly one UnresolvedMethodCall, got: {umc:?}"
        );
        let callee = "ЗаведомоНесуществующийПрефикс.КакойТоМетод";
        let start = code.find(callee).expect("callee in fixture") as u32;
        assert_eq!(umc[0].code, DiagnosticCode::UnresolvedMethodCall);
        assert_eq!(
            umc[0].range,
            ide_db::TextRange::new(start.into(), (start + callee.len() as u32).into())
        );
        assert!(
            umc[0].message.contains("Не удалось разрешить получателя вызова")
                && umc[0].message.contains("ЗаведомоНесуществующийПрефикс")
                && !umc[0].message.contains("модул"),
            "message must use the ReceiverNotResolved phrasing and name the receiver; \
             a MethodNotFound-shaped phrasing here would be a regression. got: {}",
            umc[0].message
        );
    }

    #[test]
    fn a_shadowed_receiver_does_not_hide_an_unresolved_one_in_a_sibling_method() {
        let code = r#"
Процедура Тест()
    Перем ПервыйОбщийМодуль;
    ПервыйОбщийМодуль.Метод();
КонецПроцедуры

Процедура ДругойТест()
    ВторойОбщийМодуль.Метод();
КонецПроцедуры
"#;
        let umc: Vec<_> = check_hir_diagnostic(code)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall)
            .collect();
        assert_eq!(umc.len(), 1, "only the undeclared receiver is reported, got: {umc:?}");
        assert!(umc[0].message.contains("ВторойОбщийМодуль"), "got: {}", umc[0].message);
    }

    #[test]
    fn a_form_property_name_outside_a_form_is_an_unresolved_receiver() {
        let code = "Процедура Тест()\n    Элементы.Найти(\"Х\");\nКонецПроцедуры\n";
        let umc: Vec<_> = check_hir_diagnostic(code)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall)
            .collect();
        assert_eq!(umc.len(), 1, "a common module has no form items, got: {umc:?}");
        assert!(umc[0].message.contains("Элементы"), "got: {}", umc[0].message);
        let in_form: Vec<_> = crate::test_utils::check_form_with_common_modules(
            "&НаКлиенте\nПроцедура Тест()\n    Элементы.Найти(\"Х\");\nКонецПроцедуры\n",
            &[],
        )
        .into_iter()
        .filter(|d| {
            matches!(d.code, DiagnosticCode::UnresolvedName | DiagnosticCode::UnresolvedMethodCall)
        })
        .collect();
        assert!(in_form.is_empty(), "the form owns the name, got: {in_form:?}");
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn an_unknown_method_of_a_platform_global_is_reported() {
        let code = r#"
Процедура Тест()
    ОбработкаОшибок.СовершенноНесуществующийМетод();
КонецПроцедуры
"#;
        let umc: Vec<_> = check_hir_diagnostic(code)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall)
            .collect();
        assert_eq!(umc.len(), 1, "got: {umc:?}");
        assert!(umc[0].message.contains("СовершенноНесуществующийМетод"), "{}", umc[0].message);
    }

    fn form_umc(form_source: &str) -> Vec<String> {
        crate::test_utils::check_form_with_common_modules(form_source, &[])
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall)
            .map(|d| d.message)
            .collect()
    }

    #[test]
    fn managed_form_with_readable_metadata_still_reports_unknown_receiver() {
        // The silence for unresolved bare receivers holds only where the form's attribute
        // list cannot be read. A managed form with readable metadata enumerates its
        // attributes, so a name matching none of them is still reported — as an
        // undefined name, which subsumes the unresolved-receiver verdict.
        let diags = crate::test_utils::check_form_with_common_modules(
            "&НаКлиенте\nПроцедура Сохранить()\n    НеизвестныйМодуль.Метод();\nКонецПроцедуры\n",
            &[],
        );
        let reported: Vec<_> = diags
            .iter()
            .filter(|d| {
                matches!(
                    d.code,
                    DiagnosticCode::UnresolvedName | DiagnosticCode::UnresolvedMethodCall
                ) && d.message.contains("НеизвестныйМодуль")
            })
            .collect();
        assert_eq!(
            reported.len(),
            1,
            "expected the unknown receiver to be reported once, got: {diags:?}"
        );
    }

    #[test]
    fn form_self_call_to_missing_method_emits() {
        let umc = form_umc(
            "&НаКлиенте\nПроцедура Сохранить()\n    ЭтотОбъект.НетТакогоМетода();\nКонецПроцедуры\n",
        );
        assert_eq!(
            umc.len(),
            1,
            "the form itself is a closed surface — a missing self method must surface, got: {umc:?}"
        );
        assert!(
            umc[0].contains("НетТакогоМетода"),
            "message must name the missing method, got: {}",
            umc[0]
        );
    }

    #[test]
    fn form_self_call_to_own_method_is_silent() {
        let umc = form_umc(
            "&НаКлиенте\nПроцедура Показать() Экспорт\nКонецПроцедуры\n\n&НаКлиенте\nПроцедура Сохранить()\n    ЭтотОбъект.Показать();\nКонецПроцедуры\n",
        );
        assert!(umc.is_empty(), "the module declares and exports the method, got: {umc:?}");
    }

    #[test]
    fn form_self_call_to_own_exported_server_method_is_silent() {
        let umc = form_umc(
            "&НаСервере\nФункция Посчитать() Экспорт\n    Возврат 1;\nКонецФункции\n\n&НаСервере\nПроцедура Обработать()\n    Итог = ЭтаФорма.Посчитать();\n    Итог = ЭтотОбъект.Посчитать();\nКонецПроцедуры\n",
        );
        assert!(umc.is_empty(), "an exported server method is a member of the form, got: {umc:?}");
    }

    /// Checked on 8.3.17.1549 and 8.3.27.2214: the module compiles, and the call fails
    /// at run time with «Метод объекта не обнаружен (Показать)» — on the client and on
    /// the server, through `ЭтотОбъект` and through `ЭтаФорма` alike. The same method
    /// declared `Экспорт` answers (the tests above), and so does the bare call (below).
    #[test]
    fn form_self_call_to_non_exported_method_reports_it() {
        let umc = form_umc(
            "&НаКлиенте\nПроцедура Показать()\nКонецПроцедуры\n\n&НаКлиенте\nПроцедура Сохранить()\n    ЭтотОбъект.Показать();\n    ЭтаФорма.Показать();\nКонецПроцедуры\n",
        );
        assert_eq!(
            umc,
            vec![
                "Метод 'Показать' не экспортный: через 'ЭтотОбъект' доступны только экспортные \
                 методы модуля; вызовите его без квалификатора или объявите Экспорт"
                    .to_string(),
                "Метод 'Показать' не экспортный: через 'ЭтаФорма' доступны только экспортные \
                 методы модуля; вызовите его без квалификатора или объявите Экспорт"
                    .to_string(),
            ],
        );
    }

    #[test]
    fn form_self_call_to_non_exported_server_method_reports_it() {
        let umc = form_umc(
            "&НаСервере\nФункция Посчитать()\n    Возврат 1;\nКонецФункции\n\n&НаСервере\nПроцедура Обработать()\n    Итог = ЭтаФорма.Посчитать();\nКонецПроцедуры\n",
        );
        assert_eq!(umc.len(), 1, "got: {umc:?}");
        assert!(umc[0].starts_with("Метод 'Посчитать' не экспортный"), "got: {}", umc[0]);
    }

    #[test]
    fn bare_call_to_non_exported_form_method_is_silent() {
        let umc = form_umc(
            "&НаКлиенте\nПроцедура Показать()\nКонецПроцедуры\n\n&НаКлиенте\nПроцедура Сохранить()\n    Показать();\nКонецПроцедуры\n",
        );
        assert!(umc.is_empty(), "a bare call needs no Экспорт, got: {umc:?}");
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn form_self_call_to_platform_form_method_is_silent() {
        let umc = form_umc(
            "&НаКлиенте\nПроцедура Сохранить()\n    ЭтотОбъект.Закрыть();\nКонецПроцедуры\n",
        );
        assert!(
            umc.is_empty(),
            "a platform member of the form type resolves before the module's own methods, \
             got: {umc:?}"
        );
    }

    #[test]
    fn this_form_alias_resolves_the_form_instead_of_an_unknown_module() {
        let umc = form_umc(
            "&НаКлиенте\nПроцедура Показать() Экспорт\nКонецПроцедуры\n\n&НаКлиенте\nПроцедура Сохранить()\n    ЭтаФорма.Показать();\nКонецПроцедуры\n",
        );
        assert!(
            umc.is_empty(),
            "`ЭтаФорма` is the form, not an unresolved module receiver, got: {umc:?}"
        );
    }

    #[test]
    fn parameter_shadowing_a_self_name_keeps_its_own_type() {
        let umc = form_umc(
            "&НаКлиенте\nПроцедура Тест(ЭтаФорма)\n    ЭтаФорма = Новый Массив;\n    ЭтаФорма.Вставить(0, 1);\nКонецПроцедуры\n",
        );
        assert!(
            umc.is_empty(),
            "the parameter shadows the predefined name and carries an array, got: {umc:?}"
        );
    }

    const SOURCELESS_MODULES_CONFIGURATION: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Configuration uuid="00000000-0000-0000-0000-000000000000">
        <Properties>
            <Name>TestConfiguration</Name>
        </Properties>
        <ChildObjects>
            <CommonModule>Вызывающий</CommonModule>
            <CommonModule>Закрытый</CommonModule>
            <CommonModule>БезКаталога</CommonModule>
            <CommonModule>Открытый</CommonModule>
            <CommonModule>Присваивающий</CommonModule>
            <DataProcessor>Закрытый</DataProcessor>
        </ChildObjects>
    </Configuration>
</MetaDataObject>"#;

    fn declared_common_module_xml(name: &str, uuid_tail: u32) -> String {
        format!(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <CommonModule uuid="00000000-0000-0000-0000-{uuid_tail:012}">
        <Properties>
            <Name>{name}</Name>
            <Server>true</Server>
        </Properties>
    </CommonModule>
</MetaDataObject>"#
        )
    }

    const SOURCELESS_DATA_PROCESSOR_XML: &str = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <DataProcessor uuid="00000000-0000-0000-0000-000000000301">
        <Properties>
            <Name>Закрытый</Name>
        </Properties>
    </DataProcessor>
</MetaDataObject>"#;

    const CALLER_MODULE: &str = "CommonModules/Вызывающий/Ext/Module.bsl";
    const OPEN_MODULE: &str = "CommonModules/Открытый/Ext/Module.bsl";
    const MANAGER_MODULE: &str = "DataProcessors/Закрытый/Ext/ManagerModule.bsl";
    const ASSIGNING_MODULE: &str = "CommonModules/Присваивающий/Ext/Module.bsl";

    /// The configuration declares common modules whose text the workspace does not
    /// have: `Закрытый` ships only `Ext/Module.bin` (a password-protected module) and
    /// `БезКаталога` only its XML, without a directory. The platform itself never dumps
    /// a module that way — even an empty module comes back as a `Module.bsl` holding
    /// just the BOM — so a missing body is missing text, not an empty module.
    /// `Открытый` is an ordinary module, and a data processor shares its name with the
    /// protected one.
    fn sourceless_module_diags(checked: &str) -> Vec<crate::Diagnostic> {
        let caller = "Процедура Тест() Экспорт\n    Закрытый.Метод(1);\n    БезКаталога.Метод();\n    Открытый.Метод();\nКонецПроцедуры\n";
        let open = "Процедура Другой() Экспорт\nКонецПроцедуры\n";
        let assigning = "Процедура Тест() Экспорт\n#Если Сервер И Не Сервер Тогда\n    Закрытый = Неопределено;\n    Открытый = Неопределено;\n#КонецЕсли\nКонецПроцедуры\n\nПроцедура Живая() Экспорт\n    Открытый = 1;\nКонецПроцедуры\n";
        let manager = "Процедура Тест() Экспорт\n    Закрытый.Метод(1);\nКонецПроцедуры\n";
        let caller_xml = declared_common_module_xml("Вызывающий", 201);
        let closed_xml = declared_common_module_xml("Закрытый", 202);
        let no_dir_xml = declared_common_module_xml("БезКаталога", 203);
        let open_xml = declared_common_module_xml("Открытый", 204);
        let assigning_xml = declared_common_module_xml("Присваивающий", 205);
        let files = [
            ("Configuration.xml", SOURCELESS_MODULES_CONFIGURATION),
            ("CommonModules/Вызывающий.xml", caller_xml.as_str()),
            ("CommonModules/Закрытый.xml", closed_xml.as_str()),
            ("CommonModules/Закрытый/Ext/Module.bin", "\u{1}"),
            ("CommonModules/БезКаталога.xml", no_dir_xml.as_str()),
            ("CommonModules/Открытый.xml", open_xml.as_str()),
            ("CommonModules/Присваивающий.xml", assigning_xml.as_str()),
            ("DataProcessors/Закрытый.xml", SOURCELESS_DATA_PROCESSOR_XML),
            (CALLER_MODULE, caller),
            (OPEN_MODULE, open),
            (ASSIGNING_MODULE, assigning),
            (MANAGER_MODULE, manager),
        ];
        crate::test_utils::check_config_files(&files, checked)
    }

    /// Every finding that names `receiver`: an unknown receiver may surface as an
    /// unresolved call or as an undefined name, and both accuse the same token.
    fn findings_naming(diags: &[crate::Diagnostic], receiver: &str) -> Vec<String> {
        diags
            .iter()
            .filter(|d| d.message.contains(receiver))
            .map(|d| format!("{:?}: {}", d.code, d.message))
            .collect()
    }

    /// A module whose text the workspace cannot read is a module all the same: its name
    /// denotes it, and what it exports is unknown, so a call into it is no verdict.
    /// The ordinary module next to it is the control — its missing method is reported.
    #[test]
    fn a_common_module_without_module_bsl_is_a_module_with_an_unknown_surface() {
        let diags = sourceless_module_diags(CALLER_MODULE);
        assert!(findings_naming(&diags, "Закрытый").is_empty(), "Module.bin only: {diags:?}");
        assert!(findings_naming(&diags, "БезКаталога").is_empty(), "XML only: {diags:?}");
        let open = findings_naming(&diags, "Открытый");
        assert_eq!(open.len(), 1, "a readable module really lacks the method: {diags:?}");
        assert!(!open[0].contains("Не удалось разрешить получателя"), "got: {}", open[0]);
    }

    /// In the manager module of a data processor named like the protected module, the bare
    /// name still denotes the common module — it extends the global context, the data
    /// processor's name does not.
    #[test]
    fn a_protected_common_module_wins_over_a_same_named_manager() {
        let diags = sourceless_module_diags(MANAGER_MODULE);
        let wrong: Vec<_> = diags
            .iter()
            .filter(|d| {
                matches!(
                    d.code,
                    DiagnosticCode::UnresolvedMethodCall | DiagnosticCode::RedundantAccessToObject
                )
            })
            .collect();
        assert!(wrong.is_empty(), "the call goes to the protected common module: {wrong:?}");
    }

    /// Code that resolves a module now meets the assignment check too. A branch no
    /// environment compiles (`#Если Сервер И Не Сервер`) only spells a type out for the
    /// reader, so its assignment is no verdict; the live one below it still is.
    #[test]
    fn an_assignment_in_a_branch_no_environment_compiles_is_not_judged() {
        let diags = sourceless_module_diags(ASSIGNING_MODULE);
        let assigns: Vec<_> =
            diags.iter().filter(|d| d.code == DiagnosticCode::CommonModuleAssign).collect();
        assert_eq!(assigns.len(), 1, "only the live assignment: {assigns:?}");
        assert!(assigns[0].message.contains("Открытый"), "got: {}", assigns[0].message);
    }

    /// A managed form whose main attribute `Объект` has the type `main_type`.
    fn form_xml_with_main_attribute(main_type: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.10">
    <Attributes>
        <Attribute name="Объект" id="1">
            <Type>
                <v8:Type>{main_type}</v8:Type>
            </Type>
            <MainAttribute>true</MainAttribute>
        </Attribute>
    </Attributes>
</Form>"#
        )
    }

    fn form_umc_with_main_attribute(main_type: &str, form_source: &str) -> Vec<String> {
        crate::test_utils::check_form_with_form_xml(
            form_source,
            &form_xml_with_main_attribute(main_type),
        )
        .into_iter()
        .filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall)
        .map(|d| d.message)
        .collect()
    }

    /// The main attribute mixes its form extension into the form, and the extension's
    /// methods are members of the form value: `ЭтотОбъект.Прочитать()` in an object form
    /// is the platform's `Прочитать` of the extension, not a method the module lacks.
    /// Checked on 8.3.17.1549 and 8.3.27.2214: in a form whose main attribute carries
    /// such an extension, `ЭтотОбъект.Прочитать()` and `ЭтаФорма.Записать()` run.
    #[test]
    fn form_self_call_to_a_method_of_the_main_attribute_extension_is_silent() {
        let module = "&НаКлиенте\nПроцедура Обновить()\n    ЭтотОбъект.Прочитать();\n    ЭтаФорма.Записать();\nКонецПроцедуры\n";
        for main_type in
            ["cfg:CatalogObject.Товары", "cfg:DocumentObject.Заказ", "cfg:ConstantsSet"]
        {
            let umc = form_umc_with_main_attribute(main_type, module);
            assert!(
                umc.is_empty(),
                "a method of the form extension for {main_type} is a member of the form, \
                 got: {umc:?}"
            );
        }

        let report = form_umc_with_main_attribute(
            "cfg:ReportObject.Продажи",
            "&НаКлиенте\nПроцедура Показать()\n    ЭтаФорма.УстановитьТекущийВариант(\"Основной\");\nКонецПроцедуры\n",
        );
        assert!(report.is_empty(), "a report form has the report extension, got: {report:?}");
    }

    /// The other half: the extension is the main attribute's and nobody else's. A data
    /// processor form has no `Прочитать` — checked on 8.3.17.1549 and 8.3.27.2214, the
    /// same call fails there with «Метод объекта не обнаружен (Прочитать)» — and a name no
    /// extension has stays a miss in an object form too.
    #[test]
    fn form_self_call_outside_the_main_attribute_extension_is_still_reported() {
        let processor = form_umc_with_main_attribute(
            "cfg:DataProcessorObject.Загрузка",
            "&НаКлиенте\nПроцедура Обновить()\n    ЭтотОбъект.Прочитать();\nКонецПроцедуры\n",
        );
        assert_eq!(processor.len(), 1, "a data processor form has no Прочитать: {processor:?}");
        assert!(processor[0].contains("Прочитать"), "got: {processor:?}");

        let catalog = form_umc_with_main_attribute(
            "cfg:CatalogObject.Товары",
            "&НаКлиенте\nПроцедура Обновить()\n    ЭтотОбъект.НетТакогоМетода();\nКонецПроцедуры\n",
        );
        assert_eq!(catalog.len(), 1, "no extension has this method: {catalog:?}");
        assert!(catalog[0].contains("НетТакогоМетода"), "got: {catalog:?}");
    }

    /// The extension answers only for a name the module does not declare: a module's
    /// own exported `Записать` is still the method the self call reaches, so the call
    /// is checked against that declaration's signature.
    #[test]
    fn form_self_call_to_own_method_named_like_an_extension_method_keeps_its_declaration() {
        let arg_count: Vec<_> = crate::test_utils::check_form_with_form_xml(
            "&НаКлиенте\nПроцедура Записать(Параметр) Экспорт\nКонецПроцедуры\n\n&НаКлиенте\nПроцедура Обновить()\n    ЭтаФорма.Записать(1, 2);\nКонецПроцедуры\n",
            &form_xml_with_main_attribute("cfg:CatalogObject.Товары"),
        )
        .into_iter()
        .filter(|d| d.code == DiagnosticCode::MismatchedArgCount)
        .collect();
        assert_eq!(arg_count.len(), 1, "the local signature takes one argument: {arg_count:?}");
    }

    fn platform_umc(code: &str) -> Vec<String> {
        check_hir_diagnostic(code)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall)
            .map(|d| d.message)
            .collect()
    }

    /// JSON is written through object, array and value members; the platform has no
    /// table-level call. `ЗаписьJSON` is a platform type whose member surface the curated
    /// overlays attest as complete, so the miss is reported against the type — where for
    /// any type without an attestation an unlisted member proves nothing.
    ///
    /// The assertion describes a source of a known release. The documented corpus profile
    /// serves a corpus file, which carries no platform version, so there the contract keeps
    /// the check silent by design; the silence is asserted by
    /// [`a_versionless_corpus_keeps_the_platform_miss_silent`] instead.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_an_attested_platform_type_is_reported() {
        let umc = platform_umc(
            "Процедура Тест()\n    Запись = Новый ЗаписьJSON;\n    Запись.ЗаписатьНачалоТаблицы();\nКонецПроцедуры",
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(
                umc[0].contains("ЗаписатьНачалоТаблицы"),
                "message must name the method: {umc:?}"
            );
            assert!(umc[0].contains("ЗаписьJSON"), "message must name the receiver type: {umc:?}");
        } else {
            // A corpus run: the served file carries no platform version, so the
            // completeness gate is shut by contract (see the class docs) and the very
            // same call is silent. The control says the silence is that gate and not a
            // corpus that went missing.
            assert!(
                !bsl_platform::PlatformData::instance().platform_type_member_surface_verified(
                    "JSONWriter",
                    bsl_platform::MemberSurface::Methods,
                ),
                "a corpus without a version must leave the gate shut"
            );
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// A collection that addresses its elements by name is attested for its methods only:
    /// a call the collection does not have is reported, where the element name read
    /// from it (see the field handler's test) is not.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_methods_only_attested_collection_is_reported() {
        let umc = platform_umc(
            "Процедура Тест()\n    ТабДок = Новый ТабличныйДокумент;\n    Рисунок = ТабДок.Рисунки.Найти(\"Р\");\n    Число = ТабДок.Рисунки.Количество();\nКонецПроцедуры",
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("Найти"), "message must name the method: {umc:?}");
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// An array is the commonest receiver of a mistyped call: it is attested, so a method
    /// the platform does not have is reported, and the real ones stay silent.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_an_array_is_reported() {
        let umc = platform_umc(
            "Процедура Тест()\n    М = Новый Массив;\n    М.Добавить(1);\n    М.НетТакогоМетода();\nКонецПроцедуры",
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(umc[0].contains("Массив"), "message must name the receiver type: {umc:?}");
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// The control that an attestation also takes effect through the plain
    /// `PlatformObject` path: a value tree has no kind of its own and needs no arm.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_value_tree_is_reported() {
        let umc = platform_umc(
            "Процедура Тест()\n    Д = Новый ДеревоЗначений;\n    Д.НетТакогоМетода();\nКонецПроцедуры",
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(
                umc[0].contains("ДеревоЗначений"),
                "message must name the receiver type: {umc:?}"
            );
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// A structure is attested for its methods only: its keys are properties, but the
    /// method list is the platform's own, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_structure_is_reported() {
        let umc = platform_umc(
            "Процедура Тест()\n    С = Новый Структура;\n    С.Вставить(\"К\", 1);\n    С.НетТакогоМетода();\nКонецПроцедуры",
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(umc[0].contains("Структура"), "message must name the receiver type: {umc:?}");
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// A colour is attested for its methods too, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_color_method_is_reported() {
        let umc = platform_umc(
            "Процедура Тест()
    Ц = Новый Цвет;
    Ц.НетТакогоМетода();
КонецПроцедуры",
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(umc[0].contains("Цвет"), "message must name the receiver type: {umc:?}");
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// THE CONTROL for the fields-only attestation: the qualifiers method surface is deliberately unattested, so an unknown call stays silent.
    #[test]
    fn a_miss_on_number_qualifiers_method_stays_silent_because_only_fields_are_attested() {
        let umc = platform_umc(
            "Процедура Тест()
    К = Новый КвалификаторыЧисла;
    К.НетТакогоМетода();
КонецПроцедуры",
        );
        assert!(umc.is_empty(), "a receiver not attested for methods stays open: {umc:?}");
    }

    /// A value storage is attested for its method, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_value_storage_method_is_reported() {
        let umc = platform_umc(
            "Процедура Тест()
    Х = Новый ХранилищеЗначения(1);
    Х.НетТакогоМетода();
КонецПроцедуры",
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(
                umc[0].contains("ХранилищеЗначения"),
                "message must name the receiver type: {umc:?}"
            );
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// THE CONTROL: the method the value storage really has is no miss.
    #[test]
    fn a_real_method_of_a_value_storage_stays_silent() {
        let umc = platform_umc(
            "Процедура Тест()
    Х = Новый ХранилищеЗначения(1);
    Х.Получить();
КонецПроцедуры",
        );
        assert!(umc.is_empty(), "a method the platform has is no miss: {umc:?}");
    }

    /// A spreadsheet document is attested for its methods, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_spreadsheet_document_method_is_reported() {
        let umc = platform_umc(
            "Процедура Тест()
    Т = Новый ТабличныйДокумент;
    Т.НетТакогоМетода();
КонецПроцедуры",
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(
                umc[0].contains("ТабличныйДокумент"),
                "message must name the receiver type: {umc:?}"
            );
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// THE CONTROL: a method the spreadsheet document really has is no miss.
    #[test]
    fn a_real_method_of_a_spreadsheet_document_stays_silent() {
        let umc = platform_umc(
            "Процедура Тест()
    Т = Новый ТабличныйДокумент;
    Т.Очистить();
КонецПроцедуры",
        );
        assert!(umc.is_empty(), "a method the platform has is no miss: {umc:?}");
    }

    /// THE CONTROL for the fields-only attestation: the callback description method surface is deliberately unattested, so an unknown call stays silent.
    #[test]
    fn a_miss_on_a_callback_description_method_stays_silent_because_only_fields_are_attested() {
        let umc = platform_umc(
            "Процедура Тест()
    О = Новый ОписаниеОповещения(\"Обработка\", ЭтотОбъект);
    О.НетТакогоМетода();
КонецПроцедуры",
        );
        assert!(umc.is_empty(), "a receiver not attested for methods stays open: {umc:?}");
    }

    /// A temp tables manager is attested for its methods, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_temp_tables_manager_method_is_reported() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый МенеджерВременныхТаблиц;
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(
                umc[0].contains("МенеджерВременныхТаблиц"),
                "message must name the receiver type: {umc:?}"
            );
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// THE CONTROL: a method the temp tables manager really has is no miss.
    #[test]
    fn a_real_method_of_a_temp_tables_manager_stays_silent() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый МенеджерВременныхТаблиц;
    О.Закрыть();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a method the platform has is no miss: {umc:?}");
    }

    /// A file is attested for its methods, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_file_method_is_reported() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый Файл("C:\х.txt");
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(umc[0].contains("Файл"), "message must name the receiver type: {umc:?}");
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// THE CONTROL: a method the file really has is no miss.
    #[test]
    fn a_real_method_of_a_file_stays_silent() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый Файл("C:\х.txt");
    О.ЭтоФайл();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a method the platform has is no miss: {umc:?}");
    }

    /// A data lock is attested for its methods, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_data_lock_method_is_reported() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый БлокировкаДанных;
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(
                umc[0].contains("БлокировкаДанных"),
                "message must name the receiver type: {umc:?}"
            );
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// THE CONTROL: a method the data lock really has is no miss.
    #[test]
    fn a_real_method_of_a_data_lock_stays_silent() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый БлокировкаДанных;
    О.Заблокировать();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a method the platform has is no miss: {umc:?}");
    }

    /// A fixed array is attested for its methods, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_fixed_array_method_is_reported() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый ФиксированныйМассив(Новый Массив);
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(
                umc[0].contains("ФиксированныйМассив"),
                "message must name the receiver type: {umc:?}"
            );
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// THE CONTROL: a method the fixed array really has is no miss.
    #[test]
    fn a_real_method_of_a_fixed_array_stays_silent() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый ФиксированныйМассив(Новый Массив);
    О.Количество();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a method the platform has is no miss: {umc:?}");
    }

    /// A fixed structure is attested for its methods, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_fixed_structure_method_is_reported() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый ФиксированнаяСтруктура("Код", 1);
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(
                umc[0].contains("ФиксированнаяСтруктура"),
                "message must name the receiver type: {umc:?}"
            );
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// THE CONTROL: a method the fixed structure really has is no miss.
    #[test]
    fn a_real_method_of_a_fixed_structure_stays_silent() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый ФиксированнаяСтруктура("Код", 1);
    О.Количество();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a method the platform has is no miss: {umc:?}");
    }

    /// A font is attested for its methods, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_font_method_is_reported() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый Шрифт("Arial", 10);
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(umc[0].contains("Шрифт"), "message must name the receiver type: {umc:?}");
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// THE CONTROL: a method the font really has is no miss.
    #[test]
    fn a_real_method_of_a_font_stays_silent() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый Шрифт("Arial", 10);
    О.ПолучитьАбсолютный();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a method the platform has is no miss: {umc:?}");
    }

    /// A binary data is attested for its methods, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_binary_data_method_is_reported() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый ДвоичныеДанные("C:\\файл.bin");
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(
                umc[0].contains("ДвоичныеДанные"),
                "message must name the receiver type: {umc:?}"
            );
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// THE CONTROL: a method the binary data really has is no miss.
    #[test]
    fn a_real_method_of_a_binary_data_stays_silent() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый ДвоичныеДанные("C:\\файл.bin");
    О.Размер();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a method the platform has is no miss: {umc:?}");
    }

    /// A file dialog is attested for its methods, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_file_dialog_method_is_reported() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый ДиалогВыбораФайла(РежимДиалогаВыбораФайла.Открытие);
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(
                umc[0].contains("ДиалогВыбораФайла"),
                "message must name the receiver type: {umc:?}"
            );
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// THE CONTROL: a method the file dialog really has is no miss.
    #[test]
    fn a_real_method_of_a_file_dialog_stays_silent() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый ДиалогВыбораФайла(РежимДиалогаВыбораФайла.Открытие);
    О.Показать();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a method the platform has is no miss: {umc:?}");
    }

    /// The help misspells these two English names, the platform has them.
    #[test]
    fn the_compact_document_methods_have_the_names_of_the_platform() {
        let umc = platform_umc(
            r#"Procedure Check()
    Doc = New SpreadsheetDocument;
    Doc.ConvertToCompactDocument();
    Doc.RevertToDefaultDocument();
EndProcedure"#,
        );
        assert!(umc.is_empty(), "both methods exist: {umc:?}");
    }

    /// A xml reader is attested for its methods, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_xml_reader_method_is_reported() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый ЧтениеXML;
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(umc[0].contains("ЧтениеXML"), "message must name the receiver type: {umc:?}");
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// THE CONTROL: a method the xml reader really has is no miss.
    #[test]
    fn a_real_method_of_a_xml_reader_stays_silent() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый ЧтениеXML;
    О.Закрыть();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a method the platform has is no miss: {umc:?}");
    }

    /// A fixed map is attested for its methods, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_fixed_map_method_is_reported() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый ФиксированноеСоответствие(Новый Соответствие);
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(
                umc[0].contains("ФиксированноеСоответствие"),
                "message must name the receiver type: {umc:?}"
            );
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// THE CONTROL: a method the fixed map really has is no miss.
    #[test]
    fn a_real_method_of_a_fixed_map_stays_silent() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый ФиксированноеСоответствие(Новый Соответствие);
    О.Количество();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a method the platform has is no miss: {umc:?}");
    }

    /// A composition template composer is attested for its methods, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_composition_template_composer_method_is_reported() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый КомпоновщикМакетаКомпоновкиДанных;
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(
                umc[0].contains("КомпоновщикМакетаКомпоновкиДанных"),
                "message must name the receiver type: {umc:?}"
            );
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// A xml writer is attested for its methods, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_xml_writer_method_is_reported() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый ЗаписьXML;
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(umc[0].contains("ЗаписьXML"), "message must name the receiver type: {umc:?}");
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// THE CONTROL: a method the xml writer really has is no miss.
    #[test]
    fn a_real_method_of_a_xml_writer_stays_silent() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый ЗаписьXML;
    О.Закрыть();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a method the platform has is no miss: {umc:?}");
    }

    /// A composition processor is attested for its methods, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_composition_processor_method_is_reported() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый ПроцессорКомпоновкиДанных;
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(
                umc[0].contains("ПроцессорКомпоновкиДанных"),
                "message must name the receiver type: {umc:?}"
            );
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// A picture is attested for its methods, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_picture_method_is_reported() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый Картинка;
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(umc[0].contains("Картинка"), "message must name the receiver type: {umc:?}");
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// THE CONTROL: a method the picture really has is no miss.
    #[test]
    fn a_real_method_of_a_picture_stays_silent() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый Картинка;
    О.Ширина();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a method the platform has is no miss: {umc:?}");
    }

    /// A period settings is attested for its methods, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_period_settings_method_is_reported() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый НастройкаПериода;
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(
                umc[0].contains("НастройкаПериода"),
                "message must name the receiver type: {umc:?}"
            );
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// THE CONTROL: a method the period settings really has is no miss.
    #[test]
    fn a_real_method_of_a_period_settings_stays_silent() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый НастройкаПериода;
    О.ПолучитьДатуНачала();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a method the platform has is no miss: {umc:?}");
    }

    /// A composition settings composer is attested for its methods, so a call it does not have is reported.
    #[test]
    #[cfg_attr(
        corpus_contract,
        ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
    )]
    fn a_miss_on_a_composition_settings_composer_method_is_reported() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый КомпоновщикНастроекКомпоновкиДанных;
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(umc.len(), 1, "expected one UnresolvedMethodCall, got: {umc:?}");
            assert!(umc[0].contains("НетТакогоМетода"), "message must name the method: {umc:?}");
            assert!(
                umc[0].contains("КомпоновщикНастроекКомпоновкиДанных"),
                "message must name the receiver type: {umc:?}"
            );
        } else {
            assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
        }
    }

    /// THE CONTROL: a method the composition settings composer really has is no miss.
    #[test]
    fn a_real_method_of_a_composition_settings_composer_stays_silent() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый КомпоновщикНастроекКомпоновкиДанных;
    О.ПолучитьНастройки();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a method the platform has is no miss: {umc:?}");
    }

    /// THE CONTROL for the fields-only attestation: the system info method surface is deliberately unattested, so an unknown call stays silent.
    #[test]
    fn a_miss_on_a_system_info_method_stays_silent_because_only_fields_are_attested() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый СистемнаяИнформация;
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a receiver not attested for methods stays open: {umc:?}");
    }

    /// THE CONTROL for the fields-only attestation: the standard period method surface is deliberately unattested, so an unknown call stays silent.
    #[test]
    fn a_miss_on_a_standard_period_method_stays_silent_because_only_fields_are_attested() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый СтандартныйПериод;
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a receiver not attested for methods stays open: {umc:?}");
    }

    /// THE CONTROL for the fields-only attestation: the line method surface is deliberately unattested, so an unknown call stays silent.
    #[test]
    fn a_miss_on_a_line_method_stays_silent_because_only_fields_are_attested() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый Линия(1, 1);
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a receiver not attested for methods stays open: {umc:?}");
    }

    /// THE CONTROL for the fields-only attestation: the boundary method surface is deliberately unattested, so an unknown call stays silent.
    #[test]
    fn a_miss_on_a_boundary_method_stays_silent_because_only_fields_are_attested() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый Граница(1, ВидГраницы.Включая);
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a receiver not attested for methods stays open: {umc:?}");
    }

    /// THE CONTROL for the fields-only attestation: the form attribute method surface is deliberately unattested, so an unknown call stays silent.
    #[test]
    fn a_miss_on_a_form_attribute_method_stays_silent_because_only_fields_are_attested() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый РеквизитФормы("Имя", Новый ОписаниеТипов("Строка"));
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a receiver not attested for methods stays open: {umc:?}");
    }

    /// THE CONTROL for the fields-only attestation: the choice parameter method surface is deliberately unattested, so an unknown call stays silent.
    #[test]
    fn a_miss_on_a_choice_parameter_method_stays_silent_because_only_fields_are_attested() {
        let umc = platform_umc(
            r#"Процедура Тест()
    О = Новый ПараметрВыбора("Отбор.Код", 1);
    О.НетТакогоМетода();
КонецПроцедуры"#,
        );
        assert!(umc.is_empty(), "a receiver not attested for methods stays open: {umc:?}");
    }

    /// THE CONTROL that closedness did not spread: a type nobody attested stays open.
    #[test]
    fn a_miss_on_an_unattested_type_stays_silent() {
        let umc = platform_umc(
            "Процедура Тест()
    З = Новый ЧтениеJSON;
    З.НетТакогоМетода();
КонецПроцедуры",
        );
        assert!(umc.is_empty(), "a receiver not attested for methods stays open: {umc:?}");
    }

    /// The other half of the contract, on the profile that exercises it: with a corpus
    /// whose platform version cannot be determined the completeness gate stays shut, so
    /// the very same call is silent. The controls say why that silence is the contract
    /// and not a lost corpus: the served data knows the writer, the method really is
    /// absent from it, and the gate really is the thing that is closed.
    #[test]
    #[cfg_attr(
        not(corpus_contract),
        ignore = "corpus contract: needs a corpus that carries no platform version"
    )]
    fn a_versionless_corpus_keeps_the_platform_miss_silent() {
        let data = bsl_platform::PlatformData::instance();
        assert!(
            data.get_type("ЗаписьJSON").is_some(),
            "the corpus profile must serve the pinned corpus"
        );
        assert!(
            data.get_method("JSONWriter", "ЗаписатьНачалоТаблицы").is_none(),
            "the method the positive test misses must still be absent from the corpus"
        );
        assert!(
            !data.platform_type_member_surface_verified(
                "JSONWriter",
                bsl_platform::MemberSurface::Methods
            ),
            "a corpus without a version must leave the gate shut"
        );

        let umc = platform_umc(
            "Процедура Тест()\n    Запись = Новый ЗаписьJSON;\n    Запись.ЗаписатьНачалоТаблицы();\n    Запись.ЗаписатьНачалоОбъекта();\nКонецПроцедуры",
        );
        assert!(umc.is_empty(), "an unknown platform version keeps the miss silent: {umc:?}");
    }

    /// The gate and the existing members: a JSON reader is not attested, so the
    /// same kind of miss on it stays silent, and the JSON members that do exist never
    /// report. Without the first half a rule phrased as "every platform type is closed"
    /// would be green here too.
    #[test]
    fn a_miss_without_an_attestation_and_known_members_stay_silent() {
        let unattested = platform_umc(
            "Процедура Тест()
    Запись = Новый ЧтениеJSON;
    Запись.НетТакогоМетода();
КонецПроцедуры",
        );
        assert!(
            unattested.is_empty(),
            "an unattested platform type must stay soft: {unattested:?}"
        );

        let known_members = platform_umc(
            "Процедура Тест()\n    Запись = Новый ЗаписьJSON;\n    Запись.ЗаписатьНачалоОбъекта();\n    Запись.ЗаписатьЗначение(1);\n    Запись.Закрыть();\nКонецПроцедуры",
        );
        assert!(
            known_members.is_empty(),
            "members the extract has must never report: {known_members:?}"
        );

        let undefined_receiver = platform_umc(
            "Процедура Тест()\n    Н = Неопределено;\n    Н.НетТакогоМетода();\nКонецПроцедуры",
        );
        assert!(undefined_receiver.is_empty(), "Неопределено stays soft: {undefined_receiver:?}");
    }

    /// The walk types a local by its textually latest write, so after a write made on one
    /// path only the attested type is that path's view: on the other path the local may hold
    /// a value that does have the method, and nothing proves the call wrong.
    #[test]
    fn a_platform_miss_on_one_path_only_stays_silent() {
        if !crate::test_utils::built_in_facts_are_served() {
            return;
        }
        let parameter = platform_umc(
            "Процедура Тест(Обл, Условие)\n    ТабДок = Новый ТабличныйДокумент;\n    Если Условие Тогда\n        Обл = ТабДок.ТекущаяОбласть;\n    КонецЕсли;\n    Обл.Вставить(\"К\", 1);\nКонецПроцедуры",
        );
        assert!(parameter.is_empty(), "the parameter path may hold a structure: {parameter:?}");

        let writer = platform_umc(
            "Процедура Тест(Пишущий, Условие)\n    Если Условие Тогда\n        Пишущий = Новый ЗаписьJSON;\n    КонецЕсли;\n    Пишущий.ЗаписатьНачалоТаблицы();\nКонецПроцедуры",
        );
        assert!(writer.is_empty(), "the parameter path may hold anything: {writer:?}");

        let every_path = platform_umc(
            "Процедура Тест(Условие)\n    Если Условие Тогда\n        Пишущий = Новый ЗаписьJSON;\n    Иначе\n        Пишущий = Новый ЗаписьJSON;\n    КонецЕсли;\n    Пишущий.ЗаписатьНачалоТаблицы();\nКонецПроцедуры",
        );
        assert_eq!(
            every_path.len(),
            1,
            "a writer on every path lacks the method on every path: {every_path:?}"
        );
    }
}
