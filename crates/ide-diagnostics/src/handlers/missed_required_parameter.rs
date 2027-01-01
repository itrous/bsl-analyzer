use crate::define_metadata;
use crate::metadata::*;
use crate::AnalysisContext;
use crate::BodyContext;
use crate::{Diagnostic, DiagnosticCode};
use hir::LocalRange;
use hir::{ModuleId, Name};
use vfs::FileId;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 1,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Error],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn from_hir(
    callee: &str,
    module: Option<&str>,
    mdo_type: Option<&str>,
    mdo_name: Option<&str>,
    args: &[bool],
    range: LocalRange,
    ctx: &AnalysisContext,
) -> Option<Diagnostic<LocalRange>> {
    let code = DiagnosticCode::MissedRequiredParameter;

    if ctx.is_disabled_with_metadata(code) {
        return None;
    }

    let missing = if let (Some(mdo_type_kw), Some(mdo_obj_name)) = (mdo_type, mdo_name) {
        tracing::debug!(
            mdo_type = mdo_type_kw,
            mdo_name = mdo_obj_name,
            callee,
            "Processing three-level call in from_hir"
        );
        check_manager_module_call(ctx, mdo_type_kw, mdo_obj_name, callee, args)?
    } else if let Some(module_name) = module {
        check_qualified_call(ctx, module_name, callee, args)?
    } else {
        check_local_call(ctx, callee, args)?
    };

    if missing.is_empty() {
        return None;
    }

    let param_list =
        missing.iter().map(|name| format!("'{}'", name)).collect::<Vec<_>>().join(", ");
    let message = format!("Укажите обязательный параметр {}", param_list);

    Some(Diagnostic {
        code,
        message,
        severity: ctx.severity(code),
        range,
        tags: ctx.tags(code),
        fixes: vec![],
    })
}

/// Whether the call at `range` sits in a statement inference walked inside a `#Если`
/// branch every environment of a known body decidably skips. The lowering that
/// reports a local call does not know which branches compile, so the answer comes
/// from inference; the qualified calls are dropped where inference reports them.
pub(crate) fn in_dead_branch(ctx: &BodyContext, range: LocalRange) -> bool {
    let infer = ctx.infer();
    let dead = infer.dead_stmts();
    if dead.is_empty() {
        return false;
    }
    let source_map = ctx.source_map();
    dead.iter()
        .any(|stmt| source_map.stmt_range(*stmt).is_some_and(|stmt| stmt.contains_range(range)))
}

fn check_local_call(
    ctx: &AnalysisContext,
    method_name: &str,
    args: &[bool],
) -> Option<Vec<String>> {
    let method = ctx.interface_method_named(&Name::new(method_name))?;
    Some(check_missing_params(&method, args))
}

fn check_qualified_call(
    ctx: &AnalysisContext,
    module_name: &str,
    method_name: &str,
    args: &[bool],
) -> Option<Vec<String>> {
    let _span =
        tracing::debug_span!("check_qualified_call", module = module_name, method = method_name)
            .entered();

    let name = Name::new(method_name);
    let bodies = ctx.common_module_bodies(module_name);
    if bodies.is_empty() {
        tracing::debug!("bailout: no CommonModule found in any visible configuration");
        return None;
    }

    match bodies.search_merged_surface(|module_file_id| {
        let symbol_tree = ctx.symbol_tree_for(ModuleId::new(module_file_id));
        let method = symbol_tree.find_method(&name)?;
        method.is_export.then(|| check_missing_params(method, args))
    }) {
        hir::BodySearch::Found(missing) => {
            tracing::debug!(missing_count = missing.len(), "check_qualified_call success");
            Some(missing)
        }
        hir::BodySearch::Absent => {
            tracing::debug!("bailout: method not found (or not exported) in any defining module");
            None
        }
        // Part of the module's surface could not be read, so the signature that would
        // really answer this call is unknown: measuring the call against the readable
        // remainder would demand arguments nobody can show are required.
        hir::BodySearch::Unread => {
            tracing::debug!("bailout: a body of the module could not be read");
            None
        }
    }
}

fn check_manager_module_call(
    ctx: &AnalysisContext,
    mdo_type_keyword: &str,
    mdo_name: &str,
    method_name: &str,
    args: &[bool],
) -> Option<Vec<String>> {
    let _span =
        tracing::debug_span!("check_manager_module_call", mdo_type_keyword, mdo_name, method_name)
            .entered();

    let mdo_type = match bsl_metadata::MdoType::from_plural(mdo_type_keyword) {
        Some(t) => t,
        None => {
            tracing::debug!(
                mdo_type_keyword,
                mdo_name,
                method_name,
                "Unknown MDO type keyword, cannot check manager module call"
            );
            return None;
        }
    };

    tracing::debug!(
        mdo_type = ?mdo_type,
        mdo_name,
        method_name,
        "Checking manager module method call"
    );

    let manager_file_id = find_manager_module_file(ctx, mdo_type, mdo_name)?;

    let module_id = ModuleId::new(manager_file_id);
    let manager_symbol_tree = ctx.symbol_tree_for(module_id);

    let method_name_obj = Name::new(method_name);
    let method = manager_symbol_tree.find_method(&method_name_obj)?;

    if !method.is_export {
        tracing::debug!(
            mdo_type = ?mdo_type,
            mdo_name,
            method_name,
            "Method is not exported, skipping manager module call validation"
        );
        return None;
    }

    Some(check_missing_params(method, args))
}

fn find_manager_module_file(
    ctx: &AnalysisContext,
    mdo_type: bsl_metadata::MdoType,
    mdo_name: &str,
) -> Option<FileId> {
    let snapshot_is_authoritative = ctx.has_metadata_source_root();
    let declared_name = ctx.resolve_metadata_object_declared_name(mdo_type, mdo_name);
    let effective_name = declared_name.as_deref().unwrap_or(mdo_name);
    for root in ctx.metadata_object_roots(mdo_type, mdo_name) {
        let snapshot_header = bsl_metadata::source_layout::header_candidates_for_root(&root)
            .into_iter()
            .find_map(|(header_path, modes)| {
                ctx.resolve_vfs_path_ci(base_db::METADATA_SOURCE_ROOT, &header_path, modes)
                    .map(|_| header_path)
            });
        let candidates =
            bsl_metadata::source_layout::manager_module_candidates_with_descriptors_for_header(
                &root,
                mdo_type,
                effective_name,
                snapshot_header.as_deref(),
                snapshot_is_authoritative,
            );
        if candidates.is_empty() {
            tracing::debug!(mdo_type = ?mdo_type, "MDO type does not have Manager Module");
            return None;
        }
        let descriptor_matches = |cand: &bsl_metadata::source_layout::ManagerModuleCandidate| {
            if snapshot_is_authoritative {
                ctx.resolve_vfs_path_ci(
                    base_db::METADATA_SOURCE_ROOT,
                    &cand.descriptor_path,
                    cand.descriptor_modes,
                )
                .is_some()
            } else {
                let rel_segments = cand
                    .descriptor_path
                    .strip_prefix(&root)
                    .ok()
                    .map(|rel| rel.components().count())
                    .unwrap_or(0);
                if rel_segments == cand.descriptor_modes.len() {
                    let mut cur = root.clone();
                    let rel = cand.descriptor_path.strip_prefix(&root).unwrap();
                    let mut ok = true;
                    for (comp, mode) in rel.components().zip(cand.descriptor_modes.iter()) {
                        let Some(seg) = comp.as_os_str().to_str() else {
                            ok = false;
                            break;
                        };
                        let next = match mode {
                            bsl_conventions::SegmentMatch::Exact => {
                                let p = cur.join(seg);
                                p.exists().then_some(p)
                            }
                            bsl_conventions::SegmentMatch::Ci
                            | bsl_conventions::SegmentMatch::StemExactExtCi => {
                                bsl_conventions::DirTree::child_names(
                                    &bsl_conventions::RealFs,
                                    &cur,
                                )
                                .into_iter()
                                .find(|n| n.to_str().is_some_and(|s| mode.matches(s, seg)))
                                .map(|n| cur.join(n))
                            }
                        };
                        match next {
                            Some(p) => cur = p,
                            None => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    ok && cur.is_file()
                } else {
                    cand.descriptor_path.is_file()
                }
            }
        };
        let enforce_descriptor =
            snapshot_is_authoritative || candidates.iter().any(&descriptor_matches);
        for cand in &candidates {
            if enforce_descriptor && !descriptor_matches(cand) {
                continue;
            }
            if let Some(file_id) = ctx.resolve_vfs_path_ci(
                base_db::SourceRootId(0),
                &cand.module_path,
                cand.module_modes,
            ) {
                return Some(file_id);
            }
        }
        tracing::debug!(
            mdo_type = ?mdo_type,
            mdo_name,
            root = %root.display(),
            "Manager Module file not found in VFS"
        );
    }

    tracing::debug!(
        mdo_type = ?mdo_type,
        mdo_name,
        "Metadata object not found in any visible configuration"
    );
    None
}

fn check_missing_params(method: &hir::MethodDecl, provided_args: &[bool]) -> Vec<String> {
    let mut missing = Vec::new();

    for (i, param) in method.params.iter().enumerate() {
        if param.has_default {
            continue;
        }

        // A comma-skipped position is legal in BSL and is passed as `Неопределено`,
        // so only a trailing omission can leave a parameter without a value.
        let is_missing = i >= provided_args.len();

        if is_missing {
            missing.push(param.name.as_str().to_string());
        }
    }

    missing
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{check_diagnostics_snapshot_for, check_snapshot_with_cfe};
    use crate::DiagnosticCode;
    use expect_test::expect;
    use test_fixture::CfeFixtureBuilder;

    #[test]
    fn test_positional_skip_is_not_missing() {
        let code = r#"
Процедура Тест()
    Результат = Сложение(, 2);
КонецПроцедуры

Функция Сложение(Левый, Правый)
    Возврат Левый + Правый;
КонецФункции
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::MissedRequiredParameter,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_missed_required_parameter_trailing_omission() {
        let code = r#"
Процедура Тест()
    Результат = Сложение(1);
КонецПроцедуры

Функция Сложение(Левый, Правый)
    Возврат Левый + Правый;
КонецФункции
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::MissedRequiredParameter,
            expect![[r#"
                MissedRequiredParameter @ 3:17..3:28
                  message: Укажите обязательный параметр 'Правый'
                  severity: Major"#]],
        );
    }

    #[test]
    fn test_trailing_comma_skip_is_not_missing() {
        let code = r#"
Процедура Тест()
    Результат = Сложение(1, );
КонецПроцедуры

Функция Сложение(Левый, Правый)
    Возврат Левый + Правый;
КонецФункции
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::MissedRequiredParameter,
            expect![[r#""#]],
        );
    }

    // Characterizes a known gap OUTSIDE this handler: the platform accepts
    // `Сложение(, )` and passes `Неопределено` for both parameters (measured on
    // 8.3.17.1549 and 8.3.27.2214), so the finding below is wrong. The cause is
    // upstream of the handler - for a list with no expression at all, the presence
    // list lowered for a local call drops the last position - and the snapshot is
    // kept so that fixing that lowering makes this test fail and be updated to an
    // empty expectation.
    #[test]
    fn test_both_positions_skipped_still_reports_known_lowering_gap() {
        let code = r#"
Процедура Тест()
    Результат = Сложение(, );
КонецПроцедуры

Функция Сложение(Левый, Правый)
    Возврат Левый + Правый;
КонецФункции
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::MissedRequiredParameter,
            expect![[r#"
                MissedRequiredParameter @ 3:17..3:29
                  message: Укажите обязательный параметр 'Правый'
                  severity: Major"#]],
        );
    }

    /// The common-module route counts the positions of the lowered call, not the presence
    /// list of a local call, so a skip is measured on it separately. Its all-empty call
    /// holds every position, unlike the local one characterized above.
    #[test]
    fn a_skipped_position_is_not_missing_on_a_common_module_call() {
        let messages = module_calling(
            "    Х = Другой.Три(, 2, 3);\n    Х = Другой.Три(1, , 3);\n    Х = Другой.Три(1, 2, );\n    \
             Х = Другой.Три(, , );\n    Х = Другой.Три(1, 2);\n",
        );
        assert_eq!(
            messages,
            vec!["Укажите обязательный параметр 'В'".to_string()],
            "only the trailing omission is reported"
        );
    }

    /// The manager route also counts the lowered call, and reads the signature from the
    /// manager module rather than from a common module.
    #[test]
    fn a_skipped_position_is_not_missing_on_a_manager_call() {
        const CONFIGURATION_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Configuration uuid="00000000-0000-0000-0000-000000000001">
        <Properties><Name>Тест</Name></Properties>
        <ChildObjects>
            <Catalog>Товары</Catalog>
            <CommonModule>Проба</CommonModule>
        </ChildObjects>
    </Configuration>
</MetaDataObject>"#;
        const CATALOG_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Catalog uuid="00000000-0000-0000-0000-000000000002">
        <Properties><Name>Товары</Name></Properties>
    </Catalog>
</MetaDataObject>"#;
        const MODULE_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <CommonModule uuid="00000000-0000-0000-0000-000000000003">
        <Properties><Name>Проба</Name><Server>true</Server></Properties>
    </CommonModule>
</MetaDataObject>"#;
        const MODULE_PATH: &str = "CommonModules/Проба/Ext/Module.bsl";

        let messages: Vec<_> = crate::test_utils::check_config_files_with_unreadable(
            &[
                ("Configuration.xml", CONFIGURATION_XML),
                ("Catalogs/Товары.xml", CATALOG_XML),
                ("CommonModules/Проба.xml", MODULE_XML),
                (
                    "Catalogs/Товары/Ext/ManagerModule.bsl",
                    "Функция Три(А, Б, В) Экспорт\n    Возврат А;\nКонецФункции\n",
                ),
                (
                    MODULE_PATH,
                    "Процедура Тест() Экспорт\n\
                     Х = Справочники.Товары.Три(, 2, 3);\n\
                     Х = Справочники.Товары.Три(1, 2, );\n\
                     Х = Справочники.Товары.Три(, , );\n\
                     Х = Справочники.Товары.Три(1, 2);\n\
                     КонецПроцедуры\n",
                ),
            ],
            MODULE_PATH,
            &[],
        )
        .into_iter()
        .filter(|diag| diag.code == DiagnosticCode::MissedRequiredParameter)
        .map(|diag| diag.message)
        .collect();
        assert_eq!(
            messages,
            vec!["Укажите обязательный параметр 'В'".to_string()],
            "only the trailing omission is reported"
        );
    }

    #[test]
    fn manager_module_lookup_respects_active_root_format() {
        const CONFIGURATION_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Configuration uuid="00000000-0000-0000-0000-000000000001">
        <Properties><Name>Тест</Name></Properties>
        <ChildObjects>
            <Catalog>Товары</Catalog>
            <CommonModule>Проба</CommonModule>
        </ChildObjects>
    </Configuration>
</MetaDataObject>"#;
        const CATALOG_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Catalog uuid="00000000-0000-0000-0000-000000000002">
        <Properties><Name>Товары</Name></Properties>
    </Catalog>
</MetaDataObject>"#;
        const MODULE_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <CommonModule uuid="00000000-0000-0000-0000-000000000003">
        <Properties><Name>Проба</Name><Server>true</Server></Properties>
    </CommonModule>
</MetaDataObject>"#;
        const DESIGNER_CALLER: &str = "CommonModules/Проба/Ext/Module.bsl";

        // 1. Designer root with ONLY a leftover EDT `Catalogs/Товары/ManagerModule.bsl`
        //    must ignore the inactive EDT file.
        let designer_messages: Vec<_> = crate::test_utils::check_config_files_with_unreadable(
            &[
                ("Configuration.xml", CONFIGURATION_XML),
                ("Catalogs/Товары.xml", CATALOG_XML),
                ("CommonModules/Проба.xml", MODULE_XML),
                (
                    "Catalogs/Товары/ManagerModule.bsl",
                    "Функция Три(А, Б, В) Экспорт\n    Возврат А;\nКонецФункции\n",
                ),
                (
                    DESIGNER_CALLER,
                    "Процедура Тест() Экспорт\n    Х = Справочники.Товары.Три(1, 2);\nКонецПроцедуры\n",
                ),
            ],
            DESIGNER_CALLER,
            &[],
        )
        .into_iter()
        .filter(|diag| diag.code == DiagnosticCode::MissedRequiredParameter)
        .map(|diag| diag.message)
        .collect();
        assert!(
            designer_messages.is_empty(),
            "Designer root must not read inactive EDT ManagerModule.bsl: {designer_messages:?}"
        );

        // 2. EDT root with active `Catalogs/Заказ/ManagerModule.bsl` and leftover Designer
        //    `Catalogs/Заказ/Ext/ManagerModule.bsl` must use the active EDT file.
        const EDT_CONFIG: &str = r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000010"><name>Тест</name><catalogs>Catalog.Заказ</catalogs><commonModules>CommonModule.Проба</commonModules></mdclass:Configuration>"#;
        const EDT_CATALOG: &str = r#"<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000011"><name>Заказ</name></mdclass:Catalog>"#;
        const EDT_MODULE: &str = r#"<mdclass:CommonModule xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000012"><name>Проба</name><server>true</server></mdclass:CommonModule>"#;
        const EDT_CALLER: &str = "CommonModules/Проба/Module.bsl";
        let edt_messages: Vec<_> = crate::test_utils::check_config_files_with_unreadable(
            &[
                ("Configuration/Configuration.mdo", EDT_CONFIG),
                ("Catalogs/Заказ/Заказ.mdo", EDT_CATALOG),
                ("CommonModules/Проба/Проба.mdo", EDT_MODULE),
                (
                    "Catalogs/Заказ/ManagerModule.bsl",
                    "Процедура Проверить(А) Экспорт\nКонецПроцедуры\n",
                ),
                (
                    "Catalogs/Заказ/Ext/ManagerModule.bsl",
                    "Процедура Проверить(А, Б) Экспорт\nКонецПроцедуры\n",
                ),
                (
                    EDT_CALLER,
                    "Процедура Тест() Экспорт\n    Справочники.Заказ.Проверить(1);\n    Справочники.Заказ.Проверить();\nКонецПроцедуры\n",
                ),
            ],
            EDT_CALLER,
            &[],
        )
        .into_iter()
        .filter(|diag| diag.code == DiagnosticCode::MissedRequiredParameter)
        .map(|diag| diag.message)
        .collect();
        assert_eq!(
            edt_messages,
            vec!["Укажите обязательный параметр 'А'".to_string()],
            "EDT root must use active ManagerModule.bsl and ignore leftover Designer Ext/ManagerModule.bsl"
        );

        // 3. EDT root declaring `Catalogs/Заказ/Заказ.mdo` (without its own ManagerModule)
        //    must NOT read a stray `Справочники/Заказ/ManagerModule.bsl` that lacks a descriptor.
        let stray_alias_messages: Vec<_> = crate::test_utils::check_config_files_with_unreadable(
            &[
                ("Configuration/Configuration.mdo", EDT_CONFIG),
                ("Catalogs/Заказ/Заказ.mdo", EDT_CATALOG),
                ("CommonModules/Проба/Проба.mdo", EDT_MODULE),
                (
                    "Справочники/Заказ/ManagerModule.bsl",
                    "Процедура Проверить(А, Б) Экспорт\nКонецПроцедуры\n",
                ),
                (
                    EDT_CALLER,
                    "Процедура Тест() Экспорт\n    Справочники.Заказ.Проверить(1);\nКонецПроцедуры\n",
                ),
            ],
            EDT_CALLER,
            &[],
        )
        .into_iter()
        .filter(|diag| diag.code == DiagnosticCode::MissedRequiredParameter)
        .map(|diag| diag.message)
        .collect();
        assert!(
            stray_alias_messages.is_empty(),
            "stray ManagerModule.bsl in an alias collection without descriptor must be ignored: {stray_alias_messages:?}"
        );
    }

    #[test]
    fn test_cfe_exported_common_module_signature_is_visible() {
        let code = r#"
#Область ПрограммныйИнтерфейс
// Описание
Процедура Тест() Экспорт
    РасширениеApi.Требует();
КонецПроцедуры
#КонецОбласти
"#;
        let mut builder = CfeFixtureBuilder::new("");
        builder.add_extension("ApiExt", "").add_extension_module(
            "ApiExt",
            "РасширениеApi",
            r#"
Процедура Требует(Значение) Экспорт
КонецПроцедуры
"#,
        );

        check_snapshot_with_cfe(
            code,
            builder.build(),
            expect![[r#"
                MissedRequiredParameter @ 5:5..5:26
                  message: Укажите обязательный параметр 'Значение'
                  severity: Major
                MismatchedArgCount @ 5:5..5:26
                  message: Неверное количество аргументов: ожидалось 1, передано 0
                  severity: Major"#]],
        );
    }

    #[test]
    fn test_comprehensive() {
        let code = r#"Процедура Рассчет()

    Результат = Сложение(, 2);
    Сообщить(Результат);

    Инкремент(Результат);
    Сообщить(Результат);

    Результат = Сложение(5); // Range(8, 16, 8, 27)
    Сообщить(Результат);

    Результат = Сложение(5, 4, 3);
    Сообщить(Результат);

    Результат = Сложение(); // 2xRange(14, 16, 14, 26)
    Сообщить(Результат);

    Сообщить(Сложение(,)); // Range(17, 13, 17, 24)
    Сообщить(Менеджер("Справочник")); // Range(18, 13, 18, 35)
КонецПроцедуры

Процедура Версионирование()
    ВерсионированиеПриЗаписи(1);
    Документы.ПКО.ВерсионированиеПриЗаписи(1);
    ПервыйОбщийМодуль.ВерсионированиеПриЗаписи(1); // Range(24, 22, 24, 49)
    ПервыйОбщийМодуль.ВерсионированиеПриЗаписи(2,); // Range(25, 22, 25, 50)
    ПервыйОбщийМодуль.ВерсионированиеПриЗаписи(); // 2xRange(26, 22, 26, 48)
    Сообщить(ПервыйОбщийМодуль.ВерсионированиеПриЗаписи()); // 2xRange(27, 31, 27, 57)
    Справочники.Справочник1.Тест(); // Range(28, 28, 28, 34);
    Результат = ЭтотОбъект.Сложение(, 2);

КонецПроцедуры

Функция Сложение(Левый, Правый) Экспорт
    Возврат Левый + Правый;
КонецФункции

Функция Инкремент(Значение, Приращение = 1)
    Значение = Значение + Приращение;
    Возврат Значение;
КонецФункции

Функция Менеджер(Тип = "Справочник", Вид)
    ИмяТипа = СтрШаблон("%1Менеджер.%2", Тип, Вид);
    Возврат Новый(Тип(ИмяТипа));
КонецФункции"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::MissedRequiredParameter,
            expect![[r#"
                MissedRequiredParameter @ 9:17..9:28
                  message: Укажите обязательный параметр 'Правый'
                  severity: Major
                MissedRequiredParameter @ 15:17..15:27
                  message: Укажите обязательный параметр 'Левый', 'Правый'
                  severity: Major
                MissedRequiredParameter @ 18:14..18:25
                  message: Укажите обязательный параметр 'Правый'
                  severity: Major
                MissedRequiredParameter @ 19:14..19:36
                  message: Укажите обязательный параметр 'Вид'
                  severity: Major"#]],
        );
    }

    #[test]
    fn test_optional_parameters_not_required() {
        let code = r#"
Процедура Тест()
    Инкремент(5);
КонецПроцедуры

Функция Инкремент(Значение, Приращение = 1)
    Возврат Значение + Приращение;
КонецФункции
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::MissedRequiredParameter,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_extra_parameters_allowed() {
        let code = r#"
Процедура Тест()
    Результат = Сложение(1, 2, 3, 4);
КонецПроцедуры

Функция Сложение(A, B)
    Возврат A + B;
КонецФункции
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::MissedRequiredParameter,
            expect![[r#""#]],
        );
    }

    /// The parameter list a call is measured against must come from the body that would
    /// really answer it. This route is handed the bodies as a merged surface, so an
    /// unread one anywhere in it leaves the effective signature unknown — the other body
    /// may declare the method with entirely different parameters, and measuring against
    /// it accuses the caller of missing an argument nobody can show is required.
    #[test]
    fn an_unread_body_bars_the_signature_verdict_for_the_whole_module() {
        use crate::test_utils::check_with_cfe_unreadable;

        let code = "Процедура Тест() Экспорт\nСервер.П();\nКонецПроцедуры";
        let fixture = || {
            let mut builder = CfeFixtureBuilder::new("");
            builder
                .add_base_module("Сервер", "Процедура П(Обязательный) Экспорт КонецПроцедуры")
                .add_extension("Расш", "")
                .add_extension_module(
                    "Расш",
                    "Сервер",
                    "Процедура П(Обязательный) Экспорт КонецПроцедуры",
                );
            builder.build()
        };

        // Control: with every body readable the base signature is measured and the call
        // IS accused. Without it, the silence below would prove nothing.
        let control = check_with_cfe_unreadable(code, fixture(), &[]);
        assert!(
            control.iter().any(|d| d.code == DiagnosticCode::MissedRequiredParameter),
            "control: a readable base signature must produce the verdict, got {control:?}"
        );

        let unread =
            check_with_cfe_unreadable(code, fixture(), &["CommonModules/Сервер/Ext/Module.bsl"]);
        assert!(
            !unread.iter().any(|d| d.code == DiagnosticCode::MissedRequiredParameter),
            "an unread base body leaves the effective signature unknown, got {unread:?}"
        );
    }

    /// The rule's messages for `body` as the whole of the server common module `Проба`;
    /// the module `Другой` exports the same three-parameter function.
    fn in_server_module(body: &str) -> Vec<String> {
        let mut builder = CfeFixtureBuilder::new("");
        builder.add_base_module("Проба", body).add_base_module(
            "Другой",
            "Функция Три(А, Б, В) Экспорт\n    Возврат А;\nКонецФункции\n",
        );
        crate::test_utils::check_cfe_at_with_db_setup(
            "CommonModules/Проба/Ext/Module.bsl",
            body,
            builder.build(),
            &[],
            crate::DiagnosticsConfig::default(),
            |_| {},
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        )
        .into_iter()
        .filter(|diag| diag.code == DiagnosticCode::MissedRequiredParameter)
        .map(|diag| diag.message)
        .collect()
    }

    /// The module under test: a local `Три` and a procedure whose body is `calls`.
    fn module_calling(calls: &str) -> Vec<String> {
        in_server_module(&format!(
            "Функция Три(А, Б, В) Экспорт\n    Возврат А;\nКонецФункции\n\n\
             Процедура Тест() Экспорт\n{calls}КонецПроцедуры\n"
        ))
    }

    /// The platform drops a `#Если` branch the module's environment rules out before it
    /// compiles the module, so a call there never passes anything: `#Если Сервер И Не
    /// Сервер` (a typing hint for the editor) and a client branch of a server module
    /// compile nowhere. The same calls in the plain body and in a branch the server
    /// does compile are still reported — a local call and a common-module call alike.
    #[test]
    fn a_branch_no_environment_compiles_is_not_judged() {
        const CALLS: &str = "    Х = Три(1, 2);\n    Х = Другой.Три(1, 2);\n";
        let branch = |condition: &str| {
            module_calling(&format!("#Если {condition} Тогда\n{CALLS}#КонецЕсли\n"))
        };

        let plain = module_calling(CALLS);
        assert_eq!(plain.len(), 2, "the server compiles the plain calls: {plain:?}");
        let compiled = branch("Сервер");
        assert_eq!(compiled.len(), 2, "the server compiles this branch: {compiled:?}");

        let contradiction = branch("Сервер И Не Сервер");
        assert!(contradiction.is_empty(), "no environment compiles this branch: {contradiction:?}");
        let client = branch("ТолстыйКлиентОбычноеПриложение");
        assert!(client.is_empty(), "a server module never compiles this branch: {client:?}");
    }

    /// Only the branch is silent: a call after `#КонецЕсли` in the same procedure is
    /// compiled and keeps its verdict.
    #[test]
    fn a_call_after_an_uncompiled_branch_is_still_judged() {
        let messages = module_calling(
            "#Если Сервер И Не Сервер Тогда\n    Х = Три(1, 2);\n#КонецЕсли\n    Х = Три(1, 2);\n",
        );
        assert_eq!(
            messages,
            vec!["Укажите обязательный параметр 'В'".to_string()],
            "only the compiled call after the branch is reported"
        );
    }

    /// A branch the condition cannot decide may be compiled, so its calls are
    /// judged: `Линукс` is no symbol of the help, and an `#Иначе` after such a
    /// branch is no more decided than the branch itself.
    #[test]
    fn an_undecided_branch_is_judged() {
        const CALLS: &str = "    Х = Три(1, 2);\n    Х = Другой.Три(1, 2);\n";

        let then_branch = module_calling(&format!("#Если Линукс Тогда\n{CALLS}#КонецЕсли\n"));
        assert_eq!(then_branch.len(), 2, "the condition is undecided: {then_branch:?}");
        let else_branch =
            module_calling(&format!("#Если Линукс Тогда\n#Иначе\n{CALLS}#КонецЕсли\n"));
        assert_eq!(else_branch.len(), 2, "the chain is undecided: {else_branch:?}");
        let after_taken =
            module_calling(&format!("#Если Сервер Тогда\n#Иначе\n{CALLS}#КонецЕсли\n"));
        assert!(after_taken.is_empty(), "the server takes the first branch: {after_taken:?}");
    }

    /// The session module runs on the server and in the external connection, where
    /// `Сервер` is undecided: a branch nested under `#Если Сервер` may still be
    /// compiled there, while a contradiction is false whatever `Сервер` holds.
    #[test]
    fn a_branch_is_dead_only_when_every_environment_rules_it_out() {
        let module = |call_site: &str| {
            let fixture = format!(
                "//- /Ext/SessionModule.bsl\n\
                 Функция Три(А, Б, В) Экспорт\n    Возврат А;\nКонецФункции\n\n\
                 Процедура Тест() Экспорт\n{call_site}КонецПроцедуры\n"
            );
            crate::test_utils::check_hir_diagnostic_with_fixtures(&fixture)
                .into_iter()
                .filter(|diag| diag.code == DiagnosticCode::MissedRequiredParameter)
                .map(|diag| diag.message)
                .collect::<Vec<_>>()
        };
        const CALL: &str = "    Х = Три(1, 2);\n";

        let plain = module(CALL);
        assert_eq!(plain.len(), 1, "the session module compiles the plain call: {plain:?}");
        let nested = module(&format!(
            "#Если Сервер Тогда\n#Если Не Сервер Тогда\n{CALL}#КонецЕсли\n#КонецЕсли\n"
        ));
        assert_eq!(nested.len(), 1, "the external connection may compile it: {nested:?}");

        let contradiction = module(&format!("#Если Сервер И Не Сервер Тогда\n{CALL}#КонецЕсли\n"));
        assert!(contradiction.is_empty(), "no environment compiles this branch: {contradiction:?}");
        let client = module(&format!("#Если ТонкийКлиент Тогда\n{CALL}#КонецЕсли\n"));
        assert!(client.is_empty(), "neither environment is a thin client: {client:?}");
    }

    /// A module of unknown environment may compile any of its branches.
    #[test]
    fn a_branch_of_a_module_of_unknown_environment_is_judged() {
        let fixture = "//- /test.bsl\n\
                       Функция Три(А, Б, В) Экспорт\n    Возврат А;\nКонецФункции\n\n\
                       Процедура Тест()\n#Если Сервер Тогда\n    Х = Три(1, 2);\n#КонецЕсли\n\
                       КонецПроцедуры\n";
        let messages: Vec<_> = crate::test_utils::check_hir_diagnostic_with_fixtures(fixture)
            .into_iter()
            .filter(|diag| diag.code == DiagnosticCode::MissedRequiredParameter)
            .map(|diag| diag.message)
            .collect();
        assert_eq!(messages.len(), 1, "the environment is unknown: {messages:?}");
    }

    /// A method declared in a module-level branch no environment compiles is
    /// dropped with the branch; one under an undecided region may be compiled.
    #[test]
    fn a_method_in_a_module_level_branch_no_environment_compiles_is_not_judged() {
        let module = |condition: &str| {
            in_server_module(&format!(
                "Функция Три(А, Б, В) Экспорт\n    Возврат А;\nКонецФункции\n\n\
                 #Если {condition} Тогда\n\
                 Процедура Тест() Экспорт\n    Х = Три(1, 2);\n    Х = Другой.Три(1, 2);\n\
                 КонецПроцедуры\n#КонецЕсли\n"
            ))
        };

        let dead = module("Сервер И Не Сервер");
        assert!(dead.is_empty(), "no environment compiles the method: {dead:?}");
        let client = module("ТолстыйКлиентОбычноеПриложение");
        assert!(client.is_empty(), "a server module never compiles the method: {client:?}");
        let compiled = module("Сервер");
        assert_eq!(compiled.len(), 2, "the server compiles the method: {compiled:?}");
        let undecided = module("Линукс");
        assert_eq!(undecided.len(), 2, "the region is undecided: {undecided:?}");

        let nested_mobile_dead = in_server_module(
            "Функция Три(А, Б, В) Экспорт\n    Возврат А;\nКонецФункции\n\n\
             Процедура Тест() Экспорт\n\
             #Если МобильноеПриложениеСервер Тогда\n\
             #Если ТонкийКлиент Тогда\n\
                 Х = Три(1, 2);\n\
             #КонецЕсли\n\
             #КонецЕсли\n\
             КонецПроцедуры\n",
        );
        assert!(
            nested_mobile_dead.is_empty(),
            "nested #Если ТонкийКлиент inside #Если МобильноеПриложениеСервер is dead: {nested_mobile_dead:?}"
        );
    }

    #[test]
    fn test_qualified_calls_skipped_without_metadata() {
        let code = r#"
Процедура Тест()
    ОбщийМодуль.Метод();
    Объект.Метод(1);
КонецПроцедуры

Функция Метод(A, B)
    Возврат A + B;
КонецФункции
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::MissedRequiredParameter,
            expect![[r#""#]],
        );
    }

    #[test]
    fn mobile_client_branch_resolves_local_server_method_over_builtin() {
        const CONFIG_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Configuration uuid="00000000-0000-0000-0000-000000000001">
        <Properties><Name>Тест</Name></Properties>
        <ChildObjects><CommonModule>Мой</CommonModule></ChildObjects>
    </Configuration>
</MetaDataObject>"#;
        const MODULE_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <CommonModule uuid="00000000-0000-0000-0000-000000000002">
        <Properties>
            <Name>Мой</Name>
            <Server>true</Server>
            <ClientManagedApplication>true</ClientManagedApplication>
        </Properties>
    </CommonModule>
</MetaDataObject>"#;
        const PATH: &str = "CommonModules/Мой/Ext/Module.bsl";
        for callee_prefix in ["", "#Если МобильноеПриложениеСервер Тогда\n"]
        {
            let callee_suffix = if callee_prefix.is_empty() { "" } else { "\n#КонецЕсли" };
            let src = format!(
                "&НаКлиенте\nПроцедура Тест(Значение)\n\
                 #Если МобильноеПриложениеКлиент Тогда\n\
                     Р = Формат(Значение);\n\
                 #КонецЕсли\n\
                 КонецПроцедуры\n\n\
                 {callee_prefix}&НаСервере\nФункция Формат(Значение) Экспорт\n\
                     Возврат Значение;\n\
                 КонецФункции{callee_suffix}\n"
            );
            let diags: Vec<_> = crate::test_utils::check_config_files_with_unreadable(
                &[
                    ("Configuration.xml", CONFIG_XML),
                    ("CommonModules/Мой.xml", MODULE_XML),
                    (PATH, &src),
                ],
                PATH,
                &[],
            )
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::MissedRequiredParameter)
            .collect();
            assert!(
                diags.is_empty(),
                "local &НаСервере Формат must shadow builtin inside #Если МобильноеПриложениеКлиент: {diags:?}"
            );
        }
    }
}
