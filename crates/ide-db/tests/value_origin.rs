//! End to end: BSL source -> shipped platform data -> inference -> `ValueOriginWalk`.
//!
//! Lives in `ide-db` because it is the first crate that owns a full database; `hir-ty` cannot
//! build one (the dependency points the other way). A synthetic signature would not prove the
//! chain "overlay record -> loaded facts -> `CallParam` -> the walk", so every case here
//! resolves its calls through the shipped data.
//!
//! The batch comparison query is tested here for the same reason: its globals and its keys are
//! body-local ids, so it is asked through `SalsaProvider` at the ids this setup built.

use std::sync::Arc;

use hir::{
    Body, DefDatabase, DefWithBodyId, Expr, ExprId, HirDatabase, IdConversion, MethodId,
    MethodIdInput, ModuleId, Name, Stmt, TextFact,
};
use hir_ty::value_origin::{Unproven, ValueOrigin};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::provider::AnalysisProvider;
use ide_db::RootDatabaseImpl;
use ide_db::SalsaProvider;
use rustc_hash::{FxHashMap, FxHashSet};
use test_fixture::Fixture;
use vfs::FileId;

use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::TypeKind;

fn setup(source: &str) -> (RootDatabaseImpl, FileId) {
    setup_at("CommonModules/Caller/Ext/Module.bsl", source)
}

fn setup_at(path: &str, source: &str) -> (RootDatabaseImpl, FileId) {
    let fixture = Fixture::parse(&format!("//- /project/{path}\n{source}"));
    let mut db = RootDatabaseImpl::new();
    // Without a configuration root the application-module exports are unknown, not empty.
    db.set_all_config_paths(vec![(None, "/project".into())], None);
    let mut file_set = vfs::FileSet::default();
    for (file_id, file) in &fixture.files {
        file_set.insert(*file_id, file.path.clone());
        db.set_file_text(*file_id, &file.content);
    }
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    for file_id in fixture.files.keys() {
        db.set_file_source_root(*file_id, SourceRootId(0));
    }
    let file = fixture.files.keys().copied().next().expect("one file");
    (db, file)
}

fn method(db: &RootDatabaseImpl, file_id: FileId, name: &str) -> MethodId {
    db.symbol_tree(ModuleId::new(file_id))
        .find_method(&Name::new(name))
        .unwrap_or_else(|| panic!("method `{name}`"))
        .id
}

/// The origin of the value assigned to `Итог` by its LAST assignment in procedure `П`.
fn origin(source: &str) -> ValueOrigin {
    let (db, file_id) = setup(source);
    let mid = method(&db, file_id, "П");
    let input = MethodIdInput::new(&db, mid);
    let body = db.method_body_ref(input);
    let value = assigned_value(body, "Итог");
    hir_ty::value_origin::value_origin_of(&db, file_id, DefWithBodyId::Method(mid.local_id), value)
}

/// The origin of the local `Имя` as read inside the condition of the first `Если` / `Пока` of
/// procedure `П` that reads it: a read at a header, which is not a statement of any block.
fn origin_in_condition(source: &str) -> ValueOrigin {
    let (db, file_id) = setup(source);
    let mid = method(&db, file_id, "П");
    let input = MethodIdInput::new(&db, mid);
    let body = db.method_body_ref(input);
    let is_header = |id| {
        body.enclosing_stmt(id)
            .is_some_and(|stmt| matches!(body.stmt(stmt), Stmt::If(_) | Stmt::While { .. }))
    };
    let read = body
        .exprs_iter()
        .filter(|(id, expr)| matches!(expr, Expr::Path(n) if n.as_str() == "Имя") && is_header(*id))
        .map(|(id, _)| id)
        .next()
        .expect("a read of Имя in an Если or Пока condition");
    hir_ty::value_origin::value_origin_of(&db, file_id, DefWithBodyId::Method(mid.local_id), read)
}

const TEXT: ValueOrigin = ValueOrigin::TypeNameText;
const OTHER: ValueOrigin = ValueOrigin::Other;

#[test]
fn anchor_premise_inference_types_typznch_as_type_descriptor() {
    let (db, file_id) = setup("Процедура П(О)\n    Х = ТипЗнч(О);\nКонецПроцедуры\n");
    let mid = method(&db, file_id, "П");
    let input = MethodIdInput::new(&db, mid);
    let infer = db.infer_method_ref(input);
    let body = db.method_body_ref(input);
    let call = body
        .exprs_iter()
        .find_map(|(id, expr)| match expr {
            Expr::Call { callee, .. }
                if matches!(body.expr_idx(*callee), Expr::Path(n) if n.as_str() == "ТипЗнч") =>
            {
                Some(id)
            }
            _ => None,
        })
        .expect("the ТипЗнч call");
    let ty = *infer.expr_types.get(&call).expect("the call is typed");
    let kernel: &dyn TypeKernelDb = &db;
    assert!(
        matches!(kernel.lookup_type(ty), TypeKind::TypeDescriptor),
        "ТипЗнч is typed {:?}, not TypeDescriptor (the platform type Тип)",
        kernel.lookup_type(ty)
    );
}

#[test]
fn direct_call_resolves_through_the_shipped_data() {
    assert_eq!(origin("Процедура П(О)\n    Итог = Строка(ТипЗнч(О));\nКонецПроцедуры\n"), TEXT);
}

#[test]
fn through_a_local() {
    let src = "Процедура П(О)\n    Имя = Строка(ТипЗнч(О));\n    Итог = Имя;\nКонецПроцедуры\n";
    assert_eq!(origin(src), TEXT);
}

#[test]
fn parameter_assigned_in_a_branch_is_other() {
    let src = "Процедура П(О)\n    Имя = Строка(ТипЗнч(О));\n    Если О = 1 Тогда\n        Имя = О;\n    КонецЕсли;\n    Итог = Имя;\nКонецПроцедуры\n";
    assert_eq!(origin(src), OTHER);
}

#[test]
fn a_by_value_global_between_write_and_use_keeps_the_verdict() {
    // СтрДлина takes its argument by value and is not among the 23 functions the passing
    // attestation excludes (checked against `unverified_functions` of the shipped overlay).
    let src = "Процедура П(О)\n    Имя = Строка(ТипЗнч(О));\n    Длина = СтрДлина(Имя);\n    Итог = Имя;\nКонецПроцедуры\n";
    assert_eq!(origin(src), TEXT);
}

#[test]
fn a_call_proven_by_reference_is_rewritten() {
    let src = "Процедура П(О)\n    Имя = Строка(ТипЗнч(О));\n    ВвестиСтроку(Имя);\n    Итог = Имя;\nКонецПроцедуры\n";
    assert_eq!(origin(src), ValueOrigin::Unproven(Unproven::Rewritten));
}

#[test]
fn an_unattested_global_leaves_the_direction_unknown() {
    // ОткрытьФорму is one of the 23 variant-bearing functions the attestation excludes: its
    // parameters carry no passing record, so the call is neither by-value nor by-reference.
    let src = "Процедура П(О)\n    Имя = Строка(ТипЗнч(О));\n    ОткрытьФорму(Имя);\n    Итог = Имя;\nКонецПроцедуры\n";
    assert_eq!(origin(src), ValueOrigin::Unproven(Unproven::RewriteDirectionUnknown));
}

#[test]
fn an_unresolved_callee_leaves_the_direction_unknown() {
    let src = "Процедура П(О)\n    Имя = Строка(ТипЗнч(О));\n    НеизвестнаяПроцедура(Имя);\n    Итог = Имя;\nКонецПроцедуры\n";
    assert_eq!(origin(src), ValueOrigin::Unproven(Unproven::RewriteDirectionUnknown));
}

#[test]
fn an_unresolved_call_as_the_written_value_is_opaque() {
    let src = "Процедура П(О)\n    Имя = НеизвестнаяФункция(О);\n    Итог = Имя;\nКонецПроцедуры\n";
    assert_eq!(origin(src), ValueOrigin::Unproven(Unproven::OpaqueDefinition));
}

#[test]
fn execute_is_rewritten_not_a_matter_of_direction() {
    let src = "Процедура П(О)\n    Имя = Строка(ТипЗнч(О));\n    Выполнить(\"Имя = 1\");\n    Итог = Имя;\nКонецПроцедуры\n";
    assert_eq!(origin(src), ValueOrigin::Unproven(Unproven::Rewritten));
}

#[test]
fn text_transformations_keep_the_verdict() {
    assert_eq!(
        origin("Процедура П(О)\n    Итог = ВРег(Строка(ТипЗнч(О)));\nКонецПроцедуры\n"),
        TEXT
    );
}

#[test]
fn a_result_not_following_the_text_is_other() {
    assert_eq!(
        origin("Процедура П(О)\n    Итог = СтрДлина(Строка(ТипЗнч(О)));\nКонецПроцедуры\n"),
        OTHER
    );
}

#[test]
fn one_branch_a_type_name_the_other_a_literal_is_other() {
    let src = "Процедура П(О)\n    Если О = 1 Тогда\n        Имя = Строка(ТипЗнч(О));\n    Иначе\n        Имя = \"текст\";\n    КонецЕсли;\n    Итог = Имя;\nКонецПроцедуры\n";
    assert_eq!(origin(src), OTHER);
}

#[test]
fn other_wins_over_an_unproven_definition() {
    let src = "Процедура П(О)\n    Если О = 1 Тогда\n        Имя = \"текст\";\n    Иначе\n        Имя = НеизвестнаяФункция(О);\n    КонецЕсли;\n    Итог = Имя;\nКонецПроцедуры\n";
    assert_eq!(origin(src), OTHER);
}

#[test]
fn a_value_defined_through_itself_stops_the_walk() {
    let src = "Процедура П(О)\n    Имя = Строка(ТипЗнч(О));\n    Пока О = 1 Цикл\n        Имя = ВРег(Имя);\n    КонецЦикла;\n    Итог = Имя;\nКонецПроцедуры\n";
    assert_eq!(origin(src), ValueOrigin::Unproven(Unproven::WalkLimit));
}

#[test]
fn a_module_variable_is_other() {
    let src = "Перем Глобальная;\n\nПроцедура П(О)\n    Итог = Глобальная;\nКонецПроцедуры\n";
    assert_eq!(origin(src), OTHER);
}

#[test]
fn a_literal_is_other() {
    assert_eq!(origin("Процедура П(О)\n    Итог = \"текст\";\nКонецПроцедуры\n"), OTHER);
}

#[test]
fn a_type_description_is_not_a_type_name_text() {
    // `ОписаниеТипов` is a different notion from the platform type `Тип`: the anchor must not
    // swallow it.
    let src = "Процедура П(О)
    Итог = Строка(Новый ОписаниеТипов(\"Строка\"));
КонецПроцедуры
";
    assert_ne!(origin(src), TEXT);
    assert_eq!(origin(src), OTHER);
}

#[test]
fn a_read_in_an_if_condition_is_walked() {
    let src = "Процедура П(О)
    Имя = Строка(ТипЗнч(О));
    Если Имя = \"X\" Тогда
    КонецЕсли;
КонецПроцедуры
";
    assert_eq!(origin_in_condition(src), TEXT);
}

#[test]
fn a_read_in_a_while_condition_is_walked() {
    let src = "Процедура П(О)
    Имя = Строка(ТипЗнч(О));
    Пока Имя = \"X\" Цикл
        Прервать;
    КонецЦикла;
КонецПроцедуры
";
    assert_eq!(origin_in_condition(src), TEXT);
}

#[test]
fn one_branch_a_type_name_the_other_a_literal_read_in_a_later_condition_is_other() {
    let src = "Процедура П(О)
    Если О = 1 Тогда
        Имя = Строка(ТипЗнч(О));
    Иначе
        Имя = \"текст\";
    КонецЕсли;
    Если Имя = \"X\" Тогда
    КонецЕсли;
КонецПроцедуры
";
    assert_eq!(origin_in_condition(src), OTHER);
}

/// The one operand a comparison-side query asks about: the value assigned to `target` by its
/// LAST assignment in the method.
fn assigned_value(body: &Body, target: &str) -> ExprId {
    body.stmts_iter()
        .filter_map(|(_, stmt)| match stmt {
            Stmt::Assign { target: assigned, value }
                if matches!(
                    body.expr_idx(*assigned),
                    Expr::Path(name) if name.as_str() == target
                ) =>
            {
                Some(ExprId::from_idx(*value))
            }
            _ => None,
        })
        .next_back()
        .unwrap_or_else(|| panic!("no assignment to `{target}`"))
}

fn equality_operands(body: &Body) -> [ExprId; 2] {
    body.exprs_iter()
        .find_map(|(_, expr)| match expr {
            Expr::BinaryOp { lhs, rhs, op: hir::BinaryOp::Eq } => {
                Some([ExprId::from_idx(*lhs), ExprId::from_idx(*rhs)])
            }
            _ => None,
        })
        .expect("equality in condition")
}

/// The batch comparison query at real IDs: one method's body and owner, the platform calls
/// proven in that same body, and the provider answering both the single-expression query and
/// the operand batch.
struct Batch<'a> {
    file_id: FileId,
    owner: DefWithBodyId,
    body: &'a Arc<Body>,
    globals: FxHashSet<ExprId>,
    provider: SalsaProvider<'a>,
}

impl<'a> Batch<'a> {
    fn for_method(db: &'a RootDatabaseImpl, file_id: FileId, name: &str) -> Self {
        let mid = method(db, file_id, name);
        let owner = DefWithBodyId::Method(mid.local_id);
        let provider = SalsaProvider::new(db, None);
        let globals = provider.unshadowed_platform_global_calls(file_id, owner);
        let body = db.method_body_ref(MethodIdInput::new(db, mid));
        Self { file_id, owner, body, globals, provider }
    }

    fn facts(&self, operands: &[ExprId]) -> FxHashMap<ExprId, TextFact> {
        self.provider.text_comparison_facts(
            self.file_id,
            self.owner,
            self.body,
            &self.globals,
            operands,
        )
    }

    fn last_value_assigned_to(&self, target: &str) -> ExprId {
        assigned_value(self.body, target)
    }

    /// The operand and the facts of the value assigned to `target` by its last assignment.
    fn of_last_assignment_to(&self, target: &str) -> (ExprId, FxHashMap<ExprId, TextFact>) {
        let operand = self.last_value_assigned_to(target);
        (operand, self.facts(&[operand]))
    }
}

#[test]
fn text_facts_by_call_id_marks_the_proven_wrapper() {
    let src = "Процедура П(О)
    Итог = Строка(ТипЗнч(О));
КонецПроцедуры
";
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    assert_eq!(batch.globals.len(), 2);
    let (call, facts) = batch.of_last_assignment_to("Итог");
    assert_eq!(facts, FxHashMap::from_iter([(call, TextFact::TypeNameText)]));
}

#[test]
fn text_facts_by_call_id_marks_wrappers_nested_through_marked_slots() {
    let src = "Процедура П(О)
    Итог = ВРег(СокрЛП(Строка(ТипЗнч(О))));
КонецПроцедуры
";
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (call, facts) = batch.of_last_assignment_to("Итог");
    assert_eq!(facts, FxHashMap::from_iter([(call, TextFact::TypeNameText)]));
}

#[test]
fn text_facts_by_call_id_marks_a_type_name_read_through_a_local() {
    let src = "Процедура П(О)
    Имя = Строка(ТипЗнч(О));
    Итог = Имя;
КонецПроцедуры
";
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (read, facts) = batch.of_last_assignment_to("Итог");
    assert_eq!(facts, FxHashMap::from_iter([(read, TextFact::TypeNameText)]));
}

#[test]
fn text_facts_by_call_id_marks_a_descriptor_kept_through_copies() {
    // The descriptor bit must survive a chain of copies: each read keeps it only while its
    // own inferred type is the platform type AND every definition reaching it proved one.
    let src = "Процедура П(О)
    Т = ТипЗнч(О);
    Копия = Т;
    Итог = Строка(Копия);
КонецПроцедуры
";
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (call, facts) = batch.of_last_assignment_to("Итог");
    assert_eq!(facts, FxHashMap::from_iter([(call, TextFact::TypeNameText)]));
}

#[test]
fn text_facts_by_call_id_wants_the_descriptor_from_every_definition() {
    // The read's inferred type stays the platform type even where a branch assigned the
    // parameter, so the label must come from the definitions, never from that type alone.
    let src = "Процедура П(О)
    Т = ТипЗнч(О);
    Если О = 1 Тогда
        Т = О;
    КонецЕсли;
    Итог = Строка(Т);
КонецПроцедуры
";
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (_, facts) = batch.of_last_assignment_to("Итог");
    assert!(facts.is_empty(), "{facts:?}");
}

#[test]
fn text_facts_by_call_id_stays_silent_for_a_shadowed_wrapper() {
    // A module function of the same name takes the call over, so its callee is not among the
    // platform calls proven for this body, and the batch gives the wrapper no label.
    let src = "Функция Строка(Значение)
    Возврат Значение;
КонецФункции

Процедура П(О)
    Итог = Строка(ТипЗнч(О));
КонецПроцедуры
";
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (_, facts) = batch.of_last_assignment_to("Итог");
    assert!(facts.is_empty(), "{facts:?}");
}

#[test]
fn text_facts_by_call_id_stays_silent_for_a_result_that_is_not_text() {
    let src = "Процедура П(О)
    Итог = СтрДлина(Строка(ТипЗнч(О)));
КонецПроцедуры
";
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (_, facts) = batch.of_last_assignment_to("Итог");
    assert!(facts.is_empty(), "{facts:?}");
}

#[test]
fn text_facts_by_call_id_labels_nothing_for_a_bare_type_descriptor() {
    // The platform type is the source of a name, never a label of its own.
    let src = "Процедура П(О)
    Итог = ТипЗнч(О);
КонецПроцедуры
";
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (_, facts) = batch.of_last_assignment_to("Итог");
    assert!(facts.is_empty(), "{facts:?}");
}

#[test]
fn text_facts_by_call_id_stays_silent_for_a_rejected_call() {
    // No argument for the marked slot: the call resolves to nothing the batch can read.
    let src = "Процедура П(О)
    Итог = Строка();
КонецПроцедуры
";
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (_, facts) = batch.of_last_assignment_to("Итог");
    assert!(facts.is_empty(), "{facts:?}");
}

#[test]
fn legacy_origins_see_no_facts_of_their_own() {
    assert_eq!(origin("Процедура П(О)\n    Итог = \"Д\";\nКонецПроцедуры\n"), OTHER);
    assert_eq!(origin("Процедура П(О)\n    Итог = НСтр(\"ru='Д'\");\nКонецПроцедуры\n"), OTHER);
    assert_eq!(
        origin("Процедура П(О)\n    Итог = СтрДлина(Строка(ТипЗнч(О)));\nКонецПроцедуры\n"),
        OTHER
    );
    assert_eq!(
        origin("Процедура П(О)\n    Итог = ВРег(Строка(ТипЗнч(О)));\nКонецПроцедуры\n"),
        TEXT
    );
    assert_eq!(origin("Процедура П(О)\n    Итог = ВРег(\"x\");\nКонецПроцедуры\n"), OTHER);
}

#[test]
fn the_batch_checks_a_shadowed_sources_identity_not_just_the_inferred_type() {
    // Even when the module's own `ТипЗнч` returns `Тип` (so the single-expression query
    // answers from the inferred type alone), the batch refuses, because the callee proven
    // for this body is the module's own function rather than the platform global.
    let src = "// Возвращаемое значение:
//  Тип
Функция ТипЗнч(А)
    Возврат Тип(\"Строка\");
КонецФункции

Процедура П(О)
    Итог = Строка(ТипЗнч(О));
КонецПроцедуры
";
    assert_eq!(origin(src), TEXT);
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (_, facts) = batch.of_last_assignment_to("Итог");
    assert!(facts.is_empty(), "{facts:?}");
}

#[test]
fn without_shadowing_both_queries_confirm_the_name() {
    let src = "Процедура П(О)
    Итог = Строка(ТипЗнч(О));
КонецПроцедуры
";
    assert_eq!(origin(src), TEXT);
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (call, facts) = batch.of_last_assignment_to("Итог");
    assert_eq!(facts, FxHashMap::from_iter([(call, TextFact::TypeNameText)]));
}

#[test]
fn literal_on_every_path_through_copies() {
    let src = "Процедура П(О)
    Фраза = \"Д\";
    Копия = Фраза;
    X = Копия;
КонецПроцедуры
";
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (read, facts) = batch.of_last_assignment_to("X");
    assert_eq!(facts, FxHashMap::from_iter([(read, TextFact::LiteralText)]));
}

#[test]
fn literal_on_every_path_with_different_strings_per_branch() {
    // The proof is about the SOURCE of the value: two literals that differ in their text
    // still give one on every path.
    let src = "Процедура П(О)
    Если О = 1 Тогда
        Фраза = \"Д\";
    Иначе
        Фраза = \"Документ\";
    КонецЕсли;
    Итог = Фраза;
КонецПроцедуры
";
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (read, facts) = batch.of_last_assignment_to("Итог");
    assert_eq!(facts, FxHashMap::from_iter([(read, TextFact::LiteralText)]));
}

#[test]
fn literal_on_every_path_needs_a_literal_in_each_branch() {
    let foreign = [
        "О",                     // a parameter
        "1",                     // a number
        "Строка(ТипЗнч(О))",     // a proven type name
        "НеизвестнаяФункция(О)", // a call the walk cannot resolve
    ];
    for value in foreign {
        for (first, second) in [("\"Д\"", value), (value, "\"Д\"")] {
            let src = format!(
                "Процедура П(О)\n    Если О = 1 Тогда\n        Фраза = {first};\n    Иначе\n        Фраза = {second};\n    КонецЕсли;\n    Итог = Фраза;\nКонецПроцедуры\n"
            );
            let (db, file_id) = setup(&src);
            let batch = Batch::for_method(&db, file_id, "П");
            let (_, facts) = batch.of_last_assignment_to("Итог");
            assert!(facts.is_empty(), "branches `{first}` / `{second}`: {facts:?}");
        }
    }
}

#[test]
fn literal_on_every_path_without_an_else_is_unproven() {
    // The read also sees the path that entered the body, where the name holds nothing.
    let src = "Процедура П(О)
    Если О = 1 Тогда
        Фраза = \"Д\";
    КонецЕсли;
    Итог = Фраза;
КонецПроцедуры
";
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (_, facts) = batch.of_last_assignment_to("Итог");
    assert!(facts.is_empty(), "{facts:?}");
}

#[test]
fn literal_on_every_path_treats_a_module_variable_as_other() {
    let src = "Перем Глобальная;

Процедура П(О)
    Если О = 1 Тогда
        Фраза = \"Д\";
    Иначе
        Фраза = Глобальная;
    КонецЕсли;
    Итог = Фраза;
КонецПроцедуры
";
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (_, facts) = batch.of_last_assignment_to("Итог");
    assert!(facts.is_empty(), "{facts:?}");
}

#[test]
fn literal_on_every_path_stops_at_a_self_defined_loop_value() {
    // The loop's back edge makes the read's own assignment one of its definitions.
    let src = "Процедура П(О)
    Фраза = \"Д\";
    Пока О = 1 Цикл
        Фраза = Фраза;
    КонецЦикла;
    Итог = Фраза;
КонецПроцедуры
";
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (_, facts) = batch.of_last_assignment_to("Итог");
    assert!(facts.is_empty(), "{facts:?}");
}

#[test]
fn literal_on_every_path_ends_at_the_depth_cap() {
    let chain = (1..=18)
        .map(|step| {
            let previous = step - 1;
            match step {
                1 => "    Цепь1 = \"Д\";\n".to_owned(),
                _ => format!("    Цепь{step} = Цепь{previous};\n"),
            }
        })
        .collect::<String>();
    let src = format!("Процедура П(О)\n{chain}    Итог = Цепь18;\nКонецПроцедуры\n");
    let (db, file_id) = setup(&src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (_, facts) = batch.of_last_assignment_to("Итог");
    assert!(facts.is_empty(), "{facts:?}");
}

#[test]
fn a_deep_root_leaves_a_short_one_untouched_in_the_same_batch() {
    // Each operand starts its own walk: the depth the long chain spent must not poison the
    // short one, even though both trace back to the same tail.
    let mut src = String::from("Процедура П(О)\n    Цепь1 = \"Д\";\n");
    for step in 2..=18 {
        let previous = step - 1;
        src.push_str(&format!("    Цепь{step} = Цепь{previous};\n"));
    }
    src.push_str("    Первый = Цепь18;\n    Второй = Цепь4;\nКонецПроцедуры\n");
    let (db, file_id) = setup(&src);
    let batch = Batch::for_method(&db, file_id, "П");
    let deep = batch.last_value_assigned_to("Первый");
    let short = batch.last_value_assigned_to("Второй");
    let facts = batch.facts(&[deep, short]);
    assert_eq!(facts, FxHashMap::from_iter([(short, TextFact::LiteralText)]));
}

#[test]
fn repeated_reads_share_by_value_writes_without_losing_the_literal() {
    let src = format!(
        "Процедура П(О)\nФраза = \"Д\";\n{}{}КонецПроцедуры",
        "Длина = СтрДлина(Фраза);\n".repeat(100),
        "Если Фраза = О Тогда КонецЕсли;\n".repeat(100),
    );
    let (db, file) = setup(&src);
    let batch = Batch::for_method(&db, file, "П");
    let ids: Vec<_> = batch
        .body
        .exprs_iter()
        .filter_map(|(_, expr)| match expr {
            Expr::BinaryOp { lhs, .. } => Some(ExprId::from_idx(*lhs)),
            _ => None,
        })
        .collect();
    assert_eq!(ids.len(), 100);
    let facts = batch.facts(&ids);
    assert!(ids.iter().all(|id| facts.get(id) == Some(&TextFact::LiteralText)));
}

#[test]
fn writes_at_literal_read_survive_a_by_value_global_between_write_and_use() {
    let src = "Процедура П(О)
    Фраза = \"Д\";
    Длина = СтрДлина(Фраза);
    X = Фраза;
КонецПроцедуры
";
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (read, facts) = batch.of_last_assignment_to("X");
    assert_eq!(facts, FxHashMap::from_iter([(read, TextFact::LiteralText)]));
}

#[test]
fn writes_at_literal_read_after_the_read_or_in_a_dead_branch_change_nothing() {
    let after = "Процедура П(О)
    Фраза = \"Д\";
    X = Фраза;
    Фраза = О;
КонецПроцедуры
";
    // A write only dead code performs reaches no read at all.
    let dead = "Процедура П(О)
    Фраза = \"Д\";
    Если О = 1 Тогда
        X = Фраза;
    Иначе
        Возврат;
        Фраза = О;
    КонецЕсли;
КонецПроцедуры
";
    for src in [after, dead] {
        let (db, file_id) = setup(src);
        let batch = Batch::for_method(&db, file_id, "П");
        let (read, facts) = batch.of_last_assignment_to("X");
        assert_eq!(facts, FxHashMap::from_iter([(read, TextFact::LiteralText)]), "{src:?}");
    }
}

#[test]
fn writes_at_literal_read_before_the_read_kill_the_proof() {
    let writes = [
        "ВвестиСтроку(Фраза);",         // proven by reference
        "НеизвестнаяПроцедура(Фраза);", // direction unknown
        "Выполнить(\"Фраза = 1\");",    // certainly writes
    ];
    for write in writes {
        let src = format!(
            "Процедура П(О)\n    Фраза = \"Д\";\n    {write}\n    X = Фраза;\nКонецПроцедуры\n"
        );
        let (db, file_id) = setup(&src);
        let batch = Batch::for_method(&db, file_id, "П");
        let (_, facts) = batch.of_last_assignment_to("X");
        assert!(facts.is_empty(), "`{write}`: {facts:?}");
    }
}

#[test]
fn writes_at_literal_read_reach_the_exception_handler() {
    // The handler runs after the failing statement, so a proven by-reference write before
    // the raising call is what the handler really sees; a call with no bare-name argument
    // leaves the literal written before the try intact.
    let survives = "Процедура П(О)
    Фраза = \"Д\";
    Попытка
        Ф();
    Исключение
        X = Фраза;
    КонецПопытки;
КонецПроцедуры
";
    let rewritten = "Процедура П(О)
    Фраза = \"Д\";
    Попытка
        ВвестиСтроку(Фраза);
        Ф();
    Исключение
        X = Фраза;
    КонецПопытки;
КонецПроцедуры
";
    let (db, file_id) = setup(survives);
    let batch = Batch::for_method(&db, file_id, "П");
    let (read, facts) = batch.of_last_assignment_to("X");
    assert_eq!(facts, FxHashMap::from_iter([(read, TextFact::LiteralText)]));
    let (db, file_id) = setup(rewritten);
    let batch = Batch::for_method(&db, file_id, "П");
    let (_, facts) = batch.of_last_assignment_to("X");
    assert!(facts.is_empty(), "{facts:?}");
}

#[test]
fn a_by_reference_shadow_of_a_by_value_global_kills_the_proof() {
    // The corpus marks the platform СтрДлина as by-value, but the module's own function
    // takes the call over and its parameter is not `Знач`.
    let src = "Функция СтрДлина(Длинное)
    Возврат 0;
КонецФункции

Процедура П(О)
    Фраза = \"Д\";
    Длина = СтрДлина(Фраза);
    X = Фраза;
КонецПроцедуры
";
    let (db, file_id) = setup(src);
    let batch = Batch::for_method(&db, file_id, "П");
    let (_, facts) = batch.of_last_assignment_to("X");
    assert!(facts.is_empty(), "{facts:?}");
}

#[test]
fn localized_literal_source() {
    for (body, literal) in [
        ("Итог = НСтр(\"ru='Д'\");", true),
        ("Итог = NStr(\"en='D'\", \"en\");", true),
        ("Фраза = НСтр(\"ru='Д'\"); Итог = Фраза;", true),
        (
            "Если О Тогда Фраза = НСтр(\"ru='Д'\"); Иначе Фраза = \"Д\"; КонецЕсли; Итог = Фраза;",
            true,
        ),
        ("Описание = \"ru='Д'\"; Итог = НСтр(Описание);", false),
        ("Итог = НСтр(О, \"ru\");", false),
        ("Итог = НСтр(, \"ru\");", false),
        ("Итог = НСтр(\"ru=\" + \"'Д'\");", false),
        ("Итог = ВРег(\"x\");", false),
    ] {
        let (db, file) = setup(&format!("Процедура П(О)\n{body}\nКонецПроцедуры"));
        let batch = Batch::for_method(&db, file, "П");
        let (id, facts) = batch.of_last_assignment_to("Итог");
        assert_eq!(facts.get(&id).copied(), literal.then_some(TextFact::LiteralText), "{body}");
    }
}

#[test]
fn directed_search_inputs() {
    for (expression, expected) in [
        ("Найти(Имя, Фраза)", Some(TextFact::NumericSearch)),
        ("СтрНачинаетсяС(Имя, Фраза)", Some(TextFact::PredicateSearch)),
        ("StrEndsWith(Имя, NStr(\"en='D'\"))", Some(TextFact::PredicateSearch)),
        ("Найти(Фраза, Имя)", None),
        ("Найти(Фраза, Фраза)", None),
        ("Найти(Имя, О)", None),
        ("Найти(Имя, )", None),
        ("Найти(, Фраза)", None),
        ("СтрДлина(Имя)", None),
        ("Найти(Смешанный, Фраза)", None),
        ("Найти(Имя, Смешанный)", None),
    ] {
        let (db, file) = setup(&format!("Процедура П(О)\nИмя = Строка(ТипЗнч(О)); Фраза = \"Д\";\nЕсли О Тогда Смешанный = Имя; Иначе Смешанный = Фраза; КонецЕсли;\nИтог = {expression};\nКонецПроцедуры"));
        let mut batch = Batch::for_method(&db, file, "П");
        let call = batch.last_value_assigned_to("Итог");
        let facts = batch.facts(&[]);
        assert_eq!(facts.get(&call).copied(), expected, "{expression}");
        assert_eq!(facts.len(), usize::from(expected.is_some()));
        batch.globals.clear();
        assert!(batch.facts(&[call]).is_empty());
    }
}

#[test]
fn search_requires_the_result_type_on_the_call_not_the_callee() {
    use bsl_types::builders::Builders;
    let (db, file) =
        setup("Процедура П(О)\nИтог = Найти(Строка(ТипЗнч(О)), \"Д\");\nКонецПроцедуры");
    let batch = Batch::for_method(&db, file, "П");
    let call = batch.last_value_assigned_to("Итог");
    let Expr::Call { callee, .. } = batch.body.expr(call) else { unreachable!() };
    let flow = hir::BodyFlow::detached(Arc::clone(batch.body), true);
    let hir::InferOwnerResult::Method(original) = batch.provider.infer_owner(file, batch.owner)
    else {
        unreachable!()
    };
    let mut result = (*original).clone();
    let number = result.expr_types.remove(&call).unwrap();
    result.expr_types.insert(ExprId::from_idx(*callee), number);
    for ty in
        [None, Some(db.unknown()), Some(db.string(None, false)), Some(db.boolean()), Some(number)]
    {
        if let Some(ty) = ty {
            result.expr_types.insert(call, ty);
        }
        let infer = hir::InferOwnerResult::Method(Arc::new(result.clone()));
        let facts = hir::text_comparison_facts(&db, &flow, &infer, &batch.globals, &[call]);
        let expected = match ty.map(|id| db.lookup_type(id)) {
            Some(TypeKind::Number(_)) => Some(TextFact::NumericSearch),
            Some(TypeKind::Boolean) => Some(TextFact::PredicateSearch),
            _ => None,
        };
        assert_eq!(facts.get(&call).copied(), expected);
    }
}

#[test]
fn prefix_is_only_a_requested_call_not_a_complete_name() {
    let source = "Процедура П(О)\nИтог = Лев(Строка(ТипЗнч(О)), 1);\nЕсли Итог = \"Д\" Тогда КонецЕсли;\nКонецПроцедуры";
    assert_eq!(origin(source), OTHER);
    let (db, file) = setup(source);
    let mut batch = Batch::for_method(&db, file, "П");
    let call = batch.last_value_assigned_to("Итог");
    let [read, _] = equality_operands(batch.body);
    assert_eq!(batch.facts(&[call, read]), FxHashMap::from_iter([(call, TextFact::Prefix)]));
    assert!(batch.facts(&[]).is_empty());
    batch.globals.clear();
    assert!(batch.facts(&[call]).is_empty());
    for args in ["Строка(ТипЗнч(О))", "Строка(ТипЗнч(О)),", ", 1", "О, 1", "\"Д\", 1"]
    {
        let (db, file) = setup(&format!("Процедура П(О)\nИтог = Лев({args});\nКонецПроцедуры"));
        let batch = Batch::for_method(&db, file, "П");
        assert!(batch.of_last_assignment_to("Итог").1.is_empty(), "{args}");
    }
}

#[test]
fn numeric_search_is_not_a_property_of_the_local() {
    let (db, file) = setup("Процедура П(О)\nПоз = Найти(Строка(ТипЗнч(О)), \"Д\");\nЕсли Поз = 0 Тогда КонецЕсли;\nКонецПроцедуры");
    let batch = Batch::for_method(&db, file, "П");
    let call = batch.last_value_assigned_to("Поз");
    assert_eq!(
        batch.facts(&equality_operands(batch.body)),
        FxHashMap::from_iter([(call, TextFact::NumericSearch)])
    );
}

#[test]
fn a_write_on_the_read_statement_itself_kills_the_proof() {
    // The by-reference call sits inside the statement that also holds the read: it may run
    // before the read does. The platform by-value СтрДлина writes nothing and stays a proof.
    let rewritten = "Процедура П(О)
    Фраза = \"Д\";
    Если Строка(ТипЗнч(ВвестиСтроку(Фраза))) = Фраза Тогда КонецЕсли;
КонецПроцедуры
";
    let by_value = "Процедура П(О)
    Фраза = \"Д\";
    Если Строка(ТипЗнч(СтрДлина(Фраза))) = Фраза Тогда КонецЕсли;
КонецПроцедуры
";
    for (src, proven) in [(rewritten, false), (by_value, true)] {
        let (db, file_id) = setup(src);
        let batch = Batch::for_method(&db, file_id, "П");
        let [_, read] = equality_operands(batch.body);
        let facts = batch.facts(&[read]);
        if proven {
            assert_eq!(facts, FxHashMap::from_iter([(read, TextFact::LiteralText)]), "{src:?}");
        } else {
            assert!(facts.is_empty(), "{src:?} {facts:?}");
        }
    }
}

#[test]
fn single_query_keeps_every_preprocessor_path() {
    let src = "Процедура П(О)
    Фраза = Строка(ТипЗнч(О));
#Если Сервер Тогда
    Фраза = О;
#КонецЕсли
    Итог = Фраза;
КонецПроцедуры
";
    let (db, file_id) = setup_at("Ext/ManagedApplicationModule.bsl", src);
    let mid = method(&db, file_id, "П");
    let input = MethodIdInput::new(&db, mid);
    let body = db.method_body_ref(input);
    let read = assigned_value(body, "Итог");
    assert_eq!(
        hir_ty::value_origin::value_origin_of(
            &db,
            file_id,
            DefWithBodyId::Method(mid.local_id),
            read
        ),
        OTHER
    );
}

#[test]
fn single_query_keeps_proven_by_reference_user_write() {
    let src = "Процедура Сменить(Арг)
    Арг = \"другое\";
КонецПроцедуры
Процедура П(О)
    Имя = Строка(ТипЗнч(О));
    Сменить(Имя);
    Итог = Имя;
КонецПроцедуры
";
    assert_eq!(origin(src), ValueOrigin::Unproven(Unproven::Rewritten));
}

#[test]
fn single_query_keeps_norm_name_locality_for_context_case_folding() {
    let src = "Процедура П(О)
    Перем ΟΣ;
    οσ = Строка(ТипЗнч(О));
    Итог = ΟΣ;
КонецПроцедуры
";
    assert_eq!(origin(src), TEXT);
}

#[test]
fn single_query_names_do_not_follow_a_jump_to_an_excluded_label() {
    let src = "Процедура П(О)
    Перем Имя;
    Имя = Строка(ТипЗнч(О));
#Если Клиент Тогда
    Перейти ~Цель;
#КонецЕсли
    Возврат;
#Если Не Клиент Тогда
~Цель:
    Счет = 1;
#Иначе
~Цель:
    Имя = \"другое\";
#КонецЕсли
    Итог = Имя;
КонецПроцедуры
";
    let (db, file_id) = setup_at("Ext/ManagedApplicationModule.bsl", src);
    let mid = method(&db, file_id, "П");
    let input = MethodIdInput::new(&db, mid);
    let body = db.method_body_ref(input);
    let read = assigned_value(body, "Итог");
    assert_eq!(
        hir_ty::value_origin::value_origin_of(
            &db,
            file_id,
            DefWithBodyId::Method(mid.local_id),
            read
        ),
        OTHER
    );
}

#[test]
fn public_walk_constructor_resolves_locals_from_the_inference_result() {
    for src in [
        "Процедура П(О)
    Имя = Строка(ТипЗнч(О));
    Итог = Имя;
КонецПроцедуры
",
        "Процедура П(О)
    οσ = Строка(ТипЗнч(О));
    Итог = ΟΣ;
КонецПроцедуры
",
        "Процедура П(О)
    ος = 1;
    ΟΣ = Строка(ТипЗнч(О));
    Итог = ΟΣ;
КонецПроцедуры
",
        "Процедура П(О)
    ΟΣ = 1;
    ος = Строка(ТипЗнч(О));
    Итог = ος;
КонецПроцедуры
",
    ] {
        let (db, file_id) = setup(src);
        let mid = method(&db, file_id, "П");
        let input = MethodIdInput::new(&db, mid);
        let body = db.method_body_ref(input);
        let infer = db.infer_method_ref(input);
        let flow = hir::BodyFlow::detached(Arc::clone(body), true);
        let read = assigned_value(body, "Итог");
        let mut walk = hir_ty::value_origin::ValueOriginWalk::new(
            &db,
            &flow,
            &infer.call_arg_bindings,
            &infer.expr_types,
            &infer.implicit_locals,
        );
        assert_eq!(walk.value_origin_on_every_path(read), TEXT, "{src}");
        assert_eq!(origin(src), TEXT, "{src}");
    }
}

#[test]
fn a_by_reference_parameter_is_not_a_private_local() {
    let src = "Процедура П(ΟΣ, Б)
    ΟΣ = Строка(ТипЗнч(1));
    Б = \"другое\";
    Итог = οσ;
КонецПроцедуры
Процедура Вызов()
    Х = 0;
    П(Х, Х);
КонецПроцедуры
";
    assert_ne!(origin(src), TEXT);
    let (db, file_id) = setup(src);
    let mid = method(&db, file_id, "П");
    let input = MethodIdInput::new(&db, mid);
    let body = db.method_body_ref(input);
    let infer = db.infer_method_ref(input);
    let flow = hir::BodyFlow::detached(Arc::clone(body), true);
    let read = assigned_value(body, "Итог");
    let mut walk = hir_ty::value_origin::ValueOriginWalk::new(
        &db,
        &flow,
        &infer.call_arg_bindings,
        &infer.expr_types,
        &infer.implicit_locals,
    );
    assert_ne!(walk.value_origin_on_every_path(read), TEXT);
}

#[test]
fn a_remote_server_reference_call_is_proven_rewritten() {
    let src = "&НаСервере
Процедура Сменить(Арг)
    Арг = 1;
КонецПроцедуры
&НаКлиенте
Процедура П(О)
    Перем Имя;
    Имя = Строка(ТипЗнч(О));
    Сменить(Имя);
    Итог = Имя;
КонецПроцедуры
";
    let (db, file_id) = setup_at("CommonForms/Форма/Ext/Form/Module.bsl", src);
    let mid = method(&db, file_id, "П");
    let input = MethodIdInput::new(&db, mid);
    let body = db.method_body_ref(input);
    let read = assigned_value(body, "Итог");
    assert_eq!(
        hir_ty::value_origin::value_origin_of(
            &db,
            file_id,
            DefWithBodyId::Method(mid.local_id),
            read
        ),
        ValueOrigin::Unproven(Unproven::Rewritten)
    );
}

#[test]
fn a_type_rejected_call_keeps_the_argument_passing_direction() {
    let src = "// Параметры:
//  Арг - Строка - результат
//  Код - Число - код
Процедура Сменить(Арг, Знач Код) Экспорт
    Арг = 1;
КонецПроцедуры
Процедура П(О)
    Имя = Строка(ТипЗнч(О));
    Сменить(Имя, Новый Массив);
    Итог = Имя;
КонецПроцедуры
";
    assert_eq!(origin(src), ValueOrigin::Unproven(Unproven::Rewritten));
}

#[test]
fn an_unproven_platform_call_does_not_remove_a_possible_write() {
    let src = "Процедура П()
    Перем Фраза;
    Фраза = \"Д\";
    Р = СтрСоединить(Фраза);
    Итог = Фраза;
КонецПроцедуры
";
    let (mut db, file_id) = setup(src);
    db.set_workspace_load_complete(false);
    let batch = Batch::for_method(&db, file_id, "П");
    assert!(batch.globals.is_empty());
    let (read, facts) = batch.of_last_assignment_to("Итог");
    assert_eq!(facts.get(&read), None);
}

#[test]
fn a_missing_parameter_variant_does_not_prove_a_reference_write() {
    let src = "#Если ТонкийКлиент Тогда
Процедура Сменить(Арг)
    Арг = 1;
КонецПроцедуры
#Иначе
Процедура Сменить()
КонецПроцедуры
#КонецЕсли
Процедура П(О)
    Имя = Строка(ТипЗнч(О));
    Сменить(Имя);
    Итог = Имя;
КонецПроцедуры
";
    let (db, file_id) = setup_at("Ext/ManagedApplicationModule.bsl", src);
    let mid = method(&db, file_id, "П");
    let input = MethodIdInput::new(&db, mid);
    let body = db.method_body_ref(input);
    let read = assigned_value(body, "Итог");
    assert_eq!(
        hir_ty::value_origin::value_origin_of(
            &db,
            file_id,
            DefWithBodyId::Method(mid.local_id),
            read
        ),
        ValueOrigin::Unproven(Unproven::RewriteDirectionUnknown)
    );
}

#[test]
fn public_walk_does_not_take_an_index_element_for_the_container() {
    let src = "Процедура П()
    οσ = Новый Массив(1);
    οσ[0] = Строка(ТипЗнч(1));
    Итог = ΟΣ;
КонецПроцедуры
";
    let (db, file_id) = setup(src);
    let mid = method(&db, file_id, "П");
    let input = MethodIdInput::new(&db, mid);
    let body = db.method_body_ref(input);
    let infer = db.infer_method_ref(input);
    let flow = hir::BodyFlow::detached(Arc::clone(body), true);
    let read = assigned_value(body, "Итог");
    let mut walk = hir_ty::value_origin::ValueOriginWalk::new(
        &db,
        &flow,
        &infer.call_arg_bindings,
        &infer.expr_types,
        &infer.implicit_locals,
    );
    assert_eq!(walk.value_origin_on_every_path(read), origin(src));
    // Indexed element writes are weak updates, so the container's `Новый Массив(1)`
    // definition still reaches the read (`Other`) instead of taking the element's `TypeName`.
    assert_eq!(origin(src), ValueOrigin::Other);
}

#[test]
fn mobile_remote_server_reference_call_and_uncertain_mobile_var_decl() {
    let remote_src = "#Если МобильноеПриложениеКлиент Или МобильноеПриложениеСервер Или МобильныйАвтономныйСервер Тогда\n\
                      &НаСервере\n\
                      Процедура Сменить(Арг)\n\
                      Арг = 1;\n\
                      КонецПроцедуры\n\
                      #Иначе\n\
                      &НаСервере\n\
                      Процедура Сменить(Знач Арг)\n\
                      КонецПроцедуры\n\
                      #КонецЕсли\n\
                      #Если МобильноеПриложениеКлиент Тогда\n\
                      &НаКлиенте\n\
                      Процедура П(О)\n\
                      Перем Имя;\n\
                      Имя = Строка(ТипЗнч(О));\n\
                      Сменить(Имя);\n\
                      Итог = Имя;\n\
                      КонецПроцедуры\n\
                      #КонецЕсли";
    let (db, file_id) = setup_at("CommonForms/Форма/Ext/Form/Module.bsl", remote_src);
    let mid = method(&db, file_id, "П");
    let body = db.method_body_ref(MethodIdInput::new(&db, mid));
    let read = assigned_value(body, "Итог");
    assert_eq!(
        hir_ty::value_origin::value_origin_of(
            &db,
            file_id,
            DefWithBodyId::Method(mid.local_id),
            read
        ),
        ValueOrigin::Unproven(Unproven::Rewritten)
    );

    let uncertain_src = "Перем Имя;\n\
                         #Если МобильноеПриложениеСервер Тогда\n\
                         Процедура П(О)\n\
                         #Если НеизвестныйСимвол Тогда\n\
                         Перем Имя;\n\
                         #КонецЕсли\n\
                         Имя = Строка(ТипЗнч(О));\n\
                         Сбросить();\n\
                         Итог = Имя;\n\
                         КонецПроцедуры\n\
                         Процедура Сбросить()\n\
                         Имя = 1;\n\
                         КонецПроцедуры\n\
                         #КонецЕсли";
    let (db2, file_id2) = setup_at("Ext/SessionModule.bsl", uncertain_src);
    let mid2 = method(&db2, file_id2, "П");
    let body2 = db2.method_body_ref(MethodIdInput::new(&db2, mid2));
    let read2 = assigned_value(body2, "Итог");
    assert_ne!(
        hir_ty::value_origin::value_origin_of(
            &db2,
            file_id2,
            DefWithBodyId::Method(mid2.local_id),
            read2
        ),
        ValueOrigin::TypeNameText
    );
}
