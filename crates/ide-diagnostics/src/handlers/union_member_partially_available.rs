use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use hir::LocalRange;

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

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::UnionMemberPartiallyAvailable;

    if ctx.is_disabled_with_metadata(code) {
        return;
    }

    let source_map = ctx.source_map();
    let locale = ctx.russian_sentence_locale();

    for issue in ctx.union_member_issues() {
        let Some(range) = source_map.expr_range(issue.expr) else {
            continue;
        };
        let missing_labels: Vec<String> =
            issue.missing_arms.iter().map(|&ty| ctx.kernel_type_display(ty, locale)).collect();
        let kind_word = if issue.is_field { "Поле" } else { "Метод" };
        let message = format!(
            "{kind_word} '{}' отсутствует в вариантах типа: {}",
            issue.member_name.as_str(),
            missing_labels.join(", ")
        );
        if let Some(diag) = crate::simple_hir_diagnostic(code, message, range, ctx) {
            acc.push(diag);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{check_config_files, check_file_diagnostics_with_config};
    use crate::{DiagnosticCode, DiagnosticsConfig};

    fn enabled_config() -> DiagnosticsConfig {
        let mut cfg = DiagnosticsConfig::default();
        cfg.enabled.push(DiagnosticCode::UnionMemberPartiallyAvailable);
        cfg
    }

    fn union_diags(code: &str) -> Vec<crate::Diagnostic> {
        check_file_diagnostics_with_config(code, enabled_config())
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UnionMemberPartiallyAvailable)
            .collect()
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"
// Параметры:
//  Значение - Массив, Структура
Процедура Тест(Значение)
    Значение.Свойство("А");
КонецПроцедуры
"#;
        let diags: Vec<_> = check_file_diagnostics_with_config(code, DiagnosticsConfig::default())
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UnionMemberPartiallyAvailable)
            .collect();
        assert!(diags.is_empty());
    }

    #[test]
    fn reports_partial_method_and_skips_common_absent_unknown_and_guarded() {
        let code = r#"
// Параметры:
//  Значение - Массив, Структура
Процедура Тест(Значение)
    // Есть у обоих типов — проходит
    Значение.Очистить();
    // Есть только у Структура — отсутствует у Массив
    Значение.Свойство("А");
    // Нет ни у одного типа — не дублирует UnresolvedMethodCall
    Значение.НесуществующийМетод();
    // Охрана сужает тип до Структура — проходит
    Если ТипЗнч(Значение) = Тип("Структура") Тогда
        Значение.Свойство("А");
    КонецЕсли;
    // Отрицательная охрана исключает Массив — проходит
    Если ТипЗнч(Значение) <> Тип("Массив") Тогда
        Значение.Свойство("А");
    КонецЕсли;
КонецПроцедуры

// Параметры:
//  Открытый - Массив, Произвольный
Процедура СНеизвестным(Открытый)
    Открытый.Добавить(1);
КонецПроцедуры
"#;
        let diags = union_diags(code);
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(diags.len(), 1, "got: {diags:#?}");
            assert!(diags[0].message.contains("Свойство"));
            assert!(diags[0].message.contains("Массив"));
        } else {
            assert!(diags.is_empty(), "versionless corpus keeps platform surface open: {diags:#?}");
        }
    }

    #[test]
    fn reports_partial_common_module_method_via_union_return() {
        let mod_a = r#"
Процедура ТолькоА() Экспорт
КонецПроцедуры

Процедура ОбщийМетод() Экспорт
КонецПроцедуры
"#;
        let mod_b = r#"
Процедура ОбщийМетод() Экспорт
КонецПроцедуры
"#;
        let caller = r#"
Функция ПолучитьМенеджер(Флаг)
    Если Флаг Тогда
        Возврат МодульА;
    Иначе
        Возврат МодульБ;
    КонецЕсли;
КонецФункции

Процедура Тест(Флаг)
    Менеджер = ПолучитьМенеджер(Флаг);
    Менеджер.ТолькоА();
    Менеджер.ОбщийМетод();
КонецПроцедуры
"#;
        let xml_cfg = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.18">
  <Configuration uuid="00000000-0000-0000-0000-000000000001">
    <Properties><Name>Test</Name></Properties>
    <ChildObjects>
      <CommonModule>МодульА</CommonModule>
      <CommonModule>МодульБ</CommonModule>
      <CommonModule>Вызывающий</CommonModule>
    </ChildObjects>
  </Configuration>
</MetaDataObject>"#;
        let mod_xml = |name: &str, uuid: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.18">
  <CommonModule uuid="{uuid}">
    <Properties>
      <Name>{name}</Name>
      <Global>false</Global>
      <ClientManagedApplication>false</ClientManagedApplication>
      <ClientOrdinaryApplication>false</ClientOrdinaryApplication>
      <Server>true</Server>
      <ExternalConnection>false</ExternalConnection>
      <ServerCall>false</ServerCall>
      <Privileged>false</Privileged>
      <ReturnValuesReuse>DontUse</ReturnValuesReuse>
    </Properties>
  </CommonModule>
</MetaDataObject>"#
            )
        };
        let xml_a = mod_xml("МодульА", "00000000-0000-0000-0000-000000000101");
        let xml_b = mod_xml("МодульБ", "00000000-0000-0000-0000-000000000102");
        let xml_c = mod_xml("Вызывающий", "00000000-0000-0000-0000-000000000103");
        let fixtures = [
            ("Configuration.xml", xml_cfg),
            ("CommonModules/МодульА.xml", xml_a.as_str()),
            ("CommonModules/МодульА/Ext/Module.bsl", mod_a),
            ("CommonModules/МодульБ.xml", xml_b.as_str()),
            ("CommonModules/МодульБ/Ext/Module.bsl", mod_b),
            ("CommonModules/Вызывающий.xml", xml_c.as_str()),
            ("CommonModules/Вызывающий/Ext/Module.bsl", caller),
        ];
        let diags: Vec<_> =
            check_config_files(&fixtures, "CommonModules/Вызывающий/Ext/Module.bsl")
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::UnionMemberPartiallyAvailable)
                .collect();
        assert_eq!(diags.len(), 1, "got: {diags:#?}");
        assert!(diags[0].message.contains("ТолькоА"));
        assert!(diags[0].message.contains("МодульБ"));
    }

    #[test]
    fn reports_if_else_local_union_english_method_and_respects_early_return_guard() {
        let code = r#"
Procedure Test(Flag)
    If Flag Then
        Collection = New Array;
    Else
        Collection = New Structure;
    EndIf;
    Collection.Clear();
    Collection.Property("A");
EndProcedure

// Параметры:
//  Значение - Массив, Структура
Процедура СРаннимВозвратом(Значение)
    Если ТипЗнч(Значение) = Тип("Массив") Тогда
        Возврат;
    КонецЕсли;
    Значение.Свойство("А");
КонецПроцедуры
"#;
        let diags = union_diags(code);
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(diags.len(), 1, "got: {diags:#?}");
            assert!(diags[0].message.contains("Property"));
        } else {
            assert!(diags.is_empty(), "versionless corpus keeps platform surface open: {diags:#?}");
        }
    }

    #[test]
    fn silent_on_copied_open_user_result_and_supports_query_arm_and_common_module_export_var() {
        let copied_open = r#"
Функция Выбрать(Флаг, Неведомо)
    Если Флаг Тогда
        Возврат Новый Массив;
    ИначеЕсли Неведомо Тогда
        Возврат Новый Структура;
    Иначе
        Возврат Неведомо;
    КонецЕсли;
КонецФункции

Процедура Тест(Флаг, Неведомо)
    З = Выбрать(Флаг, Неведомо);
    Копия = З;
    Копия.Свойство("А");
КонецПроцедуры
"#;
        assert!(union_diags(copied_open).is_empty(), "copied open user result must stay silent");

        let query_union = r#"
Процедура Тест(Флаг)
    Если Флаг Тогда
        Х = Новый Массив;
    Иначе
        Х = Новый Запрос;
    КонецЕсли;
    Х.Добавить(1);
КонецПроцедуры
"#;
        let query_diags = union_diags(query_union);
        if crate::test_utils::built_in_facts_are_served() {
            assert_eq!(query_diags.len(), 1, "got: {query_diags:#?}");
            assert!(query_diags[0].message.contains("Добавить"));
            assert!(query_diags[0].message.contains("Запрос"));
        } else {
            assert!(query_diags.is_empty());
        }

        // CommonModule with exported variable `Перем Поле Экспорт;`
        let mod_a = "Перем Поле Экспорт;\n";
        let mod_b = "";
        let caller = r#"
Функция Выбрать(Флаг)
    Если Флаг Тогда
        Возврат МодульА;
    Иначе
        Возврат МодульБ;
    КонецЕсли;
КонецФункции

Процедура Тест(Флаг)
    З = Выбрать(Флаг);
    Значение = З.Поле;
КонецПроцедуры
"#;
        let xml_cfg = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.18">
  <Configuration uuid="00000000-0000-0000-0000-000000000001">
    <Properties><Name>Test</Name></Properties>
    <ChildObjects>
      <CommonModule>МодульА</CommonModule>
      <CommonModule>МодульБ</CommonModule>
      <CommonModule>Вызывающий</CommonModule>
    </ChildObjects>
  </Configuration>
</MetaDataObject>"#;
        let mod_xml = |name: &str, uuid: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.18">
  <CommonModule uuid="{uuid}">
    <Properties>
      <Name>{name}</Name>
      <Global>false</Global>
      <ClientManagedApplication>false</ClientManagedApplication>
      <ClientOrdinaryApplication>false</ClientOrdinaryApplication>
      <Server>true</Server>
      <ExternalConnection>false</ExternalConnection>
      <ServerCall>false</ServerCall>
      <Privileged>false</Privileged>
      <ReturnValuesReuse>DontUse</ReturnValuesReuse>
    </Properties>
  </CommonModule>
</MetaDataObject>"#
            )
        };
        let xml_a = mod_xml("МодульА", "00000000-0000-0000-0000-000000000201");
        let xml_b = mod_xml("МодульБ", "00000000-0000-0000-0000-000000000202");
        let xml_c = mod_xml("Вызывающий", "00000000-0000-0000-0000-000000000203");
        let fixtures = [
            ("Configuration.xml", xml_cfg),
            ("CommonModules/МодульА.xml", xml_a.as_str()),
            ("CommonModules/МодульА/Ext/Module.bsl", mod_a),
            ("CommonModules/МодульБ.xml", xml_b.as_str()),
            ("CommonModules/МодульБ/Ext/Module.bsl", mod_b),
            ("CommonModules/Вызывающий.xml", xml_c.as_str()),
            ("CommonModules/Вызывающий/Ext/Module.bsl", caller),
        ];
        let cm_diags: Vec<_> =
            check_config_files(&fixtures, "CommonModules/Вызывающий/Ext/Module.bsl")
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::UnionMemberPartiallyAvailable)
                .collect();
        assert_eq!(cm_diags.len(), 1, "got: {cm_diags:#?}");
        assert!(cm_diags[0].message.contains("Поле"));
        assert!(cm_diags[0].message.contains("МодульБ"));
        assert!(!cm_diags[0].message.contains("МодульА"));
    }

    #[test]
    fn reports_partial_field_on_catalog_ref_union() {
        let xml_cfg = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.18">
  <Configuration uuid="00000000-0000-0000-0000-000000000001">
    <Properties><Name>Test</Name></Properties>
    <ChildObjects>
      <Catalog>Товары</Catalog>
      <Catalog>Контрагенты</Catalog>
      <CommonModule>Тест</CommonModule>
    </ChildObjects>
  </Configuration>
</MetaDataObject>"#;
        let goods_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.18">
  <Catalog uuid="00000000-0000-0000-0000-000000000010">
    <Properties><Name>Товары</Name></Properties>
    <ChildObjects>
      <Attribute uuid="00000000-0000-0000-0000-000000000011">
        <Properties>
          <Name>Артикул</Name>
          <Type><v8:Type xmlns:v8="http://v8.1c.ru/8.1/data/core">xs:string</v8:Type></Type>
        </Properties>
      </Attribute>
    </ChildObjects>
  </Catalog>
</MetaDataObject>"#;
        let partners_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.18">
  <Catalog uuid="00000000-0000-0000-0000-000000000012">
    <Properties><Name>Контрагенты</Name></Properties>
  </Catalog>
</MetaDataObject>"#;
        let mod_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.18">
  <CommonModule uuid="00000000-0000-0000-0000-000000000020">
    <Properties>
      <Name>Тест</Name>
      <Global>false</Global>
      <ClientManagedApplication>false</ClientManagedApplication>
      <ClientOrdinaryApplication>false</ClientOrdinaryApplication>
      <Server>true</Server>
      <ExternalConnection>false</ExternalConnection>
      <ServerCall>false</ServerCall>
      <Privileged>false</Privileged>
      <ReturnValuesReuse>DontUse</ReturnValuesReuse>
    </Properties>
  </CommonModule>
</MetaDataObject>"#;
        let code = r#"
Процедура Проверить(Флаг)
    Если Флаг Тогда
        Ссылка = Справочники.Товары.ПустаяСсылка();
    Иначе
        Ссылка = Справочники.Контрагенты.ПустаяСсылка();
    КонецЕсли;
    // Есть у обоих справочников — проходит
    Имя = Ссылка.Наименование;
    // Есть только у СправочникСсылка.Товары — отсутствует у Контрагенты
    Арт = Ссылка.Артикул;
КонецПроцедуры
"#;
        let fixtures = [
            ("Configuration.xml", xml_cfg),
            ("Catalogs/Товары.xml", goods_xml),
            ("Catalogs/Контрагенты.xml", partners_xml),
            ("CommonModules/Тест.xml", mod_xml),
            ("CommonModules/Тест/Ext/Module.bsl", code),
        ];
        let diags: Vec<_> = check_config_files(&fixtures, "CommonModules/Тест/Ext/Module.bsl")
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UnionMemberPartiallyAvailable)
            .collect();
        assert_eq!(diags.len(), 1, "got: {diags:#?}");
        assert!(diags[0].message.contains("Артикул"));
        assert!(diags[0].message.contains("Контрагенты"));
    }
}
