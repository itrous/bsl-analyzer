/// Live position of a streaming graph build, shared with an external watchdog.
///
/// A deadlocked parallel region leaves the process alive but silent — no log
/// line, no CPU, no disk growth — so the only way to notice (and to say WHERE
/// it stopped) is a heartbeat the build stamps as it moves. The build calls
/// [`note`](Self::note) at every phase/batch boundary; a monitor thread reads
/// [`ms_since_progress`](Self::ms_since_progress) and dumps
/// [`position`](Self::position) when the build stops advancing.
pub struct GraphBuildTicker {
    observer: Option<fn(&str)>,
    started: std::time::Instant,
    /// Milliseconds from `started` at the last `note`, atomically readable.
    last_progress_ms: std::sync::atomic::AtomicU64,
    position: std::sync::Mutex<String>,
    eta_started: std::sync::OnceLock<std::time::Instant>,
    eta_total_intervals: std::sync::atomic::AtomicU64,
    eta_completed_intervals: std::sync::atomic::AtomicU64,
    eta_sampled_elapsed_ns: std::sync::atomic::AtomicU64,
}

impl Default for GraphBuildTicker {
    fn default() -> Self {
        Self {
            observer: None,
            started: std::time::Instant::now(),
            last_progress_ms: std::sync::atomic::AtomicU64::new(0),
            position: std::sync::Mutex::new("created".to_owned()),
            eta_started: std::sync::OnceLock::new(),
            eta_total_intervals: std::sync::atomic::AtomicU64::new(0),
            eta_completed_intervals: std::sync::atomic::AtomicU64::new(0),
            eta_sampled_elapsed_ns: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

impl GraphBuildTicker {
    /// Observe phase boundaries without exposing the batch's source paths.
    pub fn with_observer(observer: fn(&str)) -> Self {
        Self { observer: Some(observer), ..Self::default() }
    }

    /// Configure a cold full build's equal-weight interval estimate before its first note.
    pub fn set_eta_total_intervals(&self, total: usize) {
        debug_assert!(self.eta_started.get().is_none());
        self.eta_total_intervals.store(total as u64, std::sync::atomic::Ordering::Release);
    }

    /// A remaining-time estimate from the latest completed interval sample.
    pub fn eta_seconds(&self) -> Option<u64> {
        estimate_graph_build_eta_seconds(
            self.eta_total_intervals.load(std::sync::atomic::Ordering::Acquire) as usize,
            self.eta_completed_intervals.load(std::sync::atomic::Ordering::Acquire) as usize,
            std::time::Duration::from_nanos(
                self.eta_sampled_elapsed_ns.load(std::sync::atomic::Ordering::Acquire),
            ),
        )
    }

    /// Record forward progress: the build is entering `batch` (0-based) of
    /// `total` in `phase`, whose first module is `first_path` (empty when the
    /// phase has no per-batch granularity). Also emits the heartbeat trace line
    /// (target `bsl_graph`), so the on-disk log reconstructs the build timeline.
    pub fn note(&self, phase: &str, batch: usize, total: usize, first_path: &str) {
        if let Some(observer) = self.observer {
            observer(phase);
        }
        let now = std::time::Instant::now();
        if phase != "method_nodes" {
            if let Some(started) = self.eta_started.get() {
                let elapsed_ns =
                    now.duration_since(*started).as_nanos().min(u64::MAX as u128) as u64;
                let completed =
                    self.eta_completed_intervals.load(std::sync::atomic::Ordering::Relaxed);
                let total = self.eta_total_intervals.load(std::sync::atomic::Ordering::Relaxed);
                if total > 0 && completed < total {
                    self.eta_sampled_elapsed_ns
                        .store(elapsed_ns, std::sync::atomic::Ordering::Relaxed);
                    self.eta_completed_intervals.fetch_add(1, std::sync::atomic::Ordering::Release);
                }
            } else {
                let _ = self.eta_started.set(now);
            }
        }
        let elapsed = self.started.elapsed().as_millis() as u64;
        self.last_progress_ms.store(elapsed, std::sync::atomic::Ordering::Relaxed);
        let label = if total > 0 {
            format!("{phase} batch {}/{total} (first: {first_path})", batch + 1)
        } else {
            phase.to_owned()
        };
        tracing::info!(target: "bsl_graph", elapsed_ms = elapsed, "graph build: {label}");
        *self.position.lock().unwrap() = label;
    }

    /// Milliseconds since the last [`note`](Self::note).
    pub fn ms_since_progress(&self) -> u64 {
        let elapsed = self.started.elapsed().as_millis() as u64;
        let last = self.last_progress_ms.load(std::sync::atomic::Ordering::Relaxed);
        elapsed.saturating_sub(last)
    }

    /// Human-readable last recorded position (phase + batch + first module).
    pub fn position(&self) -> String {
        self.position.lock().unwrap().clone()
    }
}

// shortcut: Equal interval weights are a heuristic, not phase-calibrated; collect phase costs
// before replacing it if production evidence shows material bias.
fn estimate_graph_build_eta_seconds(
    total_intervals: usize,
    completed_intervals: usize,
    sampled_elapsed: std::time::Duration,
) -> Option<u64> {
    let remaining = total_intervals.checked_sub(completed_intervals)?;
    if total_intervals == 0
        || completed_intervals == 0
        || remaining == 0
        || sampled_elapsed.is_zero()
    {
        return None;
    }
    let estimate_ns = sampled_elapsed
        .as_nanos()
        .checked_mul(remaining as u128)?
        .div_ceil(completed_intervals as u128);
    let seconds = estimate_ns.div_ceil(1_000_000_000);
    u64::try_from(seconds).ok().map(|seconds| seconds.max(1))
}

#[cfg(test)]
mod ticker_tests {
    use super::{estimate_graph_build_eta_seconds, GraphBuildTicker};
    use std::time::Duration;

    #[test]
    fn eta_requires_completed_measured_intervals_and_never_rounds_to_zero() {
        assert_eq!(estimate_graph_build_eta_seconds(10, 0, Duration::from_secs(4)), None);
        assert_eq!(estimate_graph_build_eta_seconds(10, 1, Duration::ZERO), None);
        assert_eq!(estimate_graph_build_eta_seconds(0, 0, Duration::from_secs(4)), None);
        assert_eq!(estimate_graph_build_eta_seconds(10, 10, Duration::from_secs(4)), None);
        assert_eq!(estimate_graph_build_eta_seconds(10, 3, Duration::from_millis(2500)), Some(6));
        assert_eq!(estimate_graph_build_eta_seconds(2, 1, Duration::from_nanos(1)), Some(1));
    }

    #[test]
    fn note_stamps_position_and_resets_stall_clock() {
        // Started 30 ms ago by its own clock, rather than slept 30 ms after.
        let ticker = GraphBuildTicker {
            started: std::time::Instant::now()
                .checked_sub(std::time::Duration::from_millis(30))
                .expect("the monotonic clock is older than 30 ms"),
            ..GraphBuildTicker::default()
        };
        let before = ticker.ms_since_progress();
        assert!(before >= 30, "the stall clock runs from the ticker's start: {before} ms");
        let noted = std::time::Instant::now();
        ticker.note("call_edges", 4, 59, "src/cfe/Ext/CommonModules/М/Ext/Module.bsl");
        let after = ticker.ms_since_progress();
        // Counted from the note, so never more than the time since it, however late this read
        // runs; a clock still counting from the start reads at least `before` more. The extra
        // millisecond absorbs the two truncations to whole milliseconds.
        let since_note = noted.elapsed().as_millis() as u64;
        assert!(
            after <= since_note + 1,
            "{after} ms since progress, {since_note} ms since the note"
        );
        if cfg!(timing_contract) {
            assert!(after < 25);
        }
        let position = ticker.position();
        assert!(position.contains("call_edges batch 5/59"), "{position}");
        assert!(position.contains("Module.bsl"), "{position}");
    }

    #[test]
    fn phase_without_batches_keeps_bare_label() {
        let ticker = GraphBuildTicker::default();
        ticker.note("catalog_edges", 0, 0, "");
        assert_eq!(ticker.position(), "catalog_edges");
    }
}
