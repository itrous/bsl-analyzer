//! Stderr of a server whose client holds the other end.
//!
//! A client that waits for an answer, or for the exit, without reading stderr lets the pipe
//! fill, and a write into a full pipe waits for as long as the client does. The records go
//! through a bounded queue instead: one thread owns the blocking write, everyone else only
//! appends, and what does not fit is counted and dropped.

use std::{
    collections::VecDeque,
    io::{self, Write},
    sync::Arc,
    time::{Duration, Instant},
};

use parking_lot::{Condvar, Mutex};

/// How much text may wait for a client that does not read.
const QUEUE_BYTES: usize = 256 * 1024;
/// How long the process may wait at its end for the queued text to leave.
const FLUSH_WAIT: Duration = Duration::from_secs(1);

struct Entry {
    bytes: Vec<u8>,
    /// Non-zero when this entry is a synthetic drop notice reporting this many lost records.
    dropped_notice: u64,
    /// Whether this notice carried a leading `\n` to separate it from a partial write.
    leading_newline: bool,
}

#[derive(Default)]
struct State {
    records: VecDeque<Entry>,
    /// Bytes of the queued records and of the one being written.
    bytes: usize,
    dropped: u64,
    writing: bool,
    /// Set when the last write hit `WouldBlock`, so the writer parks instead of spinning on
    /// repeated notice retries until new traffic arrives.
    write_blocked: bool,
    /// Set when a partial write ended without a trailing `\n` before `WouldBlock`, so the next
    /// drop notice starts on a fresh line instead of gluing onto the prefix.
    needs_leading_newline: bool,
}

impl State {
    fn drop_notice_bytes(dropped: u64, leading_newline: bool) -> Vec<u8> {
        let prefix = if leading_newline { "\n" } else { "" };
        format!("{prefix}{dropped} log records dropped: the client was not reading stderr\n")
            .into_bytes()
    }

    fn pending_drop_notice_len(&self) -> usize {
        if self.dropped > 0 {
            Self::drop_notice_bytes(self.dropped, self.needs_leading_newline).len()
        } else {
            0
        }
    }

    fn append(&mut self, entry: Entry) {
        self.bytes += entry.bytes.len();
        self.records.push_back(entry);
    }

    fn append_record(&mut self, bytes: Vec<u8>) {
        self.append(Entry { bytes, dropped_notice: 0, leading_newline: false });
    }

    fn append_drop_notice(&mut self) {
        let dropped = std::mem::take(&mut self.dropped);
        if dropped > 0 {
            let leading_newline = std::mem::take(&mut self.needs_leading_newline);
            self.append(Entry {
                bytes: Self::drop_notice_bytes(dropped, leading_newline),
                dropped_notice: dropped,
                leading_newline,
            });
        }
    }

    fn is_drained(&self) -> bool {
        self.records.is_empty() && self.dropped == 0 && !self.writing && !self.write_blocked
    }

    fn is_settled(&self) -> bool {
        self.records.is_empty() && !self.writing && (self.dropped == 0 || self.write_blocked)
    }
}

/// Truncates a single oversized record so it never exceeds `limit` bytes on its own.
fn truncate_record(record: &[u8], limit: usize) -> Vec<u8> {
    if record.len() <= limit {
        return record.to_vec();
    }
    if limit == 0 {
        return Vec::new();
    }
    let keep_newline = record.ends_with(b"\n");
    let body_limit = if keep_newline { limit - 1 } else { limit };
    let mut end = body_limit;
    if let Ok(text) = std::str::from_utf8(record) {
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
    }
    let mut out = Vec::with_capacity(end + usize::from(keep_newline));
    out.extend_from_slice(&record[..end]);
    if keep_newline {
        out.push(b'\n');
    }
    out
}

struct Shared {
    limit: usize,
    state: Mutex<State>,
    queued: Condvar,
    drained: Condvar,
}

#[derive(Clone)]
pub struct StderrQueue(Arc<Shared>);

impl StderrQueue {
    pub(super) fn start() -> io::Result<Self> {
        Self::over(io::stderr(), QUEUE_BYTES)
    }

    /// Best-effort bounded write to stderr for startup failures before logging is installed.
    pub(super) fn write_once(message: &str) {
        if let Ok(queue) = Self::start() {
            queue.push(message.as_bytes());
            queue.flush_before_exit();
        }
    }

    fn over(sink: impl Write + Send + 'static, limit: usize) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            limit,
            state: Mutex::default(),
            queued: Condvar::new(),
            drained: Condvar::new(),
        });
        let worker = shared.clone();
        std::thread::Builder::new()
            .name("stderr-writer".to_owned())
            .spawn(move || write_records(&worker, sink))?;
        Ok(Self(shared))
    }

    /// Append one record, or count it as dropped when the queue is full. A record larger than
    /// `limit` is truncated to `limit` bytes only when nothing else waits.
    pub fn push(&self, record: &[u8]) {
        let mut state = self.0.state.lock();
        if state.bytes > 0 {
            let needed = record.len().saturating_add(state.pending_drop_notice_len());
            if state.bytes.saturating_add(needed) > self.0.limit {
                state.dropped += 1;
                return;
            }
            state.write_blocked = false;
            state.append_drop_notice();
            state.append_record(record.to_vec());
        } else {
            state.write_blocked = false;
            if state.dropped > 0 {
                state.append_drop_notice();
                if state.bytes.saturating_add(record.len()) <= self.0.limit {
                    state.append_record(record.to_vec());
                } else {
                    state.dropped += 1;
                }
            } else {
                state.append_record(truncate_record(record, self.0.limit));
            }
        }
        drop(state);
        self.0.queued.notify_one();
    }

    /// Wait for the queued text to leave, no longer than `wait`: a client that does not read
    /// must not hold the process. Returns whether everything was written.
    fn flush_within(&self, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        let mut state = self.0.state.lock();
        while !state.is_settled() {
            if self.0.drained.wait_until(&mut state, deadline).timed_out() {
                return state.is_drained();
            }
        }
        state.is_drained()
    }

    pub(super) fn flush_before_exit(&self) {
        self.flush_within(FLUSH_WAIT);
    }
}

impl Write for StderrQueue {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.push(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Writes `buf` like `Write::write_all`, returning the last written byte on failure so the
/// caller knows whether an incomplete line was left in `sink`.
fn write_entry(sink: &mut impl Write, mut buf: &[u8]) -> Result<(), (io::Error, Option<u8>)> {
    let mut last_byte = None;
    while !buf.is_empty() {
        match sink.write(buf) {
            Ok(0) => {
                return Err((
                    io::Error::new(io::ErrorKind::WriteZero, "failed to write whole buffer"),
                    last_byte,
                ));
            }
            Ok(n) => {
                last_byte = Some(buf[n - 1]);
                buf = &buf[n..];
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err((error, last_byte)),
        }
    }
    Ok(())
}

fn write_records(shared: &Shared, mut sink: impl Write) {
    let mut state = shared.state.lock();
    loop {
        if state.records.is_empty() && !state.write_blocked {
            state.append_drop_notice();
        }
        let Some(entry) = state.records.pop_front() else {
            shared.drained.notify_all();
            shared.queued.wait(&mut state);
            continue;
        };
        state.writing = true;
        drop(state);
        // A closed stderr has no reader left to tell, and logging the failure would come back
        // here; a transient `WouldBlock` on a non-blocking descriptor is counted as dropped so
        // the next write reports the loss without spinning the writer thread.
        let write_result = write_entry(&mut sink, &entry.bytes);
        state = shared.state.lock();
        state.writing = false;
        state.bytes -= entry.bytes.len();
        match write_result {
            Ok(()) => state.write_blocked = false,
            Err((error, last_byte)) if error.kind() == io::ErrorKind::WouldBlock => {
                state.dropped += if entry.dropped_notice > 0 { entry.dropped_notice } else { 1 };
                state.write_blocked = true;
                match last_byte {
                    Some(byte) => state.needs_leading_newline = byte != b'\n',
                    None if entry.leading_newline => state.needs_leading_newline = true,
                    None => {}
                }
            }
            Err(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    const HANG_WATCHDOG: Duration = test_utils::wait::hang_guard(Duration::from_secs(60));

    /// A sink that reports each write it was asked for and finishes it only when told to.
    struct Gate {
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
        written: Arc<Mutex<String>>,
    }

    impl Write for Gate {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let _ = self.entered.send(());
            let _ = self.release.recv();
            self.written.lock().push_str(std::str::from_utf8(bytes).unwrap());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Blocked {
        queue: StderrQueue,
        release: mpsc::Sender<()>,
        written: Arc<Mutex<String>>,
    }

    /// A queue of `limit` bytes whose writer is already stuck on `first`.
    fn blocked(limit: usize, first: &str) -> Blocked {
        let (entered, started) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let written = Arc::new(Mutex::new(String::new()));
        let gate = Gate { entered, release: released, written: written.clone() };
        let queue = StderrQueue::over(gate, limit).unwrap();
        queue.push(first.as_bytes());
        started.recv_timeout(HANG_WATCHDOG).expect("the writer reaches the sink");
        Blocked { queue, release, written }
    }

    #[test]
    fn a_stuck_reader_costs_records_and_not_time() {
        let Blocked { queue, release, written } = blocked(16, "first\n");
        queue.push(b"second\n");
        for _ in 0..1000 {
            queue.push(b"does not fit\n");
        }
        assert!(queue.0.state.lock().bytes <= 16);

        // With the sender gone every later write of the sink finishes at once.
        drop(release);
        assert!(queue.flush_within(HANG_WATCHDOG));
        assert_eq!(
            *written.lock(),
            "first\nsecond\n1000 log records dropped: the client was not reading stderr\n"
        );
    }

    #[test]
    fn a_record_after_the_loss_follows_its_notice() {
        let Blocked { queue, release, written } = blocked(200, "first\n");
        queue.push(&[b'x'; 200]);
        queue.push(b"later\n");
        drop(release);
        assert!(queue.flush_within(HANG_WATCHDOG));
        assert_eq!(
            *written.lock(),
            "first\n1 log records dropped: the client was not reading stderr\nlater\n"
        );
    }

    #[test]
    fn a_drop_notice_does_not_push_queued_bytes_past_the_limit() {
        let Blocked { queue, release, written } =
            blocked(QUEUE_BYTES, &"x".repeat(QUEUE_BYTES - 1));
        queue.push(b"xx");
        queue.push(b"y");
        assert!(queue.0.state.lock().bytes <= QUEUE_BYTES);
        drop(release);
        assert!(queue.flush_within(HANG_WATCHDOG));
        assert!(written
            .lock()
            .ends_with("2 log records dropped: the client was not reading stderr\n"));
    }

    #[test]
    fn the_final_flush_gives_up_on_a_stuck_reader() {
        let Blocked { queue, release: _held, .. } = blocked(16, "first\n");
        assert!(!queue.flush_within(Duration::from_millis(10)));
    }

    #[test]
    fn an_oversized_record_passes_an_empty_queue_within_the_byte_limit() {
        let written = Arc::new(Mutex::new(String::new()));
        let (entered, _started) = mpsc::channel();
        let (release, released) = mpsc::channel();
        drop(release);
        let gate = Gate { entered, release: released, written: written.clone() };
        let queue = StderrQueue::over(gate, 6).unwrap();
        queue.push("длинная строка\n".as_bytes());
        assert!(queue.flush_within(HANG_WATCHDOG));
        let out = written.lock().clone();
        assert!(out.len() <= 6, "queued output exceeded limit: {out:?}");
        assert!(out.ends_with('\n'), "newline was lost: {out:?}");
        assert!(out.starts_with('д'), "prefix was lost: {out:?}");
    }

    #[test]
    fn a_transient_would_block_counts_as_dropped_and_surfaces_later() {
        struct FlakySink {
            block_once: bool,
            written: Arc<Mutex<Vec<u8>>>,
        }
        impl Write for FlakySink {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if std::mem::take(&mut self.block_once) {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                self.written.lock().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let written = Arc::new(Mutex::new(Vec::new()));
        let queue = StderrQueue::over(
            FlakySink { block_once: true, written: written.clone() },
            QUEUE_BYTES,
        )
        .unwrap();
        queue.push(b"first\n");
        assert!(!queue.flush_within(HANG_WATCHDOG));
        queue.push(b"later\n");
        assert!(queue.flush_within(HANG_WATCHDOG));
        let text = String::from_utf8(written.lock().clone()).unwrap();
        assert_eq!(text, "1 log records dropped: the client was not reading stderr\nlater\n");
    }

    #[test]
    fn a_partial_write_before_would_block_separates_the_drop_notice_with_a_newline() {
        struct PartialSink {
            step: u8,
            written: Arc<Mutex<Vec<u8>>>,
        }
        impl Write for PartialSink {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                match self.step {
                    0 => {
                        self.step = 1;
                        self.written.lock().push(bytes[0]);
                        Ok(1)
                    }
                    1 => {
                        self.step = 2;
                        Err(io::ErrorKind::WouldBlock.into())
                    }
                    _ => {
                        self.written.lock().extend_from_slice(bytes);
                        Ok(bytes.len())
                    }
                }
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let written = Arc::new(Mutex::new(Vec::new()));
        let queue =
            StderrQueue::over(PartialSink { step: 0, written: written.clone() }, QUEUE_BYTES)
                .unwrap();
        queue.push(b"9first\n");
        assert!(!queue.flush_within(HANG_WATCHDOG));
        queue.push(b"later\n");
        assert!(queue.flush_within(HANG_WATCHDOG));
        let text = String::from_utf8(written.lock().clone()).unwrap();
        assert_eq!(text, "9\n1 log records dropped: the client was not reading stderr\nlater\n");
    }
}
