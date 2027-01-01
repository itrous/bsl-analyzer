use std::sync::Arc;

use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use bsl_metadata::traits::MdObject;
use hir::platform_facts::{is_event_handler_of_owner, is_platform_event_handler, EventModuleOwner};
use hir::{Expr, ModItem};
use ide_db::TextRange;
use intern::NormName;
use rustc_hash::FxHashSet;
use stdx::case::CaseExt;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Os,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Design, MetadataTag::Unused],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    parameters: &[
        RuleParameter::text("attachableMethodPrefixes"),
    ],
};

mod remove_parameter;

const DEFAULT_ATTACHABLE_PREFIXES: &str = "подключаемый_,attachable_";

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::UnusedParameters;

    if ctx.is_disabled_with_metadata(code) {
        return vec![];
    }

    let attachable_prefixes_str = ctx
        .config
        .get_string(code, "attachableMethodPrefixes")
        .unwrap_or(DEFAULT_ATTACHABLE_PREFIXES);

    let attachable_prefixes: Vec<String> = attachable_prefixes_str
        .split(',')
        .map(|s| s.trim().fold_lower())
        .filter(|s| !s.is_empty())
        .collect();

    let mut diagnostics = Vec::new();

    let module_bodies = ctx.module_bodies();
    let item_tree = ctx.item_tree();

    let metadata = ctx.module_metadata();
    let mut fixed_signature_handlers: FxHashSet<NormName> = FxHashSet::default();
    if let Some(ref form) = metadata.form {
        // An ordinary form keeps its dialog in the binary `Ext/Form.bin`; without a usable
        // `Ext/Form/Form.json` its bindings are unknown, so ANY local method may be a handler
        // whose signature the platform fixes and the author cannot trim. Reporting their
        // parameters turns one unread file into a pack of false findings over every handler
        // of the form, so stay silent here, exactly as `UnusedLocalMethod` does, and let
        // `OrdinaryFormDialogUnread` say why the check was dropped.
        if form.handler_bindings_unknown() {
            return Vec::new();
        }
        for handler in form.event_handlers() {
            fixed_signature_handlers.insert(NormName::intern(&handler.handler_name));
        }
        for handler in form.command_handlers() {
            fixed_signature_handlers.insert(NormName::intern(handler));
        }
    }
    if let Some(ref http_service) = metadata.http_service {
        for (_, method) in http_service.all_methods() {
            if !method.is_handler_empty() {
                fixed_signature_handlers.insert(NormName::intern(method.handler()));
            }
        }
    }
    if let Some(ref web_service) = metadata.web_service {
        for operation in web_service.operations() {
            if !operation.is_handler_empty() {
                fixed_signature_handlers.insert(NormName::intern(operation.procedure_name()));
            }
        }
    }
    if let Some(ref integration_service) = metadata.integration_service {
        for handler in integration_service.receive_handlers() {
            fixed_signature_handlers.insert(NormName::intern(handler));
        }
    }

    for subscription in ctx.visible_event_subscriptions() {
        if let Some(handler) = subscription.parse_handler() {
            if metadata.common_module.as_ref().is_some_and(|module| {
                NormName::intern(&handler.module_name) == NormName::intern(module.name())
            }) && !handler.method_name.is_empty()
            {
                fixed_signature_handlers.insert(NormName::intern(&handler.method_name));
            }
        }
    }

    let module_id = hir::ModuleId::new(ctx.file_id);
    let summary = ctx.call_summary(module_id);
    let notify_candidates = ctx.notify_candidates();
    if notify_candidates.iter().any(|candidate| {
        candidate.signature_protection() == hir::NotifySignatureProtection::Indeterminate
    }) {
        fixed_signature_handlers
            .extend(summary.methods.iter().map(|method| NormName::intern(method.name.as_str())));
    }
    for candidate in notify_candidates.iter() {
        if candidate.signature_protection() != hir::NotifySignatureProtection::Protected {
            continue;
        }
        fixed_signature_handlers.insert(NormName::intern(candidate.callback_name.as_str()));
    }
    // A form-module procedure bound at runtime — `УстановитьДействие` directly, or by
    // name through a code-created command / a helper in another module — has a
    // platform-fixed signature the author cannot trim. `set_action_regs` is the typed,
    // receiver-checked fact; `name_literal_refs` is a deliberately broad name-match that
    // also covers indirect bindings, accepting that string data coinciding with a method
    // name exempts that method's parameters too.
    if metadata.module_type == bsl_metadata::ModuleType::FormModule {
        // An EXPORTED form-module method is an interface for code outside the form -
        // often outside the configuration altogether (an external processor calling
        // `Форма.Метод(...)` by name). The caller dictates the signature; a parameter the
        // body ignores is not the author's to drop.
        for method in summary.methods.iter().filter(|m| m.is_export) {
            fixed_signature_handlers.insert(NormName::intern(method.name.as_str()));
        }
        for reg in &summary.set_action_regs {
            fixed_signature_handlers.insert(NormName::intern(reg.handler_name.as_str()));
        }
        // A string excluded from the current environment can still name a form handler
        // in another build, even though it no longer contributes a live call-graph reference.
        let mut referenced = FxHashSet::default();
        for local_id in summary
            .name_literal_refs
            .iter()
            .chain(summary.name_literal_ref_sites.iter().map(|site| &site.local_id))
        {
            if !referenced.insert(*local_id) {
                continue;
            }
            if let Some(method) = summary.methods.iter().find(|m| m.local_id == *local_id) {
                fixed_signature_handlers.insert(NormName::intern(method.name.as_str()));
            }
        }
        // A handler bound by string from another module (a helper handed the form) is
        // called by the platform with its own fixed signature, like any other handler.
        let bindings = ctx.workspace_foreign_handler_bindings();
        if !bindings.is_empty() {
            for method in &summary.methods {
                if bindings.is_bound(method.name.as_str()) {
                    fixed_signature_handlers.insert(NormName::intern(method.name.as_str()));
                }
            }
        }
    }

    for (local_id, _) in module_bodies.iter_bodies() {
        if item_tree.method(local_id).is_some_and(|method| {
            method.annotations().iter().any(|annotation| annotation.kind.is_interception())
        }) {
            if let Some(name) = get_method_name(&item_tree, local_id) {
                fixed_signature_handlers.insert(NormName::intern(&name));
            }
        }
        if let Some(name) = get_method_name(&item_tree, local_id) {
            let lower = name.fold_lower();
            if attachable_prefixes.iter().any(|prefix| lower.starts_with(prefix)) {
                fixed_signature_handlers.insert(NormName::intern(&name));
            }
        }
    }

    let exemptions = SignatureExemptions {
        fixed_handlers: &fixed_signature_handlers,
        owner: EventModuleOwner::from_metadata(&metadata, || ctx.file_path()),
    };

    let common_module = metadata.module_type == bsl_metadata::ModuleType::CommonModule;
    let mut foreign_protected: Option<Arc<ide_db::NotifyForeignProtectedMethods>> = None;
    for (local_id, body) in module_bodies.iter_bodies() {
        let method = item_tree.method(local_id);
        let exported_procedure =
            method.is_some_and(|method| !method.is_function() && method.is_export());
        if exported_procedure
            && exemptions.owner.is_report_object_module()
            && is_bsp_report_callback(local_id.name)
        {
            continue;
        }

        let found = check_method(
            local_id,
            body,
            method.map(|method| method.name().as_str()),
            &module_bodies,
            &exemptions,
            code,
            ctx,
        );
        if found.is_empty() {
            continue;
        }
        if common_module && exported_procedure {
            let protected =
                foreign_protected.get_or_insert_with(|| ctx.notify_foreign_protected_methods());
            if protected.contains(local_id) {
                continue;
            }
        }
        diagnostics.extend(found);
    }

    if ctx.config.quick_fixes {
        remove_parameter::attach_fixes(ctx, &mut diagnostics);
    }
    diagnostics
}

// BSP Report Variants calls these procedures by name. Parameter names vary between reports.
fn is_bsp_report_callback(name: NormName) -> bool {
    const CALLBACKS: &[&str] = &[
        "определитьнастройкиформы",
        "присозданиинасервере",
        "передзагрузкойнастроеквкомпоновщик",
        "передзагрузкойвариантанасервере",
        "призагрузкепользовательскихнастроекнасервере",
        "приопределениипараметроввыбора",
        "приопределениииспользуемыхтаблиц",
        "послезагрузкинастроеквкомпоновщик",
        "призагрузкевариантанасервере",
        "передзаполнениемпанелибыстрыхнастроек",
        "послезаполненияпанелибыстрыхнастроек",
        "приопределенииосновныхполей",
        "передформированиемотчета",
    ];
    CALLBACKS.contains(&name.as_str())
}

/// What keeps a method's signature out of the author's hands: names bound at runtime
/// or declared in metadata, plus the module kind that decides which platform events
/// this module can receive at all.
struct SignatureExemptions<'a> {
    fixed_handlers: &'a FxHashSet<NormName>,
    owner: EventModuleOwner,
}

fn get_method_name(item_tree: &hir::ItemTree, local_id: hir::MethodKey) -> Option<String> {
    let item = item_tree.item_of(local_id)?;
    match item {
        ModItem::Procedure(idx) => Some(item_tree.procedure(*idx).name.as_str().to_string()),
        ModItem::Function(idx) => Some(item_tree.function(*idx).name.as_str().to_string()),
        ModItem::Variable(_) => None,
    }
}

fn check_method(
    local_id: hir::MethodKey,
    body: &hir::Body,
    method_name: Option<&str>,
    module_bodies: &hir::ModuleBodies,
    exemptions: &SignatureExemptions<'_>,
    code: DiagnosticCode,
    ctx: &DiagnosticsContext,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    if body.params().next().is_none() {
        return diagnostics;
    }

    if is_empty_body(body) {
        return diagnostics;
    }

    if method_name.is_some_and(is_platform_event_handler) {
        return diagnostics;
    }

    if method_name.is_some_and(|name| is_event_handler_of_owner(name, exemptions.owner)) {
        return diagnostics;
    }

    if method_name.is_some_and(|name| exemptions.fixed_handlers.contains(&NormName::intern(name))) {
        return diagnostics;
    }

    let source_map = match module_bodies.source_map(local_id) {
        Some(sm) => sm,
        None => return diagnostics,
    };

    let used_names = collect_used_identifiers(body);

    for param_id in body.params() {
        let binding = body.binding(param_id);
        let param_name = binding.name.as_str();
        let param_name_lower = param_name.fold_lower();

        if !used_names.contains(&param_name_lower) {
            if let Some(range) = source_map.binding_range(param_id) {
                diagnostics.push(create_diagnostic(param_name, range, code, ctx));
            }
        }
    }

    diagnostics
}

fn collect_used_identifiers(body: &hir::Body) -> FxHashSet<String> {
    let mut used = FxHashSet::default();

    for (_, expr) in body.exprs_iter() {
        if let Expr::Path(name) = expr {
            used.insert(name.as_str().fold_lower());
        }
    }

    used
}

fn is_empty_body(body: &hir::Body) -> bool {
    body.body_stmts().next().is_none()
}

fn create_diagnostic(
    name: &str,
    range: TextRange,
    code: DiagnosticCode,
    ctx: &DiagnosticsContext,
) -> Diagnostic {
    Diagnostic {
        code,
        message: format!("Уберите неиспользуемый параметр \"{}\"", name),
        severity: ctx.severity(code),
        range,
        tags: ctx.tags(code),
        fixes: vec![],
    }
}

#[cfg(test)]
mod tests {
    use crate::test_utils::check_diagnostics_snapshot_for;
    use crate::DiagnosticCode;
    use expect_test::expect;
    #[test]
    fn test_unused_parameter() {
        let code = r#"Процедура ВсеПлохо(А1, Знач Б1 = Ложь)
    ВызовМетода(А1);
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedParameters,
            expect![[r#"
            UnusedParameters @ 1:29..1:31
              message: Уберите неиспользуемый параметр "Б1"
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_unused_parameter_export() {
        let code = r#"Процедура ВсеПлохоИЭкспорт(А2, Знач Б2 = Ложь) Экспорт
    Вызов(А2);
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedParameters,
            expect![[r#"
            UnusedParameters @ 1:37..1:39
              message: Уберите неиспользуемый параметр "Б2"
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_all_parameters_used() {
        let code = r#"Процедура ВсеХорошо(А3, Б3)
    Б3 = А3 + 1;
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedParameters, expect![[r#""#]]);
    }

    #[test]
    fn test_empty_body_no_diagnostic() {
        let code = r#"Процедура Просто(А) Экспорт
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedParameters, expect![[r#""#]]);
    }

    #[test]
    fn test_oncreate_handler_no_diagnostic() {
        let code = r#"Процедура ПриСозданииОбъекта(Отказ)
    Если ЧтоТо Тогда
    КонецЕсли;
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedParameters, expect![[r#""#]]);
    }

    #[test]
    fn test_platform_event_handler_no_diagnostic() {
        let code = r#"Процедура ПриЗаписи(Отказ)
    Если ЧтоТо Тогда
    КонецЕсли;
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedParameters, expect![[r#""#]]);
    }

    fn object_module_of(mdo_type: bsl_metadata::MdoType, name: &str) -> hir::ModuleMetadata {
        let mut metadata = crate::test_utils::make_non_common_module_metadata(
            bsl_metadata::ModuleType::ObjectModule,
        );
        metadata.mdo = Some(std::sync::Arc::new(bsl_metadata::MetadataObject::new(mdo_type, name)));
        metadata
    }

    fn check_object_module_snapshot(
        metadata: hir::ModuleMetadata,
        code: &str,
        expected: expect_test::Expect,
    ) {
        use crate::test_utils::{check_metadata_diagnostic, format_diags};

        let diagnostics = check_metadata_diagnostic(metadata, code, |_meta, ctx| super::check(ctx));
        expected.assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn bsp_report_callbacks_keep_their_parameters() {
        for name in [
            "ОпределитьНастройкиФормы",
            "ПРИСОЗДАНИИНАСЕРВЕРЕ",
            "ПередЗагрузкойНастроекВКомпоновщик",
            "ПередЗагрузкойВариантаНаСервере",
            "ПриЗагрузкеПользовательскихНастроекНаСервере",
            "ПриОпределенииПараметровВыбора",
            "ПриОпределенииИспользуемыхТаблиц",
            "ПослеЗагрузкиНастроекВКомпоновщик",
            "ПриЗагрузкеВариантаНаСервере",
            "ПередЗаполнениемПанелиБыстрыхНастроек",
            "ПослеЗаполненияПанелиБыстрыхНастроек",
            "ПриОпределенииОсновныхПолей",
            "ПередФормированиемОтчета",
        ] {
            let code = format!(
                "Процедура {name}(Форма, КлючВарианта, Настройки) Экспорт\n    Настройки.События.ПриСозданииНаСервере = Истина;\nКонецПроцедуры"
            );
            for owner in [bsl_metadata::MdoType::Report, bsl_metadata::MdoType::ExternalReport] {
                check_object_module_snapshot(
                    object_module_of(owner, "Продажи"),
                    &code,
                    expect![""],
                );
            }
        }
    }

    #[test]
    fn bsp_report_names_do_not_exempt_unrelated_methods() {
        use crate::test_utils::check_metadata_diagnostic;
        use bsl_metadata::{MdoType, ModuleType};

        let report = object_module_of(MdoType::Report, "Продажи");
        let mut manager = report.clone();
        manager.module_type = ModuleType::ManagerModule;
        let catalog = object_module_of(MdoType::Catalog, "Товары");
        let exported =
            "Процедура ПриСозданииНаСервере(Лишний) Экспорт\n    Обновить();\nКонецПроцедуры";
        for (owner, code) in [
            (catalog, exported),
            (manager, exported),
            (report.clone(), "Процедура ПриСозданииНаСервере(Лишний)\n    Обновить();\nКонецПроцедуры"),
            (report.clone(), "Функция ПриСозданииНаСервере(Лишний) Экспорт\n    Возврат 1;\nКонецФункции"),
            (report, "Процедура ПриСозданииНаСервереДоп(Лишний) Экспорт\n    Обновить();\nКонецПроцедуры"),
        ] {
            let diagnostics = check_metadata_diagnostic(owner, code, |_, ctx| super::check(ctx));
            assert_eq!(diagnostics.len(), 1, "{code}");
            assert!(diagnostics[0].message.contains("Лишний"), "{code}");
        }
    }

    #[test]
    fn test_report_compose_result_handler_no_diagnostic() {
        let code = r#"Процедура ПриКомпоновкеРезультата(ДокументРезультат, ДанныеРасшифровки, СтандартнаяОбработка)
    ДокументРезультат.Очистить();
КонецПроцедуры"#;

        check_object_module_snapshot(
            object_module_of(bsl_metadata::MdoType::Report, "ИсторияРеквизитов"),
            code,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_report_compose_result_handler_english_no_diagnostic() {
        let code = r#"Процедура OnComposeResult(ДокументРезультат, ДанныеРасшифровки, СтандартнаяОбработка)
    ДокументРезультат.Очистить();
КонецПроцедуры"#;

        check_object_module_snapshot(
            object_module_of(bsl_metadata::MdoType::Report, "ИсторияРеквизитов"),
            code,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_report_compose_result_handler_external_report_no_diagnostic() {
        let code = r#"Процедура ПриКомпоновкеРезультата(ДокументРезультат, ДанныеРасшифровки, СтандартнаяОбработка)
    ДокументРезультат.Очистить();
КонецПроцедуры"#;

        check_object_module_snapshot(
            object_module_of(bsl_metadata::MdoType::ExternalReport, "ВнешнийОтчет"),
            code,
            expect![[r#""#]],
        );
    }

    #[test]
    fn exchange_plan_event_keeps_its_parameters_in_its_own_module_only() {
        let code = r#"Процедура ПриОтправкеДанныхГлавному(ЭлементДанных, ОтправкаЭлемента)
    Проверить(ЭлементДанных);
КонецПроцедуры"#;

        check_object_module_snapshot(
            object_module_of(bsl_metadata::MdoType::ExchangePlan, "Обмен"),
            code,
            expect![[r#""#]],
        );
        check_object_module_snapshot(
            object_module_of(bsl_metadata::MdoType::Catalog, "Товары"),
            code,
            expect![[r#"
                UnusedParameters @ 1:52..1:68
                  message: Уберите неиспользуемый параметр "ОтправкаЭлемента"
                  severity: Warning"#]],
        );
    }

    #[test]
    fn information_register_data_history_events_keep_parameters_via_register_metadata() {
        use bsl_metadata::{MdoType, ModuleType};

        let register_module = |module_type, mdo_type| {
            let mut metadata = crate::test_utils::make_non_common_module_metadata(module_type);
            metadata.register = Some(std::sync::Arc::new(
                bsl_metadata::Register::builder().name("КурсыВалют").mdo_type(mdo_type).build(),
            ));
            metadata
        };

        let rs_code = r#"Процедура ОбработкаФормированияПоВерсииИсторииДанных(Данные, СтандартнаяОбработка)
    Проверить(Данные);
КонецПроцедуры"#;
        check_object_module_snapshot(
            register_module(ModuleType::RecordSetModule, MdoType::InformationRegister),
            rs_code,
            expect![[r#""#]],
        );
        check_object_module_snapshot(
            register_module(ModuleType::RecordSetModule, MdoType::AccumulationRegister),
            rs_code,
            expect![[r#"
                UnusedParameters @ 1:62..1:82
                  message: Уберите неиспользуемый параметр "СтандартнаяОбработка"
                  severity: Warning"#]],
        );

        let mgr_code = r#"Процедура ОбработкаПослеЗаписиВерсийИсторииДанных(Версии, Отказ)
    Проверить(Версии);
КонецПроцедуры"#;
        check_object_module_snapshot(
            register_module(ModuleType::ManagerModule, MdoType::InformationRegister),
            mgr_code,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_compose_result_name_in_catalog_object_module_is_flagged() {
        let code = r#"Процедура ПриКомпоновкеРезультата(ДокументРезультат, Лишний)
    ДокументРезультат.Очистить();
КонецПроцедуры"#;

        check_object_module_snapshot(
            object_module_of(bsl_metadata::MdoType::Catalog, "Товары"),
            code,
            expect![[r#"
                UnusedParameters @ 1:54..1:60
                  message: Уберите неиспользуемый параметр "Лишний"
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_compose_result_name_outside_object_module_is_flagged() {
        let code = r#"Процедура ПриКомпоновкеРезультата(ДокументРезультат, Лишний)
    ДокументРезультат.Очистить();
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedParameters,
            expect![[r#"
            UnusedParameters @ 1:54..1:60
              message: Уберите неиспользуемый параметр "Лишний"
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_parameter_used_in_field_access() {
        let code = r#"Процедура ВсеХорошо(Объект, Объект2, Объект3)
    Объект.Поле = 1;
    Объект2.Поле.Метод(2);
    Чтото[Объект3];
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedParameters, expect![[r#""#]]);
    }

    #[test]
    fn client_common_module_parameter_used_as_receiver_is_not_unused() {
        use crate::test_utils::check_cfe_at_with_db;
        use test_fixture::CfeFixtureBuilder;

        const MODULE_PATH: &str = "CommonModules/КлиентскийМодуль/Ext/Module.bsl";
        const SOURCE: &str = r#"&НаКлиенте
Процедура ИспользоватьПриемник(Приемник, НеИспользуется)
    Приемник.Выполнить();
КонецПроцедуры
"#;
        let mut builder = CfeFixtureBuilder::new("");
        builder.add_base_module("КлиентскийМодуль", "");
        let fixture = builder.build();
        let diagnostics = check_cfe_at_with_db(
            MODULE_PATH,
            SOURCE,
            fixture,
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                for (_, root) in fixture.config_paths() {
                    let path = root.join("CommonModules/КлиентскийМодуль.xml");
                    let xml = std::fs::read_to_string(&path).unwrap();
                    let updated = xml.replace(
                        "<ClientManagedApplication>false</ClientManagedApplication>",
                        "<ClientManagedApplication>true</ClientManagedApplication>",
                    );
                    assert_ne!(updated, xml, "the module starts client-disabled");
                    std::fs::write(path, updated).unwrap();
                }
            },
            |_db, ctx| super::check(ctx),
        );
        let unused = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::UnusedParameters)
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>();
        assert_eq!(unused, ["Уберите неиспользуемый параметр \"НеИспользуется\""]);
    }

    #[test]
    fn test_detects_unused_parameters_in_fixture() {
        let code = r#"Процедура ВсеПлохо(А1, Знач Б1 = Ложь) // Параметр Б
    ВызовМетода(А1);
КонецПроцедуры

Процедура ВсеПлохоИЭкспорт(А2, Знач Б2 = Ложь) Экспорт
    Вызов(А2);
КонецПроцедуры

Процедура ВсеХорошо(А3, Б3)
    //Если А3 Тогда
    Б3 = А3 + 1;
    //КонецЕсли;
КонецПроцедуры

Процедура Просто(А) Экспорт
КонецПроцедуры

Процедура ПриСозданииОбъекта(Отказ)
    Если ЧтоТо Тогда
    КонецЕсли;
КонецПроцедуры

Процедура ВсеХорошо(Объект, Объект2, Объект3)
    Объект.Поле = 1;
    Объект2.Поле.Метод(2);
    Чтото[Объект3];
КонецПроцедуры

Процедура нпе( , знач "")
    Объект.Поле = 1;
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedParameters,
            expect![[r#"
            UnusedParameters @ 1:29..1:31
              message: Уберите неиспользуемый параметр "Б1"
              severity: Warning
            UnusedParameters @ 5:37..5:39
              message: Уберите неиспользуемый параметр "Б2"
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_form_element_event_handler_no_diagnostic() {
        use std::sync::Arc;

        let code = r#"&НаКлиенте
Процедура СписокПриАктивизацииСтроки(Элемент)
    Если ЧтоТо Тогда
    КонецЕсли;
КонецПроцедуры
"#;

        let form_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20">
    <ChildItems>
        <Table name="Список" id="1">
            <Events>
                <Event name="OnActivateRow">СписокПриАктивизацииСтроки</Event>
            </Events>
        </Table>
    </ChildItems>
</Form>"#;

        let form = bsl_metadata::xml_parser::parse_form_xml(form_xml).unwrap();

        let metadata = hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::FormModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: Some(Arc::new(form)),
            http_service: None,
            web_service: None,
            integration_service: None,
        };

        let diagnostics =
            crate::test_utils::check_metadata_diagnostic(metadata, code, |_metadata, ctx| {
                super::check(ctx)
            });
        let unused: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnusedParameters).collect();

        assert_eq!(unused.len(), 0);
    }

    fn form_module_metadata() -> hir::ModuleMetadata {
        hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::FormModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: None,
            http_service: None,
            web_service: None,
            integration_service: None,
        }
    }

    #[test]
    fn test_set_action_handler_params_no_diagnostic() {
        // `УстановитьДействие` binds the procedure as a platform event handler; its
        // signature is fixed by the platform, so an untouched `Элемент` is not unused.
        let code = r#"&НаСервере
Процедура ПриСозданииНаСервере(Отказ, СтандартнаяОбработка)
    Элементы.Валюта.УстановитьДействие("ПриИзменении", "ВалютаПриИзменении");
КонецПроцедуры

&НаКлиенте
Процедура ВалютаПриИзменении(Элемент)
    Сообщить("х");
КонецПроцедуры
"#;
        let diagnostics = crate::test_utils::check_metadata_diagnostic(
            form_module_metadata(),
            code,
            |_metadata, ctx| super::check(ctx),
        );
        let unused: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::UnusedParameters)
            .map(|d| d.message.clone())
            .collect();
        assert!(
            !unused.iter().any(|m| m.contains("Элемент")),
            "SetAction-bound handler keeps its fixed signature: {unused:?}"
        );
    }

    #[test]
    fn test_name_literal_handler_params_no_diagnostic() {
        // The handler is bound inside a helper module fed a parameter structure; the
        // name literal in this module fixes the signature. A regular method's unused
        // parameter must stay flagged.
        let code = r#"&НаСервере
Процедура ПриСозданииНаСервере(Отказ, СтандартнаяОбработка)
    Параметры = Новый Структура("ИмяСобытия, ИмяПроцедурыОбработчика", "ПриИзменении", "ВесБруттоПриИзменении");
    Помощники.ДобавитьПолеФормы(ЭтаФорма, Параметры);
КонецПроцедуры

&НаКлиенте
Процедура ВесБруттоПриИзменении(Элемент)
    Сообщить("х");
КонецПроцедуры

Процедура Обычная(Лишний)
    Сообщить("х");
КонецПроцедуры
"#;
        let diagnostics = crate::test_utils::check_metadata_diagnostic(
            form_module_metadata(),
            code,
            |_metadata, ctx| super::check(ctx),
        );
        let unused: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::UnusedParameters)
            .map(|d| d.message.clone())
            .collect();
        assert!(
            !unused.iter().any(|m| m.contains("Элемент")),
            "name-literal-bound handler keeps its fixed signature: {unused:?}"
        );
        assert!(
            unused.iter().any(|m| m.contains("Лишний")),
            "an ordinary unused parameter must stay flagged: {unused:?}"
        );
    }

    const ORDINARY_FORM_HANDLERS: &str = r#"
Процедура СуммаПриИзменении(Элемент)
    Сообщить("х");
КонецПроцедуры

Процедура Обычная(Лишний)
    Сообщить("х");
КонецПроцедуры
"#;

    fn ordinary_form_module_metadata(form: bsl_metadata::Form) -> hir::ModuleMetadata {
        let mut metadata = form_module_metadata();
        metadata.form = Some(std::sync::Arc::new(form));
        metadata
    }

    #[test]
    fn ordinary_form_with_unknown_dialog_reports_no_unused_parameters() {
        // The dialog lives in the binary `Ext/Form.bin`; with no usable sidecar the bindings
        // are unknown, so any parameter here may be the platform's. `UnusedLocalMethod`
        // already drops its check in this state.
        let form = bsl_metadata::Form::ordinary_without_dialog("Форма");
        let diagnostics = crate::test_utils::check_metadata_diagnostic(
            ordinary_form_module_metadata(form),
            ORDINARY_FORM_HANDLERS,
            |_metadata, ctx| super::check(ctx),
        );
        let unused: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::UnusedParameters)
            .map(|d| d.message.clone())
            .collect();
        assert!(unused.is_empty(), "unknown dialog must stay silent: {unused:?}");
    }

    #[test]
    fn ordinary_form_with_known_dialog_still_reports_unused_parameters() {
        // The control: with the dialog read, a bound handler keeps its fixed signature and an
        // ordinary method's unused parameter is reported exactly as before.
        let mut form = bsl_metadata::Form::ordinary_without_dialog("Форма");
        form.ordinary_dialog_known = true;
        form.event_handlers.push(bsl_metadata::FormEventHandler {
            event_type: "Привязка".to_string(),
            handler_name: "СуммаПриИзменении".to_string(),
        });
        let diagnostics = crate::test_utils::check_metadata_diagnostic(
            ordinary_form_module_metadata(form),
            ORDINARY_FORM_HANDLERS,
            |_metadata, ctx| super::check(ctx),
        );
        let unused: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::UnusedParameters)
            .map(|d| d.message.clone())
            .collect();
        assert!(
            !unused.iter().any(|m| m.contains("Элемент")),
            "a bound handler keeps its fixed signature: {unused:?}"
        );
        assert!(
            unused.iter().any(|m| m.contains("Лишний")),
            "an ordinary unused parameter must stay flagged: {unused:?}"
        );
    }

    #[test]
    fn test_name_literal_params_flagged_outside_form_module() {
        let code = r#"Процедура Настроить() Экспорт
    Имя = "Обработчик";
КонецПроцедуры

Процедура Обработчик(Параметр)
    Сообщить("х");
КонецПроцедуры
"#;
        let metadata = hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::CommonModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: None,
            http_service: None,
            web_service: None,
            integration_service: None,
        };
        let diagnostics =
            crate::test_utils::check_metadata_diagnostic(metadata, code, |_metadata, ctx| {
                super::check(ctx)
            });
        let unused: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::UnusedParameters)
            .map(|d| d.message.clone())
            .collect();
        assert!(
            unused.iter().any(|m| m.contains("Параметр")),
            "name literals fix signatures only in form modules: {unused:?}"
        );
    }

    #[test]
    fn test_http_service_handler_no_diagnostic() {
        use std::sync::Arc;

        let code = r#"Функция ЗапросPOST(Запрос)
    Возврат Новый HTTPСервисОтвет(200);
КонецФункции
"#;

        let http_service = bsl_metadata::HTTPServiceBuilder::new()
            .name("TestService")
            .root_url("test")
            .add_url_template(
                bsl_metadata::HTTPServiceURLTemplateBuilder::new()
                    .name("Запрос")
                    .template("/query")
                    .add_method(
                        bsl_metadata::HTTPServiceMethodBuilder::new()
                            .name("POST")
                            .http_method("POST")
                            .handler("ЗапросPOST")
                            .build(),
                    )
                    .build(),
            )
            .build();

        let metadata = hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::HTTPServiceModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: None,
            http_service: Some(Arc::new(http_service)),
            web_service: None,
            integration_service: None,
        };

        let diagnostics =
            crate::test_utils::check_metadata_diagnostic(metadata, code, |_metadata, ctx| {
                super::check(ctx)
            });
        let unused: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnusedParameters).collect();

        assert_eq!(unused.len(), 0);
    }

    fn unused_parameters_with(metadata: hir::ModuleMetadata, code: &str) -> Vec<String> {
        crate::test_utils::check_metadata_diagnostic(metadata, code, |_metadata, ctx| {
            super::check(ctx)
        })
        .into_iter()
        .filter(|d| d.code == DiagnosticCode::UnusedParameters)
        .map(|d| d.message)
        .collect()
    }

    #[test]
    fn test_web_service_operation_handler_no_diagnostic() {
        use std::sync::Arc;

        let code = r#"Функция Операция1(Параметр1, Лишний)
    Возврат Параметр1;
КонецФункции

Функция НеОперация(Параметр1, Лишний)
    Возврат Параметр1;
КонецФункции
"#;

        let operation = bsl_metadata::WebServiceOperationBuilder::new()
            .name("Operation1")
            .procedure_name("Операция1")
            .build();
        let web_service = bsl_metadata::WebServiceBuilder::new()
            .name("TestService")
            .add_operation(operation)
            .build();
        let metadata = hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::WebServiceModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: None,
            http_service: None,
            web_service: Some(Arc::new(web_service)),
            integration_service: None,
        };

        // The operation's parameters are dictated by the service's XML contract; the
        // unbound method of the same shape stays flagged.
        assert_eq!(
            unused_parameters_with(metadata, code),
            vec!["Уберите неиспользуемый параметр \"Лишний\"".to_string()]
        );
    }

    #[test]
    fn test_integration_service_receive_handler_no_diagnostic() {
        use std::sync::Arc;

        let code = r#"Процедура ОбработатьСообщение(Сообщение, Отказ)
    Сообщить(Сообщение);
КонецПроцедуры

Процедура НеОбработчик(Сообщение, Отказ)
    Сообщить(Сообщение);
КонецПроцедуры
"#;

        let channel = bsl_metadata::IntegrationServiceChannelBuilder::new()
            .name("input")
            .receive_message_processing("ОбработатьСообщение")
            .build();
        let service = bsl_metadata::IntegrationServiceBuilder::new()
            .name("ОбменСообщениями")
            .add_channel(channel)
            .build();
        let metadata = hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::IntegrationServiceModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: None,
            http_service: None,
            web_service: None,
            integration_service: Some(Arc::new(service)),
        };

        assert_eq!(
            unused_parameters_with(metadata, code),
            vec!["Уберите неиспользуемый параметр \"Отказ\"".to_string()]
        );
    }

    #[test]
    fn test_platform_handler_after_var_def() {
        let code = r#"Перем МояПеременная;

Процедура ПриЗаписи(Отказ)
    Если ЧтоТо Тогда
    КонецЕсли;
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedParameters, expect![[r#""#]]);
    }

    #[test]
    fn test_attachable_method_no_diagnostic() {
        let code = r#"&НаКлиенте
Процедура Подключаемый_ПродолжитьВыполнениеКомандыНаСервере(ПараметрыВыполнения, ДополнительныеПараметры) Экспорт
    ВыполнитьКомандуНаСервере(ПараметрыВыполнения);
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedParameters, expect![[r#""#]]);
    }

    #[test]
    fn test_attachable_method_english_no_diagnostic() {
        let code = r#"&AtClient
Procedure Attachable_ContinueCommandExecutionAtServer(ExecutionParameters, AdditionalParameters) Export
    ExecuteCommandAtServer(ExecutionParameters);
EndProcedure
"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedParameters, expect![[r#""#]]);
    }

    #[test]
    fn test_non_attachable_still_flags_unused() {
        let code = r#"Процедура ОбычнаяПроцедура(Параметр1, Параметр2) Экспорт
    Вызов(Параметр1);
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedParameters,
            expect![[r#"
            UnusedParameters @ 1:39..1:48
              message: Уберите неиспользуемый параметр "Параметр2"
              severity: Warning"#]],
        );
    }

    #[test]
    fn extension_interception_keeps_the_platform_signature() {
        let code = r#"&После("ОбработкаЗаполнения")
Процедура ПослеЗаполнения(ДанныеЗаполнения, СтандартнаяОбработка)
    Вызов(ДанныеЗаполнения);
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedParameters, expect![[r#""#]]);
    }

    #[test]
    fn change_and_validate_interception_keeps_the_original_signature() {
        let code = r#"&ИзменениеИКонтроль("ЗаполнитьТовары")
Процедура Расш1_ЗаполнитьТовары(Параметр, Отказ)
    Вызов(Параметр);
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedParameters, expect![[r#""#]]);
    }

    #[test]
    fn event_subscription_handler_keeps_its_declared_signature() {
        assert_event_subscription_handler_keeps_its_signature("CommonModule.Сервер.Обработчик");
    }

    #[test]
    fn event_subscription_handler_module_name_ignores_cyrillic_case() {
        assert_event_subscription_handler_keeps_its_signature("CommonModule.сервер.Обработчик");
    }

    fn assert_event_subscription_handler_keeps_its_signature(handler: &str) {
        use crate::test_utils::check_cfe_at_with_unreadable;
        use test_fixture::CfeFixtureBuilder;

        let mut builder = CfeFixtureBuilder::new("");
        builder
            .add_extension("Расширение", "")
            .add_extension_module(
                "Расширение",
                "Сервер",
                "Процедура Обработчик(Источник, Отказ, Замещение) Экспорт\n    Если Отказ Тогда\n        Возврат;\n    КонецЕсли;\nКонецПроцедуры",
            );
        let fixture = builder.build();
        let subscriptions = fixture.extensions()[0].root().join("EventSubscriptions");
        std::fs::create_dir_all(&subscriptions).expect("create EventSubscriptions directory");
        std::fs::write(
            subscriptions.join("Подписка.xml"),
            format!(
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
<EventSubscription uuid="aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"><Properties>
<Name>Подписка</Name><Source>Document.Документ1</Source><Event>BeforeWrite</Event>
<Handler>{handler}</Handler>
</Properties></EventSubscription></MetaDataObject>"#
            ),
        )
        .expect("write event subscription fixture");

        let code = "Процедура Обработчик(Источник, Отказ, Замещение) Экспорт\n    Если Отказ Тогда\n        Возврат;\n    КонецЕсли;\nКонецПроцедуры";
        let diagnostics = check_cfe_at_with_unreadable(
            "CommonModules/Сервер/Ext/Module.bsl",
            code,
            fixture,
            &[],
            super::check,
        );
        let unused = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::UnusedParameters)
            .collect::<Vec<_>>();
        assert!(unused.is_empty(), "event subscription signature is fixed by metadata: {unused:?}");
    }

    #[test]
    fn test_notify_description_non_bare_receiver_no_diagnostic() {
        let code = r#"&НаКлиенте
Процедура Вызов()
    Описание = Новый ОписаниеОповещения("Callback", ПолучитьОбъект());
КонецПроцедуры

&НаКлиенте
Процедура Callback(Результат, ДопПараметры) Экспорт
    Вызов(Результат);
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedParameters, expect![[r#""#]]);
    }

    #[test]
    fn function_receiver_keeps_the_callback_signature() {
        let code = r#"Процедура Регистрация()
    Оповещение = Новый ОписаниеОповещения("Обработчик", ВернутьПриёмник());
КонецПроцедуры

Функция ВернутьПриёмник()
    Возврат ЭтотОбъект;
КонецФункции

Процедура Обработчик(Параметр)
    Сообщить("callback");
КонецПроцедуры
"#;

        let diagnostics = crate::test_utils::check_ast_diagnostic(code, |ctx| {
            let candidates = ctx.notify_candidates();
            let candidate = candidates
                .iter()
                .find(|candidate| candidate.callback_name.as_str() == "Обработчик")
                .expect("the registration is a notification candidate");
            // A call result cannot be proven to be a foreign value here, so it must not
            // become a proven-foreign verdict; the local callback keeps its signature.
            assert_eq!(
                candidate.receiver,
                hir::NotifyCandidateReceiver::LocalBinding,
                "{candidate:#?}"
            );
            assert!(candidate.protects_local_method, "{candidate:#?}");
            assert_eq!(
                candidate.signature_protection(),
                hir::NotifySignatureProtection::Protected,
                "{candidate:#?}"
            );
            super::check(ctx)
        });
        assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    }

    #[test]
    fn indeterminate_bare_receiver_keeps_the_callback_signature() {
        let code = r#"Процедура Регистрация()
    Оповещение = Новый ОписаниеОповещения("Обработчик", Приёмник);
КонецПроцедуры

Процедура Обработчик(Параметр)
    Сообщить("callback");
КонецПроцедуры
"#;

        let diagnostics = crate::test_utils::check_ast_diagnostic(code, |ctx| {
            let candidates = ctx.notify_candidates();
            let candidate = candidates
                .iter()
                .find(|candidate| candidate.callback_name.as_str() == "Обработчик")
                .expect("the registration is a notification candidate");
            // This database has no configuration root, so the bare receiver's miss is
            // indeterminate rather than proven foreign.
            assert_eq!(
                candidate.receiver,
                hir::NotifyCandidateReceiver::LocalBinding,
                "{candidate:#?}"
            );
            assert_eq!(
                candidate.signature_protection(),
                hir::NotifySignatureProtection::Protected,
                "{candidate:#?}"
            );
            super::check(ctx)
        });
        assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    }

    #[test]
    fn greek_sigma_handler_name_uses_bsl_identifier_equivalence() {
        let code = r#"Процедура СоздатьОповещение()
    Описание = Новый ОписаниеОповещения("οσ", ЭтотОбъект);
КонецПроцедуры

Процедура ΟΣ(Параметр)
    Сообщить("callback");
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedParameters, expect![[r#""#]]);
    }

    #[test]
    fn uncompiled_notify_protects_only_a_syntactic_self_receiver() {
        let code = r#"&НаКлиенте
Процедура СоздатьОповещения()
#Если МобильныйКлиент Тогда
    Описание = Новый ОписаниеОповещения("SelfHandler", ЭтотОбъект);
    ДругойМодуль = Новый Массив;
    Описание = Новый ОписаниеОповещения("ForeignHandler", ДругойМодуль);
#КонецЕсли
КонецПроцедуры

&НаКлиенте
Процедура SelfHandler(Параметр)
    Сообщить("self");
КонецПроцедуры

&НаКлиенте
Процедура ForeignHandler(ЧужойПараметр)
    Сообщить("foreign");
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedParameters,
            expect![[r#"
                UnusedParameters @ 16:26..16:39
                  message: Уберите неиспользуемый параметр "ЧужойПараметр"
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_notify_description_callback_no_diagnostic() {
        let code = r#"&НаКлиенте
Процедура СоздатьНаОснованииАктУПД()
    ОписаниеОповещения = Новый ОписаниеОповещения("ПослеВыбораОснования", ЭтотОбъект);
    ТекущиеДанные.ПоказатьВыборЭлемента(ОписаниеОповещения, "Выбор");
КонецПроцедуры

&НаКлиенте
Процедура ПослеВыбораОснования(ВыбранныйЭлемент, Параметры) Экспорт
    Если ВыбранныйЭлемент <> Неопределено Тогда
        Вызов(ВыбранныйЭлемент.Значение);
    КонецЕсли;
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedParameters, expect![[r#""#]]);
    }

    #[test]
    fn test_notify_description_english_no_diagnostic() {
        let code = r#"&AtClient
Procedure DoSomething()
    Handler = New NotifyDescription("AfterSelection", ThisObject);
EndProcedure

&AtClient
Procedure AfterSelection(SelectedItem, AdditionalParameters) Export
    If SelectedItem <> Undefined Then
        Call(SelectedItem.Value);
    EndIf;
EndProcedure
"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedParameters, expect![[r#""#]]);
    }

    #[test]
    fn test_notify_description_client_common_module_still_flags() {
        use crate::test_utils::check_cfe_at_with_db;
        use hir::DefDatabase;
        use test_fixture::CfeFixtureBuilder;

        const CALLER: &str = "CommonModules/Caller/Ext/Module.bsl";
        const CALLER_SOURCE: &str = r#"&НаКлиенте
Процедура Вызов()
    Описание = Новый ОписаниеОповещения("Callback", КлиентскийМодуль);
КонецПроцедуры

&НаКлиенте
Процедура Callback(Результат, ДопПараметры) Экспорт
    Вызов(Результат);
КонецПроцедуры
"#;
        let mut builder = CfeFixtureBuilder::new("");
        builder
            .add_base_module("Caller", "")
            .add_base_module("КлиентскийМодуль", "Процедура Callback() Экспорт\nКонецПроцедуры");
        let fixture = builder.build();
        let diagnostics = check_cfe_at_with_db(
            CALLER,
            CALLER_SOURCE,
            fixture,
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                for (_, root) in fixture.config_paths() {
                    for name in ["Caller", "КлиентскийМодуль"] {
                        let path = root.join(format!("CommonModules/{name}.xml"));
                        let xml = std::fs::read_to_string(&path).unwrap();
                        let updated = xml.replace(
                            "<ClientManagedApplication>false</ClientManagedApplication>",
                            "<ClientManagedApplication>true</ClientManagedApplication>",
                        );
                        assert_ne!(updated, xml, "{name} starts client-disabled");
                        std::fs::write(path, updated).unwrap();
                    }
                }
            },
            |db, ctx| {
                let summary = db.module_call_summary(hir::ModuleId::new(ctx.file_id));
                assert!(matches!(
                    &summary.notify_regs[0].target,
                    hir::call_graph::NotifyTarget::Module(name)
                        if name.as_str() == "КлиентскийМодуль"
                ));
                super::check(ctx)
            },
        );
        let unused = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::UnusedParameters)
            .collect::<Vec<_>>();
        assert_eq!(unused.len(), 1, "{diagnostics:#?}");
        assert!(unused[0].message.contains("ДопПараметры"), "{diagnostics:#?}");
    }

    #[test]
    fn current_common_module_notify_receiver_keeps_exported_handler_parameters() {
        use crate::test_utils::check_cfe_at_with_db;
        use hir::DefDatabase;
        use test_fixture::CfeFixtureBuilder;

        const MODULE: &str = "ЭтотОбщийМодуль";
        const CALLER: &str = "CommonModules/ЭтотОбщийМодуль/Ext/Module.bsl";
        const SOURCE: &str = r#"&НаКлиенте
Процедура Вызов()
    Описание = Новый ОписаниеОповещения("H", ЭтотОбщийМодуль);
КонецПроцедуры

&НаКлиенте
Процедура H(Параметр) Экспорт
    Сообщить("callback body");
КонецПроцедуры
"#;
        let mut builder = CfeFixtureBuilder::new("");
        builder.add_base_module(MODULE, "");
        let fixture = builder.build();
        let diagnostics = check_cfe_at_with_db(
            CALLER,
            SOURCE,
            fixture,
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                for (_, root) in fixture.config_paths() {
                    let path = root.join(format!("CommonModules/{MODULE}.xml"));
                    let xml = std::fs::read_to_string(&path).unwrap();
                    let updated = xml.replace(
                        "<ClientManagedApplication>false</ClientManagedApplication>",
                        "<ClientManagedApplication>true</ClientManagedApplication>",
                    );
                    assert_ne!(updated, xml, "{MODULE} starts client-disabled");
                    std::fs::write(path, updated).unwrap();
                }
            },
            |db, ctx| {
                let summary = db.module_call_summary(hir::ModuleId::new(ctx.file_id));
                assert!(summary
                    .methods
                    .iter()
                    .any(|method| { method.name.as_str() == "H" && method.is_export }));
                assert!(matches!(
                    &summary.notify_regs[0].target,
                    hir::call_graph::NotifyTarget::Module(name)
                        if name.eq_ignore_case(&hir::Name::new(MODULE))
                ));
                let candidates = ctx.notify_candidates();
                let candidate = candidates
                    .iter()
                    .find(|candidate| candidate.callback_name.as_str() == "H")
                    .expect("the callback candidate is exposed");
                assert_eq!(candidate.receiver, hir::NotifyCandidateReceiver::ThisObject);
                assert!(candidate.protects_local_method);
                super::check(ctx)
            },
        );
        let unused = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::UnusedParameters)
            .collect::<Vec<_>>();
        assert!(unused.is_empty(), "the current-module callback signature is fixed: {unused:?}");

        const UNREGISTERED_SOURCE: &str = r#"&НаКлиенте
Процедура H(Параметр) Экспорт
    Сообщить("callback body");
КонецПроцедуры
"#;
        let mut builder = CfeFixtureBuilder::new("");
        builder.add_base_module(MODULE, "");
        let fixture = builder.build();
        let diagnostics = check_cfe_at_with_db(
            CALLER,
            UNREGISTERED_SOURCE,
            fixture,
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                for (_, root) in fixture.config_paths() {
                    let path = root.join(format!("CommonModules/{MODULE}.xml"));
                    let xml = std::fs::read_to_string(&path).unwrap();
                    let updated = xml.replace(
                        "<ClientManagedApplication>false</ClientManagedApplication>",
                        "<ClientManagedApplication>true</ClientManagedApplication>",
                    );
                    assert_ne!(updated, xml, "{MODULE} starts client-disabled");
                    std::fs::write(path, updated).unwrap();
                }
            },
            |_, ctx| super::check(ctx),
        );
        let unused = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::UnusedParameters)
            .collect::<Vec<_>>();
        assert_eq!(unused.len(), 1, "the unregistered parameter remains unused: {diagnostics:#?}");
        assert!(unused[0].message.contains("Параметр"), "{diagnostics:#?}");
    }

    #[test]
    fn dynamic_notify_array_protects_exported_object_module_handler_parameters() {
        use crate::test_utils::check_metadata_diagnostic;

        const REGISTERED: &str = r#"Процедура Зарегистрировать()
    Параметры = Новый Массив;
    Параметры.Добавить("H");
    Параметры.Добавить(ЭтотОбъект);
    Описание = Новый("CallbackDescription", Параметры);
КонецПроцедуры

Процедура H(Параметр) Экспорт
    Сообщить("callback body");
КонецПроцедуры
"#;
        let diagnostics = check_metadata_diagnostic(
            object_module_of(bsl_metadata::MdoType::Catalog, "Товары"),
            REGISTERED,
            |_metadata, ctx| {
                assert_eq!(
                    ctx.module_metadata().module_type,
                    bsl_metadata::ModuleType::ObjectModule
                );
                let candidates = ctx.notify_candidates();
                let candidate = candidates
                    .iter()
                    .find(|candidate| candidate.callback_name.as_str() == "H")
                    .expect("the dynamic callback candidate is exposed");
                assert_eq!(candidate.kind, hir::NotifyCandidateKind::DynamicArray);
                super::check(ctx)
            },
        );
        let unused = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::UnusedParameters)
            .collect::<Vec<_>>();
        assert!(
            unused.is_empty(),
            "the registered export has a fixed callback signature: {diagnostics:#?}"
        );

        const UNREGISTERED: &str = r#"Процедура H(Параметр) Экспорт
    Сообщить("callback body");
КонецПроцедуры
"#;
        let diagnostics = check_metadata_diagnostic(
            object_module_of(bsl_metadata::MdoType::Catalog, "Товары"),
            UNREGISTERED,
            |_metadata, ctx| {
                assert_eq!(
                    ctx.module_metadata().module_type,
                    bsl_metadata::ModuleType::ObjectModule
                );
                assert!(ctx.notify_candidates().is_empty());
                super::check(ctx)
            },
        );
        let unused = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::UnusedParameters)
            .collect::<Vec<_>>();
        assert_eq!(
            unused.len(),
            1,
            "the unregistered export parameter is unused: {diagnostics:#?}"
        );
        assert!(unused[0].message.contains("Параметр"), "{diagnostics:#?}");
    }

    #[test]
    fn test_notify_description_missing_module_still_flags() {
        use crate::test_utils::check_cfe_at_with_db;
        use hir::DefDatabase;
        use test_fixture::CfeFixtureBuilder;

        const CALLER: &str = "CommonModules/Caller/Ext/Module.bsl";
        const CALLER_SOURCE: &str = r#"&НаКлиенте
Процедура Вызов()
    Описание = Новый ОписаниеОповещения("Callback", КлиентскийМодуль);
КонецПроцедуры

&НаКлиенте
Процедура Callback(Результат, ДопПараметры) Экспорт
    Вызов(Результат);
КонецПроцедуры
"#;
        let mut builder = CfeFixtureBuilder::new("");
        builder.add_base_module("Caller", "");
        let fixture = builder.build();
        let diagnostics = check_cfe_at_with_db(
            CALLER,
            CALLER_SOURCE,
            fixture,
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                for (_, root) in fixture.config_paths() {
                    let path = root.join("CommonModules/Caller.xml");
                    let xml = std::fs::read_to_string(&path).unwrap();
                    let updated = xml.replace(
                        "<ClientManagedApplication>false</ClientManagedApplication>",
                        "<ClientManagedApplication>true</ClientManagedApplication>",
                    );
                    assert_ne!(updated, xml, "Caller starts client-disabled");
                    std::fs::write(path, updated).unwrap();
                }
            },
            |db, ctx| {
                let summary = db.module_call_summary(hir::ModuleId::new(ctx.file_id));
                assert!(matches!(
                    &summary.notify_regs[0].target,
                    hir::call_graph::NotifyTarget::Unsupported
                ));
                super::check(ctx)
            },
        );
        let unused = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::UnusedParameters)
            .collect::<Vec<_>>();
        assert_eq!(unused.len(), 1, "{diagnostics:#?}");
        assert!(unused[0].message.contains("ДопПараметры"), "{diagnostics:#?}");
    }

    #[test]
    fn test_notify_description_variable_arg_still_flags() {
        let code = r#"&НаКлиенте
Процедура Вызов()
    ИмяМетода = "Callback";
    Описание = Новый ОписаниеОповещения(ИмяМетода, ЭтотОбъект);
КонецПроцедуры

&НаКлиенте
Процедура Callback(Результат, ДопПараметры) Экспорт
    Вызов(Результат);
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedParameters,
            expect![[r#"
            UnusedParameters @ 8:31..8:43
              message: Уберите неиспользуемый параметр "ДопПараметры"
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_notify_description_unknown_parameter_array_does_not_protect_callback() {
        let code = r#"&НаКлиенте
Процедура Вызов()
    Параметры = ПолучитьПараметры();
    Описание = Новый("ОписаниеОповещения", Параметры);
КонецПроцедуры

&НаКлиенте
Процедура ПослеВыбора(Результат, ДопПараметры) Экспорт
    Вызов(Результат);
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedParameters,
            expect![[r#"
            UnusedParameters @ 8:34..8:46
              message: Уберите неиспользуемый параметр "ДопПараметры"
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_notify_description_in_module_level_code() {
        let code = r#"Описание = Новый ОписаниеОповещения("ОбработчикЗавершения", ЭтотОбъект);

&НаКлиенте
Процедура ОбработчикЗавершения(Результат, ДопПараметры) Экспорт
    Вызов(Результат);
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedParameters, expect![[r#""#]]);
    }

    #[test]
    fn test_custom_attachable_prefixes() {
        let code = r#"Процедура Обр_СобытиеФормы(Параметр1, Параметр2) Экспорт
    Вызов(Параметр1);
КонецПроцедуры
"#;

        let mut config = crate::DiagnosticsConfig::default();
        let mut params = serde_json::Map::new();
        params.insert(
            "attachableMethodPrefixes".to_string(),
            serde_json::Value::String("обр_,handler_".to_string()),
        );
        config
            .parameters
            .insert(DiagnosticCode::UnusedParameters, serde_json::Value::Object(params));

        let diagnostics =
            crate::test_utils::check_hir_diagnostic_with_config(code, config, crate::diagnostics);
        let unused: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnusedParameters).collect();

        assert_eq!(unused.len(), 0);
    }

    /// An exported form-module method is called by code the form cannot see (often
    /// an external processor), so its signature is the caller's; the same body in a
    /// non-exported method still reports.
    #[test]
    fn exported_form_module_method_keeps_its_contract_parameters() {
        use crate::test_utils::check_hir_diagnostic_with_fixtures;
        let fixture = r#"//- /Documents/Заказ/Forms/ФормаДокумента/Ext/Form/Module.bsl
Функция ВнешнийОбработчик(Первый, Второй, Третий) Экспорт
    Возврат Ложь;
КонецФункции

Функция ЛокальнаяФункция(Первый, Второй, Третий)
    Возврат Ложь;
КонецФункции

Процедура ПриОткрытии()
    ЛокальнаяФункция(1, 2, 3);
КонецПроцедуры
"#;
        let messages: Vec<String> = check_hir_diagnostic_with_fixtures(fixture)
            .into_iter()
            .filter(|d| d.code == crate::DiagnosticCode::UnusedParameters)
            .map(|d| d.message)
            .collect();
        assert_eq!(messages.len(), 3, "{messages:?}");
    }

    #[test]
    fn mixed_known_and_unknown_callback_branches_keep_the_handler_signature() {
        let code = r#"Процедура Зарегистрировать(Вход)
    А = Вход;
    А.Добавить("H");
    А.Добавить(ЭтотОбъект);
    Если Флаг Тогда
        А = Новый Массив;
        А.Добавить("Другой");
        А.Добавить(ЭтотОбъект);
    КонецЕсли;
    О = Новый("CallbackDescription", А);
КонецПроцедуры

Процедура H(Параметр)
    Сообщить("H");
КонецПроцедуры

Процедура Другой(Параметр)
    Сообщить("Другой");
КонецПроцедуры
"#;
        let diagnostics = crate::test_utils::check_hir_diagnostic_with_config(
            code,
            crate::DiagnosticsConfig::all_enabled(),
            |ctx| {
                let candidates = ctx.notify_candidates();
                assert!(
                    candidates.iter().any(|candidate| {
                        candidate.analysis_incomplete
                            && candidate.signature_protection()
                                == hir::NotifySignatureProtection::Indeterminate
                    }),
                    "a known branch beside an unknown one must stay uncertain: {candidates:#?}"
                );
                super::check(ctx)
            },
        );
        let unused = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::UnusedParameters)
            .collect::<Vec<_>>();
        assert!(
            unused.is_empty(),
            "an uncertain callback array protects every local signature: {unused:#?}"
        );
    }

    #[test]
    fn dozens_of_methods_and_constructors_fit_the_work_budget() {
        let mut code = String::new();
        for index in 0..40 {
            code.push_str(&format!(
                concat!(
                    "Процедура Регистрация{index}()\n",
                    "    Описание{index} = Новый ОписаниеОповещения(\"H{index}\", ЭтотОбъект);\n",
                    "    Параметры{index} = Новый Массив;\n",
                    "    Параметры{index}.Добавить(\"D{index}\");\n",
                    "    Параметры{index}.Добавить(ЭтотОбъект);\n",
                    "    Динамическое{index} = Новый(\"CallbackDescription\", Параметры{index});\n",
                    "КонецПроцедуры\n\n",
                    "Процедура H{index}(Параметр)\n",
                    "КонецПроцедуры\n\n",
                    "Процедура D{index}(Параметр)\n",
                    "КонецПроцедуры\n\n",
                ),
                index = index
            ));
        }

        let (db, file_id) = crate::test_utils::create_test_db(&code);
        let facts = hir::semantic_notify_facts_with_work_limit(
            &db,
            ide_db::base_db::FileIdInput::new(&db, file_id),
            100_000,
        );
        assert!(
            facts.notify_candidates.len() >= 80,
            "every static and dynamic constructor must be classified: {}",
            facts.notify_candidates.len()
        );
        assert!(
            !facts.notify_candidates.iter().any(|candidate| candidate.signature_protection()
                == hir::NotifySignatureProtection::Indeterminate),
            "dozens of methods and constructors must fit the shared budget"
        );

        let diagnostics = crate::test_utils::check_hir_diagnostic(&code);
        let unused = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::UnusedParameters)
            .collect::<Vec<_>>();
        assert!(unused.is_empty(), "every generated callback keeps its signature: {unused:#?}");
    }

    #[test]
    fn every_early_work_budget_stop_is_conservative_and_covers_all_stages() {
        let code = r#"Процедура РегистрацияРезерва()
    Описание = Новый ОписаниеОповещения("Fallback", ЭтотОбъект, Неопределено, Неопределено, Неопределено, Неопределено);
КонецПроцедуры

Процедура РегистрацияСтатическая()
#Если Сервер Тогда
    Описание = Новый ОписаниеОповещения("H", ЭтотОбъект);
#КонецЕсли
КонецПроцедуры

Процедура РегистрацияДинамическая()
    Параметры = Новый Массив;
    Параметры.Добавить("D");
    Параметры.Добавить(ЭтотОбъект);
    О = Новый("CallbackDescription", Параметры);
КонецПроцедуры

Процедура Fallback(Параметр)
КонецПроцедуры

Процедура H(Параметр)
КонецПроцедуры

Процедура D(Параметр)
КонецПроцедуры
"#;
        let (db, file_id) = crate::test_utils::create_test_db(code);
        let mut saw_marker_only = false;
        let mut saw_normalized_partial = false;
        let mut saw_syntax_fallback_partial = false;
        let mut saw_partial_registrations = false;
        let mut first_complete = None;
        for work_limit in 0..2_000 {
            let facts = hir::semantic_notify_facts_with_work_limit(
                &db,
                ide_db::base_db::FileIdInput::new(&db, file_id),
                work_limit,
            );
            let incomplete = facts.notify_candidates.iter().any(|candidate| {
                candidate.signature_protection() == hir::NotifySignatureProtection::Indeterminate
            });
            if !incomplete {
                first_complete = Some((work_limit, facts));
                break;
            }
            assert!(
                !facts.notify_candidates.is_empty(),
                "work_limit={work_limit}: exhaustion must keep a marker"
            );
            assert!(
                facts.summary.notify_candidates.is_empty(),
                "work_limit={work_limit}: raw constructor candidates are not a complete fact"
            );
            assert!(
                !facts.summary.notify_dynamic_signature_analysis_incomplete.is_empty(),
                "work_limit={work_limit}: the summary must carry module-level uncertainty"
            );
            saw_partial_registrations |= !facts.summary.notify_regs.is_empty();
            let real: Vec<_> = facts
                .notify_candidates
                .iter()
                .filter(|candidate| !candidate.analysis_incomplete)
                .collect();
            if real.is_empty() {
                saw_marker_only = true;
            }
            if real.iter().any(|candidate| candidate.registration.is_some()) {
                saw_normalized_partial = true;
            }
            if real.iter().any(|candidate| {
                candidate.registration.is_none() && !candidate.callback_name.as_str().is_empty()
            }) {
                saw_syntax_fallback_partial = true;
            }
        }

        let (work_limit, facts) = first_complete.expect("some budget must finish the projection");
        assert!(work_limit > 0, "the first budget already finished; the test covers nothing");
        assert!(
            saw_marker_only,
            "expected an early stop before any body/constructor is classified"
        );
        assert!(saw_normalized_partial, "expected an early stop inside the normalizer");
        assert!(saw_partial_registrations, "proven registrations must survive a later stop");
        assert!(
            saw_syntax_fallback_partial,
            "expected an early stop inside the syntax fallback pass"
        );
        let names: Vec<_> = facts
            .notify_candidates
            .iter()
            .map(|candidate| candidate.callback_name.as_str())
            .collect();
        for expected in ["Fallback", "H", "D"] {
            assert!(names.contains(&expected), "complete pass lost {expected}: {names:?}");
        }
        assert!(
            !facts.notify_candidates.iter().any(|candidate| candidate.signature_protection()
                == hir::NotifySignatureProtection::Indeterminate),
            "a completed result must not report indeterminate signatures"
        );
    }

    #[test]
    fn foreign_common_module_registration_protects_only_target_exported_procedure() {
        use crate::test_utils::check_cfe_at_with_db;
        use hir::DefDatabase;
        use test_fixture::CfeFixtureBuilder;
        use vfs::FileId;

        const CALLER: &str = "CommonModules/A/Ext/Module.bsl";
        const CALLER_SOURCE: &str = r#"&НаКлиенте
Процедура Зарегистрировать()
    О = Новый ОписаниеОповещения("H", M);
КонецПроцедуры

&НаКлиенте
Процедура H(ПараметрA) Экспорт
    Сообщить("local");
КонецПроцедуры
"#;
        const M_SOURCE: &str = r#"&НаКлиенте
Процедура H(Результат, КонтекстH) Экспорт
    Сообщить(Результат);
КонецПроцедуры

&НаКлиенте
Процедура K(КонтекстK) Экспорт
    Сообщить("other");
КонецПроцедуры
"#;
        const N_SOURCE: &str = r#"&НаКлиенте
Процедура H(Контекст) Экспорт
    Сообщить("third");
КонецПроцедуры
"#;
        let mut builder = CfeFixtureBuilder::new("");
        builder.add_base_module("M", M_SOURCE);
        builder.add_base_module("N", N_SOURCE);
        let fixture = builder.build();
        let diagnostics = check_cfe_at_with_db(
            CALLER,
            CALLER_SOURCE,
            fixture,
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                for (_, root) in fixture.config_paths() {
                    for (index, name) in ["A", "M", "N"].into_iter().enumerate() {
                        let path = root.join(format!("CommonModules/{name}.xml"));
                        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                        std::fs::write(
                            path,
                            format!(
                                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10"><CommonModule uuid="00000000-0000-0000-0000-00000000000{index}"><Properties><Name>{name}</Name><Global>false</Global><ClientManagedApplication>true</ClientManagedApplication><ClientOrdinaryApplication>false</ClientOrdinaryApplication><Server>true</Server><ExternalConnection>false</ExternalConnection><ServerCall>false</ServerCall><Privileged>false</Privileged><ReturnValuesReuse>DontUse</ReturnValuesReuse></Properties></CommonModule></MetaDataObject>"#,
                                index = index + 1
                            ),
                        )
                        .unwrap();
                    }
                }
            },
            |db, ctx| {
                let summary = db.module_call_summary(hir::ModuleId::new(ctx.file_id));
                assert!(
                    summary.notify_regs.iter().any(|reg| matches!(
                        &reg.target,
                        hir::call_graph::NotifyTarget::Module(name) if name.as_str() == "M"
                    )),
                    "the registration must prove its common module target: {:#?}",
                    summary.notify_regs
                );
                let unused = |file_id: FileId, config: &crate::DiagnosticsConfig| {
                    crate::file_diagnostics(db, file_id, config)
                        .into_iter()
                        .filter(|d| d.code == DiagnosticCode::UnusedParameters)
                        .map(|d| d.message)
                        .collect::<Vec<_>>()
                };
                let mut no_fixes = ctx.config.clone();
                no_fixes.quick_fixes = false;
                for config in [ctx.config, &no_fixes] {
                    let caller_unused = unused(FileId(0), config);
                    assert!(
                        caller_unused.iter().any(|m| m.contains("\"ПараметрA\"")),
                        "the registering module's own namesake stays: {caller_unused:?}"
                    );
                    let target_unused = unused(FileId(1), config);
                    assert!(
                        !target_unused.iter().any(|m| m.contains("\"КонтекстH\"")),
                        "the registered exported procedure is protected: {target_unused:?}"
                    );
                    assert!(
                        target_unused.iter().any(|m| m.contains("\"КонтекстK\"")),
                        "another procedure still reports: {target_unused:?}"
                    );
                    let third_unused = unused(FileId(2), config);
                    assert_eq!(
                        third_unused.len(),
                        1,
                        "third module stays reported: {third_unused:?}"
                    );
                }
                Vec::new()
            },
        );
        let _ = diagnostics;
    }

    fn enable_client_common_modules(fixture: &test_fixture::CfeFixture, names: &[&str]) {
        for (_, root) in fixture.config_paths() {
            for name in names {
                let path = root.join(format!("CommonModules/{name}.xml"));
                if !path.is_file() {
                    continue;
                }
                let xml = std::fs::read_to_string(&path).unwrap();
                let updated = xml.replace(
                    "<ClientManagedApplication>false</ClientManagedApplication>",
                    "<ClientManagedApplication>true</ClientManagedApplication>",
                );
                if updated != xml {
                    std::fs::write(path, updated).unwrap();
                }
            }
        }
    }

    #[test]
    fn foreign_common_module_registration_supports_dynamic_and_error_slots() {
        use crate::test_utils::check_cfe_at_with_db;
        use test_fixture::CfeFixtureBuilder;
        use vfs::FileId;

        const CALLER: &str = "CommonModules/A/Ext/Module.bsl";
        const M_SOURCE: &str = r#"Процедура H(КонтекстH) Экспорт
    Сообщить(1);
КонецПроцедуры

Процедура K(КонтекстK) Экспорт
    Сообщить(1);
КонецПроцедуры
"#;
        let cases: Vec<(&str, &str)> = vec![
            (
                "dynamic array in a method",
                r#"&НаКлиенте
Процедура Зарегистрировать()
    Перем Параметры;
    Параметры = Новый Массив;
    Параметры.Добавить("H");
    Параметры.Добавить(M);
    Описание = Новый("CallbackDescription", Параметры);
КонецПроцедуры
"#,
            ),
            (
                "registration in module code",
                r#"Перем ОписаниеМодуля;
ОписаниеМодуля = Новый ОписаниеОповещения("H", M);
"#,
            ),
            (
                "error handler slot only",
                r#"&НаКлиенте
Процедура Зарегистрировать()
    О = Новый ОписаниеОповещения("Other", M, , "H", M);
КонецПроцедуры
"#,
            ),
            (
                "english constructor spelling",
                r#"&AtClient
Procedure RegisterEnglish()
    O = New NotifyDescription("H", M);
EndProcedure
"#,
            ),
            (
                "repeated mixed-case registration",
                r#"&НаКлиенте
Процедура Зарегистрировать()
    О1 = Новый ОписаниеОповещения("H", M);
    О2 = Новый ОписаниеОповещения("h", m);
КонецПроцедуры
"#,
            ),
        ];
        for (name, source) in cases {
            let mut builder = CfeFixtureBuilder::new("");
            builder.add_base_module("A", "").add_base_module("M", M_SOURCE);
            let fixture = builder.build();
            check_cfe_at_with_db(
                CALLER,
                source,
                fixture,
                &[],
                crate::DiagnosticsConfig::all_enabled(),
                |fixture| {
                    enable_client_common_modules(fixture, &["A", "M"]);
                    for (_, root) in fixture.config_paths() {
                        for module in ["A", "M"] {
                            let path = root.join(format!("CommonModules/{module}.xml"));
                            if !path.is_file() {
                                continue;
                            }
                            let xml = std::fs::read_to_string(&path)
                                .unwrap()
                                .replace("<Server>false</Server>", "<Server>true</Server>");
                            std::fs::write(path, xml).unwrap();
                        }
                    }
                },
                |db, ctx| {
                    let target_unused = crate::file_diagnostics(db, FileId(2), ctx.config)
                        .into_iter()
                        .filter(|d| d.code == DiagnosticCode::UnusedParameters)
                        .map(|d| d.message)
                        .collect::<Vec<_>>();
                    assert!(
                        !target_unused.iter().any(|m| m.contains("\"КонтекстH\"")),
                        "{name}: registered procedure must be protected: {target_unused:?}"
                    );
                    assert!(
                        target_unused.iter().any(|m| m.contains("\"КонтекстK\"")),
                        "{name}: unregistered control procedure must still report: {target_unused:?}"
                    );
                    Vec::new()
                },
            );
        }
    }

    #[test]
    fn foreign_common_module_registration_ignores_unproven_receivers_and_non_procedures() {
        use crate::test_utils::check_cfe_at_with_db;
        use test_fixture::CfeFixtureBuilder;
        use vfs::FileId;

        const CALLER: &str = "CommonModules/A/Ext/Module.bsl";
        const CALLER_SOURCE: &str = r#"Перем Глоб;

&НаКлиенте
Процедура Тест(M)
    О = Новый ОписаниеОповещения("H", M);
    О = Новый ОписаниеОповещения("H", "M");
    О = Новый ОписаниеОповещения("H", ОбщийМодуль("M"));
    Имя = "H";
    О = Новый ОписаниеОповещения(Имя, M);
    Глоб = M;
    О = Новый ОписаниеОповещения("H", Глоб);
КонецПроцедуры

&НаКлиенте
Процедура Другая()
    M.H(1);
    О = Новый ОписаниеОповещения("HF", M);
    О = Новый ОписаниеОповещения("HN", M);
КонецПроцедуры
"#;
        const M_SOURCE: &str = r#"Процедура H(Контекст) Экспорт
    Сообщить(1);
КонецПроцедуры

Функция HF(КонтекстF) Экспорт
    Сообщить(1);
КонецФункции

Процедура HN(КонтекстN)
    Сообщить(1);
КонецПроцедуры
"#;
        let mut builder = CfeFixtureBuilder::new("");
        builder.add_base_module("M", M_SOURCE);
        let fixture = builder.build();
        check_cfe_at_with_db(
            CALLER,
            CALLER_SOURCE,
            fixture,
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| enable_client_common_modules(fixture, &["A", "M"]),
            |db, ctx| {
                let target_unused = crate::file_diagnostics(db, FileId(1), ctx.config)
                    .into_iter()
                    .filter(|d| d.code == DiagnosticCode::UnusedParameters)
                    .map(|d| d.message)
                    .collect::<Vec<_>>();
                for name in ["Контекст", "КонтекстF", "КонтекстN"] {
                    assert!(
                        target_unused.iter().any(|m| m.contains(&format!("\"{name}\""))),
                        "{name} must stay reported: {target_unused:?}"
                    );
                }
                Vec::new()
            },
        );
    }

    #[test]
    fn foreign_common_module_registration_respects_environment_and_declaration_branches() {
        use crate::test_utils::check_cfe_at_with_db;
        use test_fixture::CfeFixtureBuilder;
        use vfs::FileId;

        const CALLER: &str = "CommonModules/A/Ext/Module.bsl";
        const SOURCE_UNREACHABLE: &str = r#"&НаКлиенте
Процедура Зарегистрировать()
#Если Сервер И Не Сервер Тогда
    О = Новый ОписаниеОповещения("H", M);
#КонецЕсли
КонецПроцедуры
"#;
        const SOURCE_REACHABLE: &str = r#"&НаКлиенте
Процедура Зарегистрировать()
    О = Новый ОписаниеОповещения("H", M);
КонецПроцедуры
"#;
        const M_BRANCHES: &str = r#"#Если Клиент Тогда
&НаКлиенте
Процедура H(КлиентскийКонтекст) Экспорт
    Сообщить(1);
КонецПроцедуры
#Иначе
&НаСервере
Процедура H(СерверныйКонтекст) Экспорт
    Сообщить(1);
КонецПроцедуры
#КонецЕсли
"#;
        for (source, client_protected, server_reported) in
            [(SOURCE_UNREACHABLE, false, true), (SOURCE_REACHABLE, true, true)]
        {
            let mut builder = CfeFixtureBuilder::new("");
            builder.add_base_module("M", M_BRANCHES);
            let fixture = builder.build();
            check_cfe_at_with_db(
                CALLER,
                source,
                fixture,
                &[],
                crate::DiagnosticsConfig::all_enabled(),
                |fixture| enable_client_common_modules(fixture, &["A", "M"]),
                |db, ctx| {
                    let diagnostics = crate::file_diagnostics(db, FileId(1), ctx.config);
                    let unused: Vec<_> = diagnostics
                        .iter()
                        .filter(|d| d.code == DiagnosticCode::UnusedParameters)
                        .map(|d| d.message.clone())
                        .collect();
                    assert_eq!(
                        unused.iter().any(|m| m.contains("КлиентскийКонтекст")),
                        !client_protected,
                        "source={source}: {unused:?}"
                    );
                    assert_eq!(
                        unused.iter().any(|m| m.contains("СерверныйКонтекст")),
                        server_reported,
                        "source={source}: {unused:?}"
                    );
                    Vec::new()
                },
            );
        }
    }

    #[test]
    fn foreign_common_module_registration_uses_effective_and_weaving_routes() {
        use crate::test_utils::check_cfe_at_with_db;
        use test_fixture::CfeFixtureBuilder;
        use vfs::FileId;

        const CALLER: &str = "CommonModules/A/Ext/Module.bsl";
        const M_SOURCE: &str = r#"Процедура H(Контекст) Экспорт
    Сообщить(1);
КонецПроцедуры
"#;
        const BASE_A: &str = r#"&НаКлиенте
Процедура Проверить()
    Перем П;
    П = Новый Массив;
    О = Новый("CallbackDescription", П);
КонецПроцедуры
"#;
        let copies = |insertion: bool| {
            let insertion = if insertion {
                "#Вставка\n    П.Добавить(\"H\");\n    П.Добавить(M);\n#КонецВставки\n"
            } else {
                ""
            };
            format!(
                "&ИзменениеИКонтроль(\"Проверить\")\n&НаКлиенте\nПроцедура Расш1_Проверить()\n    Перем П;\n    П = Новый Массив;\n{insertion}    О = Новый(\"CallbackDescription\", П);\nКонецПроцедуры\n"
            )
        };
        let cases = vec![
            (
                "inserted registration",
                BASE_A.to_string(),
                "&ИзменениеИКонтроль(\"Проверить\")\n&НаКлиенте\nПроцедура Расш1_Проверить()\n#Вставка\n    О = Новый ОписаниеОповещения(\"H\", M);\n#КонецВставки\nКонецПроцедуры\n".to_string(),
                true,
            ),
            (
                "deleted registration",
                BASE_A.to_string(),
                "&ИзменениеИКонтроль(\"Проверить\")\n&НаКлиенте\nПроцедура Расш1_Проверить()\n#Удаление\n    О = Новый ОписаниеОповещения(\"H\", M);\n#КонецУдаления\n    Значение = 1;\nКонецПроцедуры\n".to_string(),
                false,
            ),
            ("weaving registration", BASE_A.to_string(), "&Вместо(\"Проверить\")\n&НаКлиенте\nПроцедура Расш_Проверить()\n    О = Новый ОписаниеОповещения(\"H\", M);\nКонецПроцедуры\n".to_string(), true),
            ("copied constructor without insertion", BASE_A.to_string(), copies(false), false),
            ("copied constructor with inserted array", BASE_A.to_string(), copies(true), true),
        ];
        for (name, base_a, source, protected) in cases {
            let mut builder = CfeFixtureBuilder::new("");
            builder
                .add_base_module("A", &base_a)
                .add_base_module("M", M_SOURCE)
                .add_extension("Расш", "")
                .add_extension_module("Расш", "A", &source);
            let fixture = builder.build();
            check_cfe_at_with_db(
                CALLER,
                &source,
                fixture,
                &[],
                crate::DiagnosticsConfig::all_enabled(),
                |fixture| enable_client_common_modules(fixture, &["A", "M"]),
                |db, ctx| {
                    let target_unused = crate::file_diagnostics(db, FileId(2), ctx.config)
                        .into_iter()
                        .filter(|d| d.code == DiagnosticCode::UnusedParameters)
                        .map(|d| d.message)
                        .collect::<Vec<_>>();
                    assert_eq!(
                        !target_unused.iter().any(|m| m.contains("\"Контекст\"")),
                        protected,
                        "{name}: {target_unused:?}"
                    );
                    Vec::new()
                },
            );
        }
    }

    #[test]
    fn foreign_registration_projection_is_empty_without_proof_and_keeps_proven_prefix() {
        use crate::test_utils::check_cfe_at_with_db;
        use ide_db::base_db::FileIdInput;
        use test_fixture::CfeFixtureBuilder;

        const CALLER: &str = "CommonModules/A/Ext/Module.bsl";
        let caller_source = {
            let mut source = String::new();
            for index in 0..8 {
                source.push_str(&format!(
                    "&НаКлиенте\nПроцедура Зарегистрировать{index}()\n    О{index} = Новый ОписаниеОповещения(\"H{index}\", M);\nКонецПроцедуры\n\n"
                ));
            }
            source
        };
        let m_source = (0..8)
            .map(|index| {
                format!("Процедура H{index}(Контекст) Экспорт\n    Сообщить(1);\nКонецПроцедуры\n")
            })
            .collect::<String>();
        let mut builder = CfeFixtureBuilder::new("");
        builder.add_base_module("M", &m_source);
        let fixture = builder.build();
        check_cfe_at_with_db(
            CALLER,
            &caller_source,
            fixture,
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| enable_client_common_modules(fixture, &["A", "M"]),
            |db, ctx| {
                let input = FileIdInput::new(db, ctx.file_id);
                let mut saw_marker_only = false;
                let mut saw_proven_prefix = false;
                let mut complete_names = Vec::new();
                for work_limit in 0..4_000 {
                    let facts = hir::semantic_notify_facts_with_work_limit(db, input, work_limit);
                    let incomplete = facts.notify_candidates.iter().any(|candidate| {
                        candidate.signature_protection()
                            == hir::NotifySignatureProtection::Indeterminate
                    });
                    let projected: Vec<String> = facts
                        .notify_candidates
                        .iter()
                        .filter(|candidate| !candidate.analysis_incomplete)
                        .filter_map(|candidate| candidate.foreign_module_registration())
                        .map(|registration| registration.callback_name.as_str().to_string())
                        .collect();
                    assert!(
                        facts
                            .notify_candidates
                            .iter()
                            .filter(|candidate| candidate.analysis_incomplete)
                            .all(|candidate| candidate.foreign_module_registration().is_none()),
                        "a budget marker never projects"
                    );
                    if incomplete {
                        if projected.is_empty() {
                            saw_marker_only = true;
                        } else {
                            assert!(projected.len() <= 8);
                            for (index, name) in projected.iter().enumerate() {
                                assert_eq!(
                                    name,
                                    &format!("H{index}"),
                                    "projected facts are a prefix"
                                );
                            }
                            saw_proven_prefix = true;
                        }
                    } else {
                        complete_names = projected;
                        break;
                    }
                }
                assert!(saw_marker_only, "a stop before classification projects nothing");
                assert!(saw_proven_prefix, "a later stop keeps only already proven registrations");
                for index in 0..8 {
                    assert!(
                        complete_names.contains(&format!("H{index}")),
                        "complete projection lost H{index}: {complete_names:?}"
                    );
                }
                Vec::new()
            },
        );
    }

    #[test]
    fn foreign_common_module_registration_excludes_mobile_not_compiled_and_after_return() {
        use crate::test_utils::check_cfe_at_with_db;
        use hir::call_graph::{
            CallerId, NotifyReceiverSyntax, NotifyReg, NotifyRegistrationEnvironments, NotifyTarget,
        };
        use hir::execution_env::EnvFlags;
        use hir::{
            Name, NotifyCallbackSlot, NotifyCandidate, NotifyCandidateKind, NotifyCandidateReceiver,
        };
        use test_fixture::CfeFixtureBuilder;
        use vfs::FileId;

        const CALLER: &str = "CommonModules/A/Ext/Module.bsl";
        const M_SOURCE: &str = r#"&НаКлиенте
Процедура H(Контекст) Экспорт
    Сообщить(1);
КонецПроцедуры
"#;
        let mobile_only = r#"&НаКлиенте
Процедура Зарегистрировать()
#Если МобильныйКлиент Тогда
    О = Новый ОписаниеОповещения("H", M);
#КонецЕсли
КонецПроцедуры
"#;
        let after_return = r#"&НаКлиенте
Процедура Зарегистрировать()
    Возврат;
    О = Новый ОписаниеОповещения("H", M);
КонецПроцедуры
"#;
        let mobile_plus_live = r#"&НаКлиенте
Процедура Зарегистрировать()
#Если МобильныйКлиент Тогда
    О = Новый ОписаниеОповещения("H", M);
#КонецЕсли
    О2 = Новый ОписаниеОповещения("H", M);
КонецПроцедуры
"#;

        for (label, source, expect_protected) in [
            ("mobile-only NotCompiled", mobile_only, false),
            ("unreachable after Return", after_return, false),
            ("mobile plus live client site", mobile_plus_live, true),
        ] {
            let mut builder = CfeFixtureBuilder::new("");
            builder.add_base_module("A", "").add_base_module("M", M_SOURCE);
            let fixture = builder.build();
            check_cfe_at_with_db(
                CALLER,
                source,
                fixture,
                &[],
                crate::DiagnosticsConfig::all_enabled(),
                |fixture| enable_client_common_modules(fixture, &["A", "M"]),
                |db, ctx| {
                    let target_fid = FileId(2);
                    let protected = ide_db::notify_foreign_protected_methods_query(
                        db,
                        ide_db::base_db::FileIdInput::new(db, target_fid),
                    );
                    let candidates = hir::semantic_notify_candidates_query(
                        db,
                        ide_db::base_db::FileIdInput::new(db, ctx.file_id),
                    );
                    let unused: Vec<_> = crate::file_diagnostics(db, target_fid, ctx.config)
                        .into_iter()
                        .filter(|d| d.code == DiagnosticCode::UnusedParameters)
                        .map(|d| d.message)
                        .collect();
                    assert_eq!(
                        !unused.iter().any(|m| m.contains("\"Контекст\"")),
                        expect_protected,
                        "{label}: unused={unused:?}, protected={protected:?}, candidates={candidates:?}"
                    );
                    if label == "mobile-only NotCompiled" {
                        // Also verify possible-only mask (definite = EMPTY, possible != EMPTY)
                        // vs empty intersection against client-only M.H.
                        let make_candidate = |possible: EnvFlags| NotifyCandidate {
                            caller: CallerId::ModuleCode,
                            constructor: hir::ExprId::from_raw(0.into()),
                            expression: hir::ExprId::from_raw(0.into()),
                            slot: NotifyCallbackSlot::Handler,
                            callback_name: Name::new("H"),
                            receiver_syntax: NotifyReceiverSyntax::BareName,
                            receiver: NotifyCandidateReceiver::ForeignModule(Name::new("M")),
                            kind: NotifyCandidateKind::Static,
                            analysis_incomplete: false,
                            protects_local_method: false,
                            site_reachable: true,
                            registration: Some(NotifyReg {
                                caller: CallerId::ModuleCode,
                                callback_expr: hir::ExprId::from_raw(0.into()),
                                callback_name: Name::new("H"),
                                receiver_syntax: NotifyReceiverSyntax::BareName,
                                target: NotifyTarget::Module(Name::new("M")),
                                environments: NotifyRegistrationEnvironments {
                                    definite: EnvFlags::EMPTY,
                                    possible,
                                },
                                range: syntax::TextRange::empty(syntax::TextSize::new(0)),
                            }),
                        };
                        let matching = make_candidate(EnvFlags::THIN_CLIENT);
                        let matched =
                            hir::notify_foreign_module_methods(db, ctx.file_id, [&matching]);
                        assert_eq!(
                            matched.len(),
                            1,
                            "possible-only client mask must protect client M.H: {matched:?}"
                        );
                        assert_eq!(matched[0].module.file_id, target_fid);

                        let disjoint = make_candidate(EnvFlags::SERVER);
                        let empty =
                            hir::notify_foreign_module_methods(db, ctx.file_id, [&disjoint]);
                        assert!(
                            empty.is_empty(),
                            "disjoint server possible mask must not protect client M.H: {empty:?}"
                        );
                    }
                    Vec::new()
                },
            );
        }
    }

    #[test]
    fn foreign_common_module_registration_respects_extension_priority_and_unreadable_body() {
        use crate::test_utils::check_cfe_at_with_db;
        use test_fixture::CfeFixtureBuilder;
        use vfs::FileId;

        const CALLER: &str = "CommonForms/Форма1/Ext/Form/Module.bsl";
        const CALLER_SOURCE: &str = r#"&НаКлиенте
Процедура Зарегистрировать()
    О = Новый ОписаниеОповещения("H", M);
КонецПроцедуры
"#;
        const HIGHER_EXPORT: &str = r#"&НаКлиенте
Процедура H(ВерхнийКонтекст) Экспорт
    Сообщить(1);
КонецПроцедуры
"#;
        const LOWER_EXPORT: &str = r#"&НаКлиенте
Процедура H(НижнийКонтекст) Экспорт
    Сообщить(1);
КонецПроцедуры
"#;
        const HIGHER_NON_EXPORT: &str = r#"&НаКлиенте
Процедура H(ВерхнийНеЭкспорт)
    Сообщить(1);
КонецПроцедуры
"#;
        const HIGHER_SERVER_ONLY: &str = r#"#Если Сервер Тогда
&НаСервере
Процедура H(СерверныйКонтекст)
    Сообщить(1);
КонецПроцедуры
#КонецЕсли
"#;

        let setup_form_and_modules = |fixture: &test_fixture::CfeFixture| {
            for (_, root) in fixture.config_paths() {
                let form = root.join("CommonForms/Форма1/Ext/Form.xml");
                std::fs::create_dir_all(form.parent().unwrap()).unwrap();
                std::fs::write(
                    form,
                    r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20"><Events/></Form>"#,
                )
                .unwrap();
            }
            enable_client_common_modules(fixture, &["M"]);
        };

        // In CFE resolution for an adopted common module M, the base body (FileId(1)) has
        // higher priority than the extension body (FileId(2)).
        // 1. Higher-priority exported procedure is protected; shadowed lower export stays reported.
        {
            let mut builder = CfeFixtureBuilder::new("");
            builder
                .add_base_module("M", HIGHER_EXPORT)
                .add_extension("Расш", "")
                .add_extension_module("Расш", "M", LOWER_EXPORT);
            check_cfe_at_with_db(
                CALLER,
                CALLER_SOURCE,
                builder.build(),
                &[],
                crate::DiagnosticsConfig::all_enabled(),
                setup_form_and_modules,
                |db, ctx| {
                    let higher_unused: Vec<_> = crate::file_diagnostics(db, FileId(1), ctx.config)
                        .into_iter()
                        .filter(|d| d.code == DiagnosticCode::UnusedParameters)
                        .map(|d| d.message)
                        .collect();
                    let lower_unused: Vec<_> = crate::file_diagnostics(db, FileId(2), ctx.config)
                        .into_iter()
                        .filter(|d| d.code == DiagnosticCode::UnusedParameters)
                        .map(|d| d.message)
                        .collect();
                    assert!(
                        !higher_unused.iter().any(|m| m.contains("ВерхнийКонтекст")),
                        "visible higher-priority export must be protected: {higher_unused:?}"
                    );
                    assert!(
                        lower_unused.iter().any(|m| m.contains("НижнийКонтекст")),
                        "shadowed lower-priority export must stay reported: {lower_unused:?}"
                    );
                    Vec::new()
                },
            );
        }

        // 2. Higher-priority non-export in the same environment blocks the lower-priority export.
        {
            let mut builder = CfeFixtureBuilder::new("");
            builder
                .add_base_module("M", HIGHER_NON_EXPORT)
                .add_extension("Расш", "")
                .add_extension_module("Расш", "M", LOWER_EXPORT);
            check_cfe_at_with_db(
                CALLER,
                CALLER_SOURCE,
                builder.build(),
                &[],
                crate::DiagnosticsConfig::all_enabled(),
                setup_form_and_modules,
                |db, ctx| {
                    let lower_unused: Vec<_> = crate::file_diagnostics(db, FileId(2), ctx.config)
                        .into_iter()
                        .filter(|d| d.code == DiagnosticCode::UnusedParameters)
                        .map(|d| d.message)
                        .collect();
                    assert!(
                        lower_unused.iter().any(|m| m.contains("НижнийКонтекст")),
                        "higher non-export in same env must block lower export: {lower_unused:?}"
                    );
                    Vec::new()
                },
            );
        }

        // 3. Higher declaration absent from the client environment passes through to the lower export.
        {
            let mut builder = CfeFixtureBuilder::new("");
            builder
                .add_base_module("M", HIGHER_SERVER_ONLY)
                .add_extension("Расш", "")
                .add_extension_module("Расш", "M", LOWER_EXPORT);
            check_cfe_at_with_db(
                CALLER,
                CALLER_SOURCE,
                builder.build(),
                &[],
                crate::DiagnosticsConfig::all_enabled(),
                setup_form_and_modules,
                |db, ctx| {
                    let lower_unused: Vec<_> = crate::file_diagnostics(db, FileId(2), ctx.config)
                        .into_iter()
                        .filter(|d| d.code == DiagnosticCode::UnusedParameters)
                        .map(|d| d.message)
                        .collect();
                    assert!(
                        !lower_unused.iter().any(|m| m.contains("НижнийКонтекст")),
                        "higher server-only body must pass through to lower client export: {lower_unused:?}"
                    );
                    Vec::new()
                },
            );
        }

        // 4. Unreadable higher-priority body prevents falling through to the lower export.
        {
            let mut builder = CfeFixtureBuilder::new("");
            builder
                .add_base_module("M", HIGHER_EXPORT)
                .add_extension("Расш", "")
                .add_extension_module("Расш", "M", LOWER_EXPORT);
            check_cfe_at_with_db(
                CALLER,
                CALLER_SOURCE,
                builder.build(),
                &["CommonModules/M/Ext/Module.bsl"],
                crate::DiagnosticsConfig::all_enabled(),
                setup_form_and_modules,
                |db, ctx| {
                    let lower_unused: Vec<_> = crate::file_diagnostics(db, FileId(2), ctx.config)
                        .into_iter()
                        .filter(|d| d.code == DiagnosticCode::UnusedParameters)
                        .map(|d| d.message)
                        .collect();
                    assert!(
                        lower_unused.iter().any(|m| m.contains("НижнийКонтекст")),
                        "unreadable higher-priority body must not fall through: {lower_unused:?}"
                    );
                    Vec::new()
                },
            );
        }

        // 5. Adopted module CAV insertion registering by its own module name protects the base file.
        {
            const BASE_ADOPTED: &str = r#"&НаКлиенте
Процедура Запустить()
КонецПроцедуры

&НаКлиенте
Процедура H(БазовыйКонтекст) Экспорт
    Сообщить(1);
КонецПроцедуры
"#;
            const EXT_CAV: &str = r#"&ИзменениеИКонтроль("Запустить")
&НаКлиенте
Процедура Расш_Запустить()
#Вставка
    О = Новый ОписаниеОповещения("H", M);
#КонецВставки
КонецПроцедуры
"#;
            let mut builder = CfeFixtureBuilder::new("");
            builder
                .add_base_module("M", BASE_ADOPTED)
                .add_extension("Расш", "")
                .add_extension_module("Расш", "M", EXT_CAV);
            check_cfe_at_with_db(
                "CommonModules/M/Ext/Module.bsl",
                EXT_CAV,
                builder.build(),
                &[],
                crate::DiagnosticsConfig::all_enabled(),
                |fixture| enable_client_common_modules(fixture, &["M"]),
                |db, ctx| {
                    let base_unused: Vec<_> = crate::file_diagnostics(db, FileId(1), ctx.config)
                        .into_iter()
                        .filter(|d| d.code == DiagnosticCode::UnusedParameters)
                        .map(|d| d.message)
                        .collect();
                    assert!(
                        !base_unused.iter().any(|m| m.contains("БазовыйКонтекст")),
                        "adopted module CAV insertion by own name must protect base export: {base_unused:?}"
                    );
                    Vec::new()
                },
            );
        }
    }
}
