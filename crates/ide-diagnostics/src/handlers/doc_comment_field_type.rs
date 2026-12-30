use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use hir::docs::{
    is_single_parameter_legacy_type_only, DocTypeSlot, DocTypeSpan, UntypedDocEntryKind,
};
use hir::{DocTypeNameResolution, ModItem, VariableId};
use rustc_hash::FxHashSet;
use stdx::case::CaseExt;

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
    parameters: &[
        RuleParameter::boolean("checkReturnSection"),
        RuleParameter::boolean("checkAnnotationInModuleDescription"),
    ],
};

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::DocCommentFieldType;

    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let check_return = ctx.config.get_bool(code, "checkReturnSection").unwrap_or(true);
    let check_module_vars =
        ctx.config.get_bool(code, "checkAnnotationInModuleDescription").unwrap_or(false);

    let item_tree = ctx.item_tree();
    let module_data = ctx.module_data();
    let mut diagnostics = Vec::new();

    for method_id in module_data.procedures.iter().chain(module_data.functions.iter()) {
        let Some(structure) = ctx.method_doc_structure(*method_id) else {
            continue;
        };

        let (is_function, name_range, sig_param_slice) = match item_tree.item_of(method_id.local_id)
        {
            Some(ModItem::Function(idx)) => {
                let func = item_tree.function(*idx);
                (true, func.name_range, &func.params[..])
            }
            Some(ModItem::Procedure(idx)) => {
                let proc = item_tree.procedure(*idx);
                (false, proc.name_range, &proc.params[..])
            }
            _ => continue,
        };
        let sig_params: FxHashSet<_> =
            sig_param_slice.iter().map(|p| p.name.as_str().fold_lower()).collect();
        let legacy_single_param =
            sig_param_slice.first().zip(structure.parameters.first()).is_some_and(|(sig, doc)| {
                is_single_parameter_legacy_type_only(
                    sig_param_slice.len(),
                    sig.name.as_str(),
                    structure.parameters.len(),
                    doc.name.as_str(),
                )
            });

        for entry in &structure.untyped_entries {
            match entry.kind {
                UntypedDocEntryKind::Field => {
                    diagnostics.push(Diagnostic {
                        code,
                        message: format!(
                            "Укажите тип поля \"{}\" в документирующем комментарии",
                            entry.name
                        ),
                        severity: ctx.severity(code),
                        range: entry.name_range,
                        tags: ctx.tags(code),
                        fixes: vec![],
                    });
                }
                UntypedDocEntryKind::MapValue => {
                    diagnostics.push(Diagnostic {
                        code,
                        message: format!(
                            "Укажите тип значения ключа \"{}\" в документирующем комментарии",
                            entry.name
                        ),
                        severity: ctx.severity(code),
                        range: entry.name_range,
                        tags: ctx.tags(code),
                        fixes: vec![],
                    });
                }
                UntypedDocEntryKind::Parameter => {
                    if entry.has_trailing_dash || sig_params.contains(&entry.name.fold_lower()) {
                        diagnostics.push(Diagnostic {
                            code,
                            message: format!(
                                "Укажите тип параметра \"{}\" в документирующем комментарии",
                                entry.name
                            ),
                            severity: ctx.severity(code),
                            range: entry.name_range,
                            tags: ctx.tags(code),
                            fixes: vec![],
                        });
                    }
                }
            }
        }

        if !legacy_single_param {
            for param in &structure.parameters {
                if param.slots.iter().all(|slot| slot_lacks_type(ctx, slot)) {
                    diagnostics.push(Diagnostic {
                        code,
                        message: format!(
                            "Укажите тип параметра \"{}\" в документирующем комментарии",
                            param.name
                        ),
                        severity: ctx.severity(code),
                        range: param.name_range,
                        tags: ctx.tags(code),
                        fixes: vec![],
                    });
                }
                for slot in &param.slots {
                    check_nested_slots(ctx, code, slot, &mut diagnostics);
                }
            }
        }

        if check_return && is_function && structure.has_returns_section {
            if structure.return_slots.is_empty() {
                let range = structure.returns_header_ranges.first().copied().unwrap_or(name_range);
                diagnostics.push(Diagnostic {
                    code,
                    message: "Укажите тип возвращаемого значения в документирующем комментарии"
                        .to_string(),
                    severity: ctx.severity(code),
                    range,
                    tags: ctx.tags(code),
                    fixes: vec![],
                });
            } else if structure.return_slots.iter().all(|slot| slot_lacks_type(ctx, slot)) {
                let range = structure
                    .return_slots
                    .first()
                    .and_then(|s| s.types.first())
                    .map(|t| t.name_range)
                    .or_else(|| structure.returns_header_ranges.first().copied())
                    .unwrap_or(name_range);
                diagnostics.push(Diagnostic {
                    code,
                    message: "Укажите тип возвращаемого значения в документирующем комментарии"
                        .to_string(),
                    severity: ctx.severity(code),
                    range,
                    tags: ctx.tags(code),
                    fixes: vec![],
                });
            }
        }

        for slot in &structure.return_slots {
            check_nested_slots(ctx, code, slot, &mut diagnostics);
        }
    }

    if check_module_vars {
        let module_id = hir::ModuleId::new(ctx.file_id);
        let interface = ctx.module_interface();
        for (idx, item) in item_tree.top_level_items().iter().enumerate() {
            let ModItem::Variable(var_idx) = item else {
                continue;
            };
            let var = item_tree.variable(*var_idx);
            let variable_id = VariableId { module: module_id, local_id: idx as u32 };
            let Some(vdocs) =
                interface.find_variable_by_id(variable_id).and_then(|v| v.docs.as_deref())
            else {
                continue;
            };
            if vdocs.purpose.is_none() && vdocs.link.is_none() {
                continue;
            }
            let first_line = vdocs
                .purpose
                .as_deref()
                .and_then(|text| text.lines().map(str::trim).find(|l| !l.is_empty()))
                .or_else(|| vdocs.raw.iter().map(|s| s.trim()).find(|l| !l.is_empty()));
            let Some(line) = first_line else {
                continue;
            };
            let declares_type = hir::doc_variable_line_declares_type(
                line,
                &|ty| ctx.resolve_doc_type_name(ty),
                &|target| ctx.reference_names_a_value(target),
            );
            if !declares_type {
                diagnostics.push(Diagnostic {
                    code,
                    message: format!(
                        "Укажите тип переменной \"{}\" в документирующем комментарии",
                        var.name
                    ),
                    severity: ctx.severity(code),
                    range: var.name_range,
                    tags: ctx.tags(code),
                    fixes: vec![],
                });
            }
        }
    }

    diagnostics
}

fn check_nested_slots(
    ctx: &DiagnosticsContext,
    code: DiagnosticCode,
    slot: &DocTypeSlot,
    out: &mut Vec<Diagnostic>,
) {
    for ty in &slot.types {
        for field in &ty.fields {
            if field.slots.iter().all(|s| slot_lacks_type(ctx, s)) {
                out.push(Diagnostic {
                    code,
                    message: format!(
                        "Укажите тип поля \"{}\" в документирующем комментарии",
                        field.name
                    ),
                    severity: ctx.severity(code),
                    range: field.name_range,
                    tags: ctx.tags(code),
                    fixes: vec![],
                });
            }
            for s in &field.slots {
                check_nested_slots(ctx, code, s, out);
            }
        }
        for entry in &ty.map_entries {
            if slot_lacks_type(ctx, &entry.slot) {
                let range =
                    entry.slot.types.first().map(|t| t.name_range).unwrap_or(entry.key_range);
                out.push(Diagnostic {
                    code,
                    message: format!(
                        "Укажите тип значения ключа \"{}\" в документирующем комментарии",
                        entry.key
                    ),
                    severity: ctx.severity(code),
                    range,
                    tags: ctx.tags(code),
                    fixes: vec![],
                });
            }
            check_nested_slots(ctx, code, &entry.slot, out);
        }
    }
}

fn slot_lacks_type(ctx: &DiagnosticsContext, slot: &DocTypeSlot) -> bool {
    if slot.types.is_empty() {
        return true;
    }
    if slot.description_element.as_ref().is_some_and(|e| type_span_lacks_type(ctx, e)) {
        return true;
    }
    slot.types.iter().all(|ty| type_span_lacks_type(ctx, ty))
}

fn type_span_lacks_type(ctx: &DiagnosticsContext, ty: &DocTypeSpan) -> bool {
    if ty.is_hyperlink {
        return false;
    }
    if ty.has_element_type {
        return !ty.element_types.is_empty()
            && ty.element_types.iter().all(|elem| type_span_lacks_type(ctx, elem));
    }
    ty.bare_name.chars().any(char::is_whitespace)
        && ctx.resolve_doc_type_name(&ty.bare_name) != DocTypeNameResolution::Resolved
}

#[cfg(test)]
mod tests {
    use super::check;
    use crate::test_utils::{check_ast_diagnostic_with_config, format_diags};
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;

    fn enabled_config() -> DiagnosticsConfig {
        let mut config = DiagnosticsConfig::default();
        config.enabled.push(DiagnosticCode::DocCommentFieldType);
        config
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"// Параметры:
//  А - текстовое описание без типа
Процедура Тест(А)
КонецПроцедуры"#;
        assert!(
            check_ast_diagnostic_with_config(code, DiagnosticsConfig::default(), check).is_empty()
        );
    }

    #[test]
    fn reports_missing_types_for_parameters_fields_and_return_sections() {
        let code = r#"// Параметры:
//  А - Строка - ок.
//  Б - текстовое описание без типа
//  В
//  Г - Структура:
//   * ПолеОк - Число - ок.
//   * ПолеБезТипа
//   * ПолеСПрозой - просто текст без типа
//   * ПолеСНеизвестнымТипом - НесуществующийТип
//
// Возвращаемое значение:
//  просто описание без указания типа
Функция Тест(А, Б, В, Г)
    Возврат Неопределено;
КонецФункции"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentFieldType @ 3:5..3:6
              message: Укажите тип параметра "Б" в документирующем комментарии
              severity: Information
            DocCommentFieldType @ 4:5..4:6
              message: Укажите тип параметра "В" в документирующем комментарии
              severity: Information
            DocCommentFieldType @ 7:8..7:19
              message: Укажите тип поля "ПолеБезТипа" в документирующем комментарии
              severity: Information
            DocCommentFieldType @ 8:8..8:19
              message: Укажите тип поля "ПолеСПрозой" в документирующем комментарии
              severity: Information
            DocCommentFieldType @ 11:4..11:26
              message: Укажите тип возвращаемого значения в документирующем комментарии
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn module_variable_annotation_check_is_disabled_by_default() {
        let code = r#"// Описание переменной без указания типа
Перем Кэш;

// ТаблицаЗначений - кэш значений
Перем ТипизированныйКэш;

// Строка - имя пользователя.
Перем Имя;

// число, неопределено - счетчик.
Перем Счетчик;

// См. Создать() - кэш значений.
Перем КэшПоСсылке;

// Смотри Создать - кэш.
Перем КэшСмотри;

// См. Сбросить() - кэш значений.
Перем КэшОтПроцедуры;

// Строка - сохранённое имя.
// См. Сбросить()
Перем КэшСТипомИСсылкой;

Функция Создать()
    Возврат Новый Массив;
КонецФункции

Процедура Сбросить()
КонецПроцедуры"#;
        assert!(check_ast_diagnostic_with_config(code, enabled_config(), check).is_empty());

        let mut strict = enabled_config();
        strict.parameters.insert(
            DiagnosticCode::DocCommentFieldType,
            serde_json::json!({"checkAnnotationInModuleDescription": true}),
        );
        let diags = check_ast_diagnostic_with_config(code, strict, check);
        expect![[r#"
            DocCommentFieldType @ 2:7..2:10
              message: Укажите тип переменной "Кэш" в документирующем комментарии
              severity: Information
            DocCommentFieldType @ 20:7..20:21
              message: Укажите тип переменной "КэшОтПроцедуры" в документирующем комментарии
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn reports_untyped_map_entries_and_prose_collection_elements() {
        let code = r#"// Параметры:
//  Данные - Соответствие:
//   * "Код"
//   * "Имя" -
//   * "Описание" - текстовое описание без типа
//  Список - Массив из текстовое описание без типа
Процедура Тест(Данные, Список)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentFieldType @ 3:8..3:13
              message: Укажите тип значения ключа "Код" в документирующем комментарии
              severity: Information
            DocCommentFieldType @ 4:8..4:13
              message: Укажите тип значения ключа "Имя" в документирующем комментарии
              severity: Information
            DocCommentFieldType @ 5:21..5:48
              message: Укажите тип значения ключа "Описание" в документирующем комментарии
              severity: Information
            DocCommentFieldType @ 6:5..6:11
              message: Укажите тип параметра "Список" в документирующем комментарии
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn accepts_lowercase_return_type_and_legacy_single_param() {
        let code = r#"// Параметры:
//  СправочникСсылка.Организации - ссылка на организацию.
//
// Возвращаемое значение:
//  таблицазначений - строки заказа.
Функция Получить(Организация)
    Возврат Новый ТаблицаЗначений;
КонецФункции"#;
        assert!(check_ast_diagnostic_with_config(code, enabled_config(), check).is_empty());
    }
}
