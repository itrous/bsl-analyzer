//! Completeness must cover every semantic route used to assemble extension diagnostics.

use base_db::{SourceRoot, SourceRootId};
use ide_db::{base_db::SourceDatabase, RootDatabaseImpl};
use ide_diagnostics::{
    diagnostics_completeness, file_diagnostics_result, DiagnosticCode, DiagnosticsCompleteness,
    DiagnosticsConfig,
};
use vfs::{FileId, FileSet, VfsPath};

const STOPPING_BODY: &str = r#"
    Перем Параметры;
    Параметры = Новый Массив;
    Параметры.Добавить("Провал");
    Параметры.Добавить(ЭтотОбъект);
    О = Новый("CallbackDescription", Параметры);
"#;

fn extension_database(extension: &str) -> (tempfile::TempDir, RootDatabaseImpl, FileId, FileId) {
    let temp = stdx::test_temp::tempdir().expect("temporary project root");
    let base_root = temp.path().join("src/cf");
    let extension_root = temp.path().join("src/cfe/X");
    std::fs::create_dir_all(&base_root).expect("base root");
    std::fs::create_dir_all(&extension_root).expect("extension root");

    let base_file = FileId(0);
    let extension_file = FileId(1);
    let base_path = base_root.join("CommonModules/M/Ext/Module.bsl");
    let extension_path = extension_root.join("CommonModules/M/Ext/Module.bsl");
    let mut files = FileSet::default();
    files.insert(base_file, VfsPath::new(base_path.to_string_lossy().as_ref()));
    files.insert(extension_file, VfsPath::new(extension_path.to_string_lossy().as_ref()));

    let mut db = RootDatabaseImpl::new();
    db.set_all_config_paths(
        vec![(None, base_root), (Some("X".to_string()), extension_root)],
        Some(bsl_metadata::ExtensionScope::InfoBase),
    );
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(files));
    db.set_file_source_root(base_file, SourceRootId(0));
    db.set_file_source_root(extension_file, SourceRootId(0));
    db.set_file_text(base_file, "Процедура Цель() Экспорт\nКонецПроцедуры\n");
    db.set_file_text(extension_file, extension);

    (temp, db, base_file, extension_file)
}

fn incomplete_config() -> DiagnosticsConfig {
    DiagnosticsConfig {
        only_enabled: Some(vec![DiagnosticCode::MissingNotifyHandler]),
        ..DiagnosticsConfig::default()
    }
}

#[test]
fn cav_insertion_and_extension_method_routes_contribute_to_both_public_apis() {
    let cav = format!(
        "&ИзменениеИКонтроль(\"Цель\")\nПроцедура Расш_Цель()\n#Вставка\n{}\n#КонецВставки\nКонецПроцедуры\n",
        STOPPING_BODY
    );
    let (_cav_temp, cav_db, _, cav_file) = extension_database(&cav);
    let cav_config = incomplete_config();

    let (effective_stopped, cav_result, cav_completeness) =
        dataflow::reaching_defs::with_visit_budget(1, || {
            let effective = ide_db::effective_target(&cav_db, cav_file)
                .expect("CAV fixture has an effective route");
            let effective_stopped =
                hir::semantic_module_call_summary_effective_query(&cav_db, effective)
                    .notify_projection_incomplete;
            (
                effective_stopped,
                file_diagnostics_result(&cav_db, cav_file, &cav_config),
                diagnostics_completeness(&cav_db, cav_file, &cav_config),
            )
        });
    assert!(effective_stopped, "the reaching-definitions seam stopped the inserted body");
    assert_eq!(
        cav_result.completeness,
        DiagnosticsCompleteness::Incomplete {
            reason: ide_diagnostics::DiagnosticsIncompleteReason::NotifyProjection,
        },
        "the CAV insertion's effective route must contribute uncertainty"
    );
    assert_eq!(cav_completeness, cav_result.completeness);

    let own_method = format!("Процедура Расш_Обычная()\n{}\nКонецПроцедуры\n", STOPPING_BODY);
    let (_own_temp, own_db, _, own_file) = extension_database(&own_method);
    let own_config = incomplete_config();
    let (weaving_stopped, own_result, own_completeness) =
        dataflow::reaching_defs::with_visit_budget(1, || {
            let weaving = ide_db::weaving_target(&own_db, own_file)
                .expect("extension module has a weaving route");
            let weaving_stopped = hir::semantic_module_call_summary_weaving_query(&own_db, weaving)
                .notify_projection_incomplete;
            (
                weaving_stopped,
                file_diagnostics_result(&own_db, own_file, &own_config),
                diagnostics_completeness(&own_db, own_file, &own_config),
            )
        });
    assert!(weaving_stopped, "the reaching-definitions seam stopped the extension body");
    assert_eq!(
        own_result.completeness,
        DiagnosticsCompleteness::Incomplete {
            reason: ide_diagnostics::DiagnosticsIncompleteReason::NotifyProjection,
        },
        "the extension method's weaving route must contribute uncertainty"
    );
    assert_eq!(own_completeness, own_result.completeness);
}

#[test]
fn standalone_route_without_base_is_reported_and_disabled_consumers_stay_lazy() {
    let mut db = RootDatabaseImpl::new();
    let file = FileId(0);
    let mut files = FileSet::default();
    files.insert(file, VfsPath::new("/test/Standalone.bsl"));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(files));
    db.set_file_source_root(file, SourceRootId(0));
    db.set_file_text(file, &format!("Процедура Т()\n{}\nКонецПроцедуры", STOPPING_BODY));

    let config = incomplete_config();
    let (result, completeness) = dataflow::reaching_defs::with_visit_budget(1, || {
        (file_diagnostics_result(&db, file, &config), diagnostics_completeness(&db, file, &config))
    });
    assert!(matches!(result.completeness, DiagnosticsCompleteness::Incomplete { .. }));
    assert_eq!(completeness, result.completeness);

    let disabled = DiagnosticsConfig {
        disabled: vec![
            DiagnosticCode::MissingNotifyHandler,
            DiagnosticCode::UnusedParameters,
            DiagnosticCode::UnusedLocalMethod,
            DiagnosticCode::CommandModuleExportMethods,
        ],
        ..DiagnosticsConfig::default()
    };
    let (disabled_result, disabled_completeness) =
        dataflow::reaching_defs::with_visit_budget(1, || {
            (
                file_diagnostics_result(&db, file, &disabled),
                diagnostics_completeness(&db, file, &disabled),
            )
        });
    assert_eq!(disabled_result.completeness, DiagnosticsCompleteness::Complete);
    assert_eq!(disabled_completeness, DiagnosticsCompleteness::Complete);
}

#[test]
fn cav_insertion_uses_effective_query_flow_for_incorrect_use_like_in_query() {
    let config = DiagnosticsConfig {
        only_enabled: Some(vec![DiagnosticCode::IncorrectUseLikeInQuery]),
        ..DiagnosticsConfig::default()
    };

    let cav_attested = r#"&ИзменениеИКонтроль("Цель")
Процедура Расш_Цель()
#Вставка
	Q = New Query;
	Q.Text = "SELECT &Text LIKE &P + ""%"" AS Matched";
	Q.Execute();
#КонецВставки
КонецПроцедуры
"#;
    let (_temp1, db1, _, file1) = extension_database(cav_attested);
    let result1 = file_diagnostics_result(&db1, file1, &config);
    assert_eq!(
        result1
            .diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseLikeInQuery)
            .count(),
        1,
        "CAV #Вставка must attest Query receiver via effective body inference"
    );

    let cav_rewritten = r#"&ИзменениеИКонтроль("Цель")
Процедура Расш_Цель()
#Вставка
	Q = New Query;
	Q.Text = "SELECT &Text LIKE NULL AS Matched";
	Q.Text = StrReplace(Q.Text, "NULL", "&Mask");
	Q.Execute();
#КонецВставки
КонецПроцедуры
"#;
    let (_temp2, db2, _, file2) = extension_database(cav_rewritten);
    let result2 = file_diagnostics_result(&db2, file2, &config);
    assert_eq!(
        result2
            .diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseLikeInQuery)
            .count(),
        0,
        "CAV #Вставка must suppress query templates rewritten before execution"
    );
}

#[test]
fn query_text_flow_dead_copies_converge_and_budget_stop_reports_incomplete() {
    let cfg = DiagnosticsConfig {
        only_enabled: Some(vec![DiagnosticCode::IncorrectUseLikeInQuery]),
        ..Default::default()
    };

    // 1500 write-only dead copies stay O(live vars) and produce the finding cleanly.
    let dead_copies: String = (0..1500).map(|i| format!("Копия{i} = Текст;\n")).collect();
    let dead_src = format!(
        "Функция Тест()\nТекст = \"ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало\";\n{dead_copies}Возврат Текст;\nКонецФункции\n"
    );
    let (_tmp1, mut db1, base1, _) = extension_database("");
    db1.set_file_text(base1, &dead_src);
    let r1 = file_diagnostics_result(&db1, base1, &cfg);
    assert_eq!(r1.diagnostics.len(), 1);
    assert_eq!(r1.completeness, DiagnosticsCompleteness::Complete);
    assert_eq!(diagnostics_completeness(&db1, base1, &cfg), DiagnosticsCompleteness::Complete);

    // 1500 live copies that are all read genuinely exceed the solver work budget and MUST NOT
    // publish `DiagnosticsCompleteness::Complete` while dropping findings.
    let live_copies: String = (0..1500).map(|i| format!("Копия{i} = Текст;\n")).collect();
    let live_reads: String = (0..1500).map(|i| format!("Итог = Копия{i};\n")).collect();
    let live_src = format!(
        "Функция Тест()\nТекст = \"ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало\";\n{live_copies}{live_reads}Возврат Итог;\nКонецФункции\n"
    );
    let (_tmp2, mut db2, base2, _) = extension_database("");
    db2.set_file_text(base2, &live_src);
    let r2 = file_diagnostics_result(&db2, base2, &cfg);
    assert_eq!(
        r2.completeness,
        DiagnosticsCompleteness::Incomplete {
            reason: ide_diagnostics::DiagnosticsIncompleteReason::QueryTextFlow,
        }
    );
    assert_eq!(diagnostics_completeness(&db2, base2, &cfg), r2.completeness);

    // Disabling all QueryTextFlow consumers keeps completeness Complete without running query flow.
    let disabled_cfg = DiagnosticsConfig {
        disabled: vec![
            DiagnosticCode::IncorrectUseLikeInQuery,
            DiagnosticCode::ChainedInPredicateInQuery,
        ],
        ..Default::default()
    };
    assert_eq!(
        diagnostics_completeness(&db2, base2, &disabled_cfg),
        DiagnosticsCompleteness::Complete
    );

    // ChainedInPredicateInQuery alone (with IncorrectUseLikeInQuery disabled) must still report
    // QueryTextFlow incompleteness when query_literal_flow_facts hits its budget.
    let chained_cfg = DiagnosticsConfig {
        only_enabled: Some(vec![DiagnosticCode::ChainedInPredicateInQuery]),
        ..Default::default()
    };
    let chained_live_src = format!(
        "Функция Тест()\nТекст = \"ВЫБРАТЬ 1 КАК П ГДЕ 1 В (1, 2) В (ИСТИНА)\";\n{live_copies}{live_reads}Возврат Итог;\nКонецФункции\n"
    );
    let (_tmp2b, mut db2b, base2b, _) = extension_database("");
    db2b.set_file_text(base2b, &chained_live_src);
    let r2b = file_diagnostics_result(&db2b, base2b, &chained_cfg);
    assert!(r2b.diagnostics.is_empty());
    assert_eq!(
        r2b.completeness,
        DiagnosticsCompleteness::Incomplete {
            reason: ide_diagnostics::DiagnosticsIncompleteReason::QueryTextFlow,
        }
    );
    assert_eq!(diagnostics_completeness(&db2b, base2b, &chained_cfg), r2b.completeness);

    // #5: Missing `&ИзменениеИКонтроль` target in base (`effective.is_none()`) preserves
    // `IncorrectUseLikeInQuery` inside the unspliced method body.
    let (_tmp3, db3, _, file3) = extension_database(
        "&ИзменениеИКонтроль(\"НетТакойЦели\")\nПроцедура Расш_Тест()\nТ = \"ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО Т.Имя\";\n#Вставка\nА = 1;\n#КонецВставки\nКонецПроцедуры\n",
    );
    assert_eq!(file_diagnostics_result(&db3, file3, &cfg).diagnostics.len(), 1);

    // #6: Effective completeness checks the mapped `LikeUsage` position, not the head literal of
    // a multi-literal concatenation spliced across `Copied`/`Inserted`.
    let writes: String = (0..1500).map(|i| format!("Копия{i} = Текст;\n")).collect();
    let reads: String = (0..1500).map(|i| format!("Итог = Копия{i};\n")).collect();
    let spliced_concat = format!(
        "&ИзменениеИКонтроль(\"Цель\")\nПроцедура Расш_Цель()\nТекст = \"ВЫБРАТЬ 1 КАК Номер\"\n#Вставка\n + \", &Имя ПОДОБНО NULL КАК Совпало\"\n#КонецВставки\n;\n#Вставка\n{writes}{reads}Сообщить(Итог);\n#КонецВставки\nКонецПроцедуры\n"
    );
    let (_tmp4, db4, _, file4) = extension_database(&spliced_concat);
    let r4 = file_diagnostics_result(&db4, file4, &cfg);
    assert_eq!(
        r4.completeness,
        DiagnosticsCompleteness::Incomplete {
            reason: ide_diagnostics::DiagnosticsIncompleteReason::QueryTextFlow,
        }
    );
    assert_eq!(diagnostics_completeness(&db4, file4, &cfg), r4.completeness);

    // #13: 1000 methods with computed LIKE stay linear in `diagnostics_completeness` (no
    // per-query `line_starts` clone or unused file mapping on standalone files).
    let (_tmp5, mut db5, file5, _) = extension_database("");
    let many_methods: String = (0..1000)
        .map(|i| {
            format!(
                "Функция Тест{i}()\nВозврат \"ВЫБРАТЬ &Имя ПОДОБНО NULL КАК Совпало\";\nКонецФункции\n"
            )
        })
        .collect();
    db5.set_file_text(file5, &many_methods);
    assert_eq!(diagnostics_completeness(&db5, file5, &cfg), DiagnosticsCompleteness::Complete);
}

#[test]
fn query_text_flow_scan_budget_stop_reports_incomplete() {
    let cfg = DiagnosticsConfig {
        only_enabled: Some(vec![DiagnosticCode::IncorrectUseLikeInQuery]),
        ..Default::default()
    };
    let (_tmp6, mut db6, file6, _) = extension_database("");
    // Put the > 64 KiB multiline comment inside the LIKE pattern expression itself so 260 distinct
    // `СтрЗаменить` searches genuinely exceed the 16 MiB scan budget and report `Incomplete`.
    let long_comment: String = format!("\n|// {}", "a".repeat(256)).repeat(260);
    let steps: String =
        (0..260).map(|i| format!("Т = СтрЗаменить(Т, \"XYZ{i}\", \"x\");\n")).collect();
    db6.set_file_text(
        file6,
        &format!(
            "Функция Тест()\nТ = \"ВЫБРАТЬ &Имя ПОДОБНО &Маска +{long_comment}\n|\"\"%\"\" КАК Совпало\";\n{steps}Возврат СтрЗаменить(Т, \"&Маска\", \"&ДругаяМаска\");\nКонецФункции\n",
        ),
    );
    let r6 = file_diagnostics_result(&db6, file6, &cfg);
    assert!(r6.diagnostics.is_empty(), "exhausted scan budget must suppress unproven finding");
    assert_eq!(
        r6.completeness,
        DiagnosticsCompleteness::Incomplete {
            reason: ide_diagnostics::DiagnosticsIncompleteReason::QueryTextFlow,
        }
    );

    // `СтрШаблон` also meters the same 16 MiB scan budget on huge LIKE pattern slices.
    let (_tmp7, mut db7, file7, _) = extension_database("");
    let tmpl_steps: String = (0..260).map(|i| format!("К{i} = СтрШаблон(Т, \"x\");\n")).collect();
    db7.set_file_text(
        file7,
        &format!(
            "Функция Тест()\nТ = \"ВЫБРАТЬ &Имя ПОДОБНО &Маска +{long_comment}\n|\"\"%\"\" КАК Совпало\";\n{tmpl_steps}Возврат СтрЗаменить(Т, \"&Маска\", \"&ДругаяМаска\");\nКонецФункции\n",
        ),
    );
    let r7 = file_diagnostics_result(&db7, file7, &cfg);
    assert!(r7.diagnostics.is_empty(), "exhausted StrTemplate scan budget must suppress finding");
    assert_eq!(
        r7.completeness,
        DiagnosticsCompleteness::Incomplete {
            reason: ide_diagnostics::DiagnosticsIncompleteReason::QueryTextFlow,
        }
    );

    // `СтрШаблон` template-layout scans when embedding a query value arg also meter the scan budget.
    let (_tmp8, mut db8, file8, _) = extension_database("");
    let pad = "a".repeat(15_000);
    let embed_steps = "К = СтрШаблон(Ш, Т, 2, 3, 4, 5, 6, 7, 8, 9, 10);\n".repeat(1_200);
    db8.set_file_text(
        file8,
        &format!(
            "Функция Тест()\nТ = \"ВЫБРАТЬ &Имя ПОДОБНО &Маска + \"\"%\"\" КАК Совпало\";\nШ = \"{pad}%1%2%3%4%5%6%7%8%9%10\";\n{embed_steps}Возврат Новый Запрос(Т);\nКонецФункции\n",
        ),
    );
    let r8 = file_diagnostics_result(&db8, file8, &cfg);
    assert_eq!(
        r8.completeness,
        DiagnosticsCompleteness::Incomplete {
            reason: ide_diagnostics::DiagnosticsIncompleteReason::QueryTextFlow,
        }
    );
}
