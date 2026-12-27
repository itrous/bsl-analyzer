//! Guard against stack overflow when inferring return types across deep chains of
//! un-annotated forwarding functions.

use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::TypeKind;
use hir::{DefDatabase, MethodId, MethodIdInput, ModuleId, Name};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use test_fixture::Fixture;
use vfs::FileId;

fn setup(source: &str) -> (RootDatabaseImpl, FileId) {
    let fixture =
        Fixture::parse(&format!("//- /project/CommonModules/Chain/Ext/Module.bsl\n{source}"));
    let mut db = RootDatabaseImpl::new();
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

fn forwarding_chain_source(len: usize) -> String {
    let mut src = String::new();
    for i in 0..len {
        src.push_str(&format!("Функция Ф{i}() Экспорт\n    Возврат Ф{}();\nКонецФункции\n", i + 1));
    }
    src.push_str(&format!("Функция Ф{len}() Экспорт\n    Возврат 1;\nКонецФункции\n"));
    src
}

#[test]
fn short_return_type_forwarding_chain_still_infers_concrete_type() {
    let (db, file_id) = setup(&forwarding_chain_source(5));
    let f0 = method(&db, file_id, "Ф0");
    let ty = hir_ty::method_graph::method_return_type_query(&db, MethodIdInput::new(&db, f0));
    assert!(matches!(db.lookup_type(ty), TypeKind::Number(_)));
}

#[test]
fn deep_return_type_forwarding_chain_does_not_overflow_stack_or_poison_callee() {
    // Run on a standard 2 MiB stack (matching default tokio worker threads) so an unbounded
    // recursion fails here instead of being masked by a large test-runner stack.
    let handle = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let (db, file_id) = setup(&forwarding_chain_source(400));
            let f0 = method(&db, file_id, "Ф0");
            let f400 = method(&db, file_id, "Ф400");

            let _ =
                hir_ty::method_graph::method_return_type_query(&db, MethodIdInput::new(&db, f0));

            // The depth cutoff must avoid entering/memoising the callee at the boundary, so
            // querying the tail method afterwards still infers its concrete return type.
            let tail_ty =
                hir_ty::method_graph::method_return_type_query(&db, MethodIdInput::new(&db, f400));
            assert!(matches!(db.lookup_type(tail_ty), TypeKind::Number(_)));
        })
        .expect("spawn bounded-stack worker");

    handle.join().expect("deep forwarding chain must complete without stack overflow");
}

#[test]
fn result_open_after_infer_eviction_reuses_return_summary_without_reinfer() {
    let mut source = String::from(
        "Функция F(Парам) Экспорт\n\
         \tЕсли Парам Тогда\n\
         \t\tВозврат \"строка\";\n\
         \tИначе\n\
         \t\tВозврат Парам;\n\
         \tКонецЕсли;\n\
         КонецФункции\n",
    );
    // More than `METHOD_SWEEP` (2048) methods so `enforce_lru_deep()` evicts `F`'s
    // `infer_method_query` cell while keeping the 262k SIEVE return-summary cache resident.
    const DUMMY_COUNT: usize = 2100;
    for i in 0..DUMMY_COUNT {
        source.push_str(&format!("Функция Д{i}() Возврат {i}; КонецФункции\n"));
    }

    let fixture =
        Fixture::parse(&format!("//- /project/CommonModules/Chain/Ext/Module.bsl\n{source}"));
    let mut db = RootDatabaseImpl::new_with_salsa_events();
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
    let file_id = fixture.files.keys().copied().next().expect("one file");

    let mid = method(&db, file_id, "F");
    let ty = hir_ty::method_graph::method_return_type_query(&db, MethodIdInput::new(&db, mid));
    assert!(matches!(db.lookup_type(ty), TypeKind::String(_)));

    for i in 0..DUMMY_COUNT {
        let dummy = method(&db, file_id, &format!("Д{i}"));
        let _ = hir_ty::method_graph::infer_method_query(&db, MethodIdInput::new(&db, dummy));
    }

    db.enforce_lru_deep();
    assert!(db.salsa_events_reset(), "salsa events must be enabled");

    let open = hir_ty::method_graph::method_result_open_query(&db, MethodIdInput::new(&db, mid));
    assert!(open, "the unknown parameter branch makes the result open");
    assert_eq!(
        db.salsa_family_churn("infer_method_query"),
        Some((0, 0)),
        "reading open_result after infer_method eviction must not re-infer the method body"
    );
    assert_eq!(
        db.salsa_family_churn("method_return_summary_query"),
        Some((0, 0)),
        "return summary must remain cached across infer_method eviction"
    );

    // Positive control: `F` really was evicted from `infer_method_query`.
    let _ = hir_ty::method_graph::infer_method_query(&db, MethodIdInput::new(&db, mid));
    let (infer_execs, _) = db.salsa_family_churn("infer_method_query").unwrap();
    assert_eq!(
        infer_execs, 1,
        "positive control: F's infer_method_query cell was evicted before method_result_open_query"
    );
}

#[test]
fn recursive_arithmetic_return_does_not_latch_transient_open_result() {
    use hir_ty::method_graph::{
        infer_method_query, method_result_open_query, method_return_type_query,
    };

    let run = |source: &str, body_first: bool| -> (bool, bool) {
        let (db, file) = setup(source);
        let m = MethodIdInput::new(&db, method(&db, file, "F"));
        if body_first {
            let _ = infer_method_query(&db, m);
        }
        let is_number =
            matches!(db.lookup_type(method_return_type_query(&db, m)), TypeKind::Number(_));
        let is_open = method_result_open_query(&db, m);
        (is_number, is_open)
    };

    let closed_recursive = "Функция F(N) Экспорт\n\
        \tЕсли N = 0 Тогда\n\
        \t\tВозврат 0;\n\
        \tКонецЕсли;\n\
        \tВозврат F(N - 1) + 1;\n\
        КонецФункции\n";
    assert_eq!(
        (run(closed_recursive, false), run(closed_recursive, true)),
        ((true, false), (true, false)),
        "converged numeric recursion must stay closed regardless of cache warmup order"
    );

    let closed_direct_and_arithmetic = "Функция F(N) Экспорт\n\
        \tЕсли N = 0 Тогда\n\
        \t\tВозврат 0;\n\
        \tИначеЕсли N = 1 Тогда\n\
        \t\tВозврат F(N - 1);\n\
        \tКонецЕсли;\n\
        \tВозврат F(N - 1) + 1;\n\
        КонецФункции\n";
    assert_eq!(
        (
            run(closed_direct_and_arithmetic, false),
            run(closed_direct_and_arithmetic, true),
        ),
        ((true, false), (true, false)),
        "direct recursive return must not echo transient open_result from arithmetic branch under either cycle head"
    );

    let open_recursive = "Функция F(N, Парам) Экспорт\n\
        \tЕсли N = 0 Тогда\n\
        \t\tВозврат 0;\n\
        \tИначеЕсли N = 1 Тогда\n\
        \t\tВозврат Парам;\n\
        \tКонецЕсли;\n\
        \tВозврат F(N - 1, Парам) + 1;\n\
        КонецФункции\n";
    assert_eq!(
        (run(open_recursive, false), run(open_recursive, true)),
        ((true, true), (true, true)),
        "genuinely open recursive method must remain open after type convergence"
    );
}
