//! Shared workspace-drift classification.
//!
//! One implementation of "what did these drained hub entries change" so diagnostics and
//! search agree on the taxonomy instead of each re-deriving it. Events are hints: this
//! re-stats every path ([`file_fingerprint`]) so a coalesced create/delete settles on
//! what is actually on disk now — the "stats are truth" discipline the diagnostics drift
//! path has always used.
//!
//! The taxonomy (`.xml` metadata / `.bsl` body modified / `.bsl` removed / subtree
//! rescan / config) is shared, and extension matching is case-insensitive for every
//! caller — one policy, owned by `bsl_conventions`. Baseline-relative behaviour is
//! still the caller's, selected by the `baseline` argument:
//!
//! - With a baseline (diagnostics), a new `.bsl` lands in `bsl_added`, a removed
//!   tracked `.bsl` in `bsl_removed` — both are reconciled into the live resident in
//!   place (the file universe moves without a rebuild). Content-unchanged touches are
//!   dropped, and `new_fp`/`removed_keys` carry the stats delta. Only a removed
//!   directory subtree (descendants unenumerable) remains `structural_rescan`.
//! - Without a baseline (search), every present `.bsl` is `bsl_modified`, every gone
//!   `.bsl` is `bsl_removed`, and every `.xml` (present or gone) is a resolver input;
//!   `structural_rescan` reduces to a real subtree removal.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::change_hub::{ChangeEntry, ChangeKind};
#[cfg(test)]
use crate::graph::scan::file_fingerprint;
use crate::graph::scan::file_fingerprint_aliased;

/// A changed path in both spellings drift consumers need. `key` is the scan-universe
/// canonical string (diagnostics stats, resolves, and re-keys by it); `raw` is the
/// watcher's spelling (search strips its possibly-symlinked source root against it, so a
/// canonicalised key would fail to match).
pub(crate) struct DriftPath {
    pub key: String,
    pub raw: PathBuf,
}

/// Drained hub entries bucketed by on-disk truth and file class. See the module docs for
/// the baseline-relative behaviour.
#[derive(Default)]
pub(crate) struct DriftClassification {
    /// `.xml` metadata that changed (added / edited / removed). Diagnostics point-refreshes
    /// the substrate for these; search resolves them to affected documents.
    pub xml_paths: Vec<DriftPath>,
    /// `.bsl` bodies present on disk with changed content. Diagnostics re-keys them; search
    /// marks them dirty.
    pub bsl_modified: Vec<DriftPath>,
    /// Brand-new `.bsl` files (present on disk, absent from the baseline). Diagnostics
    /// registers them into the live resident in place. Empty without a baseline (search
    /// treats any present file as `bsl_modified`).
    pub bsl_added: Vec<DriftPath>,
    /// `.bsl` files gone from disk. Search removes them; diagnostics tombstones the
    /// resident registration in place (only tracked files land here with a baseline).
    pub bsl_removed: Vec<DriftPath>,
    /// A change no point-refresh can express: a removed directory subtree whose
    /// descendants the drain could not enumerate. Diagnostics full-rebuilds; search
    /// re-walks.
    pub structural_rescan: bool,
    /// An analyzer config file at the workspace root changed.
    pub config_changed: bool,
    /// On-disk fingerprints for every present drifted file (added/edited `.xml`, added
    /// and modified `.bsl`), for the diagnostics stats delta. Empty without a baseline.
    pub new_fp: HashMap<String, u64>,
    /// Baseline keys now gone (a removed tracked `.xml` or `.bsl`), for the diagnostics
    /// stats delta. Empty without a baseline.
    pub removed_keys: Vec<String>,
}

/// Classify drained hub `entries`. `config_paths` are the canonical analyzer-config file
/// paths at the workspace root (a match forces `config_changed`); `baseline` is the
/// per-path fingerprint map to diff against, or `None` for the stateless (search) policy.
pub(crate) fn classify_drift(
    entries: &[ChangeEntry],
    config_paths: &HashSet<PathBuf>,
    baseline: Option<&HashMap<String, u64>>,
    source_roots: &[PathBuf],
    exclusions: &project_model::ExcludedPaths,
) -> DriftClassification {
    let mut out = DriftClassification::default();
    let mut seen: HashSet<String> = HashSet::new();
    let colliding_edt =
        project_model::source_set::CollidingEdtFilter::new_in_scope(source_roots, exclusions);

    for entry in entries {
        // A vanished directory subtree expands into removed descendants the drain could
        // not enumerate — structural, so let a full scan/rebuild (or re-walk) sort it out.
        if entry.kind == ChangeKind::SubtreeRemoved {
            out.structural_rescan = true;
            continue;
        }
        // Only a file at THIS exact location is config drift; an identically-named file
        // elsewhere in the tree is not (parity with the scan path).
        if config_paths.contains(&entry.canonical) {
            out.config_changed = true;
            continue;
        }
        // `canonical` already carries the scan-universe key spelling.
        let key = entry.canonical.to_string_lossy().into_owned();
        if !seen.insert(key.clone()) {
            continue;
        }
        let is_meta = project_model::is_metadata_path(Path::new(&key));
        let is_bsl = project_model::is_bsl_source_path(Path::new(&key));
        if !is_meta && !is_bsl {
            continue;
        }
        if is_bsl
            && (colliding_edt.is_colliding(&entry.raw)
                || colliding_edt.is_colliding(&entry.canonical))
        {
            continue;
        }
        let is_xml = is_meta;
        let drift_path = |k: &str| DriftPath { key: k.to_owned(), raw: entry.raw.clone() };
        let fp_opt = file_fingerprint_aliased(&entry.canonical, &entry.raw);

        // Creating or removing a root descriptor (`Configuration.xml` / `Configuration/Configuration.mdo`)
        // can flip a root between Designer, EDT, and colliding layouts — force a full rescan so
        // colliding BSL membership stays history-independent. When `baseline` is `None` (search drift),
        // also keep flowing into `out.xml_paths` so whole-collection context marks still run.
        if is_xml
            && (bsl_metadata::source_layout::is_configuration_descriptor_path(&entry.raw)
                || bsl_metadata::source_layout::is_configuration_descriptor_path(&entry.canonical))
            && baseline.is_none_or(|base| base.contains_key(&key) != fp_opt.is_some())
        {
            out.structural_rescan = true;
            if baseline.is_some() {
                continue;
            }
        }

        match fp_opt {
            Some(fp) => match baseline {
                // Search: any present file is a body edit / metadata edit to act on.
                None => {
                    if is_xml {
                        out.xml_paths.push(drift_path(&key));
                    } else {
                        out.bsl_modified.push(drift_path(&key));
                    }
                }
                Some(base) => match base.get(&key) {
                    // Unchanged content (a spurious event or a mtime-only touch): no-op.
                    Some(&old) if old == fp => {}
                    Some(_) => {
                        if is_xml {
                            out.xml_paths.push(drift_path(&key));
                        } else {
                            out.bsl_modified.push(drift_path(&key));
                        }
                        out.new_fp.insert(key.clone(), fp);
                    }
                    None => {
                        // A brand-new `.xml` is a substrate re-discovery; a brand-new
                        // `.bsl` is an in-place resident registration.
                        if is_xml {
                            out.xml_paths.push(drift_path(&key));
                        } else {
                            out.bsl_added.push(drift_path(&key));
                        }
                        out.new_fp.insert(key.clone(), fp);
                    }
                },
            },
            None => match baseline {
                // Search: a gone file is a removal (`.bsl`) or a metadata removal (`.xml`).
                None => {
                    if is_xml {
                        out.xml_paths.push(drift_path(&key));
                    } else {
                        out.bsl_removed.push(drift_path(&key));
                    }
                }
                Some(base) => {
                    // Only act on the removal of a file that was tracked; an untracked
                    // removal is not drift for the resident.
                    if base.contains_key(&key) {
                        if is_xml {
                            out.xml_paths.push(drift_path(&key));
                        } else {
                            out.bsl_removed.push(drift_path(&key));
                        }
                        out.removed_keys.push(key.clone());
                    }
                }
            },
        }

        // Touching, modifying, or removing an ordinary form binary (`Form.bin` / `Form.oform`)
        // can flip its companion `Form.json` sidecar between fresh and stale even when the
        // binary's own content fingerprint did not change. Only recheck companions that are
        // actually present on disk, tracked in `baseline`, not excluded, and whose fingerprint
        // changed — never insert an absent/unchanged companion into `seen` lest it swallow a
        // later real removal event in the same batch.
        if let Some(base) = baseline {
            if let Some(comp_raw) =
                bsl_metadata::xml_parser::find_ordinary_binary_companion_sidecar(&entry.raw)
                    .or_else(|| {
                        bsl_metadata::xml_parser::find_ordinary_binary_companion_sidecar(
                            &entry.canonical,
                        )
                    })
            {
                let comp_canon = comp_raw.canonicalize().unwrap_or_else(|_| comp_raw.clone());
                let comp_key = comp_canon.to_string_lossy().into_owned();
                if !seen.contains(&comp_key)
                    && base.contains_key(&comp_key)
                    && !exclusions.is_excluded(&comp_canon)
                    && !exclusions.is_excluded(&comp_raw)
                {
                    if let Some(comp_fp) = file_fingerprint_aliased(&comp_canon, &comp_raw) {
                        if base.get(&comp_key).copied() != Some(comp_fp) {
                            seen.insert(comp_key.clone());
                            out.xml_paths.push(DriftPath { key: comp_key.clone(), raw: comp_raw });
                            out.new_fp.insert(comp_key, comp_fp);
                        }
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(canonical: &str, kind: ChangeKind) -> ChangeEntry {
        ChangeEntry {
            canonical: PathBuf::from(canonical),
            raw: PathBuf::from(canonical),
            kind,
            seq: 0,
        }
    }

    /// Without a baseline (search), on-disk truth drives the taxonomy: a present `.bsl`
    /// is a body edit, a gone `.bsl` a removal, any `.xml` a resolver input, and a
    /// subtree removal a re-walk. No fingerprints are computed.
    #[test]
    fn stateless_policy_buckets_by_kind_and_extension() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let present_bsl = root.join("Present.bsl");
        std::fs::write(&present_bsl, "Процедура П() КонецПроцедуры").unwrap();
        let present_xml = root.join("Present.xml");
        std::fs::write(&present_xml, "<x/>").unwrap();
        let gone_bsl = root.join("Gone.bsl");
        let gone_xml = root.join("Gone.xml");

        let entries = [
            entry(present_bsl.to_str().unwrap(), ChangeKind::MaybeChanged),
            entry(present_xml.to_str().unwrap(), ChangeKind::MaybeChanged),
            entry(gone_bsl.to_str().unwrap(), ChangeKind::MaybeRemoved),
            entry(gone_xml.to_str().unwrap(), ChangeKind::MaybeRemoved),
            entry(&root.join("Catalogs").to_string_lossy(), ChangeKind::SubtreeRemoved),
        ];

        let class = classify_drift(
            &entries,
            &HashSet::new(),
            None,
            &[],
            &project_model::ExcludedPaths::default(),
        );

        assert_eq!(class.bsl_modified.len(), 1);
        assert_eq!(class.bsl_modified[0].key, present_bsl.to_string_lossy());
        assert_eq!(class.bsl_removed.len(), 1);
        assert_eq!(class.bsl_removed[0].key, gone_bsl.to_string_lossy());
        // A present and a removed xml both feed the resolver.
        assert_eq!(class.xml_paths.len(), 2);
        assert!(class.structural_rescan, "a subtree removal forces a re-walk");
        assert!(class.new_fp.is_empty(), "no fingerprints without a baseline");
        assert!(class.removed_keys.is_empty());
    }

    /// With a baseline (diagnostics), content-unchanged touches drop out, a modified body
    /// is a re-key with a fresh fingerprint, and a new `.bsl` folds into a structural
    /// rebuild — the old inline rules.
    #[test]
    fn baseline_policy_matches_inline_rules() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let modified = root.join("Modified.bsl");
        std::fs::write(&modified, "Процедура П() КонецПроцедуры").unwrap();
        let unchanged = root.join("Unchanged.bsl");
        std::fs::write(&unchanged, "Процедура Н() КонецПроцедуры").unwrap();
        let new_bsl = root.join("New.bsl");
        std::fs::write(&new_bsl, "Процедура М() КонецПроцедуры").unwrap();
        let edited_xml = root.join("Edited.xml");
        std::fs::write(&edited_xml, "<x/>").unwrap();

        let mut baseline = HashMap::new();
        // `Unchanged.bsl` carries its true current fingerprint (so it is skipped);
        // `Modified.bsl` a stale one (so it is re-keyed). `New.bsl`/`Edited.xml` absent.
        baseline.insert(
            unchanged.to_string_lossy().into_owned(),
            file_fingerprint(&unchanged).unwrap(),
        );
        baseline.insert(modified.to_string_lossy().into_owned(), 0);

        let entries = [
            entry(modified.to_str().unwrap(), ChangeKind::MaybeChanged),
            entry(unchanged.to_str().unwrap(), ChangeKind::MaybeChanged),
            entry(new_bsl.to_str().unwrap(), ChangeKind::MaybeChanged),
            entry(edited_xml.to_str().unwrap(), ChangeKind::MaybeChanged),
        ];

        let class = classify_drift(
            &entries,
            &HashSet::new(),
            Some(&baseline),
            &[],
            &project_model::ExcludedPaths::default(),
        );

        assert_eq!(class.bsl_modified.len(), 1, "only the content-changed body");
        assert_eq!(class.bsl_modified[0].key, modified.to_string_lossy());
        assert!(class.new_fp.contains_key(&modified.to_string_lossy().into_owned()));
        assert_eq!(class.xml_paths.len(), 1, "the new xml is a substrate re-discovery");
        assert_eq!(class.bsl_added.len(), 1, "a new .bsl registers in place");
        assert_eq!(class.bsl_added[0].key, new_bsl.to_string_lossy());
        assert!(
            class.new_fp.contains_key(&new_bsl.to_string_lossy().into_owned()),
            "the new body's fingerprint enters the stats delta"
        );
        assert!(!class.structural_rescan, "a new .bsl no longer forces a rebuild");
        assert!(class.bsl_removed.is_empty(), "nothing was removed");
    }

    /// A tracked `.bsl` removal unregisters in place; an untracked removal is a no-op.
    /// A tracked `.xml` removal is a resolver input; both removals carry stats-delete keys.
    #[test]
    fn baseline_policy_gates_removals_on_the_baseline() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let tracked_bsl = root.join("Tracked.bsl");
        let untracked_bsl = root.join("Untracked.bsl");
        let tracked_xml = root.join("Tracked.xml");

        let mut baseline = HashMap::new();
        baseline.insert(tracked_bsl.to_string_lossy().into_owned(), 1);
        baseline.insert(tracked_xml.to_string_lossy().into_owned(), 2);

        let entries = [
            entry(tracked_bsl.to_str().unwrap(), ChangeKind::MaybeRemoved),
            entry(untracked_bsl.to_str().unwrap(), ChangeKind::MaybeRemoved),
            entry(tracked_xml.to_str().unwrap(), ChangeKind::MaybeRemoved),
        ];

        let class = classify_drift(
            &entries,
            &HashSet::new(),
            Some(&baseline),
            &[],
            &project_model::ExcludedPaths::default(),
        );

        assert!(!class.structural_rescan, "a tracked body removal unregisters in place");
        assert_eq!(class.bsl_removed.len(), 1, "only the tracked body removal is drift");
        assert_eq!(class.bsl_removed[0].key, tracked_bsl.to_string_lossy());
        assert_eq!(class.xml_paths.len(), 1, "the tracked xml removal feeds the resolver");
        let mut removed = class.removed_keys.clone();
        removed.sort();
        let mut expected = vec![
            tracked_bsl.to_string_lossy().into_owned(),
            tracked_xml.to_string_lossy().into_owned(),
        ];
        expected.sort();
        assert_eq!(removed, expected, "both tracked removals leave the stats baseline");
    }

    /// Extension matching is policy-dependent: the baseline (diagnostics) policy keeps the
    /// old exact lowercase suffix, so an uppercase `Module.BSL` is ignored; the stateless
    /// (search) policy matches case-insensitively, so the same path is classified.
    #[test]
    fn an_uppercase_extension_is_a_body_for_both_callers() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let upper = root.join("Module.BSL");
        std::fs::write(&upper, "Процедура П() КонецПроцедуры").unwrap();
        let key = upper.to_string_lossy().into_owned();

        let entries = [entry(&key, ChangeKind::MaybeChanged)];

        // One policy for both callers: `Module.BSL` is a module body whether the
        // classification runs against a baseline (diagnostics) or without one (search).
        let baseline = HashMap::new();
        let diag = classify_drift(
            &entries,
            &HashSet::new(),
            Some(&baseline),
            &[],
            &project_model::ExcludedPaths::default(),
        );
        assert_eq!(diag.bsl_added.len(), 1, "с бейзлайном новый .BSL — добавленное тело");

        let search = classify_drift(
            &entries,
            &HashSet::new(),
            None,
            &[],
            &project_model::ExcludedPaths::default(),
        );
        assert_eq!(search.bsl_modified.len(), 1, "без бейзлайна .BSL — правка тела");
        assert_eq!(search.bsl_modified[0].key, key);
    }

    /// An analyzer-config file at the workspace root is config drift; anything else at a
    /// non-config location is not.
    #[test]
    fn config_paths_flag_config_drift() {
        let root = PathBuf::from("/ws");
        let toml = root.join("bsl-analyzer.toml");
        let mut config_paths = HashSet::new();
        config_paths.insert(toml.clone());

        let entries = [entry(toml.to_str().unwrap(), ChangeKind::MaybeChanged)];
        let class = classify_drift(
            &entries,
            &config_paths,
            Some(&HashMap::new()),
            &[],
            &project_model::ExcludedPaths::default(),
        );
        assert!(class.config_changed);
        assert!(class.xml_paths.is_empty() && class.bsl_modified.is_empty());
    }

    #[test]
    fn colliding_edt_bsl_is_skipped_and_descriptor_change_triggers_rescan() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().join("both");
        let cfg_xml = root.join("Configuration.xml");
        let cfg_mdo = root.join("Configuration/Configuration.mdo");
        let edt_bsl = root.join("CommonModules/Tools/Module.bsl");
        let designer_bsl = root.join("CommonModules/Tools/Ext/Module.bsl");
        std::fs::create_dir_all(cfg_mdo.parent().unwrap()).unwrap();
        std::fs::create_dir_all(edt_bsl.parent().unwrap()).unwrap();
        std::fs::create_dir_all(designer_bsl.parent().unwrap()).unwrap();
        std::fs::write(&cfg_xml, "<MetaDataObject/>").unwrap();
        std::fs::write(&cfg_mdo, "<mdclass:Configuration/>").unwrap();
        std::fs::write(&edt_bsl, "// colliding edt").unwrap();
        std::fs::write(&designer_bsl, "// designer").unwrap();

        let entries = [
            entry(edt_bsl.to_str().unwrap(), ChangeKind::MaybeChanged),
            entry(designer_bsl.to_str().unwrap(), ChangeKind::MaybeChanged),
        ];
        let class = classify_drift(
            &entries,
            &HashSet::new(),
            Some(&HashMap::new()),
            std::slice::from_ref(&root),
            &project_model::ExcludedPaths::default(),
        );
        assert_eq!(class.bsl_added.len(), 1);
        assert_eq!(class.bsl_added[0].key, designer_bsl.to_string_lossy());

        // Appearance of Configuration.mdo (absent from baseline) forces a structural rescan.
        let marker_entries = [entry(cfg_mdo.to_str().unwrap(), ChangeKind::MaybeChanged)];
        let rescan = classify_drift(
            &marker_entries,
            &HashSet::new(),
            Some(&HashMap::new()),
            std::slice::from_ref(&root),
            &project_model::ExcludedPaths::default(),
        );
        assert!(rescan.structural_rescan);
    }

    #[test]
    fn touching_edt_form_oform_alone_rechecks_companion_form_json_staleness() {
        use std::time::{Duration, UNIX_EPOCH};

        let tmp = stdx::test_temp::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let d = root.join("CommonForms/F");
        std::fs::create_dir_all(&d).unwrap();
        let b = d.join("Form.oform");
        let j = d.join("FORM.JSON");
        std::fs::write(&b, "bin").unwrap();
        std::fs::write(&j, r#"{"schema":2,"form":{"boundHandlers":["H"]}}"#).unwrap();
        let set = |p: &Path, n: u64| {
            std::fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(n))
                .unwrap();
        };
        set(&b, 100);
        set(&j, 200);
        let base = HashMap::from(
            [&b, &j].map(|p| (p.to_string_lossy().into_owned(), file_fingerprint(p).unwrap())),
        );
        set(&b, 300);
        assert_ne!(base[j.to_str().unwrap()], file_fingerprint(&j).unwrap());
        let c = classify_drift(
            &[entry(b.to_str().unwrap(), ChangeKind::MaybeChanged)],
            &HashSet::new(),
            Some(&base),
            std::slice::from_ref(&root),
            &Default::default(),
        );
        assert!(c.structural_rescan || !c.xml_paths.is_empty());
        assert_eq!(c.xml_paths[0].key, j.to_string_lossy());

        // Excluded untracked companion must NOT be synthesized into drift.
        let base_only_bin =
            HashMap::from([(b.to_string_lossy().into_owned(), file_fingerprint(&b).unwrap())]);
        let ex = project_model::ExcludedPaths::new([j.clone()]);
        let c_ex = classify_drift(
            &[entry(b.to_str().unwrap(), ChangeKind::MaybeChanged)],
            &HashSet::new(),
            Some(&base_only_bin),
            std::slice::from_ref(&root),
            &ex,
        );
        assert!(c_ex.xml_paths.is_empty() && c_ex.new_fp.is_empty());

        // Deleting companion in the same batch after a binary event must NOT be swallowed.
        std::fs::remove_file(&j).unwrap();
        let c_del = classify_drift(
            &[
                entry(b.to_str().unwrap(), ChangeKind::MaybeChanged),
                entry(j.to_str().unwrap(), ChangeKind::MaybeRemoved),
            ],
            &HashSet::new(),
            Some(&base),
            std::slice::from_ref(&root),
            &Default::default(),
        );
        assert_eq!(c_del.removed_keys, vec![j.to_string_lossy().into_owned()]);
        assert_eq!(c_del.xml_paths.len(), 1);

        // Symlinked Form.json companion must match its canonical key in `base`.
        #[cfg(unix)]
        {
            let target_dir = root.join("z/CommonForms/F");
            std::fs::create_dir_all(&target_dir).unwrap();
            let target = target_dir.join("Form.json");
            std::fs::write(&target, r#"{"schema":2,"form":{"boundHandlers":["H"]}}"#).unwrap();
            std::os::unix::fs::symlink(&target, &j).unwrap();
            set(&b, 100);
            set(&target, 200);
            let sym_base = HashMap::from([
                (b.to_string_lossy().into_owned(), file_fingerprint(&b).unwrap()),
                (
                    target.to_string_lossy().into_owned(),
                    file_fingerprint_aliased(&target, &j).unwrap(),
                ),
            ]);
            set(&b, 300);
            let c_sym = classify_drift(
                &[entry(b.to_str().unwrap(), ChangeKind::MaybeChanged)],
                &HashSet::new(),
                Some(&sym_base),
                std::slice::from_ref(&root),
                &Default::default(),
            );
            assert_eq!(c_sym.xml_paths.len(), 1);
            assert_eq!(c_sym.xml_paths[0].key, target.to_string_lossy());
            assert_eq!(c_sym.xml_paths[0].raw, j);
        }
    }
}
