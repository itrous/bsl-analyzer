//! `cache list` and `cache prune`: the manual counterpart of the automatic abandoned-cache
//! sweep.
//!
//! The sweep removes what it can prove dead, and now also a scope digest a live backend has
//! superseded when another digest of the same living tree was registered more recently. These
//! commands show the whole family with what is actually knowable about each directory, and
//! remove from it on an explicit request or by the same rules. Removal is a dry run unless
//! `--execute` is given, which is the spelling `search baseline admin gc` and `prune` already
//! use.

use std::{
    error::Error,
    path::{Path, PathBuf},
    time::SystemTime,
};

use clap::{Args, Subcommand, ValueEnum};
use mcp_server::cache_inventory::{
    read_family, remove_entry, CacheEntry, FamilyInventory, LeaseState, Selection,
};

#[derive(Subcommand)]
pub enum CacheCommand {
    /// List every directory of the workspace cache family with its size, the workspace it
    /// records, the state of its lease, and what each of the two removal rules says about it.
    List(CacheListArgs),

    /// Remove cache directories that no live workspace needs. Prints the plan and changes
    /// nothing unless `--execute` is given; every line states why its directory was chosen or
    /// refused.
    Prune(CachePruneArgs),
}

#[derive(Args, Clone)]
pub struct CacheListArgs {
    #[command(flatten)]
    pub common: CacheCommonArgs,
}

#[derive(Args, Clone)]
pub struct CachePruneArgs {
    #[command(flatten)]
    pub common: CacheCommonArgs,

    /// Remove exactly these directories, by the name shown by `cache list`. Selects a directory
    /// whose workspace still exists even when a keep verdict (including a registered scope)
    /// would leave it; a live lease and a directory written within the last ten minutes still
    /// refuse it even when named. Repeat, or separate with commas.
    #[arg(long = "dir", value_delimiter = ',')]
    pub dirs: Vec<String>,

    /// Apply the plan. Without it nothing is deleted.
    #[arg(long)]
    pub execute: bool,
}

#[derive(Args, Clone)]
pub struct CacheCommonArgs {
    /// Cache base to read, as `mcp serve --cache-dir` takes it. Defaults to `BSL_CACHE_DIR`,
    /// then to the OS cache directory - the base of the family that persists across runs.
    #[arg(long = "cache-dir")]
    pub cache_dir: Option<PathBuf>,

    #[arg(long, value_enum, default_value_t = CacheOutputFormat::Text)]
    pub format: CacheOutputFormat,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum CacheOutputFormat {
    #[default]
    Text,
    Json,
}

pub fn run(command: CacheCommand) -> Result<(), Box<dyn Error + Send + Sync>> {
    match command {
        CacheCommand::List(args) => list(args),
        CacheCommand::Prune(args) => prune(args),
    }
}

/// Family directory to act on, and whether the automatic sweep reaches it.
///
/// Family directory: `--cache-dir`, else `BSL_CACHE_DIR`, else the OS cache directory.
///
/// A workspace that lives under the system temp directory is served by a throwaway family
/// instead, which these commands do not reach by default: it has no stable location to name, and
/// a run that wants it passes `--cache-dir`.
///
/// The automatic sweep only ever runs on the default base (an explicit `--cache-dir` may be
/// shared or user-owned), so a family reached through an override is reported as not swept.
fn family(cache_dir: Option<&Path>) -> std::io::Result<(PathBuf, bool)> {
    let (base, sweep_applies) = match cache_dir {
        Some(path) => (std::path::absolute(path)?, false),
        None => match std::env::var_os(mcp_server::WORKSPACE_CACHE_BASE_ENV) {
            // An empty override is refused here as `mcp serve` refuses it, so both read the
            // variable the same way instead of the command silently listing another family.
            Some(value) if value.is_empty() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "selected cache base is empty",
                ))
            }
            Some(value) => (std::path::absolute(PathBuf::from(value))?, false),
            None => (mcp_server::default_persistent_base()?, true),
        },
    };
    Ok((mcp_server::family_in_base(&base), sweep_applies))
}

/// A family directory that does not exist means nothing has been cached under this base yet - a
/// normal state on a fresh machine, and an answer to "what is there", not a failure. Every
/// other read error is still one.
fn read(
    family: &Path,
    named: &[String],
    now: SystemTime,
) -> std::io::Result<Option<FamilyInventory>> {
    match read_family(family, named, now) {
        Ok(inventory) => Ok(Some(inventory)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn missing_family(family: &Path) -> String {
    format!(
        "No workspace cache family at {}: nothing has been cached under this base.\n",
        family.display()
    )
}

fn list(args: CacheListArgs) -> Result<(), Box<dyn Error + Send + Sync>> {
    let now = SystemTime::now();
    let (family, sweep_applies) = family(args.common.cache_dir.as_deref())?;
    let Some(inventory) = read(&family, &[], now)? else {
        match args.common.format {
            CacheOutputFormat::Text => print!("{}", missing_family(&family)),
            CacheOutputFormat::Json => println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "family": family.display().to_string(),
                    "exists": false,
                    "truncated": false,
                    "total_size_bytes": 0,
                    "reclaimable_bytes": 0,
                    "entries": [],
                }))?
            ),
        }
        return Ok(());
    };
    match args.common.format {
        CacheOutputFormat::Text => print!("{}", render_list(&inventory, now, sweep_applies)),
        CacheOutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&list_json(&inventory, now, sweep_applies))?
            )
        }
    }
    Ok(())
}

fn prune(args: CachePruneArgs) -> Result<(), Box<dyn Error + Send + Sync>> {
    let now = SystemTime::now();
    let (family, sweep_applies) = family(args.common.cache_dir.as_deref())?;
    let Some(inventory) = read(&family, &args.dirs, now)? else {
        match args.common.format {
            CacheOutputFormat::Text => print!("{}", missing_family(&family)),
            CacheOutputFormat::Json => println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "family": family.display().to_string(),
                    "exists": false,
                    "executed": false,
                    "truncated": false,
                    "unknown_names": args.dirs,
                    "reclaimable_bytes": 0,
                    "removed": [],
                    "failed": [],
                    "entries": [],
                }))?
            ),
        }
        return Ok(());
    };
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    if args.execute {
        for (entry, _) in inventory.selected() {
            match remove_entry(&family, entry) {
                Ok(()) => removed.push(entry.name.clone()),
                Err(error) => failed.push((entry.name.clone(), error.to_string())),
            }
        }
    }
    match args.common.format {
        CacheOutputFormat::Text => {
            print!("{}", render_prune(&inventory, args.execute, &removed, &failed, now))
        }
        CacheOutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(&prune_json(
                &inventory,
                args.execute,
                &removed,
                &failed,
                now,
                sweep_applies
            ))?
        ),
    }
    if failed.is_empty() && inventory.unknown_names.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} cache directories could not be removed, {} named directories were not found",
            failed.len(),
            inventory.unknown_names.len()
        )
        .into())
    }
}

/// `1 directory` / `2 directories`: a count a person reads should not be ungrammatical.
fn directories(count: usize) -> String {
    format!("{count} {}", if count == 1 { "directory" } else { "directories" })
}

/// Mebibytes with one decimal: the family is measured in gigabytes and a byte count of it is
/// unreadable, while a directory below a tenth of a mebibyte is not worth a number.
fn mib(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

/// Age in whole days and hours. An absolute timestamp would need a date crate; what a reader
/// wants here is how long ago the directory was last written.
fn age(modified: Option<SystemTime>, now: SystemTime) -> String {
    let Some(elapsed) = modified.and_then(|modified| now.duration_since(modified).ok()) else {
        return "unknown".to_owned();
    };
    let hours = elapsed.as_secs() / 3600;
    if hours >= 24 {
        format!("{}d ago", hours / 24)
    } else {
        format!("{hours}h ago")
    }
}

fn workspace_line(entry: &CacheEntry) -> String {
    match (entry.workspace(), entry.tree) {
        (Some(tree), Some(existence)) => {
            let source = if entry.marker.is_some() { "marker" } else { "lease" };
            format!("{} ({source}, tree {})", tree.display(), existence.label())
        }
        _ => "not recorded".to_owned(),
    }
}

fn lease_line(entry: &CacheEntry) -> String {
    match &entry.lease {
        LeaseState::Stale { workspace: Some(_) } => "stale (names its workspace)".to_owned(),
        LeaseState::Stale { workspace: None } => "stale (names no workspace)".to_owned(),
        other => other.label().to_owned(),
    }
}

fn entry_block(entry: &CacheEntry, now: SystemTime, sweep_applies: bool) -> String {
    let verdict = match entry.selection {
        Selection::Prune(_) => "prune would remove",
        Selection::Keep(_) => "prune would keep",
    };
    // The automatic sweep only runs on the default base, so an explicit family must not claim
    // what it "would" do there.
    let sweep = if !sweep_applies {
        "not swept (only the default base is swept)"
    } else if entry.sweep_would_remove {
        "yes"
    } else {
        "no"
    };
    format!(
        "  {}\n    size:      {} in {} files, last write {}\n    workspace: {}\n    \
         lease:     {}\n    sweep:     {sweep}\n    {verdict}: {}\n",
        entry.name,
        mib(entry.size_bytes),
        entry.files,
        age(entry.modified, now),
        workspace_line(entry),
        lease_line(entry),
        entry.selection.explain(),
    )
}

fn render_list(inventory: &FamilyInventory, now: SystemTime, sweep_applies: bool) -> String {
    let mut out = format!("Workspace cache family {}\n", inventory.family.display());
    if inventory.entries.is_empty() {
        out.push_str("  (no cache directories)\n");
        return out;
    }
    let left_behind = inventory.entries.iter().filter(|entry| !entry.sweep_would_remove);
    out.push_str(&format!(
        "  {}, {} in all; the automatic sweep leaves {} of them behind, {}\n\n",
        directories(inventory.entries.len()),
        mib(inventory.total_size()),
        left_behind.clone().count(),
        mib(left_behind.map(|entry| entry.size_bytes).sum()),
    ));
    for entry in &inventory.entries {
        out.push_str(&entry_block(entry, now, sweep_applies));
    }
    out.push_str(&format!(
        "\n  `cache prune` would remove {} of them, reclaiming {}. The `sweep` line is what the \
         automatic sweep does on its own.\n",
        inventory.selected().count(),
        mib(inventory.reclaimable()),
    ));
    if inventory.truncated {
        out.push_str("  Listing stopped at the sweep's own entry limit; run again after this.\n");
    }
    out
}

fn render_prune(
    inventory: &FamilyInventory,
    executed: bool,
    removed: &[String],
    failed: &[(String, String)],
    now: SystemTime,
) -> String {
    let mut out = format!("Workspace cache family {}\n", inventory.family.display());
    if inventory.truncated {
        out.push_str(
            "  The family holds more entries than the sweep's own limit; only the first were read.\n",
        );
    }
    for name in &inventory.unknown_names {
        if inventory.truncated {
            out.push_str(&format!(
                "  No directory named {name} among those read; the listing stopped at the \
                 sweep's entry limit.\n"
            ));
        } else {
            out.push_str(&format!("  No directory named {name}; nothing was done about it.\n"));
        }
    }
    let selected: Vec<&CacheEntry> = inventory.selected().map(|(entry, _)| entry).collect();
    if selected.is_empty() {
        out.push_str("  Nothing selected for removal.\n");
    } else {
        // Only a successful rename-and-delete reclaimed anything: a directory that failed is
        // reported below and must not be counted in this line as removed.
        let (count, bytes) = if executed {
            let reclaimed: Vec<&CacheEntry> =
                selected.iter().copied().filter(|entry| removed.contains(&entry.name)).collect();
            (removed.len(), reclaimed.iter().map(|entry| entry.size_bytes).sum())
        } else {
            (selected.len(), inventory.reclaimable())
        };
        out.push_str(&format!(
            "  {} {}, {} in all:\n",
            directories(count),
            if executed { "removed" } else { "selected for removal" },
            mib(bytes),
        ));
        for entry in &selected {
            let outcome = if !executed {
                "would remove".to_owned()
            } else if removed.contains(&entry.name) {
                "removed".to_owned()
            } else {
                "FAILED".to_owned()
            };
            out.push_str(&format!(
                "    {outcome} {} ({}, last write {}) - {}\n",
                entry.name,
                mib(entry.size_bytes),
                age(entry.modified, now),
                entry.selection.explain(),
            ));
        }
    }
    let kept: Vec<&CacheEntry> =
        inventory.entries.iter().filter(|entry| entry.selection.prune_reason().is_none()).collect();
    if !kept.is_empty() {
        out.push_str(&format!("  {} kept:\n", directories(kept.len())));
        for entry in kept {
            out.push_str(&format!(
                "    kept {} ({}) - {}\n",
                entry.name,
                mib(entry.size_bytes),
                entry.selection.explain(),
            ));
        }
    }
    for (name, error) in failed {
        out.push_str(&format!("  {name}: {error}\n"));
    }
    if !executed && !selected.is_empty() {
        out.push_str("  Dry run: nothing was deleted. Use --execute to apply.\n");
    }
    out
}

fn entry_json(entry: &CacheEntry, now: SystemTime) -> serde_json::Value {
    serde_json::json!({
        "name": entry.name,
        "path": entry.path.display().to_string(),
        "size_bytes": entry.size_bytes,
        "files": entry.files,
        "last_write_seconds_ago": entry
            .modified
            .and_then(|modified| now.duration_since(modified).ok())
            .map(|elapsed| elapsed.as_secs()),
        "workspace": entry.workspace().map(|tree| tree.display().to_string()),
        "workspace_source": entry.workspace().map(|_| {
            if entry.marker.is_some() {
                "marker"
            } else {
                "lease"
            }
        }),
        "workspace_tree": entry.tree.map(|existence| existence.label()),
        "lease": entry.lease.label(),
        "sweep_would_remove": entry.sweep_would_remove,
        "prune_selects": entry.selection.prune_reason().is_some(),
        "reason": entry.selection.label(),
        "reason_text": entry.selection.explain(),
    })
}

fn list_json(
    inventory: &FamilyInventory,
    now: SystemTime,
    sweep_applies: bool,
) -> serde_json::Value {
    serde_json::json!({
        "family": inventory.family.display().to_string(),
        "exists": true,
        "sweep_applies": sweep_applies,
        "truncated": inventory.truncated,
        "total_size_bytes": inventory.total_size(),
        "reclaimable_bytes": inventory.reclaimable(),
        "entries": inventory
            .entries
            .iter()
            .map(|entry| entry_json(entry, now))
            .collect::<Vec<_>>(),
    })
}

fn prune_json(
    inventory: &FamilyInventory,
    executed: bool,
    removed: &[String],
    failed: &[(String, String)],
    now: SystemTime,
    sweep_applies: bool,
) -> serde_json::Value {
    serde_json::json!({
        "family": inventory.family.display().to_string(),
        "exists": true,
        "sweep_applies": sweep_applies,
        "executed": executed,
        "truncated": inventory.truncated,
        "unknown_names": inventory.unknown_names,
        "reclaimable_bytes": inventory.reclaimable(),
        "removed": removed,
        "failed": failed
            .iter()
            .map(|(name, error)| serde_json::json!({ "name": name, "error": error }))
            .collect::<Vec<_>>(),
        "entries": inventory
            .entries
            .iter()
            .map(|entry| entry_json(entry, now))
            .collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    /// A fixture family: directories built by hand, as the ones found on disk are.
    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self { dir: stdx::test_temp::tempdir().unwrap() }
        }

        fn path(&self) -> &Path {
            self.dir.path()
        }

        fn entry(&self, name: &str, bytes: usize) -> PathBuf {
            let dir = self.dir.path().join(name);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("bsl-graph.db"), vec![b'x'; bytes]).unwrap();
            dir
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(self.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| !name.ends_with(".lock"))
                .collect();
            names.sort();
            names
        }

        /// Every path under the family with its size: a dry run has to leave this identical,
        /// and a listing of names alone would not notice an emptied file.
        fn snapshot(&self) -> Vec<String> {
            let mut rows: Vec<String> = walkdir::WalkDir::new(self.path())
                .follow_links(false)
                .into_iter()
                .flatten()
                .map(|entry| {
                    let size = entry.metadata().map(|meta| meta.len()).unwrap_or_default();
                    format!("{} {size}", entry.path().display())
                })
                .collect();
            rows.sort();
            rows
        }

        fn read(&self, named: &[&str]) -> FamilyInventory {
            let named: Vec<String> = named.iter().map(|name| (*name).to_owned()).collect();
            read_family(self.path(), &named, later()).unwrap()
        }
    }

    /// When the report is taken: forty days after the fixture was built, so a directory in it
    /// is unambiguously old. The clock moves rather than the files, because `measure` reports
    /// the newest time inside a directory - its own mtime included - and `std` cannot backdate
    /// a directory on Windows.
    const FORTY_DAYS: Duration = Duration::from_secs(40 * 24 * 3600);

    fn later() -> SystemTime {
        SystemTime::now() + FORTY_DAYS
    }

    fn live_lease(dir: &Path) {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        let record = serde_json::json!({
            "generation": 1, "token": 1, "pid": 1, "heartbeat_secs": now,
        });
        fs::write(dir.join("writer.lease"), record.to_string()).unwrap();
    }

    #[test]
    fn list_states_both_verdicts_for_a_directory_with_no_identity() {
        let fixture = Fixture::new();
        fixture.entry("aa", 2 * 1024 * 1024);
        let rendered = render_list(&fixture.read(&[]), later(), true);
        assert!(rendered.contains("size:      2.0 MB in 1 files"), "{rendered}");
        assert!(rendered.contains("workspace: not recorded"), "{rendered}");
        assert!(rendered.contains("lease:     absent"), "{rendered}");
        assert!(rendered.contains("sweep:     no"), "{rendered}");
        assert!(
            rendered
                .contains("prune would remove: nothing in it records which workspace it serves"),
            "{rendered}"
        );
    }

    #[test]
    fn an_explicit_base_does_not_claim_what_the_sweep_would_do() {
        let fixture = Fixture::new();
        fixture.entry("aa", 1024);
        let rendered = render_list(&fixture.read(&[]), later(), false);
        assert!(rendered.contains("sweep:     not swept"), "{rendered}");
    }

    #[test]
    fn list_names_the_live_writer_as_the_reason_it_is_kept() {
        let fixture = Fixture::new();
        let dir = fixture.entry("aa", 1024);
        live_lease(&dir);
        let rendered = render_list(&fixture.read(&[]), later(), true);
        assert!(rendered.contains("lease:     live"), "{rendered}");
        assert!(rendered.contains("prune would keep: a live writer holds its lease"), "{rendered}");
    }

    #[test]
    fn list_tells_an_existing_tree_from_a_gone_one() {
        let fixture = Fixture::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let present = fixture.entry("aa", 1024);
        fs::write(present.join("workspace.path"), tree.path().to_string_lossy().as_bytes())
            .unwrap();
        let gone = fixture.entry("bb", 1024);
        let missing = fixture.path().join("no-such-tree");
        fs::write(gone.join("workspace.path"), missing.to_string_lossy().as_bytes()).unwrap();
        let rendered = render_list(&fixture.read(&[]), later(), true);
        assert!(rendered.contains("tree present)"), "{rendered}");
        assert!(rendered.contains("tree gone)"), "{rendered}");
        assert!(rendered.contains("(marker, tree"), "{rendered}");
        assert!(
            rendered.contains("prune would remove: the workspace it was built for no longer"),
            "{rendered}"
        );
    }

    #[test]
    fn an_empty_family_says_so_instead_of_printing_a_total() {
        let fixture = Fixture::new();
        let rendered = render_list(&fixture.read(&[]), later(), true);
        assert!(rendered.contains("(no cache directories)"), "{rendered}");
    }

    #[test]
    fn a_dry_run_prints_the_plan_and_deletes_nothing() {
        let fixture = Fixture::new();
        fixture.entry("aa", 3 * 1024 * 1024);
        let tree = stdx::test_temp::tempdir().unwrap();
        let kept = fixture.entry("bb", 1024);
        fs::write(kept.join("workspace.path"), tree.path().to_string_lossy().as_bytes()).unwrap();
        let before = fixture.snapshot();
        let inventory = fixture.read(&[]);
        let rendered = render_prune(&inventory, false, &[], &[], later());
        assert!(rendered.contains("1 directory selected for removal, 3.0 MB in all"), "{rendered}");
        assert!(
            rendered.contains(
                "would remove aa (3.0 MB, last write 40d ago) - nothing in it records which \
                 workspace it serves"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("kept bb (0.0 MB) - the workspace it records still"),
            "{rendered}"
        );
        assert!(rendered.contains("Dry run: nothing was deleted. Use --execute to apply."));
        assert_eq!(fixture.snapshot(), before, "a dry run must leave the fixture untouched");
    }

    #[test]
    fn executing_removes_only_the_selected_directory() {
        let fixture = Fixture::new();
        fixture.entry("aa", 1024);
        let live = fixture.entry("bb", 1024);
        live_lease(&live);
        let inventory = fixture.read(&[]);
        let mut removed = Vec::new();
        for (entry, _) in inventory.selected() {
            remove_entry(fixture.path(), entry).unwrap();
            removed.push(entry.name.clone());
        }
        let rendered = render_prune(&inventory, true, &removed, &[], later());
        assert!(rendered.contains("1 directory removed, 0.0 MB in all"), "{rendered}");
        assert!(rendered.contains("removed aa ("), "{rendered}");
        assert_eq!(fixture.names(), ["bb"]);
    }

    #[test]
    fn the_removed_line_counts_only_what_was_removed() {
        let fixture = Fixture::new();
        fixture.entry("aa", 1024);
        fixture.entry("bb", 2048);
        let failed = vec![("bb".to_owned(), "access denied".to_owned())];
        let rendered = render_prune(&fixture.read(&[]), true, &["aa".to_owned()], &failed, later());
        assert!(rendered.contains("1 directory removed, 0.0 MB in all"), "{rendered}");
        assert!(rendered.contains("FAILED bb"), "{rendered}");
    }

    #[test]
    fn a_truncated_read_is_named_instead_of_a_missing_directory() {
        let fixture = Fixture::new();
        let inventory = FamilyInventory {
            family: fixture.path().to_path_buf(),
            entries: Vec::new(),
            truncated: true,
            unknown_names: vec!["aa".to_owned()],
        };
        let rendered = render_prune(&inventory, false, &[], &[], later());
        assert!(rendered.contains("only the first were read"), "{rendered}");
        assert!(rendered.contains("No directory named aa among those read"), "{rendered}");
        assert!(!rendered.contains("nothing was done about it"), "{rendered}");
    }

    #[test]
    fn naming_a_directory_the_family_lacks_is_said_out_loud() {
        let fixture = Fixture::new();
        fixture.entry("aa", 1024);
        let rendered = render_prune(&fixture.read(&["nope"]), false, &[], &[], later());
        assert!(rendered.contains("No directory named nope"), "{rendered}");
        assert!(rendered.contains("Nothing selected for removal."), "{rendered}");
        assert!(rendered.contains("kept aa (0.0 MB) - not among the directories named with --dir"));
    }

    #[test]
    fn naming_a_directory_whose_tree_exists_selects_it() {
        let fixture = Fixture::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let dir = fixture.entry("aa", 1024);
        fs::write(dir.join("workspace.path"), tree.path().to_string_lossy().as_bytes()).unwrap();
        let rendered = render_prune(&fixture.read(&["aa"]), false, &[], &[], later());
        assert!(
            rendered.contains(
                "would remove aa (0.0 MB, last write 40d ago) - named on the \
                               command line with --dir"
            ),
            "{rendered}"
        );
    }

    #[test]
    fn a_failed_removal_is_reported_by_name() {
        let fixture = Fixture::new();
        fixture.entry("aa", 1024);
        let failed = vec![("aa".to_owned(), "access denied".to_owned())];
        let rendered = render_prune(&fixture.read(&[]), true, &[], &failed, later());
        assert!(rendered.contains("FAILED aa ("), "{rendered}");
        assert!(rendered.contains("aa: access denied"), "{rendered}");
    }

    #[test]
    fn json_carries_both_verdicts_and_the_reason_code() {
        let fixture = Fixture::new();
        let dir = fixture.entry("aa", 1024);
        live_lease(&dir);
        fixture.entry("bb", 1024);
        let value = list_json(&fixture.read(&[]), later(), true);
        let entries = value["entries"].as_array().unwrap();
        let live = entries.iter().find(|entry| entry["name"] == "aa").unwrap();
        assert_eq!(live["lease"], "live");
        assert_eq!(live["prune_selects"], false);
        assert_eq!(live["reason"], "live-writer");
        assert_eq!(live["sweep_would_remove"], false);
        let orphan = entries.iter().find(|entry| entry["name"] == "bb").unwrap();
        assert_eq!(orphan["prune_selects"], true);
        assert_eq!(orphan["reason"], "unidentified");
        assert_eq!(orphan["sweep_would_remove"], false);
        assert_eq!(value["reclaimable_bytes"], 1024);
        // Only the orphan is reclaimable; the total also carries the live directory,
        // lease record included, whose length is not this test's subject.
        assert!(
            value["total_size_bytes"].as_u64().unwrap() > 1024,
            "{}",
            value["total_size_bytes"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn json_of_a_family_under_a_non_utf8_base_is_still_written() {
        use std::os::unix::ffi::OsStringExt;
        let root = stdx::test_temp::tempdir().unwrap();
        let family = root
            .path()
            .join(std::ffi::OsString::from_vec(b"nonutf\xff".to_vec()))
            .join("workspaces")
            .join("v1");
        fs::create_dir_all(family.join("aa")).unwrap();
        fs::write(family.join("aa").join("bsl-graph.db"), b"x").unwrap();
        let inventory = read_family(&family, &[], later()).unwrap();
        let json = serde_json::to_string(&list_json(&inventory, later(), true)).unwrap();
        assert!(json.contains("nonutf"), "{json}");
    }

    #[test]
    fn prune_json_of_a_dry_run_removes_nothing_and_says_so() {
        let fixture = Fixture::new();
        fixture.entry("aa", 1024);
        let before = fixture.snapshot();
        let value = prune_json(&fixture.read(&[]), false, &[], &[], later(), true);
        assert_eq!(value["executed"], false);
        assert_eq!(value["removed"].as_array().unwrap().len(), 0);
        assert_eq!(value["reclaimable_bytes"], 1024);
        assert_eq!(fixture.snapshot(), before);
    }

    #[test]
    fn a_family_that_was_never_created_reads_as_absent_rather_than_failing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let missing = dir.path().join("workspaces").join("v1");
        assert!(read(&missing, &[], later()).unwrap().is_none());
        let rendered = missing_family(&missing);
        assert!(rendered.contains("nothing has been cached under this base"), "{rendered}");
        assert!(rendered.contains(&missing.display().to_string()), "{rendered}");
    }

    #[test]
    fn an_unreadable_family_is_still_an_error() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let not_a_directory = dir.path().join("file");
        fs::write(&not_a_directory, b"x").unwrap();
        let error = read(&not_a_directory, &[], later()).unwrap_err();
        assert_ne!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
    }

    #[test]
    fn one_directory_is_not_called_directories() {
        assert_eq!(directories(1), "1 directory");
        assert_eq!(directories(0), "0 directories");
        assert_eq!(directories(2), "2 directories");
    }

    #[test]
    fn an_explicit_cache_dir_names_the_family_under_it() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let (resolved, sweep_applies) = family(Some(dir.path())).unwrap();
        assert_eq!(resolved, dir.path().join("workspaces").join("v1"));
        assert!(!sweep_applies, "the automatic sweep never runs on an explicit base");
    }
}
