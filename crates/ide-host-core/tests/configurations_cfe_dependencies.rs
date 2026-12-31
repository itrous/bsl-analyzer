//! End-to-end host adapter check: `Project::with_config` → `ExtensionTopology` →
//! `workspace_configs_from_project` with a transitive CFE chain (`deep` → `tests`
//! → `yaxunit`).

use hir::ConfigsDatabase;
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use project_model::{ExtensionDecl, Project, ProjectConfig, StructuredExtensionDecl};
use std::path::PathBuf;
use vfs::{FileId, FileSet, VfsPath};

fn fixture_root(name: &str) -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/cfe_dependencies"))
        .join(name)
}

fn config_names(db: &RootDatabaseImpl, file_id: FileId) -> Vec<Option<String>> {
    db.configurations(file_id).into_iter().map(|c| c.name).collect()
}

/// The full production path — `Project::with_config` → `ExtensionTopology` →
/// `workspace_configs_from_project` — with a TRANSITIVE chain
/// (deep → tests → yaxunit): the two-edge closure must arrive in topological
/// order, the diamond-shared dependency must appear once, and a same-name
/// attribute redeclared by the most-dependent overlay must win (reversing the
/// forward fold would keep the base declaration and fail this).
#[test]
fn project_built_snapshot_resolves_a_transitive_chain() {
    let decl = |name: &str, dir: &str, deps: &[&str]| {
        ExtensionDecl::Structured(StructuredExtensionDecl {
            name: name.to_string(),
            path: format!("../bsl-metadata/fixtures/cfe_dependencies/{dir}"),
            depends_on: deps.iter().map(|s| s.to_string()).collect(),
            scope: Some(bsl_metadata::ExtensionScope::InfoBase),
        })
    };
    let config = ProjectConfig {
        configuration_root: Some("../bsl-metadata/fixtures/cfe_dependencies/base".to_string()),
        extensions: Some(vec![
            decl("yaxunit", "yaxunit", &[]),
            decl("tests", "tests_ext", &["yaxunit"]),
            decl("deep", "deep", &["tests"]),
        ]),
        ..Default::default()
    };
    let project =
        Project::with_config(env!("CARGO_MANIFEST_DIR"), config).expect("fixture project builds");
    let snapshot = ide_host_core::workspace_configs_from_project(&project);

    let mut db = RootDatabaseImpl::new();
    let deep_file = FileId::from_raw(1);
    let mut file_set = FileSet::default();
    file_set.insert(
        deep_file,
        VfsPath::new(
            fixture_root("deep")
                .join("CommonModules/МодульГлубокий/Ext/Module.bsl")
                .to_string_lossy()
                .to_string(),
        ),
    );
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(deep_file, SourceRootId(0));
    db.set_file_text(deep_file, "Процедура Тест() КонецПроцедуры");
    db.set_workspace_configs_snapshot(snapshot);

    assert_eq!(
        config_names(&db, deep_file),
        [None, Some("yaxunit".to_string()), Some("tests".to_string()), Some("deep".to_string())],
        "the two-edge transitive closure arrives in topological order, the \
         diamond-shared yaxunit exactly once",
    );
    assert!(
        db.resolve_common_module(deep_file, "МодульЮнит").is_some(),
        "a transitive dependency's module resolves through two edges",
    );

    let merged = db.merged_visible_configuration(deep_file).expect("merged configuration for deep");
    let goods = merged
        .find_metadata_object(bsl_metadata::MdoType::Catalog, "Товары")
        .expect("merged Товары");
    let color =
        goods.attributes.iter().find(|a| a.name == "Цвет").expect("Цвет present in merged view");
    assert!(
        matches!(color.attr_type, bsl_metadata::AttributeType::Number { .. }),
        "the most-dependent overlay's redeclaration must win over the base \
         (forward composition, own last); got {:?}",
        color.attr_type,
    );
}
