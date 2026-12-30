use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use hir::docs::{is_single_parameter_legacy_type_only, DocTypeSlot, DocTypeSpan};
use hir::{DocTypeNameResolution, ModItem};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Minor,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 2,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Badpractice],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::DocCommentType;

    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let item_tree = ctx.item_tree();
    let module_data = ctx.module_data();
    let mut diagnostics = Vec::new();

    for method_id in module_data.procedures.iter().chain(module_data.functions.iter()) {
        let Some(structure) = ctx.method_doc_structure(*method_id) else {
            continue;
        };
        let sig_params: &[hir::Param] = match item_tree.item_of(method_id.local_id) {
            Some(ModItem::Function(idx)) => &item_tree.function(*idx).params,
            Some(ModItem::Procedure(idx)) => &item_tree.procedure(*idx).params,
            _ => &[],
        };
        let legacy_single_param =
            sig_params.first().zip(structure.parameters.first()).is_some_and(|(sig, doc)| {
                is_single_parameter_legacy_type_only(
                    sig_params.len(),
                    sig.name.as_str(),
                    structure.parameters.len(),
                    doc.name.as_str(),
                )
            });
        if legacy_single_param {
            let doc = &structure.parameters[0];
            if ctx.resolve_doc_type_name(&doc.name) == DocTypeNameResolution::Unresolved {
                diagnostics.push(Diagnostic {
                    code,
                    message: format!(
                        "Неизвестный тип \"{}\" в документирующем комментарии",
                        doc.name
                    ),
                    severity: ctx.severity(code),
                    range: doc.name_range,
                    tags: ctx.tags(code),
                    fixes: vec![],
                });
            }
            for slot in doc.slots.iter().skip(1) {
                check_slot(ctx, code, slot, &mut diagnostics);
            }
        } else {
            for param in &structure.parameters {
                for slot in &param.slots {
                    check_slot(ctx, code, slot, &mut diagnostics);
                }
            }
        }
        for slot in &structure.return_slots {
            check_slot(ctx, code, slot, &mut diagnostics);
        }
    }

    diagnostics
}

fn check_slot(
    ctx: &DiagnosticsContext,
    code: DiagnosticCode,
    slot: &DocTypeSlot,
    out: &mut Vec<Diagnostic>,
) {
    for ty in &slot.types {
        check_type_span(ctx, code, ty, out);
    }
    if let Some(elem) = &slot.description_element {
        check_type_span(ctx, code, elem, out);
    }
}

fn check_type_span(
    ctx: &DiagnosticsContext,
    code: DiagnosticCode,
    ty: &DocTypeSpan,
    out: &mut Vec<Diagnostic>,
) {
    if !ty.is_hyperlink {
        let res = ctx.resolve_doc_type_name(&ty.bare_name);
        // Multi-word prose placed where a type should be is a missing-type issue
        // (`DocCommentFieldType`), not an unknown type identifier.
        let is_prose_sentence =
            ty.bare_name.chars().any(char::is_whitespace) && res != DocTypeNameResolution::Resolved;
        if !is_prose_sentence && res == DocTypeNameResolution::Unresolved {
            out.push(Diagnostic {
                code,
                message: format!(
                    "Неизвестный тип \"{}\" в документирующем комментарии",
                    ty.bare_name
                ),
                severity: ctx.severity(code),
                range: ty.name_range,
                tags: ctx.tags(code),
                fixes: vec![],
            });
        }
    }

    for elem in &ty.element_types {
        check_type_span(ctx, code, elem, out);
    }
    for field in &ty.fields {
        for slot in &field.slots {
            check_slot(ctx, code, slot, out);
        }
    }
    for entry in &ty.map_entries {
        check_slot(ctx, code, &entry.slot, out);
    }
}

#[cfg(test)]
mod tests {
    use super::check;
    use crate::test_utils::{check_ast_diagnostic_with_config, format_diags};
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;

    fn enabled_config() -> DiagnosticsConfig {
        let mut config = DiagnosticsConfig::default();
        config.enabled.push(DiagnosticCode::DocCommentType);
        config
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"// Параметры:
//  А - НесуществующийТип - описание.
Процедура Тест(А)
КонецПроцедуры"#;
        assert!(
            check_ast_diagnostic_with_config(code, DiagnosticsConfig::default(), check).is_empty()
        );
    }

    #[test]
    fn reports_unknown_parameter_nested_field_collection_and_return_types() {
        let code = r#"// Параметры:
//  А - Строка - ок.
//  Б - НесуществующийТип - опечатка.
//  В - Массив из СпискоЗначений - вложенная опечатка.
//  Г - Структура:
//   * Поле1 - ТаблицаЗначений - ок.
//   * Поле2 - ОпечаткаТипа - ошибка в поле.
//  Д - СправочникСсылка.Номенклатура - без конфига Incomplete (молчит).
//  Е - НесуществующийПрефикс.Объект - неверный префикс.
//
// Возвращаемое значение:
//  НеизвестныйВозврат - ошибка возврата.
Функция Тест(А, Б, В, Г, Д, Е)
    Возврат Неопределено;
КонецФункции"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentType @ 3:9..3:26
              message: Неизвестный тип "НесуществующийТип" в документирующем комментарии
              severity: Information
            DocCommentType @ 4:19..4:33
              message: Неизвестный тип "СпискоЗначений" в документирующем комментарии
              severity: Information
            DocCommentType @ 7:16..7:28
              message: Неизвестный тип "ОпечаткаТипа" в документирующем комментарии
              severity: Information
            DocCommentType @ 9:9..9:37
              message: Неизвестный тип "НесуществующийПрефикс.Объект" в документирующем комментарии
              severity: Information
            DocCommentType @ 12:5..12:23
              message: Неизвестный тип "НеизвестныйВозврат" в документирующем комментарии
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn ignores_free_prose_without_type_section() {
        let code = r#"// Параметры:
//  А - текстовое описание без типа
//  Б - Структура:
//   * Поле - строка описания поля
Процедура Тест(А, Б)
КонецПроцедуры"#;
        assert!(check_ast_diagnostic_with_config(code, enabled_config(), check).is_empty());
    }

    #[test]
    fn validates_metadata_object_types_against_loaded_configuration() {
        let config_xml = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Configuration uuid="00000000-0000-0000-0000-000000000001">
        <Properties><Name>ТестКонфиг</Name></Properties>
        <ChildObjects>
            <Catalog>Номенклатура</Catalog>
            <CommonModule>Проверка</CommonModule>
        </ChildObjects>
    </Configuration>
</MetaDataObject>"#;
        let catalog_xml = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Catalog uuid="00000000-0000-0000-0000-000000000002">
        <Properties><Name>Номенклатура</Name></Properties>
    </Catalog>
</MetaDataObject>"#;
        let module_xml = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <CommonModule uuid="00000000-0000-0000-0000-000000000003">
        <Properties><Name>Проверка</Name></Properties>
    </CommonModule>
</MetaDataObject>"#;
        let checked = "CommonModules/Проверка/Ext/Module.bsl";
        let source = r#"// Параметры:
//  А - СправочникСсылка.Номенклатура - ок.
//  Б - СправочникСсылка.НетТакого - ошибка.
//  В - ВнешняяОбработкаОбъект.Импорт - внешняя обработка (Incomplete).
//  Г - СправочникМенеджерЗначения.Номенклатура - неверный фасет.
//  Д - РегистрНакопленияМенеджерЗаписи.Остатки - неверный фасет регистра.
//  Е - ОтчетСсылка.МойОтчет - неверный фасет отчета.
Процедура Тест(А, Б, В, Г, Д, Е)
КонецПроцедуры
"#;
        let files = [
            ("Configuration.xml", config_xml),
            ("Catalogs/Номенклатура.xml", catalog_xml),
            ("CommonModules/Проверка.xml", module_xml),
            (checked, source),
        ];
        let diags: Vec<_> =
            crate::test_utils::check_config_files_with_unreadable(&files, checked, &[])
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::DocCommentType)
                .collect();
        expect![[r#"
            DocCommentType @ 3:9..3:35
              message: Неизвестный тип "СправочникСсылка.НетТакого" в документирующем комментарии
              severity: Information
            DocCommentType @ 5:9..5:48
              message: Неизвестный тип "СправочникМенеджерЗначения.Номенклатура" в документирующем комментарии
              severity: Information
            DocCommentType @ 6:9..6:48
              message: Неизвестный тип "РегистрНакопленияМенеджерЗаписи.Остатки" в документирующем комментарии
              severity: Information
            DocCommentType @ 7:9..7:29
              message: Неизвестный тип "ОтчетСсылка.МойОтчет" в документирующем комментарии
              severity: Information"#]]
        .assert_eq(&format_diags(source, &diags));
    }

    #[test]
    fn allows_trailing_sentence_dot_and_legacy_single_param_type_only() {
        let code = r#"// Параметры:
//  А - Строка.
//  Б - СправочникСсылка.Номенклатура.
//
// Возвращаемое значение:
//  Булево.
Функция Тест(А, Б)
    Возврат Истина;
КонецФункции

// Параметры:
//  СправочникСсылка.Организации - организация.
Функция Проверить(Организация)
    Возврат Истина;
КонецФункции"#;
        assert!(check_ast_diagnostic_with_config(code, enabled_config(), check).is_empty());

        let legacy_continuation = r#"// Параметры:
//  СправочникСсылка.Организации - ссылка на организацию.
//  - ОшибкаТипа.Объект - другой вариант.
Процедура Тест(Организация)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(legacy_continuation, enabled_config(), check);
        expect![[r#"
            DocCommentType @ 3:7..3:24
              message: Неизвестный тип "ОшибкаТипа.Объект" в документирующем комментарии
              severity: Information"#]]
        .assert_eq(&format_diags(legacy_continuation, &diags));
    }

    #[test]
    fn stays_silent_while_workspace_load_is_incomplete() {
        use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
        use ide_db::RootDatabaseImpl;
        use vfs::{FileId, FileSet, VfsPath};

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("Configuration.xml"),
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10"><Configuration uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>К</Name></Properties><ChildObjects><Catalog>Товары</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
        )
        .unwrap();
        let mod_path = root.join("CommonModules/Тест/Ext/Module.bsl");
        std::fs::create_dir_all(mod_path.parent().unwrap()).unwrap();
        let source = "// Параметры:\n//  Товар - СправочникСсылка.Товары\nПроцедура Проверить(Товар)\nКонецПроцедуры\n";
        std::fs::write(&mod_path, source).unwrap();

        let mut db = RootDatabaseImpl::new();
        let file_id = FileId(0);
        let mut files = FileSet::default();
        files.insert(file_id, VfsPath::new(mod_path.to_string_lossy().into_owned()));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(files));
        db.set_file_source_root(file_id, SourceRootId(0));
        db.set_file_text(file_id, source);
        db.set_all_config_paths(vec![(None, root.to_path_buf())], None);
        db.set_workspace_load_complete(false);

        let diags: Vec<_> =
            crate::file_diagnostics(&db, file_id, &DiagnosticsConfig::all_enabled())
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::DocCommentType)
                .collect();
        assert!(diags.is_empty());
    }
}
