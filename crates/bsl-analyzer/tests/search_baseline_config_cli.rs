//! The external `[search.baseline]` patch as the CLI sees it: selection order,
//! early file/target errors, and every `search baseline` leaf reaching the same
//! merged target. Live interactions with a real PostgreSQL are separate, ignored
//! tests.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rmcp::model::CallToolRequestParams;
use rmcp::service::{RoleClient, RunningService, ServiceExt};

const EXE: &str = env!("CARGO_BIN_EXE_bsl-analyzer-app");
const OBSOLETE_ENV: [&str; 2] = ["BSL_SEARCH_BASELINE_PG_URL", "url_env"];
const LIVE_AMBIENT_ENV: [&str; 15] = [
    "BSL_SEARCH_BASELINE_CONFIG",
    "BSL_SEARCH_BASELINE_PG_URL",
    "BSL_SEARCH_BASELINE_PG_SCHEMA",
    "BSL_SEARCH_REFERENCE_PG_SCHEMA",
    "BSL_SEARCH_PG_POOL_MAX",
    "EMBEDDING_URL",
    "EMBEDDING_MODEL",
    "EMBEDDING_PROVIDER",
    "EMBEDDING_DIM",
    "EMBEDDING_API_KEY",
    "EMBEDDING_QUERY_PREFIX",
    "EMBEDDING_DOCUMENT_PREFIX",
    "EMBEDDING_MAX_INPUT_TOKENS",
    "EMBEDDING_TOKENIZER_FILE",
    "EMBEDDING_TOKENIZER_SHA256",
];

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn chmod_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).unwrap();
}

/// A credential helper that records every call and answers with a URL matching the
/// fixture target (`127.0.0.1:1/bsl`), so the run reaches the connection attempt.
fn helper(dir: &Path, marker: &str) -> String {
    let log = dir.join(format!("helper-{marker}.log"));
    let marker = marker.to_owned();
    let script = dir.join(format!("helper-{marker}.sh"));
    write(
        &script,
        &format!(
            "#!/bin/sh\npayload=$(cat)\nprintf '%s\\n' \"$payload\" >> '{}'\nprintf '%s' '{{\"protocol\":\"bsl-analyzer.postgres-helper.v1\",\"ok\":true,\"url\":\"postgres://u:p@127.0.0.1:1/bsl\"}}'\n",
            log.display()
        ),
    );
    chmod_executable(&script);
    script.display().to_string()
}

fn helper_log(dir: &Path, marker: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(format!("helper-{marker}.log"))).ok()
}

fn external(dir: &Path, marker: &str, extra: &str) -> PathBuf {
    let path = dir.join(format!("external-{marker}.toml"));
    write(
        &path,
        &format!(
            "[search.baseline]\nbackend = \"postgres\"\n\n[search.baseline.postgres]\nhost = \"127.0.0.1\"\nport = 1\ndbname = \"bsl\"\nschema = \"bsl_test\"\nvault_role_base = \"role\"\n\n[search.baseline.postgres.credential_helper]\nprogram = \"{}\"\nargs = []\n{extra}",
            helper(dir, marker)
        ),
    );
    path
}

fn repo_config(dir: &Path) {
    write(
        &dir.join("bsl-analyzer.toml"),
        "[search.baseline.workspace_code.policy]\npublish_branches = [\"develop\"]\n",
    );
}

fn project(dir: &Path) -> PathBuf {
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    project
}

/// Runs the binary with the ambient configuration of this machine removed, so a
/// developer's ai-01 environment cannot change what a fixture proves.
fn run(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(EXE);
    for key in [
        "BSL_SEARCH_BASELINE_CONFIG",
        "BSL_SEARCH_BASELINE_PG_SCHEMA",
        "BSL_SEARCH_REFERENCE_PG_SCHEMA",
        "BSL_SEARCH_PG_POOL_MAX",
        "BSL_SEARCH_BASELINE_PG_URL",
        "EMBEDDING_URL",
        "EMBEDDING_MODEL",
        "EMBEDDING_PROVIDER",
        "EMBEDDING_QUERY_PREFIX",
        "EMBEDDING_DOCUMENT_PREFIX",
    ] {
        command.env_remove(key);
    }
    for (key, value) in envs {
        command.env(key, value);
    }
    command.current_dir(cwd).args(args).output().expect("run bsl-analyzer")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn external_baseline_compatibility() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let project = project(dir.path());
    repo_config(dir.path());

    let output = run(
        dir.path(),
        &["analyze", "-s", project.to_str().unwrap(), "--format", "jsonl"],
        &[("BSL_SEARCH_BASELINE_CONFIG", "/nonexistent/external.toml")],
    );
    assert!(output.status.success(), "analyze must not read the patch: {}", stderr(&output));

    let output = run(
        dir.path(),
        &["check-config", "--config", dir.path().join("bsl-analyzer.toml").to_str().unwrap()],
        &[("BSL_SEARCH_BASELINE_CONFIG", "/nonexistent/external.toml")],
    );
    assert!(output.status.success(), "check-config must not read the patch: {}", stderr(&output));

    let output =
        run(dir.path(), &["analyze", "--baseline-config", "/nonexistent/external.toml"], &[]);
    assert!(!output.status.success(), "analyze must reject the flag");
    assert!(stderr(&output).contains("--baseline-config"), "{}", stderr(&output));

    let output = run(
        dir.path(),
        &["search", "baseline", "inspect", "list-snapshots"],
        &[("BSL_SEARCH_BASELINE_CONFIG", "/nonexistent/external.toml")],
    );
    assert!(!output.status.success());
    assert!(stderr(&output).contains("external.toml"), "{}", stderr(&output));

    // A correct project target without any knob keeps working.
    let output = run(
        dir.path(),
        &["check-config", "--config", dir.path().join("bsl-analyzer.toml").to_str().unwrap()],
        &[],
    );
    assert!(output.status.success(), "{}", stderr(&output));
}

#[test]
fn external_baseline_path_precedence() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let project = project(dir.path());
    repo_config(&project);
    let a = external(dir.path(), "a", "");
    let b = external(dir.path(), "b", "");

    // CLI A wins over env B, and the relative path resolves against the caller's cwd.
    let output = run(
        &project,
        &[
            "search",
            "baseline",
            "--baseline-config",
            "../external-a.toml",
            "inspect",
            "list-snapshots",
        ],
        &[("BSL_SEARCH_BASELINE_CONFIG", b.to_str().unwrap())],
    );
    assert!(!output.status.success(), "the fixture host is unreachable");
    assert!(helper_log(dir.path(), "a").is_some(), "CLI file must win: {}", stderr(&output));
    assert!(helper_log(dir.path(), "b").is_none(), "the env file must not be read");

    // A missing env file does not affect an explicit CLI file.
    let output = run(
        &project,
        &[
            "search",
            "baseline",
            "--baseline-config",
            a.to_str().unwrap(),
            "inspect",
            "list-snapshots",
        ],
        &[("BSL_SEARCH_BASELINE_CONFIG", "/nonexistent/env.toml")],
    );
    assert!(helper_log(dir.path(), "a").is_some(), "{}", stderr(&output));

    // Without a flag the environment selects the file, from any cwd.
    let output = run(
        &project,
        &["search", "baseline", "inspect", "list-snapshots"],
        &[("BSL_SEARCH_BASELINE_CONFIG", b.to_str().unwrap())],
    );
    assert!(helper_log(dir.path(), "b").is_some(), "{}", stderr(&output));
}

#[test]
fn external_baseline_file_errors() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let project = project(dir.path());
    repo_config(&project);

    let malformed = dir.path().join("malformed.toml");
    write(&malformed, "[search.baseline\nbackend = ");
    let no_table = dir.path().join("no-table.toml");
    write(&no_table, "# a comment only\n");
    let unsupported = dir.path().join("unsupported.toml");
    write(&unsupported, "[search.baseline]\nsource = { root = \"x\" }\n");

    let cases: Vec<(PathBuf, &str, &str)> = vec![
        (PathBuf::from(""), "a value is required", ""),
        (dir.path().join("missing.toml"), "missing.toml", ""),
        (dir.path().to_path_buf(), "Is a directory", ""),
        (malformed.clone(), "invalid TOML", ""),
        (no_table.clone(), "missing required external baseline config table: search.baseline", ""),
        (
            unsupported.clone(),
            "unsupported external baseline config key: search.baseline.source",
            "",
        ),
    ];
    for (path, expected, _) in cases {
        let path_text = path.to_string_lossy().into_owned();
        let output = run(
            &project,
            &["search", "baseline", "--baseline-config", &path_text, "inspect", "list-snapshots"],
            &[],
        );
        assert!(!output.status.success(), "{path_text} must fail");
        assert!(
            stderr(&output).contains(expected),
            "{path_text}: expected {expected:?}, got {}",
            stderr(&output)
        );
        assert!(helper_log(dir.path(), "a").is_none(), "no helper may run for {path_text}");
    }
}

#[test]
fn external_baseline_complete_target() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let project = project(dir.path());
    repo_config(&project);

    let complete = external(dir.path(), "complete", "");
    let output = run(
        &project,
        &[
            "search",
            "baseline",
            "--baseline-config",
            complete.to_str().unwrap(),
            "inspect",
            "list-snapshots",
        ],
        &[],
    );
    let helper_calls = helper_log(dir.path(), "complete").unwrap_or_else(|| {
        panic!(
            "the helper must be reached; status {:?}; stdout: {}; stderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            stderr(&output)
        )
    });
    assert!(helper_calls.contains("resolve-url"), "{helper_calls}");
    assert!(!stderr(&output).contains("missing required PostgreSQL config field"));

    let incomplete = dir.path().join("incomplete.toml");
    write(
        &incomplete,
        &format!(
            "[search.baseline]\nbackend = \"postgres\"\n[search.baseline.postgres]\nhost = \"127.0.0.1\"\ndbname = \"bsl\"\nschema = \"bsl_test\"\n[search.baseline.postgres.credential_helper]\nprogram = \"{}\"\n",
            helper(dir.path(), "incomplete")
        ),
    );
    let output = run(
        &project,
        &[
            "search",
            "baseline",
            "--baseline-config",
            incomplete.to_str().unwrap(),
            "inspect",
            "list-snapshots",
        ],
        &[],
    );
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("missing required PostgreSQL config field"),
        "{}",
        stderr(&output)
    );
    assert!(helper_log(dir.path(), "incomplete").is_none(), "no helper before validation");
}

#[test]
fn external_baseline_cli_routes() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let project = project(dir.path());
    repo_config(&project);
    let external = external(dir.path(), "routes", "");

    let routes: Vec<(&str, &[&str])> = vec![
        (
            "publish",
            &[
                "publish",
                "-s",
                ".",
                "--snapshot-id",
                "cli:routes",
                "--branch",
                "develop",
                "--allow-non-policy-branch",
            ],
        ),
        ("list-snapshots", &["inspect", "list-snapshots"]),
        ("show-snapshot", &["inspect", "show-snapshot", "--snapshot-id", "missing"]),
        ("list-file-objects", &["inspect", "list-file-objects"]),
        ("show-file-object", &["inspect", "show-file-object", "--file-object-id", "missing"]),
        ("list-embeddings", &["inspect", "list-embeddings"]),
        ("show-embedding-coverage", &["inspect", "show-embedding-coverage"]),
        ("retention", &["inspect", "retention"]),
        ("migrate", &["admin", "migrate"]),
        ("migrate-hnsw-on", &["admin", "migrate", "--semantic-hnsw", "on"]),
        ("migrate-hnsw-off", &["admin", "migrate", "--semantic-hnsw", "off"]),
        ("gc", &["admin", "gc"]),
        ("prune", &["admin", "prune"]),
    ];

    for (name, leaf) in routes {
        let mut args = vec!["search", "baseline", "--baseline-config", external.to_str().unwrap()];
        args.extend(leaf.iter().copied());
        let before = helper_log(dir.path(), "routes").map_or(0, |log| log.len());
        let output = run(&project, &args, &[]);
        let after = helper_log(dir.path(), "routes").map_or(0, |log| log.len());
        assert!(
            after > before,
            "{name} must reach the external helper; stderr: {}",
            stderr(&output)
        );
    }
}

#[test]
fn admin_migrate_rejects_an_unknown_semantic_hnsw_value() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let project = project(dir.path());
    repo_config(&project);
    let external = external(dir.path(), "hnswbad", "");

    let output = run(
        &project,
        &[
            "search",
            "baseline",
            "--baseline-config",
            external.to_str().unwrap(),
            "admin",
            "migrate",
            "--semantic-hnsw",
            "maybe",
        ],
        &[],
    );

    assert!(!output.status.success(), "an unknown mode must stop at clap");
    assert!(stderr(&output).contains("--semantic-hnsw"), "{}", stderr(&output));
    assert!(stderr(&output).contains("possible values"), "{}", stderr(&output));
    assert!(
        helper_log(dir.path(), "hnswbad").is_none(),
        "the value is validated before any credential lookup"
    );
}

#[test]
fn external_baseline_mcp_serve_wiring() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let project = project(dir.path());
    let missing = dir.path().join("missing.toml");
    let valid = external(dir.path(), "mcp", "");

    // The flag is read before the server starts: a missing file is a launch error.
    let output = run(
        dir.path(),
        &[
            "mcp",
            "serve",
            "--profile",
            "reference",
            "--mode",
            "stdio",
            "--baseline-config",
            missing.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!output.status.success(), "a missing mcp serve config must stop the launch");
    assert!(stderr(&output).contains("missing.toml"), "{}", stderr(&output));

    // The environment is the second way in, with the same early failure.
    let output = run(
        dir.path(),
        &["mcp", "serve", "--profile", "reference", "--mode", "stdio"],
        &[("BSL_SEARCH_BASELINE_CONFIG", missing.to_str().unwrap())],
    );
    assert!(!output.status.success(), "a missing env config must stop the launch");
    assert!(stderr(&output).contains("missing.toml"), "{}", stderr(&output));

    // The pool is validated before any helper or daemon exists, even for reference.
    let output = run(
        dir.path(),
        &[
            "mcp",
            "serve",
            "--profile",
            "reference",
            "--mode",
            "stdio",
            "--baseline-config",
            valid.to_str().unwrap(),
        ],
        &[("BSL_SEARCH_PG_POOL_MAX", "0")],
    );
    assert!(!output.status.success(), "an invalid pool must stop mcp serve");
    assert!(
        stderr(&output).contains("BSL_SEARCH_PG_POOL_MAX must be an integer in 1..=16"),
        "{}",
        stderr(&output)
    );
    assert!(helper_log(dir.path(), "mcp").is_none(), "no helper before the pool gate");
    let _ = project;
}

#[test]
fn postgres_pool_max_config() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let project = project(dir.path());
    repo_config(&project);
    let external = external(dir.path(), "pool", "");

    for invalid in ["", "0", "17", "two", "1.5"] {
        let output = run(
            &project,
            &[
                "search",
                "baseline",
                "--baseline-config",
                external.to_str().unwrap(),
                "inspect",
                "list-snapshots",
            ],
            &[("BSL_SEARCH_PG_POOL_MAX", invalid)],
        );
        assert!(!output.status.success(), "{invalid:?} must stop the launch");
        assert!(
            stderr(&output).contains("BSL_SEARCH_PG_POOL_MAX must be an integer in 1..=16"),
            "{invalid:?}: {}",
            stderr(&output)
        );
        assert!(
            helper_log(dir.path(), "pool").is_none(),
            "the helper must not run for {invalid:?}"
        );
    }

    let output = run(
        &project,
        &[
            "search",
            "baseline",
            "--baseline-config",
            external.to_str().unwrap(),
            "inspect",
            "list-snapshots",
        ],
        &[("BSL_SEARCH_PG_POOL_MAX", "2")],
    );
    assert!(helper_log(dir.path(), "pool").is_some(), "valid limit starts: {}", stderr(&output));
}

/// CLI does not read the MCP schema variables: the external leaf stays the schema.
///
/// The sentinel is published into the external schema and then read back with two
/// different schema variables pointing at schemas that do not exist. A CLI that
/// started honouring them would look there and fail.
#[test]
#[ignore = "необязательный тест: требует живую PostgreSQL; запуск: BSL_TEST_PG_URL=... cargo test -p bsl-analyzer --test search_baseline_config_cli external_baseline_schema_precedence -- --ignored --test-threads=1"]
fn external_baseline_schema_precedence() {
    let url = std::env::var("BSL_TEST_PG_URL")
        .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
    let dir = stdx::test_temp::tempdir().unwrap();
    let project = project(dir.path());
    repo_config(&project);
    write(
        &project.join("CommonModules/Схема/Ext/Module.bsl"),
        "Процедура Схема() Экспорт\nКонецПроцедуры\n",
    );
    let schema = format!("bsl_cli_schema_{}", std::process::id());
    let (host, port, dbname) = pg_parts(&url);
    let external = dir.path().join("schema.toml");
    let credential = dir.path().join("schema-helper.sh");
    write(
        &credential,
        "#!/bin/sh\ncat >/dev/null\nprintf '%s' '{\"protocol\":\"bsl-analyzer.postgres-helper.v1\",\"ok\":true,\"url\":\"'\nprintf '%s' \"$BSL_TEST_PG_URL\"\nprintf '%s' '\"}'\n",
    );
    chmod_executable(&credential);
    write(
        &external,
        &format!(
            "[search.baseline]\nbackend = \"postgres\"\n\n[search.baseline.postgres]\nhost = \"{host}\"\nport = {port}\ndbname = \"{dbname}\"\nschema = \"{schema}\"\nvault_role_base = \"role\"\n\n[search.baseline.postgres.credential_helper]\nprogram = \"{}\"\nargs = []\n",
            credential.display()
        ),
    );

    let live = [("BSL_TEST_PG_URL", url.as_str())];
    let migrate = run(
        &project,
        &[
            "search",
            "baseline",
            "--baseline-config",
            external.to_str().unwrap(),
            "admin",
            "migrate",
            "-s",
            ".",
        ],
        &live,
    );
    assert!(migrate.status.success(), "migrate: {}", stderr(&migrate));
    let publish = run(
        &project,
        &[
            "search",
            "baseline",
            "--baseline-config",
            external.to_str().unwrap(),
            "publish",
            "-s",
            ".",
            "--snapshot-id",
            "cli-schema-sentinel",
            "--branch",
            "develop",
            "--allow-non-policy-branch",
        ],
        &live,
    );
    assert!(publish.status.success(), "publish: {}", stderr(&publish));

    let inspect = run(
        &project,
        &[
            "search",
            "baseline",
            "--baseline-config",
            external.to_str().unwrap(),
            "inspect",
            "show-snapshot",
            "--snapshot-id",
            "cli-schema-sentinel",
        ],
        &[
            ("BSL_TEST_PG_URL", url.as_str()),
            ("BSL_SEARCH_BASELINE_PG_SCHEMA", "bsl_cli_schema_absent_a"),
            ("BSL_SEARCH_REFERENCE_PG_SCHEMA", "bsl_cli_schema_absent_b"),
        ],
    );
    assert!(
        inspect.status.success(),
        "CLI must ignore schema-env and read the external schema: {}",
        stderr(&inspect)
    );
    assert!(
        String::from_utf8_lossy(&inspect.stdout).contains("cli-schema-sentinel"),
        "{}",
        String::from_utf8_lossy(&inspect.stdout)
    );
}

/// The chapter is executable: every marked block parses, and no obsolete URL knob
/// survives. The textual contract needs no database.
#[test]
fn external_baseline_documentation_contract() {
    let document = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/central-postgres-search/13-cli-commands.md"),
    )
    .unwrap();
    for obsolete in OBSOLETE_ENV {
        assert!(!document.contains(obsolete), "obsolete knob {obsolete} remains");
    }
    for required in [
        "--baseline-config",
        "BSL_SEARCH_BASELINE_CONFIG",
        "BSL_SEARCH_PG_POOL_MAX",
        "BSL_SEARCH_BASELINE_PG_SCHEMA",
        "BSL_SEARCH_REFERENCE_PG_SCHEMA",
        "missing required external baseline config table",
        "unsupported external baseline config key",
    ] {
        assert!(document.contains(required), "the chapter must document {required}");
    }
    let blocks = marked_blocks(&document);
    assert!(blocks.iter().filter(|(kind, _)| *kind == "toml").count() >= 2);
    assert!(blocks.iter().filter(|(kind, _)| *kind == "bash").count() >= 3);
    for (kind, body) in &blocks {
        if *kind == "toml" {
            toml::from_str::<toml::Table>(body).expect("a documented TOML block must parse");
        }
    }
}

fn marked_blocks(document: &str) -> Vec<(String, String)> {
    let mut blocks = Vec::new();
    let mut lines = document.lines();
    while let Some(line) = lines.next() {
        if line.trim() != "<!-- external-baseline-smoke -->" {
            continue;
        }
        let fence = lines.next().expect("a marker must be followed by a fenced block");
        let kind = fence.trim_start_matches("```").split_whitespace().next().unwrap_or("");
        let mut body = String::new();
        for line in lines.by_ref() {
            if line.trim() == "```" {
                break;
            }
            body.push_str(line);
            body.push('\n');
        }
        blocks.push((kind.to_owned(), body));
    }
    blocks
}

/// Executes the documented examples against a disposable schema. The operator's
/// host, database, schema and helper values are replaced; keys and flags are not.
#[test]
#[ignore = "необязательный тест: требует живую PostgreSQL; запуск: BSL_TEST_PG_URL=... cargo test -p bsl-analyzer --test search_baseline_config_cli external_baseline_live -- --ignored --test-threads=1"]
fn external_baseline_live_documented_examples() {
    let url = std::env::var("BSL_TEST_PG_URL")
        .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
    let dir = stdx::test_temp::tempdir().unwrap();
    let project = project(dir.path());
    write(
        &project.join("CommonModules/Проба/Ext/Module.bsl"),
        "Процедура Проба() Экспорт\nКонецПроцедуры\n",
    );
    let schema = format!("bsl_docs_{}", std::process::id());
    let (host, port, dbname) = pg_parts(&url);
    let external = dir.path().join("baseline.toml");
    let credential = dir.path().join("docs-helper.sh");
    write(
        &credential,
        "#!/bin/sh\ncat >/dev/null\nprintf '%s' '{\"protocol\":\"bsl-analyzer.postgres-helper.v1\",\"ok\":true,\"url\":\"'\nprintf '%s' \"$BSL_TEST_PG_URL\"\nprintf '%s' '\"}'\n",
    );
    chmod_executable(&credential);
    write(
        &external,
        &format!(
            "[search.baseline]\nbackend = \"postgres\"\n\n[search.baseline.postgres]\nhost = \"{host}\"\nport = {port}\ndbname = \"{dbname}\"\nschema = \"{schema}\"\nvault_role_base = \"role\"\n\n[search.baseline.postgres.credential_helper]\nprogram = \"{}\"\nargs = []\n",
            credential.display()
        ),
    );

    // The schema is disposable and starts empty, so the chapter's first block — publish —
    // needs the storage the later `admin migrate` block would create. Prepare it with the
    // same documented command before executing the blocks in document order.
    let mut migrate = Command::new(EXE);
    clean_live_env(&mut migrate);
    let migrate = migrate
        .args([
            "search",
            "baseline",
            "admin",
            "migrate",
            "--baseline-config",
            external.to_str().unwrap(),
            "--source-dir",
            project.to_str().unwrap(),
        ])
        .env("BSL_TEST_PG_URL", &url)
        .current_dir(&project)
        .output()
        .unwrap();
    assert!(
        migrate.status.success(),
        "admin migrate setup failed: {}",
        String::from_utf8_lossy(&migrate.stderr)
    );

    let document = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/central-postgres-search/13-cli-commands.md"),
    )
    .unwrap();
    let mut executed = 0;
    for (kind, body) in marked_blocks(&document) {
        if kind != "bash" {
            continue;
        }
        let command = body
            .replace("bsl-analyzer ", &format!("'{EXE}' ",))
            .replace("/etc/bsl-analyzer/baseline.toml", external.to_str().unwrap())
            .replace("./my-project", project.to_str().unwrap())
            .replace("$CI_COMMIT_SHA", "docs-commit");
        if command.contains("mcp serve") {
            let text = run_documented_serve(&command, &external, &url, &project);
            assert!(
                text.contains("Backend:  postgres")
                    || text.contains("External baseline: configured"),
                "the documented mcp serve did not reach the external baseline: {text}"
            );
            executed += 1;
            continue;
        }
        let mut shell = Command::new("/bin/sh");
        clean_live_env(&mut shell);
        let output = shell
            .arg("-c")
            .arg(&command)
            .env("BSL_SEARCH_BASELINE_CONFIG", &external)
            .env("BSL_TEST_PG_URL", &url)
            .current_dir(&project)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "documented block failed: {command}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        executed += 1;
    }
    assert!(executed >= 3, "the live smoke must execute the examples, not just parse them");

    // publish → inspect: the snapshot the chapter's publish block wrote must come back,
    // so a wrong schema or target is distinguishable from success.
    let mut inspect = Command::new(EXE);
    clean_live_env(&mut inspect);
    let inspect = inspect
        .args([
            "search",
            "baseline",
            "inspect",
            "show-snapshot",
            "--snapshot-id",
            "workspace-code:develop@docs-commit",
            "--baseline-config",
            external.to_str().unwrap(),
            "--source-dir",
            project.to_str().unwrap(),
        ])
        .env("BSL_TEST_PG_URL", &url)
        .current_dir(&project)
        .output()
        .unwrap();
    assert!(
        inspect.status.success(),
        "the published sentinel is not readable: {}",
        String::from_utf8_lossy(&inspect.stderr)
    );
    assert!(
        String::from_utf8_lossy(&inspect.stdout).contains("workspace-code:develop@docs-commit"),
        "inspect must return the documented snapshot: {}",
        String::from_utf8_lossy(&inspect.stdout)
    );
}

/// Ambient configuration of the developer's machine must not decide what a live
/// documented example does; the plan requires clearing it for process/env tests.
fn clean_live_env(command: &mut Command) {
    for key in LIVE_AMBIENT_ENV {
        command.env_remove(key);
    }
}

fn clean_live_env_tokio(command: &mut tokio::process::Command) {
    for key in LIVE_AMBIENT_ENV {
        command.env_remove(key);
    }
}

/// Run the documented `mcp serve` block as a real stdio server and ask its `status`.
///
/// The block cannot simply be piped to `/bin/sh` with a closed stdin: an MCP server
/// answers an initialize handshake, and EOF before it is a launch error, not a smoke
/// success. This drives the same argv the block prints and reads the configured
/// backend from the status text.
fn run_documented_serve(command: &str, external: &Path, url: &str, project: &Path) -> String {
    let joined = command.replace("\\\n", " ");
    let mut words = joined.split_whitespace().map(|word| word.trim_matches('\'').to_owned());
    let exe = words.next().expect("the documented serve block starts with the binary");
    let args: Vec<String> = words.collect();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("documented serve test runtime");
    let text = runtime.block_on(async move {
        let mut command = tokio::process::Command::new(&exe);
        command
            .args(&args)
            .env("BSL_SEARCH_BASELINE_CONFIG", external)
            .env("BSL_TEST_PG_URL", url)
            .current_dir(project)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        clean_live_env_tokio(&mut command);
        let mut child = command.spawn().expect("start the documented mcp serve");
        let stdout = child.stdout.take().expect("documented serve stdout");
        let stdin = child.stdin.take().expect("documented serve stdin");
        let client: RunningService<RoleClient, ()> =
            ().serve((stdout, stdin)).await.expect("documented mcp serve initialize");
        let mut text = String::new();
        for _ in 0..200 {
            let response = client
                .call_tool(CallToolRequestParams::new("search").with_arguments(
                    serde_json::Map::from_iter([(
                        "action".to_owned(),
                        serde_json::json!("status"),
                    )]),
                ))
                .await
                .expect("documented search status");
            text = response
                .content
                .iter()
                .filter_map(|block| block.as_text())
                .map(|block| block.text.as_str())
                .collect::<String>();
            if text.contains("Backend:  postgres") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let _ = client.cancel().await;
        let _ = child.kill().await;
        let _ = child.wait().await;
        text
    });
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    text
}

fn pg_parts(url: &str) -> (String, u16, String) {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let rest = rest.rsplit_once('@').map(|(_, rest)| rest).unwrap_or(rest);
    let (authority, tail) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host.to_owned(), port.parse().unwrap_or(5432)),
        None => (authority.to_owned(), 5432),
    };
    let dbname = tail.split('?').next().unwrap_or(tail).to_owned();
    (host, port, dbname)
}
