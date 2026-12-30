use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use hir::LocalRange;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Blocker,
    scope: DiagnosticScope::Bsl,
    modules: &[
        bsl_metadata::ModuleType::FormModule,
        bsl_metadata::ModuleType::ObjectModule,
        bsl_metadata::ModuleType::ManagerModule,
        bsl_metadata::ModuleType::RecordSetModule,
        bsl_metadata::ModuleType::ValueManagerModule,
    ],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Error, MetadataTag::Unpredictable],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::GlobalContextMethodConflict;
    if ctx.is_disabled_with_metadata(code) || !METADATA.modules.contains(&module_type(ctx)) {
        return;
    }

    let Some(range) = ctx.method_name_range() else {
        return;
    };
    let name = ctx.text_of(range);
    let Some(decl) = ctx.decl() else {
        return;
    };

    let message = if conflicts_with_global_function(ctx, &name, &decl.directives) {
        format!("Имя метода формы \"{name}\" конфликтует с глобальной функцией платформы")
    } else if conflicts_with_own_type_method(ctx, &name, decl) {
        format!("Имя \"{name}\" уже занято встроенным методом этого модуля")
    } else {
        return;
    };

    // The 8312 collision is the precise account of this declaration: while that
    // check is enabled it already names the problem, and this report would be a
    // duplicate. Disabling it must not silence this one too — the two toggles
    // are independent (github#170), so ask the config, not the lowering alone.
    if !ctx.is_disabled_with_metadata(DiagnosticCode::GlobalContextMethodCollision8312)
        && ctx.lower().diagnostics.iter().any(|diag| {
            matches!(diag, hir::BodyDiagnostic::GlobalContextMethodCollision8312 { .. })
        })
    {
        return;
    }

    acc.push(Diagnostic {
        code,
        message,
        severity: ctx.severity(code),
        range,
        tags: ctx.tags(code),
        fixes: vec![],
    });
}

fn module_type(ctx: &BodyContext) -> bsl_metadata::ModuleType {
    ctx.module_metadata().module_type
}

fn conflicts_with_global_function(
    ctx: &BodyContext,
    name: &str,
    directives: &[hir::AnnotationKind],
) -> bool {
    if module_type(ctx) != bsl_metadata::ModuleType::FormModule {
        return false;
    }
    let Some(thick_client_only) = hir::platform_facts::global_function_is_thick_client_only(name)
    else {
        return false;
    };

    // In a managed form, an explicit client method is compiled for thin/web
    // clients. A thick-client-only global (such as ПолучитьОбщуюФорму) is not
    // part of that method's context, and the platform accepts the declaration.
    // Keep the server-side check: native 8.3.27 reports the same name as a
    // collision for &НаСервере, while accepting &НаКлиенте in a managed form.
    let client_method_of_managed_form = directives == [hir::AnnotationKind::AtClient]
        && ctx
            .module_metadata()
            .form
            .as_ref()
            .is_some_and(|form| form.form_type() == bsl_metadata::FormType::Managed);
    !(client_method_of_managed_form && thick_client_only)
}

/// The platform type behind the module already has a method of this name in an
/// environment where `decl` is compiled with that type's context.
fn conflicts_with_own_type_method(ctx: &BodyContext, name: &str, decl: &hir::MethodDecl) -> bool {
    let metadata = ctx.module_metadata();
    let target = ctx.target_platform_version();
    hir::platform_facts::conflicts_with_own_type_method(
        &metadata,
        name,
        decl,
        ctx.file_compilation_context(),
        &ctx.env_options(),
        ctx.compatibility_mode(),
        target.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{
        check_metadata_diagnostic_with_config, make_non_common_module_metadata,
    };
    use crate::DiagnosticCode;
    use std::sync::Arc;

    fn conflicts(
        source: &str,
        form_type: Option<bsl_metadata::FormType>,
    ) -> Vec<crate::Diagnostic> {
        conflicts_with(source, form_type, &[])
    }

    /// `disabled` выключает коды в конфиге — так же, как их выключает
    /// пользователь, чтобы проверить независимость тумблеров (github#170).
    fn conflicts_with(
        source: &str,
        form_type: Option<bsl_metadata::FormType>,
        disabled: &[DiagnosticCode],
    ) -> Vec<crate::Diagnostic> {
        let mut metadata = make_non_common_module_metadata(bsl_metadata::ModuleType::FormModule);
        metadata.form = form_type.map(|form_type| {
            Arc::new(bsl_metadata::Form::new(
                "ТестоваяФорма".to_string(),
                form_type,
                uuid::Uuid::nil(),
            ))
        });
        let mut config = crate::DiagnosticsConfig::all_enabled();
        config.disabled.extend_from_slice(disabled);
        check_metadata_diagnostic_with_config(metadata, source, config, |_, ctx| {
            crate::diagnostics(ctx)
                .into_iter()
                .filter(|diag| diag.code == DiagnosticCode::GlobalContextMethodConflict)
                .collect()
        })
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn reports_server_context_collision_and_allows_client_only_global_in_managed_form() {
        let server =
            "&НаСервере\nФункция ПолучитьОбщуюФорму()\n    Возврат Неопределено;\nКонецФункции";
        let client =
            "&НаКлиенте\nФункция ПолучитьОбщуюФорму()\n    Возврат Неопределено;\nКонецФункции";

        assert_eq!(conflicts(server, Some(bsl_metadata::FormType::Managed)).len(), 1);
        assert!(conflicts(client, Some(bsl_metadata::FormType::Managed)).is_empty());
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn preserves_unannotated_ba029_collision() {
        let source =
            "Функция ПредставлениеПериода(Начало, Конец)\n    Возврат Начало;\nКонецФункции";
        assert_eq!(conflicts(source, None).len(), 1);
    }

    /// Выключение `GlobalContextMethodCollision8312` не глушит этот конфликт:
    /// у проверок независимые тумблеры. Пока 8312 включена, её точный отчёт
    /// выигрывает и дубля нет; выключили — конфликт обязан ответить (github#170).
    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn disabling_the_8312_collision_does_not_silence_the_conflict() {
        // `ПроверитьБит` лежит и в списке коллизий 8312, и в глобальных
        // функциях платформы — пересечение, на котором связка и была видна.
        let source = "Функция ПроверитьБит()\n    Возврат Ложь;\nКонецФункции";

        let both = conflicts(source, Some(bsl_metadata::FormType::Managed));
        assert!(both.is_empty(), "with 8312 enabled its precise report wins: {both:#?}");

        let conflict_only = conflicts_with(
            source,
            Some(bsl_metadata::FormType::Managed),
            &[DiagnosticCode::GlobalContextMethodCollision8312],
        );
        assert_eq!(
            conflict_only.len(),
            1,
            "disabling 8312 must not silence the conflict: {conflict_only:#?}"
        );
    }

    fn conflicting_names(metadata: hir::ModuleMetadata, source: &str) -> Vec<String> {
        let config = crate::DiagnosticsConfig::all_enabled();
        check_metadata_diagnostic_with_config(metadata, source, config, |_, ctx| {
            crate::diagnostics(ctx)
                .into_iter()
                .filter(|diag| diag.code == DiagnosticCode::GlobalContextMethodConflict)
                .collect()
        })
        .into_iter()
        .map(|diag| {
            source[usize::from(diag.range.start())..usize::from(diag.range.end())].to_string()
        })
        .collect()
    }

    fn form_of(form_type: bsl_metadata::FormType) -> hir::ModuleMetadata {
        let mut metadata = make_non_common_module_metadata(bsl_metadata::ModuleType::FormModule);
        metadata.form = Some(Arc::new(bsl_metadata::Form::new(
            "ТестоваяФорма".to_string(),
            form_type,
            uuid::Uuid::nil(),
        )));
        metadata
    }

    fn module_of(
        module_type: bsl_metadata::ModuleType,
        mdo_type: bsl_metadata::MdoType,
    ) -> hir::ModuleMetadata {
        let mut metadata = make_non_common_module_metadata(module_type);
        metadata.mdo = Some(Arc::new(bsl_metadata::MetadataObject::new(mdo_type, "Проба")));
        metadata
    }

    /// `Открыть` lives on the client, `РеквизитФормыВЗначение` on the server,
    /// `ПроверитьЗаполнение` on both.
    #[test]
    fn a_managed_form_method_conflicts_where_the_form_context_is_available() {
        let source = |directive: &str| {
            format!(
                "{directive}\nПроцедура оТкРыТь(Команда)\nКонецПроцедуры\n\n\
                 {directive}\nФункция FormAttributeToValue()\n    Возврат 1;\nКонецФункции\n\n\
                 {directive}\nПроцедура ПроверитьЗаполнение()\nКонецПроцедуры\n\n\
                 {directive}\nПроцедура ОткрытьДокумент()\nКонецПроцедуры\n"
            )
        };
        let expected: [(&str, &[&str]); 6] = [
            ("&НаКлиенте", &["оТкРыТь", "ПроверитьЗаполнение"]),
            ("&AtClient", &["оТкРыТь", "ПроверитьЗаполнение"]),
            ("&НаСервере", &["FormAttributeToValue", "ПроверитьЗаполнение"]),
            ("", &["FormAttributeToValue", "ПроверитьЗаполнение"]),
            ("&НаСервереБезКонтекста", &[]),
            ("&НаКлиентеНаСервереБезКонтекста", &[]),
        ];
        for (directive, names) in expected {
            let found =
                conflicting_names(form_of(bsl_metadata::FormType::Managed), &source(directive));
            assert_eq!(found, names, "{directive}");
        }
        let ordinary = form_of(bsl_metadata::FormType::Ordinary);
        assert!(conflicting_names(ordinary, &source("")).is_empty());
    }

    #[test]
    fn a_method_conflicts_with_the_type_its_module_belongs_to() {
        use bsl_metadata::{MdoType, ModuleType};

        let source = "Процедура Записать()\nКонецПроцедуры\n\n\
                      Procedure CreateItem()\nEndProcedure\n\n\
                      Процедура Выгрузить() Экспорт\nКонецПроцедуры\n";
        for (module_type, mdo_type, names) in [
            (ModuleType::ObjectModule, MdoType::Catalog, &["Записать"][..]),
            (ModuleType::ManagerModule, MdoType::Catalog, &["CreateItem"][..]),
            (
                ModuleType::RecordSetModule,
                MdoType::InformationRegister,
                &["Записать", "Выгрузить"][..],
            ),
            (ModuleType::ValueManagerModule, MdoType::Constant, &["Записать"][..]),
            (ModuleType::ObjectModule, MdoType::DataProcessor, &[][..]),
            (ModuleType::CommandModule, MdoType::Catalog, &[][..]),
        ] {
            let found = conflicting_names(module_of(module_type, mdo_type), source);
            assert_eq!(found, names, "{module_type:?} {mdo_type:?}");
        }
    }

    /// Interceptors carry their own names, and a handler is not a platform method.
    #[test]
    fn interceptors_and_event_handlers_are_free_names() {
        let source = "&Вместо(\"Записать\")\nПроцедура Расш_Записать()\nКонецПроцедуры\n\n\
                      Процедура ПередЗаписью(Отказ)\n    Записать();\nКонецПроцедуры\n";
        let object =
            module_of(bsl_metadata::ModuleType::ObjectModule, bsl_metadata::MdoType::Catalog);
        assert!(conflicting_names(object, source).is_empty());
    }

    #[test]
    fn preprocessor_regions_and_client_kinds_narrow_own_type_conflicts() {
        // `НачатьРедактированиеЭлемента` exists only on the mobile client, so `#Если ТонкийКлиент`
        // does not collide.
        let thin_only = "#Если ТонкийКлиент Тогда\n&НаКлиенте\n\
                         Процедура НачатьРедактированиеЭлемента()\nКонецПроцедуры\n#КонецЕсли\n";
        assert!(conflicting_names(form_of(bsl_metadata::FormType::Managed), thin_only).is_empty());

        // `#Если Клиент` with no compilation directive (server default) and `#Если Сервер` with
        // `&НаКлиенте` compile in no overlapping environment.
        let mismatched = "#Если Клиент Тогда\nПроцедура РеквизитФормыВЗначение()\nКонецПроцедуры\n#КонецЕсли\n\n\
                          #Если Сервер Тогда\n&НаКлиенте\nПроцедура Открыть()\nКонецПроцедуры\n#КонецЕсли\n";
        assert!(conflicting_names(form_of(bsl_metadata::FormType::Managed), mismatched).is_empty());

        // Contradictory preprocessor branch in an object module compiles nowhere.
        let dead_object =
            "#Если Сервер И Не Сервер Тогда\nПроцедура Записать()\nКонецПроцедуры\n#КонецЕсли\n";
        let object =
            module_of(bsl_metadata::ModuleType::ObjectModule, bsl_metadata::MdoType::Catalog);
        assert!(conflicting_names(object, dead_object).is_empty());
    }

    #[test]
    fn directive_less_form_interceptors_do_not_assume_server_context() {
        // Without a compilation directive, an extension interceptor inherits the intercepted
        // method's directive and context, so it must not be assumed `&НаСервере`.
        let bare = "&Перед(\"Обработка\")\nПроцедура РеквизитФормыВЗначение()\nКонецПроцедуры\n\n\
                    &Вместо(\"Обработка\")\nПроцедура Открыть()\nКонецПроцедуры\n";
        assert!(conflicting_names(form_of(bsl_metadata::FormType::Managed), bare).is_empty());

        // An explicit compilation directive on the interceptor is checked normally.
        let explicit = "&НаКлиенте\n&Перед(\"Обработка\")\nПроцедура Открыть()\nКонецПроцедуры\n";
        assert_eq!(
            conflicting_names(form_of(bsl_metadata::FormType::Managed), explicit),
            ["Открыть"]
        );
    }

    #[test]
    fn register_modules_populated_via_register_metadata_are_checked() {
        use bsl_metadata::{MdoType, ModuleType};

        let mut rs = make_non_common_module_metadata(ModuleType::RecordSetModule);
        rs.register = Some(Arc::new(
            bsl_metadata::Register::builder()
                .name("КурсыВалют")
                .mdo_type(MdoType::InformationRegister)
                .build(),
        ));
        assert_eq!(conflicting_names(rs, "Процедура Записать()\nКонецПроцедуры\n"), ["Записать"]);

        let mut mgr = make_non_common_module_metadata(ModuleType::ManagerModule);
        mgr.register = Some(Arc::new(
            bsl_metadata::Register::builder()
                .name("КурсыВалют")
                .mdo_type(MdoType::InformationRegister)
                .build(),
        ));
        assert_eq!(
            conflicting_names(mgr, "Функция СрезПоследних()\nВозврат 1;\nКонецФункции\n"),
            ["СрезПоследних"]
        );
    }

    #[test]
    fn target_platform_version_excludes_methods_added_later() {
        const CONFIG_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.18">
    <Configuration uuid="11111111-1111-1111-1111-111111111111">
        <Properties>
            <Name>Тест</Name>
            <ScriptVariant>Russian</ScriptVariant>
        </Properties>
        <ChildObjects>
            <Catalog>Валюты</Catalog>
        </ChildObjects>
    </Configuration>
</MetaDataObject>"#;
        const CATALOG_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.18">
    <Catalog uuid="22222222-2222-2222-2222-222222222222">
        <Properties>
            <Name>Валюты</Name>
        </Properties>
    </Catalog>
</MetaDataObject>"#;

        let source = "Процедура ВыбратьПоСсылкам() Экспорт\nКонецПроцедуры\n";
        let run = |target: Option<&str>, min: Option<&str>| {
            crate::test_utils::check_cfe_at_with_db_setup(
                "Catalogs/Валюты/Ext/ManagerModule.bsl",
                source,
                test_fixture::CfeFixtureBuilder::new(CONFIG_XML).build(),
                &[],
                crate::DiagnosticsConfig::all_enabled(),
                |fixture| {
                    let root = fixture.root();
                    std::fs::create_dir_all(root.join("Catalogs/Валюты/Ext")).unwrap();
                    std::fs::write(root.join("Catalogs/Валюты.xml"), CATALOG_XML).unwrap();
                },
                |db| {
                    db.set_target_platform_version(target.map(Arc::from));
                    db.set_min_platform_version(min.map(Arc::from));
                },
                |db, ctx| {
                    crate::file_diagnostics(db, ctx.file_id, ctx.config)
                        .into_iter()
                        .filter(|diag| diag.code == DiagnosticCode::GlobalContextMethodConflict)
                        .collect()
                },
            )
        };
        assert!(run(Some("8.3.20"), None).is_empty());
        assert_eq!(run(Some("8.3.26"), None).len(), 1);
        // `min_platform_version` is a lower bound, not the target platform, so 8.3.26 still conflicts on default 8.3.27.
        assert_eq!(run(None, Some("8.3.20")).len(), 1);
    }
}
