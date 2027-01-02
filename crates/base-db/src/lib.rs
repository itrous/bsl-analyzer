use std::hash::BuildHasherDefault;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use dashmap::DashMap;
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};
use vfs::{FileId, VfsPath};

mod change;
mod input;
mod queries;
pub mod scope;

pub use change::FileChange;
pub use input::{
    content_revision, DiagnosticsConfigId, DiagnosticsConfigInput, FileIdInput, FileRevisionInput,
    FileSourceRootInput, FileTextInput, SourceRoot, SourceRootId, SourceRootInput, BSL_SOURCE_ROOT,
    METADATA_SOURCE_ROOT,
};
pub use queries::{
    decode_disk_bytes, defer_reads_on_pause, defer_reads_on_pause_for, file_text_query,
    file_text_unmemoized, method_regions_query, parse_query, read_disk_bytes,
    read_disk_bytes_aliased, read_disk_revision, read_disk_revision_aliased,
    read_disk_revision_streaming_aliased, read_disk_revision_with, read_disk_text,
    read_disk_text_aliased, read_disk_text_cancellable, read_disk_text_unless_paused_aliased,
    resolve_vfs_path_ci_query, resolve_vfs_path_query, set_parse_lru_sweep_mode,
    DeferReadsOnPauseGuard, DiskRevisionRead,
};
pub use scope::AnalysisScope;
pub use stdx::read_gate::{with_thread_path_aliases, PathAliasGuard};
pub use stdx::{Locale, UnknownLocale};

/// A storage's immutable authority for opening a saved source or metadata file.
pub trait DiskFileOpener: Send + Sync {
    /// Verify that the pinned source directories still back their admitted locations.
    fn validate_binding(&self) -> std::io::Result<()>;
    /// Open the admitted file; a changed binding must fail before reading its bytes.
    fn open(&self, path: &std::path::Path) -> std::io::Result<std::fs::File>;
    /// Open the admitted file unless a source pause is currently active.
    fn open_unless_paused(&self, path: &std::path::Path) -> std::io::Result<Option<std::fs::File>>;
    /// Open the admitted file, waiting for any active source pause until `cancelled` fires.
    fn open_until(
        &self,
        path: &std::path::Path,
        cancelled: &dyn Fn() -> bool,
    ) -> std::io::Result<Option<std::fs::File>>;
}

/// Frozen file inputs used by immutable batch databases that lazily read files
/// outside their current lowering batch.
#[derive(Debug, Clone)]
pub struct FrozenFileContentSnapshot {
    revisions: Arc<FxHashMap<FileId, u64>>,
    open_revisions: FxHashMap<FileId, u64>,
    open_texts: Arc<FxHashMap<FileId, Arc<str>>>,
    unreadable: Arc<FxHashSet<FileId>>,
    protected: Arc<FxHashSet<FileId>>,
    disk_aliases: Arc<RwLock<FxHashMap<PathBuf, PathBuf>>>,
    disk_reads: Arc<AtomicU64>,
    drifted: Arc<AtomicBool>,
}

impl FrozenFileContentSnapshot {
    /// Lazy text read attempts, shared by all database clones using this snapshot.
    pub fn lazy_disk_reads(&self) -> u64 {
        self.disk_reads.load(Ordering::Relaxed)
    }

    /// Creates a file-content view captured before a batch database is opened.
    pub fn new(
        revisions: Arc<FxHashMap<FileId, u64>>,
        open_texts: Arc<FxHashMap<FileId, Arc<str>>>,
    ) -> Self {
        let open_revisions =
            open_texts.iter().map(|(&file_id, text)| (file_id, content_revision(text))).collect();
        Self {
            revisions,
            open_revisions,
            open_texts,
            unreadable: Arc::default(),
            protected: Arc::default(),
            disk_aliases: Arc::new(RwLock::new(FxHashMap::default())),
            disk_reads: Arc::default(),
            drifted: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Whether this snapshot freezes any file revisions, overlays, or unreadable marks
    /// (as opposed to an alias-only holder installed on a live `EditorView`).
    pub fn has_frozen_entries(&self) -> bool {
        !self.revisions.is_empty()
            || !self.open_texts.is_empty()
            || !self.unreadable.is_empty()
            || !self.protected.is_empty()
    }

    /// Records the walked spelling of canonical disk paths covered by a paused root.
    pub fn with_disk_aliases(
        mut self,
        aliases: impl IntoIterator<Item = (PathBuf, PathBuf)>,
    ) -> Self {
        self.disk_aliases = Arc::new(RwLock::new(
            aliases.into_iter().filter(|(canonical, walked)| canonical != walked).collect(),
        ));
        self
    }

    /// Replaces the walked-spelling table; shared with snapshots cloned from this one.
    pub fn replace_disk_aliases(&self, aliases: impl IntoIterator<Item = (PathBuf, PathBuf)>) {
        let mut table = self.disk_aliases.write().unwrap_or_else(|e| e.into_inner());
        table.clear();
        table.extend(aliases.into_iter().filter(|(canonical, walked)| canonical != walked));
    }

    /// Adds one walked spelling, leaving the rest of the table intact.
    pub fn record_disk_alias(&self, canonical: PathBuf, walked: PathBuf) {
        if canonical != walked {
            self.disk_aliases.write().unwrap_or_else(|e| e.into_inner()).insert(canonical, walked);
        }
    }

    /// A copy of the walked-spelling table.
    pub fn disk_aliases(&self) -> Vec<(PathBuf, PathBuf)> {
        self.disk_aliases
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(canonical, walked)| (canonical.clone(), walked.clone()))
            .collect()
    }

    /// The walked path a canonical disk path was reached through, when it is covered by a pause.
    pub fn disk_alias(&self, canonical: &Path) -> Option<PathBuf> {
        self.disk_aliases.read().unwrap_or_else(|e| e.into_inner()).get(canonical).cloned()
    }

    /// Derive a walked spelling for a path not yet in the table by mapping the
    /// canonical directory prefix of a known alias onto its walked prefix. The two
    /// spellings of one directory may differ in component depth, so only the suffix
    /// shared by the known pair is stripped, never a fixed component count.
    pub fn derived_disk_alias(&self, canonical: &Path) -> Option<PathBuf> {
        let table = self.disk_aliases.read().unwrap_or_else(|e| e.into_inner());
        if table.is_empty() {
            return None;
        }
        let canonical_components: Vec<_> = canonical.components().collect();
        let mut best: Option<(usize, PathBuf)> = None;
        for (known_canonical, known_walked) in table.iter() {
            let known_canonical_components: Vec<_> = known_canonical.components().collect();
            let known_walked_components: Vec<_> = known_walked.components().collect();
            let shared_suffix = known_canonical_components
                .iter()
                .rev()
                .zip(known_walked_components.iter().rev())
                .take_while(|(left, right)| left == right)
                .count();
            if shared_suffix >= known_canonical_components.len()
                || shared_suffix >= known_walked_components.len()
            {
                continue;
            }
            let canonical_dir =
                &known_canonical_components[..known_canonical_components.len() - shared_suffix];
            let walked_dir =
                &known_walked_components[..known_walked_components.len() - shared_suffix];
            if canonical_components.len() <= canonical_dir.len() {
                continue;
            }
            if !canonical_components[..canonical_dir.len()]
                .iter()
                .zip(canonical_dir)
                .all(|(left, right)| left == right)
            {
                continue;
            }
            let mut walked = PathBuf::new();
            for component in walked_dir {
                walked.push(component.as_os_str());
            }
            for component in &canonical_components[canonical_dir.len()..] {
                walked.push(component.as_os_str());
            }
            if walked != canonical
                && best.as_ref().is_none_or(|(best_len, _)| canonical_dir.len() > *best_len)
            {
                best = Some((canonical_dir.len(), walked));
            }
        }
        best.map(|(_, walked)| walked)
    }

    /// Marks files whose captured bytes could not be decoded as source text.
    pub fn with_unreadable_files(mut self, file_ids: impl IntoIterator<Item = FileId>) -> Self {
        self.unreadable = Arc::new(file_ids.into_iter().collect());
        self
    }

    /// Marks unreadable files whose captured bytes are a password-protected 1C V8 container.
    pub fn with_protected_files(mut self, file_ids: impl IntoIterator<Item = FileId>) -> Self {
        self.protected = Arc::new(file_ids.into_iter().collect());
        self
    }

    /// The revision captured for a file, including the empty input used for unreadable files.
    pub fn revision(&self, file_id: FileId) -> Option<u64> {
        self.open_revisions
            .get(&file_id)
            .copied()
            .or_else(|| self.revisions.get(&file_id).copied())
            .or_else(|| self.is_unreadable(file_id).then(|| content_revision("")))
    }

    /// Whether the captured source could not be read as UTF-8.
    pub fn is_unreadable(&self, file_id: FileId) -> bool {
        self.unreadable.contains(&file_id) || self.protected.contains(&file_id)
    }

    /// Whether the captured unreadable source is a password-protected 1C V8 container.
    pub fn is_protected(&self, file_id: FileId) -> bool {
        self.protected.contains(&file_id)
    }

    /// Record that a file no longer matches this immutable source view.
    pub fn note_drift(&self) {
        self.drifted.store(true, Ordering::SeqCst);
    }

    /// Whether any consumer observed content that disagreed with this source view.
    pub fn has_drifted(&self) -> bool {
        self.drifted.load(Ordering::SeqCst)
    }

    fn open_text(&self, file_id: FileId) -> Option<&str> {
        self.open_texts
            .get(&file_id)
            .map(AsRef::as_ref)
            .or_else(|| self.is_unreadable(file_id).then_some(""))
    }

    /// Share a captured overlay with another input-only view without copying its bytes.
    pub fn overlay_text(&self, file_id: FileId) -> Option<Arc<str>> {
        self.open_texts.get(&file_id).cloned()
    }
}

#[salsa::db]
pub trait SourceDatabase: salsa::Database {
    /// An independent view may confine lazy disk reads to its admitted roots.
    fn disk_file_opener(&self) -> Option<&Arc<dyn DiskFileOpener>> {
        None
    }

    fn file_text_input(&self, file_id: FileId) -> FileTextInput;

    fn try_file_text_input(&self, file_id: FileId) -> Option<FileTextInput>;

    fn file_revision_input(&self, file_id: FileId) -> FileRevisionInput;

    fn try_file_revision_input(&self, file_id: FileId) -> Option<FileRevisionInput>;

    /// Immutable file revisions and open buffers available as a lazy fallback.
    /// Implementations must keep this snapshot fixed while Salsa memos can read it.
    fn frozen_file_content_snapshot(&self) -> Option<&FrozenFileContentSnapshot> {
        None
    }

    fn source_root_input(&self, source_root_id: SourceRootId) -> SourceRootInput;

    /// The same, for a caller that is ASKING whether a root is registered rather
    /// than asserting it. A database with no roots at all is an ordinary state —
    /// a tool answering from the platform alone before any workspace is built
    /// holds one — and such a caller must not have to risk the panic above to
    /// find out.
    fn try_source_root_input(&self, source_root_id: SourceRootId) -> Option<SourceRootInput>;

    fn file_source_root_input(&self, file_id: FileId) -> FileSourceRootInput;

    fn set_file_text(&mut self, file_id: FileId, text: &str);

    /// Register a file's content revision without storing its text; the text is
    /// read from disk on demand by [`file_text`](Self::file_text). See
    /// [`Files::set_file_revision_from_disk`].
    fn set_file_revision_from_disk(&mut self, file_id: FileId, revision: u64);

    /// Register a file that exists but whose bytes could not be read. See
    /// [`Files::set_file_unreadable`].
    fn set_file_unreadable(&mut self, file_id: FileId);

    /// Register a password-protected 1C V8 binary module (also marked unreadable).
    /// See [`Files::set_file_protected`].
    fn set_file_protected(&mut self, file_id: FileId);

    /// Whether the file's empty text stands for ignorance rather than content. See
    /// [`Files::file_is_unread`] for what an unregistered file answers, and why.
    fn file_is_unread(&self, file_id: FileId) -> bool;

    /// Whether the unreadable file is a password-protected 1C V8 binary container.
    fn file_is_protected(&self, file_id: FileId) -> bool;

    /// The file's source text, as a version-keyed tracked query: returns the
    /// in-memory overlay when present, otherwise reads disk and verifies the
    /// bytes against the file's content revision. LRU-evictable.
    fn file_text(&self, file_id: FileId) -> Arc<str>;

    /// Borrowed variant of [`file_text`](Self::file_text) for read-only paths:
    /// no `Arc` refcount traffic per read.
    fn file_text_ref(&self, file_id: FileId) -> &Arc<str>;

    fn set_file_source_root(&mut self, file_id: FileId, source_root_id: SourceRootId);

    fn set_source_root(&mut self, source_root_id: SourceRootId, source_root: SourceRoot);

    fn resolve_vfs_path(&self, source_root_id: SourceRootId, vfs_path: &VfsPath) -> Option<FileId>;

    /// Предыдущий разбор файла, если он открыт. См. [`Files::parse_snapshot`].
    fn parse_snapshot(&self, file_id: FileId) -> Option<ParseSnapshot>;

    /// Запомнить разбор открытого файла как подсказку следующему. См.
    /// [`Files::store_parse_snapshot`].
    fn store_parse_snapshot(&self, file_id: FileId, snapshot: ParseSnapshot);

    /// Учесть исход одного исполнения `parse_query`.
    fn count_parse(&self, outcome: ParseOutcome);

    /// Счётчики исходов `parse_query` этой базы. См. [`ParseStats`].
    fn parse_stats(&self) -> ParseStats;

    /// Count a disk read that unwound because its bytes drifted from the file's recorded
    /// revision. See [`Files::note_disk_drift`].
    fn note_disk_drift(&self);

    /// How many disk reads of this database drifted from their revision. See
    /// [`Files::disk_drift_count`].
    fn disk_drift_count(&self) -> u64;

    /// Count a disk read that failed because the file vanished on disk (`NotFound`).
    fn note_disk_missing(&self);

    /// Shared counter of disk reads that failed with `NotFound`.
    fn disk_missing_counter(&self) -> Arc<AtomicU64>;
}

/// Предыдущий разбор открытого файла и текст, из которого он получен —
/// подсказка `parse_query`, чтобы правку внутри метода разобрать фрагментом.
/// На значение запроса не влияет, только на цену его получения.
#[derive(Debug, Clone)]
pub struct ParseSnapshot {
    pub text: Arc<str>,
    pub parse: syntax::Parse<syntax::SyntaxNode>,
}

/// Чем кончилось одно исполнение `parse_query`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseOutcome {
    /// Файл разобран целиком: снимка не было или тексты равны.
    Full,
    /// Фрагмент метода разобран и вклеен в старое дерево.
    Spliced,
    /// Снимок был, но гард отверг вклейку — файл разобран целиком.
    Refused(parser::reparse::Refusal),
    /// Проверка под `BSL_REPARSE_VERIFY` нашла расхождение вклейки с полным
    /// разбором; в значение ушёл полный разбор.
    Mismatched,
}

/// Счётчики исходов `parse_query` — на базу, а не на процесс: тесты одного
/// бинаря идут параллельно и делить счётчик не могут.
#[derive(Debug, Default)]
struct ParseCounters {
    full: AtomicU64,
    spliced: AtomicU64,
    mismatched: AtomicU64,
    refused: [AtomicU64; parser::reparse::Refusal::ALL.len()],
}

/// Снимок [`ParseCounters`]; `refused` индексируется
/// [`Refusal::index`](parser::reparse::Refusal::index).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ParseStats {
    pub full: u64,
    pub spliced: u64,
    pub mismatched: u64,
    pub refused: [u64; parser::reparse::Refusal::ALL.len()],
}

impl ParseStats {
    /// Returns `(reason_label, delta)` pairs for every reparse refusal reason
    /// whose counter increased between `self` and `after`.
    pub fn refused_deltas(&self, after: &Self) -> Vec<(String, u64)> {
        parser::reparse::Refusal::ALL
            .iter()
            .filter_map(|refusal| {
                let delta = after.refused[refusal.index()] - self.refused[refusal.index()];
                (delta > 0).then(|| (format!("{refusal:?}"), delta))
            })
            .collect()
    }
}

#[salsa::db]
pub trait RootQueryDb: SourceDatabase {
    fn parse(&self, file_id: FileId) -> syntax::Parse<syntax::SyntaxNode>;

    /// Borrow the parsed tree directly from the memo, skipping the `Vec<SyntaxError>`
    /// deep clone that [`parse`](Self::parse) pays on every read. Prefer this on hot
    /// per-file paths that only read the syntax node or errors; [`parse`](Self::parse)
    /// stays for callers that must own the `Parse`. The borrow is tied to `&self`, and
    /// Salsa only evicts a memo under `&mut`, so it cannot dangle.
    fn parse_ref(&self, file_id: FileId) -> &syntax::Parse<syntax::SyntaxNode>;

    fn method_regions(
        &self,
        file_id: FileId,
    ) -> Arc<std::collections::HashMap<syntax::TextRange, String>>;
}

#[derive(Debug, Default, Clone)]
pub struct Files {
    file_texts: Arc<DashMap<FileId, FileTextInput, BuildHasherDefault<FxHasher>>>,
    file_revisions: Arc<DashMap<FileId, FileRevisionInput, BuildHasherDefault<FxHasher>>>,
    source_roots: Arc<DashMap<SourceRootId, SourceRootInput, BuildHasherDefault<FxHasher>>>,
    file_source_roots: Arc<DashMap<FileId, FileSourceRootInput, BuildHasherDefault<FxHasher>>>,
    file_source_root_fallback: Arc<OnceLock<FileSourceRootInput>>,
    frozen_root_mappings: Arc<OnceLock<Vec<(vfs::file_set::FileSet, FileSourceRootInput)>>>,
    parse_snapshots: Arc<DashMap<FileId, ParseSnapshot, BuildHasherDefault<FxHasher>>>,
    parse_counters: Arc<ParseCounters>,
    disk_drifts: Arc<AtomicU64>,
    disk_missing: Arc<AtomicU64>,
}

impl Files {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn file_text(&self, file_id: FileId) -> FileTextInput {
        self.file_texts.get(&file_id).map(|entry| *entry.value()).unwrap_or_else(|| {
            tracing::error!(?file_id, "file text not set — this is a programming error, all files must be loaded before queries run");
            panic!("file text not set for {:?}", file_id)
        })
    }

    pub fn try_file_text(&self, file_id: FileId) -> Option<FileTextInput> {
        self.file_texts.get(&file_id).map(|entry| *entry.value())
    }

    /// Предыдущий разбор файла. Есть только у файла с оверлеем: снимок
    /// пришпиливает дерево и текст, и для каждого разобранного файла с диска
    /// это была бы вторая копия рабочего множества.
    pub fn parse_snapshot(&self, file_id: FileId) -> Option<ParseSnapshot> {
        self.parse_snapshots.get(&file_id).map(|entry| entry.value().clone())
    }

    pub fn store_parse_snapshot(&self, file_id: FileId, snapshot: ParseSnapshot) {
        self.parse_snapshots.insert(file_id, snapshot);
    }

    /// Count a disk read that unwound because its bytes drifted from the file's recorded
    /// revision. Every handle of one database shares the count.
    pub fn note_disk_drift(&self) {
        self.disk_drifts.fetch_add(1, Ordering::SeqCst);
    }

    /// How many disk reads of this database drifted from their revision. A cancellation
    /// that starts no revision comes from such a read only when this moved: an LRU
    /// eviction and every other exclusive access cancel the same way without one.
    pub fn disk_drift_count(&self) -> u64 {
        self.disk_drifts.load(Ordering::SeqCst)
    }

    pub fn note_disk_missing(&self) {
        self.disk_missing.fetch_add(1, Ordering::SeqCst);
    }

    pub fn disk_missing_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.disk_missing)
    }

    pub fn count_parse(&self, outcome: ParseOutcome) {
        let counters = &self.parse_counters;
        let cell = match outcome {
            ParseOutcome::Full => &counters.full,
            ParseOutcome::Spliced => &counters.spliced,
            ParseOutcome::Mismatched => &counters.mismatched,
            ParseOutcome::Refused(refusal) => &counters.refused[refusal.index()],
        };
        cell.fetch_add(1, Ordering::Relaxed);
    }

    pub fn parse_stats(&self) -> ParseStats {
        let counters = &self.parse_counters;
        let mut refused = [0u64; parser::reparse::Refusal::ALL.len()];
        for (slot, cell) in refused.iter_mut().zip(&counters.refused) {
            *slot = cell.load(Ordering::Relaxed);
        }
        ParseStats {
            full: counters.full.load(Ordering::Relaxed),
            spliced: counters.spliced.load(Ordering::Relaxed),
            mismatched: counters.mismatched.load(Ordering::Relaxed),
            refused,
        }
    }

    pub fn set_file_text(&self, db: &mut dyn SourceDatabase, file_id: FileId, text: &str) {
        self.set_file_text_marked(db, file_id, text, salsa::Durability::LOW, false, false);
    }

    pub fn set_file_text_with_durability(
        &self,
        db: &mut dyn SourceDatabase,
        file_id: FileId,
        text: &str,
        durability: salsa::Durability,
    ) {
        self.set_file_text_marked(db, file_id, text, durability, false, false);
    }

    /// Pin `text` as this file's resident overlay, recording whether the text stands
    /// for the file's real content or for the fact that it could not be read.
    fn set_file_text_marked(
        &self,
        db: &mut dyn SourceDatabase,
        file_id: FileId,
        text: &str,
        durability: salsa::Durability,
        unreadable: bool,
        protected: bool,
    ) {
        use salsa::Setter;

        let existing = self.file_texts.get(&file_id).map(|e| *e.value());
        match existing {
            Some(input) => {
                input.set_text(db).with_durability(durability).to(text.to_string());
            }
            None => {
                let input = FileTextInput::builder(text.to_string()).durability(durability).new(db);
                let previous = self.file_texts.insert(file_id, input);
                debug_assert!(
                    previous.is_none(),
                    "concurrent set_file_text violates single-mutator invariant"
                );
            }
        }
        // Set the revision in the SAME exclusive `&mut db` op so a snapshot never
        // observes overlay-and-revision out of step. The revision is the
        // invalidation trigger for `file_text_query` and the token a later disk
        // re-read (when this file is closed) must match.
        self.set_file_revision_with_durability(
            db,
            file_id,
            input::content_revision(text),
            durability,
            unreadable,
            protected,
        );
    }

    /// The content-revision input handle for a file (panics if neither
    /// [`set_file_text`](Self::set_file_text) nor
    /// [`set_file_revision_from_disk`](Self::set_file_revision_from_disk) ran for it).
    pub fn file_revision(&self, file_id: FileId) -> FileRevisionInput {
        self.file_revisions.get(&file_id).map(|entry| *entry.value()).unwrap_or_else(|| {
            tracing::error!(?file_id, "file revision not set — this is a programming error, all files must be registered before queries run");
            panic!("file revision not set for {:?}", file_id)
        })
    }

    pub fn try_file_revision(&self, file_id: FileId) -> Option<FileRevisionInput> {
        self.file_revisions.get(&file_id).map(|entry| *entry.value())
    }

    pub fn try_source_root(&self, source_root_id: SourceRootId) -> Option<SourceRootInput> {
        self.source_roots.get(&source_root_id).map(|entry| *entry.value())
    }

    /// Register a file's content revision WITHOUT storing its text (the
    /// disk-backed path): `file_text_query` will read the file from disk on
    /// demand and verify the bytes hash to this revision. Used by batch analysis
    /// and for closed LSP files to keep them evictable instead of resident.
    ///
    /// Drops any existing in-memory overlay for the file in the SAME exclusive
    /// update so `file_text_query` (which prefers the overlay) actually falls
    /// through to the disk read. Without this, a once-open file's stale overlay
    /// would be hash-checked against the new disk revision and panic.
    pub fn set_file_revision_from_disk(
        &self,
        db: &mut dyn SourceDatabase,
        file_id: FileId,
        revision: u64,
    ) {
        self.file_texts.remove(&file_id);
        self.parse_snapshots.remove(&file_id);
        let durability = self.durability_for_file(db, file_id).unwrap_or(salsa::Durability::LOW);
        self.set_file_revision_with_durability(db, file_id, revision, durability, false, false);
    }

    /// The durability of a file's inputs, decided by its source root (see
    /// [`SourceRoot::durability`]); `None` when the file has no root mapping yet.
    fn durability_for_file(
        &self,
        db: &dyn SourceDatabase,
        file_id: FileId,
    ) -> Option<salsa::Durability> {
        let mapping = self.file_source_roots.get(&file_id).map(|e| *e.value())?;
        let source_root_id = mapping.source_root_id(db);
        let root_input = self.source_roots.get(&source_root_id).map(|e| *e.value())?;
        Some(root_input.root(db).durability())
    }

    /// The single sink every text/revision registration funnels through, and so the
    /// only place `unreadable` is written. Taking it as a parameter here — rather
    /// than listing the writers and setting it in each — means a new writer cannot
    /// forget it: the compiler asks. The list is easy to get wrong, and was: the
    /// only production `SourceDatabase` routes `set_file_text` through
    /// `set_file_text_smart`, not through `Files::set_file_text`.
    fn set_file_revision_with_durability(
        &self,
        db: &mut dyn SourceDatabase,
        file_id: FileId,
        revision: u64,
        durability: salsa::Durability,
        unreadable: bool,
        protected: bool,
    ) {
        use salsa::Setter;

        let existing = self.file_revisions.get(&file_id).map(|e| *e.value());
        match existing {
            Some(input) => {
                input.set_revision(db).with_durability(durability).to(revision);
                // An input write is a change to salsa whatever the value, and a
                // memo that read the flag directly — cross-module resolution asks
                // it for every candidate body — would be re-run by every edit of
                // that file. Write it only when the answer actually flips.
                if input.unreadable(db) != unreadable {
                    input.set_unreadable(db).with_durability(durability).to(unreadable);
                }
                if input.protected(db) != protected {
                    input.set_protected(db).with_durability(durability).to(protected);
                }
            }
            None => {
                let input = FileRevisionInput::builder(revision, unreadable, protected)
                    .durability(durability)
                    .new(db);
                let previous = self.file_revisions.insert(file_id, input);
                debug_assert!(
                    previous.is_none(),
                    "concurrent set_file_revision violates single-mutator invariant"
                );
            }
        }
    }

    /// Register a file whose bytes could not be read: an empty text input (so a
    /// later query yields `""` instead of panicking on a disk re-read) plus the
    /// mark that says the emptiness is ignorance, not content.
    pub fn set_file_unreadable(&self, db: &mut dyn SourceDatabase, file_id: FileId) {
        let durability = self.durability_for_file(db, file_id).unwrap_or(salsa::Durability::LOW);
        self.set_file_text_marked(db, file_id, "", durability, true, false);
    }

    /// Register a password-protected 1C V8 binary module (also marked unreadable).
    pub fn set_file_protected(&self, db: &mut dyn SourceDatabase, file_id: FileId) {
        let durability = self.durability_for_file(db, file_id).unwrap_or(salsa::Durability::LOW);
        self.set_file_text_marked(db, file_id, "", durability, true, true);
    }

    /// Whether `file_id` is a file that exists but could not be read. A file with
    /// no revision input at all answers `false`: the batch databases of the graph
    /// build register inputs only for their own batch, yet resolve call targets
    /// through a module index built over the whole source root, so an unregistered
    /// candidate is routine there. Panicking would turn every cross-batch call into
    /// a crash; `false` keeps the pre-existing behaviour for a file we know nothing
    /// about.
    pub fn file_is_unread(&self, db: &dyn SourceDatabase, file_id: FileId) -> bool {
        self.file_revisions
            .get(&file_id)
            .map(|entry| entry.value().unreadable(db))
            .or_else(|| {
                db.frozen_file_content_snapshot().map(|snapshot| snapshot.is_unreadable(file_id))
            })
            .unwrap_or(false)
    }

    /// Whether `file_id` is a password-protected 1C V8 binary container.
    pub fn file_is_protected(&self, db: &dyn SourceDatabase, file_id: FileId) -> bool {
        self.file_revisions
            .get(&file_id)
            .map(|entry| entry.value().protected(db))
            .or_else(|| {
                db.frozen_file_content_snapshot().map(|snapshot| snapshot.is_protected(file_id))
            })
            .unwrap_or(false)
    }

    pub fn set_file_text_smart(&self, db: &mut dyn SourceDatabase, file_id: FileId, text: &str) {
        let durability = self.durability_for_file(db, file_id);

        match durability {
            Some(d) => {
                tracing::debug!(
                    ?file_id,
                    durability = ?d,
                    "set_file_text_smart: determined durability from source root"
                );
                self.set_file_text_with_durability(db, file_id, text, d);
            }
            None => {
                tracing::debug!(
                    ?file_id,
                    "set_file_text_smart: fallback to LOW durability (source root not set)"
                );
                self.set_file_text_with_durability(db, file_id, text, salsa::Durability::LOW);
            }
        }
    }

    pub fn source_root(&self, source_root_id: SourceRootId) -> SourceRootInput {
        self.source_roots.get(&source_root_id).map(|entry| *entry.value()).unwrap_or_else(|| {
            tracing::error!(?source_root_id, "source root not set — this is a programming error");
            panic!("source root not set for {:?}", source_root_id)
        })
    }

    /// The `SourceRootInput` carries the root's own durability: `file_text_query`'s
    /// disk branch reads it (path resolution), so a LOW root input would floor every
    /// disk-backed text memo under the root at LOW regardless of the file inputs.
    pub fn set_source_root(
        &self,
        db: &mut dyn SourceDatabase,
        source_root_id: SourceRootId,
        source_root: SourceRoot,
    ) {
        use salsa::Setter;

        let durability = source_root.durability();
        let existing = self.source_roots.get(&source_root_id).map(|e| *e.value());
        match existing {
            Some(input) => {
                input.set_root(db).with_durability(durability).to(source_root);
            }
            None => {
                let input = SourceRootInput::builder(source_root).durability(durability).new(db);
                let previous = self.source_roots.insert(source_root_id, input);
                debug_assert!(
                    previous.is_none(),
                    "concurrent set_source_root violates single-mutator invariant"
                );
            }
        }
    }

    pub fn file_source_root(&self, file_id: FileId) -> FileSourceRootInput {
        self.try_file_source_root(file_id).unwrap_or_else(|| {
            tracing::error!(?file_id, "file source root not set — this is a programming error");
            panic!("file source root not set for {:?}", file_id)
        })
    }

    /// Explicit registration, immutable root membership, then a single-root fallback.
    pub fn try_file_source_root(&self, file_id: FileId) -> Option<FileSourceRootInput> {
        self.file_source_roots
            .get(&file_id)
            .map(|entry| *entry.value())
            .or_else(|| {
                self.frozen_root_mappings.get().and_then(|roots| {
                    roots
                        .iter()
                        .find_map(|(files, input)| files.path_for_file(&file_id).map(|_| *input))
                })
            })
            .or_else(|| self.file_source_root_fallback.get().copied())
    }

    /// Freeze root membership with one Salsa mapping input per root, sharing FileSets.
    /// Explicit registrations still take precedence over this immutable batch view.
    pub fn set_frozen_root_mappings(
        &self,
        db: &mut dyn SourceDatabase,
        roots: &[(SourceRootId, SourceRoot)],
    ) {
        let mappings = roots
            .iter()
            .map(|(id, root)| {
                let input = FileSourceRootInput::builder(*id).durability(root.durability()).new(db);
                (root.file_set().clone(), input)
            })
            .collect();
        assert!(
            self.frozen_root_mappings.set(mappings).is_ok(),
            "frozen root mappings can only be installed once"
        );
    }

    /// Configure a fallback mapping for files in a single frozen source root.
    /// Explicit per-file mappings still take precedence.
    pub fn set_file_source_root_fallback(
        &self,
        db: &mut dyn SourceDatabase,
        source_root_id: SourceRootId,
    ) {
        if let Some(existing) = self.file_source_root_fallback.get() {
            assert_eq!(
                existing.source_root_id(db),
                source_root_id,
                "a batch database cannot have fallbacks for multiple source roots",
            );
            return;
        }

        let durability = self
            .source_roots
            .get(&source_root_id)
            .map(|input| input.root(db).durability())
            .unwrap_or(salsa::Durability::LOW);
        let input = FileSourceRootInput::builder(source_root_id).durability(durability).new(db);
        assert!(
            self.file_source_root_fallback.set(input).is_ok(),
            "file source-root fallback was concurrently initialized",
        );
    }

    /// The file→root mapping inherits the target root's durability (the root input
    /// must already be registered; an unknown root falls back to LOW). Same reason
    /// as [`Self::set_source_root`]: `file_text_query`'s disk branch reads the
    /// mapping, so it must not undercut the root's durability floor.
    pub fn set_file_source_root(
        &self,
        db: &mut dyn SourceDatabase,
        file_id: FileId,
        source_root_id: SourceRootId,
    ) {
        use salsa::Setter;

        let durability = self
            .source_roots
            .get(&source_root_id)
            .map(|e| *e.value())
            .map(|input| input.root(db).durability())
            .unwrap_or(salsa::Durability::LOW);
        let existing = self.file_source_roots.get(&file_id).map(|e| *e.value());
        match existing {
            // The host re-registers a file's root on every change to it, and an
            // input write is a change to salsa whatever the value: every memo
            // that read the file's root directly — path resolution under
            // inference does — would re-run per edit. Write only what changed.
            Some(input) if input.source_root_id(db) == source_root_id => {}
            Some(input) => {
                input.set_source_root_id(db).with_durability(durability).to(source_root_id);
            }
            None => {
                let input =
                    FileSourceRootInput::builder(source_root_id).durability(durability).new(db);
                let previous = self.file_source_roots.insert(file_id, input);
                debug_assert!(
                    previous.is_none(),
                    "concurrent set_file_source_root violates single-mutator invariant"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vfs::file_set::FileSet;
    use vfs::VfsPath;

    #[test]
    fn frozen_root_mappings_use_two_inputs_for_growing_bsl_and_xml_roots() {
        for count in [100, 10_000] {
            let mut bsl = FileSet::new();
            let mut xml = FileSet::new();
            for id in 0..count {
                bsl.insert(FileId(id), VfsPath::new(format!("/root/M{id}.bsl")));
                xml.insert(FileId(count + id), VfsPath::new(format!("/root/M{id}.xml")));
            }
            let roots = [
                (BSL_SOURCE_ROOT, SourceRoot::new_local(bsl)),
                (METADATA_SOURCE_ROOT, SourceRoot::new_metadata(xml)),
            ];
            let mut db = TestDatabase::default();
            let files = db.files.clone();
            for (id, root) in &roots {
                db.set_source_root(*id, root.clone());
            }
            files.set_frozen_root_mappings(&mut db, &roots);
            assert_eq!(files.file_source_roots.len(), 0, "no per-file Salsa mapping inputs");
            assert_eq!(files.frozen_root_mappings.get().unwrap().len(), 2);
            assert_eq!(
                files.file_source_root(FileId(0)),
                files.file_source_root(FileId(count - 1))
            );
            assert_eq!(
                files.file_source_root(FileId(count)),
                files.file_source_root(FileId(count * 2 - 1))
            );
            assert_eq!(files.file_source_root(FileId(0)).source_root_id(&db), BSL_SOURCE_ROOT);
            assert_eq!(
                files.file_source_root(FileId(count)).source_root_id(&db),
                METADATA_SOURCE_ROOT
            );
            assert!(files.try_file_source_root(FileId(count * 2)).is_none());
            files.set_file_source_root(&mut db, FileId(0), METADATA_SOURCE_ROOT);
            assert_eq!(files.file_source_root(FileId(0)).source_root_id(&db), METADATA_SOURCE_ROOT);
        }
    }

    #[salsa::db]
    #[derive(Clone)]
    struct TestDatabase {
        storage: salsa::Storage<Self>,
        files: Files,
        frozen_file_content: Option<Arc<FrozenFileContentSnapshot>>,
        events: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Default for TestDatabase {
        fn default() -> Self {
            let events: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
            Self {
                storage: salsa::Storage::new(Some(Box::new({
                    let events = events.clone();
                    move |event| events.lock().unwrap().push(format!("{:?}", event.kind))
                }))),
                files: Files::default(),
                frozen_file_content: None,
                events,
            }
        }
    }

    impl TestDatabase {
        fn take_events(&self) -> Vec<String> {
            std::mem::take(&mut self.events.lock().unwrap())
        }
    }

    #[salsa::db]
    impl salsa::Database for TestDatabase {}

    #[salsa::db]
    impl SourceDatabase for TestDatabase {
        fn file_text_input(&self, file_id: FileId) -> FileTextInput {
            self.files.file_text(file_id)
        }

        fn try_file_text_input(&self, file_id: FileId) -> Option<FileTextInput> {
            self.files.try_file_text(file_id)
        }

        fn file_revision_input(&self, file_id: FileId) -> FileRevisionInput {
            self.files.file_revision(file_id)
        }

        fn try_file_revision_input(&self, file_id: FileId) -> Option<FileRevisionInput> {
            self.files.try_file_revision(file_id)
        }

        fn frozen_file_content_snapshot(&self) -> Option<&FrozenFileContentSnapshot> {
            self.frozen_file_content.as_deref()
        }

        fn file_text(&self, file_id: FileId) -> Arc<str> {
            self.file_text_ref(file_id).clone()
        }

        fn file_text_ref(&self, file_id: FileId) -> &Arc<str> {
            let input = FileIdInput::new(self, file_id);
            file_text_query(self, input)
        }

        fn set_file_revision_from_disk(&mut self, file_id: FileId, revision: u64) {
            let files = self.files.clone();
            files.set_file_revision_from_disk(self, file_id, revision);
        }

        fn set_file_unreadable(&mut self, file_id: FileId) {
            let files = self.files.clone();
            files.set_file_unreadable(self, file_id);
        }

        fn set_file_protected(&mut self, file_id: FileId) {
            let files = self.files.clone();
            files.set_file_protected(self, file_id);
        }

        fn file_is_unread(&self, file_id: FileId) -> bool {
            self.files.file_is_unread(self, file_id)
        }

        fn file_is_protected(&self, file_id: FileId) -> bool {
            self.files.file_is_protected(self, file_id)
        }

        fn parse_snapshot(&self, file_id: FileId) -> Option<ParseSnapshot> {
            self.files.parse_snapshot(file_id)
        }

        fn store_parse_snapshot(&self, file_id: FileId, snapshot: ParseSnapshot) {
            self.files.store_parse_snapshot(file_id, snapshot);
        }

        fn count_parse(&self, outcome: ParseOutcome) {
            self.files.count_parse(outcome);
        }

        fn parse_stats(&self) -> ParseStats {
            self.files.parse_stats()
        }

        fn note_disk_drift(&self) {
            self.files.note_disk_drift();
        }

        fn disk_drift_count(&self) -> u64 {
            self.files.disk_drift_count()
        }

        fn note_disk_missing(&self) {
            self.files.note_disk_missing();
        }

        fn disk_missing_counter(&self) -> Arc<AtomicU64> {
            self.files.disk_missing_counter()
        }

        fn source_root_input(&self, source_root_id: SourceRootId) -> SourceRootInput {
            self.files.source_root(source_root_id)
        }

        fn try_source_root_input(&self, source_root_id: SourceRootId) -> Option<SourceRootInput> {
            self.files.try_source_root(source_root_id)
        }

        fn file_source_root_input(&self, file_id: FileId) -> FileSourceRootInput {
            self.files.file_source_root(file_id)
        }

        fn set_file_text(&mut self, file_id: FileId, text: &str) {
            let files = self.files.clone();
            files.set_file_text(self, file_id, text);
        }

        fn set_file_source_root(&mut self, file_id: FileId, source_root_id: SourceRootId) {
            let files = self.files.clone();
            files.set_file_source_root(self, file_id, source_root_id);
        }

        fn set_source_root(&mut self, source_root_id: SourceRootId, source_root: SourceRoot) {
            let files = self.files.clone();
            files.set_source_root(self, source_root_id, source_root);
        }

        fn resolve_vfs_path(
            &self,
            source_root_id: SourceRootId,
            vfs_path: &VfsPath,
        ) -> Option<FileId> {
            let source_root_input = self.source_root_input(source_root_id);
            let vfs_path_str = vfs_path.as_path().to_string_lossy().to_string();
            resolve_vfs_path_query(self, source_root_input, vfs_path_str)
        }
    }

    #[salsa::db]
    impl RootQueryDb for TestDatabase {
        fn parse(&self, file_id: FileId) -> syntax::Parse<syntax::SyntaxNode> {
            self.parse_ref(file_id).clone()
        }

        fn parse_ref(&self, file_id: FileId) -> &syntax::Parse<syntax::SyntaxNode> {
            let input = FileIdInput::new(self, file_id);
            parse_query(self, input)
        }

        fn method_regions(
            &self,
            file_id: FileId,
        ) -> Arc<std::collections::HashMap<syntax::TextRange, String>> {
            let input = FileIdInput::new(self, file_id);
            method_regions_query(self, input)
        }
    }

    #[salsa::tracked(lru = 10, returns(copy))]
    fn test_fileid_query<'db>(
        db: &'db dyn salsa::Database,
        file_id_input: FileIdInput<'db>,
    ) -> u32 {
        file_id_input.file_id(db).0
    }

    static UNREAD_PROBE_RUNS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    /// A memo whose only dependency is one file's unreadability, so re-execution
    /// counts as the observable for invalidation.
    #[salsa::tracked(returns(copy))]
    fn unread_probe_query<'db>(
        db: &'db dyn SourceDatabase,
        file_id_input: FileIdInput<'db>,
    ) -> bool {
        UNREAD_PROBE_RUNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        db.file_is_unread(file_id_input.file_id(db))
    }

    fn register_disk_backed(db: &mut TestDatabase, file_id: FileId, text: &str) {
        db.set_file_source_root(file_id, SourceRootId(0));
        db.set_file_revision_from_disk(file_id, input::content_revision(text));
    }

    #[test]
    fn a_registered_file_is_readable_until_marked_and_readable_again_once_reread() {
        let mut db = TestDatabase::default();
        let overlaid = FileId(0);
        let disk_backed = FileId(1);

        let mut file_set = FileSet::new();
        file_set.insert(overlaid, VfsPath::new("/Overlaid.bsl"));
        file_set.insert(disk_backed, VfsPath::new("/DiskBacked.bsl"));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));

        db.set_file_source_root(overlaid, SourceRootId(0));
        db.set_file_text(overlaid, "Процедура П() КонецПроцедуры");
        register_disk_backed(&mut db, disk_backed, "Процедура П() КонецПроцедуры");

        assert!(!db.file_is_unread(overlaid), "an overlay is content, not ignorance");
        assert!(!db.file_is_unread(disk_backed), "a disk-backed revision is content too");

        db.set_file_unreadable(overlaid);
        db.set_file_unreadable(disk_backed);
        assert!(db.file_is_unread(overlaid));
        assert!(db.file_is_unread(disk_backed));

        // Healing goes through the ordinary registration, so it must clear the mark
        // without a second call — otherwise a file that came back stays mute forever.
        db.set_file_text(overlaid, "Процедура П() КонецПроцедуры");
        register_disk_backed(&mut db, disk_backed, "Процедура П() КонецПроцедуры");
        assert!(!db.file_is_unread(overlaid), "re-registration clears the mark");
        assert!(!db.file_is_unread(disk_backed), "re-registration clears the mark");
    }

    #[test]
    fn an_empty_file_is_not_an_unread_one() {
        let mut db = TestDatabase::default();
        let file_id = FileId(0);

        let mut file_set = FileSet::new();
        file_set.insert(file_id, VfsPath::new("/Empty.bsl"));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
        db.set_file_source_root(file_id, SourceRootId(0));

        db.set_file_text(file_id, "");
        assert_eq!(&*db.file_text(file_id), "");
        assert!(!db.file_is_unread(file_id), "an honestly empty module is readable");

        db.set_file_unreadable(file_id);
        assert_eq!(&*db.file_text(file_id), "", "a hole still answers with empty text");
        assert!(db.file_is_unread(file_id), "and only the mark tells the two apart");
    }

    #[test]
    fn a_memo_reading_unreadability_is_recomputed_only_for_its_own_file() {
        let mut db = TestDatabase::default();
        let watched = FileId(0);
        let other = FileId(1);

        let mut file_set = FileSet::new();
        file_set.insert(watched, VfsPath::new("/Watched.bsl"));
        file_set.insert(other, VfsPath::new("/Other.bsl"));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
        db.set_file_source_root(watched, SourceRootId(0));
        db.set_file_source_root(other, SourceRootId(0));
        db.set_file_text(watched, "Процедура П() КонецПроцедуры");
        db.set_file_text(other, "Процедура П() КонецПроцедуры");

        let probe = |db: &TestDatabase| {
            let input = FileIdInput::new(db, watched);
            unread_probe_query(db, input)
        };

        UNREAD_PROBE_RUNS.store(0, std::sync::atomic::Ordering::SeqCst);
        assert!(!probe(&db));
        assert!(!probe(&db));
        assert_eq!(UNREAD_PROBE_RUNS.load(std::sync::atomic::Ordering::SeqCst), 1, "memoised");

        db.set_file_unreadable(watched);
        assert!(probe(&db), "the memo follows its own file");
        assert_eq!(UNREAD_PROBE_RUNS.load(std::sync::atomic::Ordering::SeqCst), 2);

        // Positive control: without it the test would pass on an implementation that
        // recomputes on every write anywhere, proving nothing about the dependency.
        db.set_file_unreadable(other);
        assert!(probe(&db));
        assert_eq!(
            UNREAD_PROBE_RUNS.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "another file's mark is not this memo's business"
        );
    }

    /// A text edit re-registers the file, and re-registration carries the
    /// unreadable flag. Writing the flag when it did not change would re-run
    /// every memo that read it — cross-module resolution reads it for each
    /// candidate body — on every edit of that file.
    // Its own probe and counter: the tests run in parallel, and a counter shared
    // with `a_memo_reading_unreadability_is_recomputed_only_for_its_own_file`
    // would count that test's runs here.
    static EDIT_PROBE_RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    #[salsa::tracked(returns(copy))]
    fn edit_probe_query<'db>(db: &'db dyn SourceDatabase, file_id_input: FileIdInput<'db>) -> bool {
        EDIT_PROBE_RUNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        db.file_is_unread(file_id_input.file_id(db))
    }

    #[test]
    fn a_text_edit_does_not_touch_the_unreadable_mark() {
        let mut db = TestDatabase::default();
        let file_id = FileId(0);
        let mut file_set = FileSet::new();
        file_set.insert(file_id, VfsPath::new("/Edited.bsl"));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
        db.set_file_source_root(file_id, SourceRootId(0));
        db.set_file_text(file_id, "Процедура П() КонецПроцедуры");

        let probe = |db: &TestDatabase| edit_probe_query(db, FileIdInput::new(db, file_id));
        EDIT_PROBE_RUNS.store(0, std::sync::atomic::Ordering::SeqCst);
        assert!(!probe(&db));

        db.set_file_text(file_id, "Процедура П() Х = 1; КонецПроцедуры");
        assert!(!probe(&db));
        assert_eq!(
            EDIT_PROBE_RUNS.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "an edit that leaves the file readable must not re-run the reader"
        );

        // Positive control: the mark itself still moves the memo.
        db.set_file_unreadable(file_id);
        assert!(probe(&db));
        assert_eq!(EDIT_PROBE_RUNS.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    static ROOT_PROBE_RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    #[salsa::tracked(returns(copy))]
    fn root_probe_query<'db>(db: &'db dyn SourceDatabase, file_id_input: FileIdInput<'db>) -> u32 {
        ROOT_PROBE_RUNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        db.file_source_root_input(file_id_input.file_id(db)).source_root_id(db).0
    }

    /// The host re-registers a changed file's root on every change. Path
    /// resolution under inference reads the root input directly, so a write
    /// that changes nothing would re-run inference for every method that
    /// resolved a path.
    #[test]
    fn re_registering_the_same_source_root_is_not_a_write() {
        let mut db = TestDatabase::default();
        let file_id = FileId(0);
        let mut set0 = FileSet::new();
        set0.insert(file_id, VfsPath::new("/Same.bsl"));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(set0));
        db.set_source_root(SourceRootId(1), SourceRoot::new_local(FileSet::new()));
        db.set_file_source_root(file_id, SourceRootId(0));

        let probe = |db: &TestDatabase| root_probe_query(db, FileIdInput::new(db, file_id));
        ROOT_PROBE_RUNS.store(0, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(probe(&db), 0);

        db.set_file_source_root(file_id, SourceRootId(0));
        assert_eq!(probe(&db), 0);
        assert_eq!(
            ROOT_PROBE_RUNS.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the same root again must leave the reader's memo standing"
        );

        // Positive control: a real move re-runs the reader.
        db.set_file_source_root(file_id, SourceRootId(1));
        assert_eq!(probe(&db), 1);
        assert_eq!(ROOT_PROBE_RUNS.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn an_unregistered_file_answers_readable_where_asking_its_revision_panics() {
        let db = TestDatabase::default();
        let stranger = FileId(7);

        assert!(!db.file_is_unread(stranger), "nothing known means nothing claimed");

        // Positive control: the same id through the revision input DOES panic, so the
        // assertion above is about the contract and not about an id that is somehow
        // registered anyway.
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let asked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            db.file_revision_input(stranger)
        }));
        std::panic::set_hook(previous);
        assert!(asked.is_err(), "an unregistered file has no revision input at all");
    }

    #[test]
    fn test_fileid_salsa_compatible() {
        let db = TestDatabase::default();

        let file_id = FileId(42);
        let file_id_input = FileIdInput::new(&db, file_id);

        let result = test_fileid_query(&db, file_id_input);
        assert_eq!(result, 42);

        let result2 = test_fileid_query(&db, file_id_input);
        assert_eq!(result2, 42);

        let file_id2 = FileId(100);
        let file_id_input2 = FileIdInput::new(&db, file_id2);
        let result3 = test_fileid_query(&db, file_id_input2);
        assert_eq!(result3, 100);

        let file_id_input3 = FileIdInput::new(&db, file_id);
        assert_eq!(file_id_input, file_id_input3);
    }

    #[test]
    fn test_parse_query() {
        let mut db = TestDatabase::default();
        let file_id = FileId(0);

        let mut file_set = FileSet::new();
        file_set.insert(file_id, VfsPath::new("/test.bsl"));
        let source_root = SourceRoot::new_local(file_set);
        db.set_source_root(SourceRootId(0), source_root);
        db.set_file_source_root(file_id, SourceRootId(0));

        db.set_file_text(file_id, "Процедура Тест() КонецПроцедуры");

        let result = db.parse(file_id);
        assert!(!result.has_errors());
    }

    #[test]
    fn test_incremental_reparse() {
        let mut db = TestDatabase::default();
        let file_id = FileId(0);

        let mut file_set = FileSet::new();
        file_set.insert(file_id, VfsPath::new("/test.bsl"));
        let source_root = SourceRoot::new_local(file_set);
        db.set_source_root(SourceRootId(0), source_root);
        db.set_file_source_root(file_id, SourceRootId(0));

        db.set_file_text(file_id, "Процедура Тест() КонецПроцедуры");
        let parse1 = db.parse(file_id);
        assert!(!parse1.has_errors());

        let parse2 = db.parse(file_id);
        assert!(!parse2.has_errors());
        assert_eq!(parse1.syntax_node().text(), parse2.syntax_node().text());

        db.set_file_text(file_id, "Процедура Тест2() КонецПроцедуры");
        let parse3 = db.parse(file_id);
        assert!(!parse3.has_errors());
        assert_ne!(parse1.syntax_node().text(), parse3.syntax_node().text());
    }

    #[test]
    fn test_file_change_apply() {
        let mut db = TestDatabase::default();
        let file_id = FileId(0);

        let mut change = FileChange::new();
        change.change_file(file_id, Some(Arc::from("Процедура Тест() КонецПроцедуры")));

        let mut file_set = FileSet::new();
        file_set.insert(file_id, VfsPath::new("/test.bsl"));
        let source_root = SourceRoot::new_local(file_set);
        change.set_roots(vec![source_root]);

        change.apply(&mut db);

        let result = db.parse(file_id);
        assert!(!result.has_errors());
    }

    #[test]
    fn read_disk_text_preserves_bom_verbatim() {
        let dir = stdx::test_temp::unique_dir("bsl_rdt_bom");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bom.bsl");
        // A leading BOM plus body; read_disk_text must not strip it, so the
        // revision computed here matches what file_text_query recomputes on read.
        let raw = "\u{FEFF}Процедура Т() КонецПроцедуры";
        std::fs::write(&path, raw).unwrap();

        let got = queries::read_disk_text(&path).unwrap();
        assert_eq!(got, raw);
        assert_eq!(input::content_revision(&got), input::content_revision(raw));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn decode_disk_bytes_matches_read_disk_text_verbatim() {
        // The VFS loader decodes watcher bytes via `decode_disk_bytes`; its output
        // must hash identically to `read_disk_text`'s disk re-read, or a BOM-led
        // file's recorded revision (from the loader) diverges from the on-read hash
        // and `file_text_query` trips `verify_disk_revision`. 1C BSL files are saved with
        // a UTF-8 BOM, so the BOM must survive both paths.
        let raw = "\u{FEFF}Процедура Т() КонецПроцедуры";
        let decoded = queries::decode_disk_bytes(raw.as_bytes()).unwrap();
        assert_eq!(decoded, raw);
        assert_eq!(input::content_revision(&decoded), input::content_revision(raw));
    }

    #[test]
    fn streamed_revision_checks_utf8_and_matches_editor_revision() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("Template.xml");
        for prefix in [0, input::REVISION_CHUNK_BYTES - 1, input::REVISION_CHUNK_BYTES * 2 - 2] {
            let text = format!("{}💬Ж", "x".repeat(prefix));
            std::fs::write(&path, &text).unwrap();
            assert_eq!(read_disk_revision(&path).unwrap(), (content_revision(&text), text.len()));
            let mut bytes = text.into_bytes();
            bytes.pop();
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(
                read_disk_revision(&path).unwrap_err().kind(),
                std::io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn content_revision_folds_in_length() {
        assert_eq!(input::content_revision("abc"), input::content_revision("abc"));
        assert_ne!(input::content_revision("ab"), input::content_revision("ba"));
        // length is folded in so a prefix is not aliased with the longer text
        assert_ne!(input::content_revision("a"), input::content_revision("aa"));
    }

    #[test]
    fn file_text_query_returns_overlay() {
        let mut db = TestDatabase::default();
        let file_id = FileId(0);

        let mut file_set = FileSet::new();
        file_set.insert(file_id, VfsPath::new("/ov.bsl"));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
        db.set_file_source_root(file_id, SourceRootId(0));

        db.set_file_text(file_id, "Процедура Тест() КонецПроцедуры");
        assert_eq!(&*db.file_text(file_id), "Процедура Тест() КонецПроцедуры");
    }

    #[test]
    fn file_text_query_reads_disk_without_overlay() {
        let dir = stdx::test_temp::unique_dir("bsl_ft_disk");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("disk.bsl");
        let content = "Функция Ф() Возврат 1; КонецФункции";
        std::fs::write(&path, content).unwrap();

        let mut db = TestDatabase::default();
        let file_id = FileId(7);
        let mut file_set = FileSet::new();
        file_set.insert(file_id, VfsPath::new(path.clone()));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
        db.set_file_source_root(file_id, SourceRootId(0));
        // disk-backed: no overlay text, only the content revision
        db.set_file_revision_from_disk(file_id, input::content_revision(content));
        let frozen =
            Arc::new(FrozenFileContentSnapshot::new(Default::default(), Default::default()));
        db.frozen_file_content = Some(frozen.clone());
        assert_eq!(&*db.file_text(file_id), content);
        assert_eq!(frozen.lazy_disk_reads(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A memo whose whole input cone lives under the metadata root must survive a
    /// LOW-durability write with a shallow O(1) verification — no walk into its
    /// dependencies — while the same memo shape under a local root deep-verifies.
    /// Deep verification is observable as a `DidValidateMemoizedValue` event for
    /// the nested `file_text_query` memo when `parse_query` is re-validated.
    #[test]
    fn metadata_root_cone_shallow_verifies_after_low_write() {
        use salsa::Database;

        let dir = stdx::test_temp::unique_dir("bsl_durability");
        std::fs::create_dir_all(&dir).unwrap();
        let xml_path = dir.join("Товары.xml");
        let bsl_path = dir.join("Модуль.bsl");
        let xml_content = "<MetaDataObject/>";
        let bsl_content = "Процедура А() КонецПроцедуры";
        std::fs::write(&xml_path, xml_content).unwrap();
        std::fs::write(&bsl_path, bsl_content).unwrap();

        let mut db = TestDatabase::default();
        let xml_file = FileId(0);
        let bsl_file = FileId(1);

        let mut metadata_set = FileSet::new();
        metadata_set.insert(xml_file, VfsPath::new(xml_path.clone()));
        db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(metadata_set));
        let mut bsl_set = FileSet::new();
        bsl_set.insert(bsl_file, VfsPath::new(bsl_path.clone()));
        db.set_source_root(BSL_SOURCE_ROOT, SourceRoot::new_local(bsl_set));

        db.set_file_source_root(xml_file, METADATA_SOURCE_ROOT);
        db.set_file_source_root(bsl_file, BSL_SOURCE_ROOT);
        db.set_file_revision_from_disk(xml_file, input::content_revision(xml_content));
        db.set_file_revision_from_disk(bsl_file, input::content_revision(bsl_content));

        let _ = db.parse(xml_file);
        let _ = db.parse(bsl_file);

        db.synthetic_write(salsa::Durability::LOW);

        db.take_events();
        let _ = db.parse(xml_file);
        let xml_events = db.take_events();
        assert!(
            !xml_events.iter().any(|e| {
                e.contains("DidValidateMemoizedValue") && e.contains("file_text_query")
            }),
            "metadata-rooted parse must shallow-verify after a LOW write, \
             but its file_text dependency was walked: {xml_events:#?}"
        );

        db.take_events();
        let _ = db.parse(bsl_file);
        let bsl_events = db.take_events();
        assert!(
            bsl_events.iter().any(|e| {
                e.contains("DidValidateMemoizedValue") && e.contains("file_text_query")
            }),
            "local-rooted parse is LOW and must deep-verify its file_text dependency \
             after a LOW write: {bsl_events:#?}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn derived_disk_aliases_keep_the_walked_prefix_depth() {
        let snapshot = FrozenFileContentSnapshot::new(Arc::default(), Arc::default())
            .with_disk_aliases([(
                PathBuf::from("/tmp/real/Old.bsl"),
                PathBuf::from("/tmp/a/b/ws/link/Old.bsl"),
            )]);
        assert_eq!(
            snapshot.derived_disk_alias(Path::new("/tmp/real/New.bsl")),
            Some(PathBuf::from("/tmp/a/b/ws/link/New.bsl"))
        );
    }

    #[test]
    fn frozen_file_content_lazily_reads_overlay_and_revision_pinned_files() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let open_path = dir.path().join("open.bsl");
        let closed_path = dir.path().join("closed.bsl");
        let drift_path = dir.path().join("drift.bsl");
        let open_disk = "Процедура НаДиске() КонецПроцедуры";
        let open_buffer = "Процедура ВБуфере() КонецПроцедуры";
        let closed_text = "Процедура Закрытая() КонецПроцедуры";
        let drift_captured = "Процедура ДоИзменения() КонецПроцедуры";
        std::fs::write(&open_path, open_disk).unwrap();
        std::fs::write(&closed_path, closed_text).unwrap();
        std::fs::write(&drift_path, drift_captured).unwrap();

        let open_file = FileId(0);
        let closed_file = FileId(1);
        let drift_file = FileId(2);
        let root_id = SourceRootId(0);
        let mut file_set = FileSet::new();
        file_set.insert(open_file, VfsPath::new(open_path.clone()));
        file_set.insert(closed_file, VfsPath::new(closed_path.clone()));
        file_set.insert(drift_file, VfsPath::new(drift_path.clone()));
        let mut db = TestDatabase::default();
        db.set_source_root(root_id, SourceRoot::new_local(file_set));
        let files = db.files.clone();
        files.set_file_source_root_fallback(&mut db, root_id);
        db.frozen_file_content = Some(Arc::new(FrozenFileContentSnapshot::new(
            Arc::new(FxHashMap::from_iter([
                (open_file, content_revision(open_disk)),
                (closed_file, content_revision(closed_text)),
                (drift_file, content_revision(drift_captured)),
            ])),
            Arc::new(FxHashMap::from_iter([(open_file, Arc::<str>::from(open_buffer))])),
        )));

        std::fs::write(&open_path, "Процедура ПозжеНаДиске() КонецПроцедуры").unwrap();
        std::fs::write(&drift_path, "Процедура ПослеСнимка() КонецПроцедуры").unwrap();

        assert!(db.try_file_revision_input(open_file).is_none());
        assert_eq!(&*db.file_text(open_file), open_buffer);
        assert_eq!(&*db.file_text(closed_file), closed_text);
        let drift = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            db.file_text(drift_file);
        }))
        .expect_err("a changed closed file must not escape the frozen revision");
        assert!(matches!(
            drift.downcast_ref::<salsa::Cancelled>(),
            Some(salsa::Cancelled::PendingWrite)
        ));
        assert!(
            db.frozen_file_content.as_ref().unwrap().has_drifted(),
            "a lazy read records drift on the shared frozen snapshot",
        );
    }

    #[test]
    fn frozen_unreadable_files_stay_empty_and_are_marked_without_registration() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("unreadable.bsl");
        std::fs::write(&path, [0xff, 0xfe]).unwrap();
        let file_id = FileId(5);
        let mut file_set = FileSet::new();
        file_set.insert(file_id, VfsPath::new(path));

        let mut db = TestDatabase::default();
        let root_id = SourceRootId(0);
        db.set_source_root(root_id, SourceRoot::new_local(file_set));
        let files = db.files.clone();
        files.set_file_source_root_fallback(&mut db, root_id);
        db.frozen_file_content = Some(Arc::new(
            FrozenFileContentSnapshot::new(
                Arc::new(FxHashMap::default()),
                Arc::new(FxHashMap::default()),
            )
            .with_unreadable_files([file_id]),
        ));

        assert!(db.try_file_revision_input(file_id).is_none());
        assert!(db.file_is_unread(file_id));
        assert_eq!(&*db.file_text(file_id), "");
    }

    #[test]
    fn file_text_query_supersedes_a_read_on_disk_drift() {
        let dir = stdx::test_temp::unique_dir("bsl_ft_drift");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("drift.bsl");
        std::fs::write(&path, "actual on-disk bytes").unwrap();

        let mut db = TestDatabase::default();
        let file_id = FileId(3);
        let mut file_set = FileSet::new();
        file_set.insert(file_id, VfsPath::new(path));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
        db.set_file_source_root(file_id, SourceRootId(0));
        // revision computed from DIFFERENT content than what is on disk → drift
        db.set_file_revision_from_disk(file_id, input::content_revision("a stale snapshot"));

        // Twice in one revision: the second read proves the unwound read left no value behind.
        let drifts_before = db.disk_drift_count();
        for _ in 0..2 {
            let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                db.file_text(file_id);
            }))
            .expect_err("a drifted disk read returns nothing");
            assert!(
                matches!(
                    payload.downcast_ref::<salsa::Cancelled>(),
                    Some(salsa::Cancelled::PendingWrite)
                ),
                "a drifted disk read is a pending write, not a panic"
            );
        }
        assert_eq!(db.disk_drift_count(), drifts_before + 2, "each drifted read is counted");

        db.set_file_revision_from_disk(file_id, input::content_revision("actual on-disk bytes"));
        assert_eq!(&*db.file_text(file_id), "actual on-disk bytes");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A file that is gone is not a write waiting to be applied: the read stays a panic that
    /// names the file, so a sweep can skip it, and nothing is returned in its place.
    #[test]
    fn file_text_query_still_panics_on_an_unreadable_disk_file() {
        let dir = stdx::test_temp::unique_dir("bsl_ft_gone");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gone.bsl");

        let mut db = TestDatabase::default();
        let file_id = FileId(4);
        let mut file_set = FileSet::new();
        file_set.insert(file_id, VfsPath::new(path));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
        db.set_file_source_root(file_id, SourceRootId(0));
        db.set_file_revision_from_disk(file_id, input::content_revision("text that was there"));
        let drifts_before = db.disk_drift_count();

        let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            db.file_text(file_id);
        }))
        .expect_err("an unreadable file returns nothing");
        assert!(
            payload.downcast_ref::<salsa::Cancelled>().is_none(),
            "an unreadable file is not a pending write"
        );
        let message = payload.downcast_ref::<String>().expect("a panic message");
        assert!(message.contains("cannot read"), "the panic names the failed read: {message}");
        assert_eq!(db.disk_drift_count(), drifts_before, "an unreadable file is not a drift");
        std::fs::remove_dir_all(&dir).ok();
    }
}
