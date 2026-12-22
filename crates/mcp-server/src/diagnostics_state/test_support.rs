use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::change_hub::{SinkCursor, WorkspaceChangeHub};

use super::lifecycle::{lock_inner, lock_recover, DiagnosticsState};
use super::types::{DiagnosticsStatus, ResidentOutcome};

/// A private copy of the checked-in metadata fixture, so derived caches never land in the
/// repo tree and each stand starts cold.
pub(crate) fn staged_designer_fixture() -> tempfile::TempDir {
    let src = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer"));
    let dst = stdx::test_temp::tempdir().expect("scratch workspace");
    for entry in walkdir::WalkDir::new(src) {
        let entry = entry.expect("walk fixture");
        let rel = entry.path().strip_prefix(src).expect("path under fixture root");
        let target = dst.path().join(rel);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&target).expect("mkdir");
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).expect("mkdir parent");
            }
            fs::copy(entry.path(), &target).expect("copy fixture file");
        }
    }
    dst
}

pub(crate) fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// Write only a common module's descriptor XML (not its `Ext/Module.bsl`), so a test
/// can flip a metadata property as pure `.xml` drift without touching the body.
pub(crate) fn write_common_module_xml(root: &Path, name: &str, server: bool) {
    let client = !server;
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core">
	<CommonModule uuid="00000000-0000-0000-0000-0000000000{id:02}">
		<Properties>
			<Name>{name}</Name>
			<Global>false</Global>
			<ClientManagedApplication>{client}</ClientManagedApplication>
			<Server>{server}</Server>
			<ExternalConnection>false</ExternalConnection>
			<ClientOrdinaryApplication>{client}</ClientOrdinaryApplication>
			<ServerCall>false</ServerCall>
			<Privileged>false</Privileged>
			<ReturnValuesReuse>DontUse</ReturnValuesReuse>
		</Properties>
	</CommonModule>
</MetaDataObject>"#,
        id = name.len(),
    );
    write(root, &format!("CommonModules/{name}.xml"), &xml);
}

pub(crate) fn write_common_module(root: &Path, name: &str, server: bool, body: &str) {
    write_common_module_xml(root, name, server);
    write(root, &format!("CommonModules/{name}/Ext/Module.bsl"), body);
}

pub(crate) fn sample_workspace(root: &Path) {
    write_common_module(root, "Сервер", true, "&НаСервере\nФункция Считать() Экспорт КонецФункции");
}

pub(crate) fn module_path(root: &Path, name: &str) -> PathBuf {
    root.join(format!("CommonModules/{name}/Ext/Module.bsl"))
}

/// The module both roots hold, spelled relative to whichever root owns it.
pub(crate) const SHARED_MODULE_REL: &str = "CommonModules/Общий/Ext/Module.bsl";

pub(crate) const CONFIGURATION_SYMBOL: &str = "ФункцияКонфигурации";
pub(crate) const EXTENSION_SYMBOL: &str = "ФункцияРасширения";

/// A workspace whose configuration IS the workspace directory and whose extension lives
/// outside it, both holding a module at [`SHARED_MODULE_REL`].
///
/// Every part of the shape is load-bearing:
///
/// - the extension is OUTSIDE the workspace because a root that canonically lies inside the
///   configuration is rejected rather than registered, and a stand built that way measures
///   the rejection instead of the subject;
/// - the configuration is the workspace directory itself, so a path read against the
///   workspace — today's reading — lands on a REAL file. A configuration in a subdirectory
///   would make the wrong reading miss instead, and a miss cannot tell "answered from the
///   namesake" from "answered from nothing";
/// - the two modules differ in TEXT. Identical bytes would make the two files
///   indistinguishable in any answer derived from content, and the whole point is telling
///   them apart.
///
/// Returns the temporary directory (kept alive by the caller), the workspace and the
/// extension root.
pub(crate) fn workspace_with_an_outside_extension() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = stdx::test_temp::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let extension = dir.path().join("outside-ext");
    for (root, name) in [(&workspace, "Конфа"), (&extension, "Расш")] {
        fs::create_dir_all(root).unwrap();
        fs::write(
            root.join("Configuration.xml"),
            format!("<Configuration><Name>{name}</Name></Configuration>"),
        )
        .unwrap();
    }
    write_common_module_xml(&workspace, "Общий", true);
    write(
        &workspace,
        SHARED_MODULE_REL,
        &format!("&НаСервере\nФункция {CONFIGURATION_SYMBOL}() Экспорт Возврат 1; КонецФункции\n"),
    );
    write_common_module_xml(&extension, "Общий", true);
    write(
        &extension,
        SHARED_MODULE_REL,
        &format!("&НаСервере\nФункция {EXTENSION_SYMBOL}() Экспорт Возврат 2; КонецФункции\n"),
    );
    fs::write(
        workspace.join("bsl-analyzer.toml"),
        format!(
            "[source]\nroot = \".\"\nextensions = [{{ name = \"a\", path = {extension:?}, scope = \"InfoBase\" }}]\n"
        ),
    )
    .unwrap();
    (dir, workspace, extension)
}

/// The identifier the root table gives the extension of
/// [`workspace_with_an_outside_extension`]. Read from the table rather than spelled out: a
/// root outside the workspace is identified by its absolute spelling, and hard-coding that
/// would pin the test to a rule it is not testing.
pub(crate) fn extension_root_id(workspace: &Path, extension: &Path) -> String {
    let project = crate::project::at(workspace).expect("the fixture is a valid project");
    let (roots, _rejected) = crate::project::workspace_roots(&project, &[]);
    let file = extension.join(SHARED_MODULE_REL);
    let canonical = file.canonicalize().expect("the extension's module exists");
    roots.root_of(&file, &canonical).expect("the extension's file has an owning root").root_id
}

/// A workspace whose configuration sits in a SUBDIRECTORY, with no extensions at all.
/// This is the shape where the configuration's own hits are already unreadable back: their
/// paths are spelled against the configuration root while the resident reads a bare relative
/// path against the project root, and the two differ only when the configuration is nested.
pub(crate) fn workspace_with_a_nested_configuration() -> (tempfile::TempDir, PathBuf) {
    let dir = stdx::test_temp::tempdir().unwrap();
    let workspace = dir.path().to_path_buf();
    let configuration = workspace.join("src").join("cf");
    fs::create_dir_all(&configuration).unwrap();
    fs::write(
        configuration.join("Configuration.xml"),
        "<Configuration><Name>Конфа</Name></Configuration>",
    )
    .unwrap();
    write_common_module_xml(&configuration, "Общий", true);
    write(
        &configuration,
        SHARED_MODULE_REL,
        &format!("&НаСервере\nФункция {CONFIGURATION_SYMBOL}() Экспорт Возврат 1; КонецФункции\n"),
    );
    fs::write(workspace.join("bsl-analyzer.toml"), "[source]\nroot = \"src/cf\"\n").unwrap();
    (dir, workspace)
}

/// Номинальный бюджет ожиданий тестового harness; обычный профиль применяет к нему
/// конечный `hang_guard`, а `timing_contract` использует его как временную границу.
fn wait_budget() -> Duration {
    std::env::var("BSL_TEST_WAIT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(Duration::from_secs(30), Duration::from_secs)
}

/// Ждать наступления события до конечного wall-clock deadline.
///
/// Шаг опроса задаёт частоту проб, а `hang_guard` сохраняет указанный срок под
/// `timing_contract` и даёт обычному прогону конечный guard, не зависящий от числа опросов.
/// Проба возвращает либо результат, либо наблюдение, объясняющее, почему ещё рано; после
/// истечения срока помощник называет предмет ожидания, последнее наблюдение и потраченное время.
pub(crate) fn wait_until<T, S: std::fmt::Debug>(
    what: &str,
    mut probe: impl FnMut() -> Result<T, S>,
) -> T {
    let started = std::time::Instant::now();
    let budget = test_utils::wait::hang_guard(wait_budget());
    let budget =
        if cfg!(timing_contract) { budget.min(Duration::from_secs(20 * 60)) } else { budget };
    let deadline = started.checked_add(budget).expect("diagnostics wait budget fits Instant");
    let mut observation = match probe() {
        Ok(value) => return value,
        Err(observation) => observation,
    };
    let mut spent = 0;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10).min(remaining));
        spent += 1;
        observation = match probe() {
            Ok(value) => return value,
            Err(observation) => observation,
        };
    }
    panic!(
        "{what}: not satisfied after {spent} polls in {:?}, last observation {observation:?}",
        started.elapsed()
    );
}

/// Run the first load of `state` to its published outcome by joining the loader, which
/// returns once the outcome is published: no poll of the status decides when a stand is ready.
pub(crate) fn join_load(state: &DiagnosticsState) {
    state
        .ensure_loading()
        .expect("the first load starts a build")
        .join()
        .expect("the loader finishes");
    match state.status() {
        DiagnosticsStatus::Ready { .. } => {}
        DiagnosticsStatus::Failed(msg) => panic!("diagnostics load failed: {msg}"),
        other => panic!("the loader ended without publishing a resident: {other:?}"),
    }
}

pub(crate) fn wait_ready(state: &DiagnosticsState) {
    wait_until("the diagnostics db becomes ready", || match state.status() {
        DiagnosticsStatus::Ready { .. } => Ok(()),
        DiagnosticsStatus::Failed(msg) => panic!("diagnostics load failed: {msg}"),
        other => Err(other),
    });
}

pub(super) fn write_catalog(root: &Path, name: &str, code_length: u32) {
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Catalog uuid="00000000-0000-0000-0000-0000000000{id:02}">
        <Properties><Name>{name}</Name><CodeLength>{code_length}</CodeLength></Properties>
    </Catalog>
</MetaDataObject>"#,
        id = name.len(),
    );
    write(root, &format!("Catalogs/{name}.xml"), &xml);
}

/// Whether the resident has raised its fan-out pool. Only a sweep or a warm-up raises
/// it, so a stand that never swept and never warmed has none: a pool that is up after a
/// call is the work of one of the two.
pub(crate) fn fan_out_pool_is_raised(state: &DiagnosticsState) -> bool {
    match state.read(|resident, _| resident.sweep_pool.get().is_some()) {
        ResidentOutcome::Ready(raised, _) => raised,
        _ => panic!("expected Ready outcome"),
    }
}

pub(super) fn catalog_resolves(state: &DiagnosticsState, module: &Path) -> bool {
    let out = state.read(|resident, _| {
        let fid = resident.file_id_for(module).expect("module resolves to a FileId");
        resident
            .db()
            .resolve_metadata_object_for_file(fid, bsl_metadata::MdoType::Catalog, "Товары")
            .is_some()
    });
    match out {
        ResidentOutcome::Ready(v, _) => v,
        _ => panic!("expected Ready outcome"),
    }
}

pub(super) fn module_diag_fingerprint(state: &DiagnosticsState, module: &Path) -> Vec<String> {
    let out = state.read(|resident, _| {
        let fid = resident.file_id_for(module).expect("module resolves to a FileId");
        let analysis = resident.analysis();
        let mut lines: Vec<String> =
            analysis.diagnostics(fid, resident.config()).iter().map(|d| format!("{d:?}")).collect();
        lines.sort();
        lines
    });
    match out {
        ResidentOutcome::Ready(v, _) => v,
        _ => panic!("expected Ready outcome"),
    }
}

#[cfg(unix)]
pub(super) fn module_is_server(state: &DiagnosticsState, module: &Path) -> Option<bool> {
    let out = state.read(|resident, _| {
        let fid = resident.file_id_for(module)?;
        Some(resident.db().common_module_for_file_id(fid)?.is_server())
    });
    match out {
        ResidentOutcome::Ready(v, _) => v,
        _ => panic!("expected Ready outcome"),
    }
}

pub(super) fn state_with_hub(root: &Path) -> (DiagnosticsState, WorkspaceChangeHub) {
    let hub = WorkspaceChangeHub::start(vec![root.to_path_buf()]);
    assert!(hub.wait_until_watching(), "the hub must arm");
    let mut state =
        DiagnosticsState::for_workspace(root.to_path_buf()).with_change_hub(hub.clone());
    state.drift_interval = Duration::from_millis(0);
    (state, hub)
}

/// A closure that keeps the diagnostics sink lossy: it drains whatever the hub
/// holds for the state's cursor and throws it away, advancing the cursor exactly
/// as a delivery would.
///
/// Needed where `&state` is out of reach, since a reconciler probe owns everything
/// it touches; and needed at all because one write is not one event: the watcher
/// may emit another for the same file at any moment, and the reconciler counts a
/// path delivered during its scan as merely late rather than missed. A test that
/// discards once and hopes no duplicate arrives is testing the machine's timing,
/// not its rule.
pub(super) fn cursor_discarder(state: &DiagnosticsState) -> impl FnOnce() + Send + 'static {
    let hub = state.change_hub.clone();
    let cursor = state.hub_cursor.clone();
    move || {
        let current = *lock_recover(&cursor);
        if let (Some(hub), Some(current)) = (hub, current) {
            let batch = hub.drain(current);
            // Store only if the slot still holds the subscription that was drained: an
            // eviction in between must not be undone by this write-back.
            let mut slot = lock_recover(&cursor);
            if *slot == Some(current) {
                *slot = Some(batch.cursor);
            }
        }
    }
}

/// Keep discarding until the hub has nothing left to say, and report whether it
/// went quiet within the budget.
///
/// A completed `fs::write` is one edit but several raw events, and the hub's
/// accumulator records them on its own schedule. Draining once leaves whatever
/// has not landed yet to arrive later — during a reconcile tick it would be read
/// as a delivery, and a test simulating a LOST delivery would observe the
/// opposite of what it set up. Consuming to quiet removes those events instead
/// of racing them.
pub(super) fn discard_until_quiet(
    state: &DiagnosticsState,
    hub: &WorkspaceChangeHub,
    quiet_rounds: usize,
    what: &str,
) {
    let mut quiet = 0usize;
    wait_until(what, || {
        let before = hub.events_seen();
        state.drain_and_discard_cursor();
        if hub.events_seen() == before {
            quiet += 1;
            if quiet == quiet_rounds {
                return Ok(());
            }
        } else {
            quiet = 0;
        }
        Err(format!("{quiet}/{quiet_rounds} quiet rounds, {} events seen", hub.events_seen()))
    });
}

pub(super) fn raw_generation(state: &DiagnosticsState) -> u64 {
    lock_inner(&state.inner).generation
}

pub(super) fn wait_for_apply(state: &DiagnosticsState, generation: u64, what: &str) {
    wait_until(what, || {
        let _ = state.read(|_, _| ());
        match raw_generation(state) {
            now if now > generation => Ok(()),
            now => Err(format!("generation still {now}, waiting for more than {generation}")),
        }
    });
}

pub(super) fn wait_for_delivery(
    hub: &WorkspaceChangeHub,
    cursor: &mut SinkCursor,
    needle: &str,
    what: &str,
) {
    let mut drained = 0usize;
    wait_until(what, || {
        let batch = hub.drain(*cursor);
        *cursor = batch.cursor;
        drained += batch.entries.len();
        if batch.entries.iter().any(|entry| entry.raw.to_string_lossy().contains(needle)) {
            Ok(())
        } else {
            Err(format!("{drained} entries delivered, none holding {needle:?}"))
        }
    });
}

/// The module of the finality counterexample, relative to its workspace.
pub(crate) const FINALITY_MODULE_REL: &str = "src/cf/CommonModules/М/Ext/Module.bsl";

/// The baseline a finality workspace carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FinalityForm {
    /// No baseline configured at all.
    Off,
    V1,
    Set,
    /// A partition set whose selection leaves the module's partition unsuppressed.
    Unsuppressed,
}

fn finality_git(dir: &Path, args: &[&str]) {
    let mut command = std::process::Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(&key);
        }
    }
    let output = command
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(args)
        .output()
        .expect("run git");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

/// A workspace for the finality counterexample, scoped by `[analysis].diff_base`.
///
/// The vendor commit holds the self-assignments a and b on 1-based lines 2 and 3, and the
/// baseline records the first `recorded` of them by occurrence. The working tree re-indents
/// b and adds c below it, so the diff scope is lines 3–4: b and c. A normalised snippet
/// ignores the indentation, so b keeps its recorded identity.
pub(crate) fn finality_workspace(form: FinalityForm, recorded: u32) -> tempfile::TempDir {
    use std::io::Write as _;

    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    write(root, "src/cf/Configuration.xml", "<Configuration/>");
    write(root, "src/cfe/Ext/Configuration.xml", "<Configuration/>");
    write(root, FINALITY_MODULE_REL, "Процедура Тест()\n    А = А;\n    А = А;\nКонецПроцедуры\n");
    let baseline = match form {
        FinalityForm::Off => "",
        FinalityForm::V1 => "[diagnostics.baseline]\npath = \"baseline.json\"\n",
        FinalityForm::Set => "[diagnostics.baseline]\ndirectory = \"baselines\"\n",
        FinalityForm::Unsuppressed => {
            "[diagnostics.baseline]\ndirectory = \"baselines\"\ninclude = [\"extension:Ext\"]\n"
        }
    };
    write(
        root,
        "bsl-analyzer.toml",
        &format!(
            "[source]\nroot = \"src/cf\"\n\
             extensions = [{{ name = \"Ext\", path = \"src/cfe/Ext\", scope = \"InfoBase\" }}]\n\n\
             [analysis]\ndiff_base = \"vendor\"\n\n\
             [diagnostics.parameters]\nSelfAssign = true\n\n{baseline}"
        ),
    );

    let entries: Vec<_> = (0..recorded)
        .map(|occurrence| ide::diagnostics_baseline::DiagnosticsBaselineEntry {
            fingerprint: ide::diagnostics_baseline::diagnostic_fingerprint(
                FINALITY_MODULE_REL,
                "SelfAssign",
                "А = А;",
                occurrence,
            ),
            path: FINALITY_MODULE_REL.to_owned(),
            code: "SelfAssign".to_owned(),
            snippet: "А = А;".to_owned(),
            occurrence,
            message: "SelfAssign".to_owned(),
            severity: "warning".to_owned(),
            range: ide::diagnostics_baseline::DiagnosticsBaselineRange {
                start_line: occurrence + 1,
                start_column: 4,
                end_line: occurrence + 1,
                end_column: 9,
            },
        })
        .collect();
    let project = project_model::Project::new(root).unwrap();
    match form {
        FinalityForm::Off => {}
        FinalityForm::V1 => {
            let resolved = project.diagnostics_baseline().unwrap().unwrap();
            let baseline = ide::diagnostics_baseline::DiagnosticsBaseline {
                schema_version: ide::diagnostics_baseline::DIAGNOSTICS_BASELINE_SCHEMA_VERSION,
                scope: ide::diagnostics_baseline::DiagnosticsBaselineScope {
                    source_root: resolved.scope.source_root.clone(),
                    extensions: resolved.scope.extensions.clone(),
                },
                diagnostics: entries,
            };
            fs::write(
                root.join("baseline.json"),
                ide::diagnostics_baseline::diagnostics_baseline_json(&baseline).unwrap(),
            )
            .unwrap();
        }
        FinalityForm::Set | FinalityForm::Unsuppressed => {
            use ide::partitioned_diagnostics_baseline::{
                diagnostics_manifest, diagnostics_manifest_json, diagnostics_partition_json,
                partition_object_path, DiagnosticsBaselineManifestEntry,
            };
            let plan = project.diagnostics_baseline_partition_plan().unwrap().unwrap();
            let directory =
                project_model::ManagedBaselineDirectory::open(root, "baselines", true).unwrap();
            let mut manifest_entries = Vec::new();
            for partition in &plan.partitions {
                if !plan.enabled_partition_ids.contains(&partition.id) {
                    continue;
                }
                let diagnostics = if partition.id == "main" { entries.clone() } else { vec![] };
                let bytes =
                    diagnostics_partition_json(partition.identity.clone(), diagnostics).unwrap();
                let hash = blake3::hash(&bytes).to_hex().to_string();
                let path = partition_object_path(&partition.id, &partition.key, &hash).unwrap();
                directory.create_file_new(&path).unwrap().write_all(&bytes).unwrap();
                manifest_entries.push(DiagnosticsBaselineManifestEntry {
                    partition_id: partition.id.clone(),
                    file: path,
                    blake3: hash,
                });
            }
            let manifest =
                diagnostics_manifest(plan.project_scope_fingerprint.clone(), manifest_entries);
            directory
                .create_file_new("manifest.json")
                .unwrap()
                .write_all(&diagnostics_manifest_json(&manifest).unwrap())
                .unwrap();
        }
    }

    finality_git(root, &["init", "-q"]);
    finality_git(root, &["add", "."]);
    finality_git(root, &["commit", "-q", "-m", "vendor"]);
    finality_git(root, &["branch", "vendor"]);
    write(
        root,
        FINALITY_MODULE_REL,
        "Процедура Тест()\n    А = А;\n\tА = А;\n\tА = А;\nКонецПроцедуры\n",
    );
    dir
}

/// Adds to the finality workspace's v1 baseline a recorded occurrence of the module that
/// the current text does not produce: only a run that proves the module analysed in full
/// may report it resolved.
pub(crate) fn finality_add_phantom(root: &Path) {
    let path = root.join("baseline.json");
    let mut baseline: ide::diagnostics_baseline::DiagnosticsBaseline =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut phantom = baseline.diagnostics[0].clone();
    phantom.occurrence = 7;
    phantom.fingerprint = ide::diagnostics_baseline::diagnostic_fingerprint(
        FINALITY_MODULE_REL,
        "SelfAssign",
        "А = А;",
        7,
    );
    baseline.diagnostics.push(phantom);
    fs::write(&path, ide::diagnostics_baseline::diagnostics_baseline_json(&baseline).unwrap())
        .unwrap();
}

/// Drops `[analysis].diff_base` from the finality workspace: the same files, unscoped.
pub(crate) fn finality_unscope(root: &Path) {
    let path = root.join("bsl-analyzer.toml");
    let config = fs::read_to_string(&path).unwrap().replace("diff_base = \"vendor\"\n", "");
    fs::write(path, config).unwrap();
}

/// A state of the finality workspace whose first load has finished. The loader thread is
/// joined, not polled for: it publishes the resident before it returns, so no wait on a
/// clock stands between the test and the loaded state.
pub(crate) fn finality_ready_state(root: &Path) -> DiagnosticsState {
    let state = DiagnosticsState::for_workspace(root.to_path_buf());
    let loader = state.ensure_loading().expect("the first load starts a build");
    loader.join().expect("the loader thread does not panic");
    assert!(
        matches!(state.status(), DiagnosticsStatus::Ready { .. }),
        "the load ended without publishing a resident: {:?}",
        state.status()
    );
    state
}

/// The module of the notification-exhaustion counterexample, relative to its workspace.
pub(crate) const NOTIFY_EXHAUSTION_MODULE_REL: &str = "CommonModules/Клиент/Ext/Module.bsl";
pub(crate) const NOTIFY_EXHAUSTION_NEIGHBOUR_REL: &str = "CommonModules/Сервер/Ext/Module.bsl";

/// A client common module whose notification projection exhausts its production work
/// budget, so its `DiagnosticsResult` reports the notify projection incomplete.
///
/// The exhaustion comes from MODULE-LEVEL conditionals. Each one feeds an item into the
/// module-code body, which saturates the projection's work budget at its hard cap, and
/// each one also charges the projection's conditional index — one entry, one merge
/// level of the range sort, and its segment-tree slots — for roughly `log2(N) + 3`
/// units. The index cost therefore grows as `N · (log2 N + 3)` while the budget stays
/// capped, and the count only has to clear that cap with a margin: 131,072 conditionals
/// charge ≈2.6M units against the ≈1.6M cap. In-method regions would lose this race —
/// they feed the per-item budget faster (256 units per body item) than the sort spends,
/// so the projection finishes before it exhausts.
pub(crate) fn notify_exhaustion_module_text() -> String {
    const REGIONS: usize = 131_072;
    let mut text = String::with_capacity(REGIONS * 32 + 256);
    for _ in 0..REGIONS {
        text.push_str("#Если Сервер Тогда\n#КонецЕсли\n");
    }
    text.push_str(
        "&НаКлиенте\nПроцедура Зарегистрировать()\n\tОписание = Новый ОписаниеОповещения(\"Обработчик\", ЭтотОбъект);\nКонецПроцедуры\n\n&НаКлиенте\nПроцедура Обработчик(Параметр)\nКонецПроцедуры\n",
    );
    text
}

/// A workspace holding the exhaustion module ([`notify_exhaustion_module_text`] at
/// [`NOTIFY_EXHAUSTION_MODULE_REL`]), a small server module that analyzes to completion,
/// and the optional diagnostics baseline written at `baseline.json`.
pub(crate) fn notify_exhaustion_workspace(
    baseline: Option<ide::diagnostics_baseline::DiagnosticsBaseline>,
) -> tempfile::TempDir {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    write_common_module(root, "Клиент", false, &notify_exhaustion_module_text());
    write_common_module(root, "Сервер", true, "Процедура Считать() Экспорт\nКонецПроцедуры\n");
    if let Some(baseline) = baseline {
        write(root, "bsl-analyzer.toml", "[diagnostics.baseline]\npath = \"baseline.json\"\n");
        fs::write(
            root.join("baseline.json"),
            ide::diagnostics_baseline::diagnostics_baseline_json(&baseline).unwrap(),
        )
        .unwrap();
    }
    dir
}

/// The baseline entries of the exhaustion stand: the module-level `CodeOutOfRegion`
/// finding of each module, recorded by occurrence, plus a phantom seventh occurrence of
/// the exhaustion module's finding that the text does not produce. Only a run that
/// proves a file analyzed in full may report the phantom resolved.
pub(crate) fn notify_exhaustion_baseline_entries(
) -> Vec<ide::diagnostics_baseline::DiagnosticsBaselineEntry> {
    use ide::diagnostics_baseline::{
        diagnostic_fingerprint, DiagnosticsBaselineEntry, DiagnosticsBaselineRange,
    };
    let entry = |path: &str, snippet: &str, occurrence: u32| DiagnosticsBaselineEntry {
        fingerprint: diagnostic_fingerprint(path, "CodeOutOfRegion", snippet, occurrence),
        path: path.to_owned(),
        code: "CodeOutOfRegion".to_owned(),
        snippet: snippet.to_owned(),
        occurrence,
        message: "CodeOutOfRegion".to_owned(),
        severity: "warning".to_owned(),
        range: DiagnosticsBaselineRange {
            start_line: 0,
            start_column: 0,
            end_line: 0,
            end_column: 8,
        },
    };
    let module = NOTIFY_EXHAUSTION_MODULE_REL;
    let neighbour = NOTIFY_EXHAUSTION_NEIGHBOUR_REL;
    // The two methods sit outside any #Область, so each yields one CodeOutOfRegion
    // finding whose snippet is the method's own declaration line.
    let registered = entry(module, "Процедура Зарегистрировать()", 0);
    let mut phantom = registered.clone();
    phantom.occurrence = 7;
    phantom.fingerprint =
        diagnostic_fingerprint(module, "CodeOutOfRegion", "Процедура Зарегистрировать()", 7);
    vec![registered, phantom, entry(neighbour, "Процедура Считать() Экспорт", 0)]
}

pub(crate) fn while_resident_busy(state: &DiagnosticsState, f: impl FnOnce()) {
    let _query = state.inner.lock();
    f();
}
