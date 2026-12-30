use crate::define_metadata;
use crate::metadata::*;
use crate::AnalysisContext;
use crate::{Diagnostic, DiagnosticCode};
use hir::LocalRange;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Vulnerability,
    severity: DiagnosticSeverityLevel::Critical,
    scope: DiagnosticScope::Bsl,
    modules: &[
        bsl_metadata::ModuleType::CommandModule,
        bsl_metadata::ModuleType::ExternalConnectionModule,
        bsl_metadata::ModuleType::FormModule,
        bsl_metadata::ModuleType::ObjectModule,
        bsl_metadata::ModuleType::OrdinaryApplicationModule,
    ],
    minutes_to_fix: 1,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Error, MetadataTag::Standard],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn from_hir(range: LocalRange, ctx: &AnalysisContext) -> Option<Diagnostic<LocalRange>> {
    // An ORDINARY form module is thick-client-only code: it has no server context, and the
    // standard exempts code running on the client. The `&НаКлиенте` exemption in lowering is
    // syntactic, and a compilation directive there does not move a method off the thick
    // client, so even `&НаСервере` code is client code.
    if ctx.is_ordinary_form_module() {
        return None;
    }
    crate::simple_hir_diagnostic(
        DiagnosticCode::ExecuteExternalCode,
        "Запрещено выполнять внешний код на сервере",
        range,
        ctx,
    )
}

#[cfg(test)]
mod tests {
    use crate::test_utils::check_diagnostics_snapshot_for;
    use crate::DiagnosticCode;
    use expect_test::expect;

    fn check(code: &str, expected: expect_test::Expect) {
        check_diagnostics_snapshot_for(code, DiagnosticCode::ExecuteExternalCode, expected);
    }

    #[test]
    fn test_client_only_exemption() {
        let code = r#"&НаКлиенте
Процедура ПрименитьФормулуСкидки(ТекстФормулы)
	Выполнить(ТекстФормулы);
КонецПроцедуры

&НаКлиенте
Функция ЗначениеФормулы(ТекстФормулы)
	Возврат Вычислить(ТекстФормулы);
КонецФункции
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn test_server_annotation() {
        let code = r#"&НаСервере
Процедура ПрименитьФормулуСкидки(ТекстФормулы)
	Выполнить(ТекстФормулы);
КонецПроцедуры
"#;
        check(
            code,
            expect![[r#"
            ExecuteExternalCode @ 3:2..3:26
              message: Запрещено выполнять внешний код на сервере
              severity: Critical"#]],
        );
    }

    #[test]
    fn test_execute_on_server_without_context() {
        let code = r#"&НаСервереБезКонтекста
Процедура ПересчитатьПоФормуле(ТекстФормулы)
	Выполнить(ТекстФормулы);
КонецПроцедуры
"#;
        check(
            code,
            expect![[r#"
            ExecuteExternalCode @ 3:2..3:26
              message: Запрещено выполнять внешний код на сервере
              severity: Critical"#]],
        );
    }

    #[test]
    fn test_eval_on_client_server_without_context() {
        let code = r#"&НаКлиентеНаСервереБезКонтекста
Функция ЗначениеФормулы(ТекстФормулы)
	Возврат Вычислить(ТекстФормулы);
КонецФункции
"#;
        check(
            code,
            expect![[r#"
            ExecuteExternalCode @ 3:10..3:33
              message: Запрещено выполнять внешний код на сервере
              severity: Critical"#]],
        );
    }

    #[test]
    fn test_client_at_server_annotation() {
        let code = r#"&НаКлиентеНаСервере
Функция ЗначениеФормулы(ТекстФормулы)
	Возврат Вычислить(ТекстФормулы);
КонецФункции
"#;
        check(
            code,
            expect![[r#"
            ExecuteExternalCode @ 3:10..3:33
              message: Запрещено выполнять внешний код на сервере
              severity: Critical"#]],
        );
    }

    #[test]
    fn test_methods_without_annotations() {
        let code = r#"Процедура ПрименитьФормулуСкидки(ТекстФормулы)
	Выполнить(ТекстФормулы);
КонецПроцедуры

Функция ЗначениеФормулы(ТекстФормулы)
	Возврат Вычислить(ТекстФормулы);
КонецФункции
"#;
        check(
            code,
            expect![[r#"
            ExecuteExternalCode @ 2:2..2:26
              message: Запрещено выполнять внешний код на сервере
              severity: Critical
            ExecuteExternalCode @ 6:10..6:33
              message: Запрещено выполнять внешний код на сервере
              severity: Critical"#]],
        );
    }

    #[test]
    fn test_qualified_and_similar_names_ignored() {
        let code = r#"&НаСервере
Функция ЗначениеФормулы(Калькулятор, ТекстФормулы)
	Промежуточное = Калькулятор.Вычислить(ТекстФормулы);
	Калькулятор.Выполнить();
	Возврат ВычислитьОкругленно(Промежуточное);
КонецФункции
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn an_extension_annotation_does_not_move_a_client_method_to_the_server() {
        let method = |annotations: &str| {
            format!(
                "{annotations}\nПроцедура Расш_Открыть(Формула)\n\tВыполнить(Формула);\n\tА = Вычислить(Формула);\nКонецПроцедуры\n"
            )
        };
        let reported = |annotations: &str| {
            crate::test_utils::check_diagnostics_for(
                &method(annotations),
                DiagnosticCode::ExecuteExternalCode,
            )
            .len()
        };
        for silent in
            ["&НаКлиенте", "&НаКлиенте\n&После(\"Открыть\")", "&Вместо(\"Открыть\")\n&НаКлиенте"]
        {
            assert_eq!(reported(silent), 0, "{silent}");
        }
        for checked in [
            "&После(\"Открыть\")",
            "&НаСервере\n&После(\"Открыть\")",
            "&НаКлиентеНаСервере",
            "#Если Клиент Тогда\n&НаКлиенте\n&После(\"ОткрытьНаКлиенте\")\n#Иначе\n&НаСервере\n&После(\"ОткрытьНаСервере\")\n#КонецЕсли",
        ] {
            assert_eq!(reported(checked), 2, "{checked}");
        }

        let wrapped_whole = format!(
            "#Если Клиент Тогда\n{}\n#КонецЕсли\n",
            method("&НаКлиенте\n&После(\"Открыть\")")
        );
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                &wrapped_whole,
                DiagnosticCode::ExecuteExternalCode
            )
            .len(),
            0
        );

        let torn_full_header = r#"
#Если Клиент Тогда
&НаКлиенте
&После("ОткрытьНаКлиенте")
Процедура Расш_Открыть(Формула)
#Иначе
&НаСервере
&После("ОткрытьНаСервере")
Процедура Расш_Открыть(Формула)
#КонецЕсли
	Выполнить(Формула);
	А = Вычислить(Формула);
КонецПроцедуры
"#;
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                torn_full_header,
                DiagnosticCode::ExecuteExternalCode
            )
            .len(),
            2
        );

        let torn_client_prefix_and_shared_tail = r#"
#Если Клиент Тогда
&НаКлиенте
Процедура П(Текст)
	Выполнить(Текст);
#Иначе
&НаСервере
Процедура П(Текст)
#КонецЕсли
	А = Вычислить(Текст);
КонецПроцедуры
"#;
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                torn_client_prefix_and_shared_tail,
                DiagnosticCode::ExecuteExternalCode
            )
            .len(),
            1
        );

        let torn_client_call_with_shared_semicolon = r#"
#Если Клиент Тогда
&НаКлиенте
Процедура П(Текст)
	Выполнить(Текст)
#Иначе
&НаСервере
Процедура П(Текст)
	Сообщить(Текст)
#КонецЕсли
	;
КонецПроцедуры
"#;
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                torn_client_call_with_shared_semicolon,
                DiagnosticCode::ExecuteExternalCode
            )
            .len(),
            0
        );

        let torn_in_body = r#"
&НаКлиенте
&После("Открыть")
Процедура Расш_Открыть(Формула)
	Если Ложь
		#Если ВебКлиент Тогда
		Или Истина
		#КонецЕсли
	Тогда
		Выполнить(Формула);
	КонецЕсли;
КонецПроцедуры
"#;
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                torn_in_body,
                DiagnosticCode::ExecuteExternalCode
            )
            .len(),
            0
        );
    }
}
