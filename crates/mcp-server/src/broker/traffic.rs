//! What a shared backend can see of its clients' traffic: when bytes last moved in either
//! direction, and how many requests are still waiting for their answer.
//!
//! The broker otherwise knows only "sessions != 0". A superseded backend (see
//! [`super::supersede`]) leaves after its clients have been quiet for a period, and "quiet"
//! has to mean traffic, with a request in flight never counted as quiet however long it runs.
//!
//! Requests are counted from the wire: a message with an `id` and a `method` entering the
//! backend is a request, a message with an `id` and no `method` leaving it is its answer, and
//! a cancellation notification retires the request it names. A session that ends takes its
//! unanswered requests with it.

use std::collections::HashSet;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use std::future::Future;

/// A message larger than this is passed over unread: its request cannot be tracked, and
/// buffering it would let one client grow the backend without bound.
const MAX_TRACKED_MESSAGE: usize = 8 << 20;
const MAX_HEADER_BYTES: usize = 8192;

/// Backend-wide view over every session's traffic.
pub(crate) struct Traffic {
    base: Instant,
    last_ms: AtomicU64,
    in_flight: AtomicU64,
}

impl Traffic {
    pub(crate) fn new() -> Self {
        Self { base: Instant::now(), last_ms: AtomicU64::new(0), in_flight: AtomicU64::new(0) }
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.base.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub(crate) fn touch(&self) {
        // A concurrent touch can compute an earlier millisecond than one already stored;
        // monotonically keeping the newest keeps quiet_for from jumping ahead of real traffic.
        self.last_ms.fetch_max(self.now_ms(), Ordering::SeqCst);
    }

    pub(crate) fn quiet_for(&self) -> Duration {
        Duration::from_millis(self.now_ms().saturating_sub(self.last_ms.load(Ordering::SeqCst)))
    }

    pub(crate) fn in_flight(&self) -> u64 {
        self.in_flight.load(Ordering::SeqCst)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Framing {
    /// One JSON message per line (MCP over a stream).
    Lines,
    /// `Content-Length` headers, then the body (LSP).
    ContentLength,
}

struct Scanner {
    framing: Framing,
    buf: Vec<u8>,
    /// Bytes of an oversized body (or the rest of an oversized line) still to pass over.
    skip: usize,
    skipping_line: bool,
}

impl Scanner {
    fn new(framing: Framing) -> Self {
        Self { framing, buf: Vec::new(), skip: 0, skipping_line: false }
    }

    fn feed(&mut self, mut bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        match self.framing {
            Framing::Lines => {
                while let Some(at) = bytes.iter().position(|b| *b == b'\n') {
                    let (head, rest) = bytes.split_at(at);
                    bytes = &rest[1..];
                    if self.skipping_line {
                        self.skipping_line = false;
                        continue;
                    }
                    self.buf.extend_from_slice(head);
                    let line = std::mem::take(&mut self.buf);
                    if !line.iter().all(u8::is_ascii_whitespace) {
                        out.push(line);
                    }
                }
                if !self.skipping_line {
                    self.buf.extend_from_slice(bytes);
                    if self.buf.len() > MAX_TRACKED_MESSAGE {
                        self.buf = Vec::new();
                        self.skipping_line = true;
                    }
                }
            }
            Framing::ContentLength => {
                if self.skip > 0 {
                    let n = self.skip.min(bytes.len());
                    self.skip -= n;
                    bytes = &bytes[n..];
                }
                self.buf.extend_from_slice(bytes);
                loop {
                    if self.skip > 0 {
                        let n = self.skip.min(self.buf.len());
                        self.skip -= n;
                        self.buf.drain(..n);
                        if self.skip > 0 {
                            break;
                        }
                    }
                    let Some(end) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        if self.buf.len() > MAX_HEADER_BYTES {
                            self.buf.clear();
                        }
                        break;
                    };
                    let header = String::from_utf8_lossy(&self.buf[..end]).to_ascii_lowercase();
                    let length = header
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok());
                    let body_at = end + 4;
                    match length {
                        None => {
                            self.buf.drain(..body_at);
                        }
                        Some(length) if length > MAX_TRACKED_MESSAGE => {
                            self.buf.drain(..body_at);
                            self.skip = length;
                        }
                        Some(length) => {
                            if self.buf.len() < body_at + length {
                                break;
                            }
                            let body = self.buf[body_at..body_at + length].to_vec();
                            self.buf.drain(..body_at + length);
                            out.push(body);
                        }
                    }
                }
            }
        }
        out
    }
}

#[derive(Deserialize)]
struct Head {
    #[serde(default)]
    id: Option<serde_json::Value>,
    #[serde(default)]
    method: Option<String>,
}

struct SessionState {
    inbound: Scanner,
    outbound: Scanner,
    pending: HashSet<String>,
}

/// One session's side of the accounting. Dropping it (the session is over) gives back
/// whatever the client never got an answer to.
pub(crate) struct SessionTraffic {
    traffic: Arc<Traffic>,
    state: Mutex<SessionState>,
}

impl SessionTraffic {
    pub(crate) fn new(traffic: Arc<Traffic>, framing: Framing) -> Arc<Self> {
        Arc::new(Self {
            traffic,
            state: Mutex::new(SessionState {
                inbound: Scanner::new(framing),
                outbound: Scanner::new(framing),
                pending: HashSet::new(),
            }),
        })
    }

    pub(crate) fn touch(&self) {
        self.traffic.touch();
    }

    pub(crate) fn inbound(&self, bytes: &[u8]) {
        self.traffic.touch();
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        for body in state.inbound.feed(bytes) {
            let Ok(head) = serde_json::from_slice::<Head>(&body) else { continue };
            match (&head.method, &head.id) {
                (Some(_), Some(id)) => {
                    if state.pending.insert(id.to_string()) {
                        self.traffic.in_flight.fetch_add(1, Ordering::SeqCst);
                    }
                }
                (Some(method), None)
                    if method == "notifications/cancelled" || method == "$/cancelRequest" =>
                {
                    let id =
                        serde_json::from_slice::<serde_json::Value>(&body).ok().and_then(|v| {
                            let named = if method == "$/cancelRequest" {
                                &v["params"]["id"]
                            } else {
                                &v["params"]["requestId"]
                            };
                            (!named.is_null()).then(|| named.to_string())
                        });
                    self.retire(&mut state, id);
                }
                _ => {}
            }
        }
    }

    pub(crate) fn outbound(&self, bytes: &[u8]) {
        self.traffic.touch();
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        for body in state.outbound.feed(bytes) {
            let Ok(head) = serde_json::from_slice::<Head>(&body) else { continue };
            if let (None, Some(id)) = (&head.method, &head.id) {
                self.retire(&mut state, Some(id.to_string()));
            }
        }
    }

    fn retire(&self, state: &mut SessionState, id: Option<String>) {
        if id.is_some_and(|id| state.pending.remove(&id)) {
            self.traffic.in_flight.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[cfg(test)]
    pub(crate) fn pending(&self) -> usize {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).pending.len()
    }
}

impl Drop for SessionTraffic {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(|p| p.into_inner());
        let left = state.pending.len() as u64;
        if left > 0 {
            self.traffic.in_flight.fetch_sub(left, Ordering::SeqCst);
        }
    }
}

/// An MCP session's stream as the backend sees it: counts traffic, tells the first byte
/// from a bare liveness probe, and on a quiet retirement says why the backend is leaving
/// before it closes the stream.
pub(crate) struct TrafficProbe<S> {
    inner: S,
    session: Arc<SessionTraffic>,
    on_first_byte: Option<Box<dyn FnOnce() + Send>>,
    retirement: Pin<Box<WaitForCancellationFutureOwned>>,
    retirement_seen: bool,
    farewell: Option<(Vec<u8>, usize)>,
    at_message_boundary: bool,
}

impl<S> TrafficProbe<S> {
    pub(crate) fn new(
        inner: S,
        session: Arc<SessionTraffic>,
        on_first_byte: impl FnOnce() + Send + 'static,
        retirement: CancellationToken,
        farewell: Vec<u8>,
    ) -> Self {
        Self {
            inner,
            session,
            on_first_byte: Some(Box::new(on_first_byte)),
            retirement: Box::pin(retirement.cancelled_owned()),
            retirement_seen: false,
            farewell: Some((farewell, 0)),
            at_message_boundary: true,
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for TrafficProbe<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if !this.retirement_seen && this.retirement.as_mut().poll(cx).is_ready() {
            this.retirement_seen = true;
            // A farewell written into the middle of a message would corrupt it: say it only
            // between messages, and otherwise just close.
            if !this.at_message_boundary {
                this.farewell = None;
            }
        }
        if this.retirement_seen {
            if let Some((bytes, written)) = this.farewell.as_mut() {
                while *written < bytes.len() {
                    match Pin::new(&mut this.inner).poll_write(cx, &bytes[*written..]) {
                        Poll::Ready(Ok(n)) if n > 0 => *written += n,
                        Poll::Ready(_) => {
                            this.farewell = None;
                            break;
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }
                if this.farewell.is_some() {
                    match Pin::new(&mut this.inner).poll_flush(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(_) => this.farewell = None,
                    }
                }
            }
            return Poll::Ready(Ok(()));
        }
        let before = buf.filled().len();
        let poll = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll {
            if buf.filled().len() > before {
                this.session.inbound(&buf.filled()[before..]);
                if let Some(callback) = this.on_first_byte.take() {
                    callback();
                }
            }
        }
        poll
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for TrafficProbe<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let poll = Pin::new(&mut this.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &poll {
            if *n > 0 {
                this.session.outbound(&buf[..*n]);
                this.at_message_boundary = buf[*n - 1] == b'\n';
            }
        }
        poll
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(framing: Framing) -> (Arc<Traffic>, Arc<SessionTraffic>) {
        let traffic = Arc::new(Traffic::new());
        (Arc::clone(&traffic), SessionTraffic::new(traffic, framing))
    }

    #[test]
    fn a_request_is_in_flight_until_its_answer_leaves() {
        let (traffic, session) = session(Framing::Lines);
        session.inbound(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/call\"}\n");
        assert_eq!(traffic.in_flight(), 1);
        // Control: a notification and a server request are not the client's requests.
        session.inbound(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n");
        session.outbound(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\n");
        assert_eq!(traffic.in_flight(), 1);
        session.outbound(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n");
        assert_eq!(traffic.in_flight(), 0);
    }

    #[test]
    fn messages_split_across_reads_are_counted_once() {
        let (traffic, session) = session(Framing::Lines);
        session.inbound(b"{\"jsonrpc\":\"2.0\",\"id\":\"a\",");
        assert_eq!(traffic.in_flight(), 0);
        session.inbound(b"\"method\":\"x\"}\n");
        assert_eq!(traffic.in_flight(), 1);
    }

    #[test]
    fn a_cancelled_request_and_a_dropped_session_give_their_requests_back() {
        let (traffic, first) = session(Framing::Lines);
        first.inbound(b"{\"id\":1,\"method\":\"x\"}\n");
        first.inbound(b"{\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1}}\n");
        assert_eq!(traffic.in_flight(), 0);
        let second = SessionTraffic::new(Arc::clone(&traffic), Framing::Lines);
        second.inbound(b"{\"id\":2,\"method\":\"x\"}\n{\"id\":3,\"method\":\"y\"}\n");
        assert_eq!(traffic.in_flight(), 2);
        drop(second);
        assert_eq!(traffic.in_flight(), 0);
    }

    #[test]
    fn content_length_framing_counts_lsp_requests_and_skips_notifications() {
        let (traffic, session) = session(Framing::ContentLength);
        let frame = |body: &str| format!("Content-Length: {}\r\n\r\n{body}", body.len());
        let request = frame("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"textDocument/hover\"}");
        let (a, b) = request.as_bytes().split_at(20);
        session.inbound(a);
        assert_eq!(traffic.in_flight(), 0);
        session.inbound(b);
        session
            .inbound(frame("{\"jsonrpc\":\"2.0\",\"method\":\"textDocument/didOpen\"}").as_bytes());
        assert_eq!(traffic.in_flight(), 1);
        session.inbound(frame("{\"method\":\"$/cancelRequest\",\"params\":{\"id\":1}}").as_bytes());
        assert_eq!(traffic.in_flight(), 0);
        session.inbound(request.as_bytes());
        session.outbound(frame("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":null}").as_bytes());
        assert_eq!(traffic.in_flight(), 0);
        assert_eq!(session.pending(), 0);
    }

    #[test]
    fn an_oversized_message_is_passed_over_without_losing_the_next_one() {
        let (traffic, session) = session(Framing::ContentLength);
        let big = MAX_TRACKED_MESSAGE + 10;
        session.inbound(format!("Content-Length: {big}\r\n\r\n").as_bytes());
        session.inbound(&vec![b'x'; big]);
        let body = "{\"id\":9,\"method\":\"m\"}";
        session.inbound(format!("Content-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
        assert_eq!(traffic.in_flight(), 1);
    }

    #[tokio::test]
    async fn a_retiring_session_is_told_why_between_messages_and_then_closed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (_traffic, session) = session(Framing::Lines);
        let retirement = CancellationToken::new();
        let (client, server) = tokio::io::duplex(4096);
        let mut probe =
            TrafficProbe::new(server, session, || {}, retirement.clone(), b"bye\n".to_vec());
        let mut client = client;
        probe.write_all(b"{\"id\":1,\"result\":{}}\n").await.unwrap();
        retirement.cancel();
        let mut buf = [0u8; 16];
        // EOF for the session's reader, after the farewell reached the client.
        assert_eq!(probe.read(&mut buf).await.unwrap(), 0);
        drop(probe);
        let mut said = String::new();
        client.read_to_string(&mut said).await.unwrap();
        assert_eq!(said, "{\"id\":1,\"result\":{}}\nbye\n");
    }

    #[tokio::test]
    async fn a_session_cut_in_the_middle_of_a_message_gets_no_farewell() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (_traffic, session) = session(Framing::Lines);
        let retirement = CancellationToken::new();
        let (mut client, server) = tokio::io::duplex(4096);
        let mut probe =
            TrafficProbe::new(server, session, || {}, retirement.clone(), b"bye\n".to_vec());
        probe.write_all(b"{\"id\":1,").await.unwrap();
        retirement.cancel();
        let mut buf = [0u8; 16];
        assert_eq!(probe.read(&mut buf).await.unwrap(), 0);
        drop(probe);
        let mut said = String::new();
        client.read_to_string(&mut said).await.unwrap();
        assert_eq!(said, "{\"id\":1,", "a farewell would have corrupted the message");
    }
}
