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

#[derive(Default)]
struct State {
    records: VecDeque<Vec<u8>>,
    /// Bytes of the queued records and of the one being written.
    bytes: usize,
    dropped: u64,
    writing: bool,
}

impl State {
    fn append(&mut self, record: Vec<u8>) {
        self.bytes += record.len();
        self.records.push_back(record);
    }

    fn append_drop_notice(&mut self) {
        let dropped = std::mem::take(&mut self.dropped);
        if dropped > 0 {
            self.append(
                format!("{dropped} log records dropped: the client was not reading stderr\n")
                    .into_bytes(),
            );
        }
    }

    fn is_drained(&self) -> bool {
        self.records.is_empty() && self.dropped == 0 && !self.writing
    }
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
    /// the whole queue is accepted only when nothing else waits.
    pub fn push(&self, record: &[u8]) {
        let mut state = self.0.state.lock();
        if state.bytes > 0 && state.bytes + record.len() > self.0.limit {
            state.dropped += 1;
            return;
        }
        state.append_drop_notice();
        state.append(record.to_vec());
        drop(state);
        self.0.queued.notify_one();
    }

    /// Wait for the queued text to leave, no longer than `wait`: a client that does not read
    /// must not hold the process. Returns whether everything was written.
    fn flush_within(&self, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        let mut state = self.0.state.lock();
        while !state.is_drained() {
            if self.0.drained.wait_until(&mut state, deadline).timed_out() {
                return state.is_drained();
            }
        }
        true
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

fn write_records(shared: &Shared, mut sink: impl Write) {
    let mut state = shared.state.lock();
    loop {
        if state.records.is_empty() {
            state.append_drop_notice();
        }
        let Some(record) = state.records.pop_front() else {
            shared.drained.notify_all();
            shared.queued.wait(&mut state);
            continue;
        };
        state.writing = true;
        drop(state);
        // A closed stderr has no reader left to tell, and logging the failure would come back
        // here.
        let _ = sink.write_all(&record);
        state = shared.state.lock();
        state.writing = false;
        state.bytes -= record.len();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    const HANG_WATCHDOG: Duration = test_utils::wait::ceiling(Duration::from_secs(60));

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
    fn the_final_flush_gives_up_on_a_stuck_reader() {
        let Blocked { queue, release: _held, .. } = blocked(16, "first\n");
        assert!(!queue.flush_within(Duration::from_millis(10)));
    }

    #[test]
    fn an_oversized_record_passes_an_empty_queue() {
        let written = Arc::new(Mutex::new(String::new()));
        let (entered, _started) = mpsc::channel();
        let (release, released) = mpsc::channel();
        drop(release);
        let gate = Gate { entered, release: released, written: written.clone() };
        let queue = StderrQueue::over(gate, 4).unwrap();
        queue.push(b"longer than the queue\n");
        assert!(queue.flush_within(HANG_WATCHDOG));
        assert_eq!(*written.lock(), "longer than the queue\n");
    }
}
