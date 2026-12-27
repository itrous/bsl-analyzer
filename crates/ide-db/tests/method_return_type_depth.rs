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
