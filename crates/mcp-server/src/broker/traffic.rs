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

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use std::future::Future;

/// A message larger than this is streamed for its JSON-RPC head instead of buffered: its
/// request or answer still counts as traffic, while one client cannot grow the backend
/// without bound.
const MAX_TRACKED_MESSAGE: usize = 8 << 20;
const MAX_HEADER_BYTES: usize = 8192;
/// Bound on token bytes kept directly for a message head (keys, method, id); longer tokens
/// are folded into a digest so ids on both sides of the threshold still agree.
const MAX_HEAD_TOKEN: usize = 64 * 1024;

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

enum Scanned {
    Body(Vec<u8>),
    Heads(Vec<ParsedHead>),
}

#[derive(Default)]
struct ParsedHead {
    id: Option<String>,
    method: Option<String>,
    has_method: bool,
    cancel_id: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Capture {
    None,
    Id,
    Method,
    Params,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ObjectKind {
    Tracked,
    Params,
}

enum JsonFrame {
    Object { kind: ObjectKind, head: ParsedHead },
    Array { top_level: bool },
}

enum ParseState {
    Value,
    ValueOrArrayEnd,
    ObjectKeyOrEnd,
    Colon,
    AfterValue,
    String {
        is_key: bool,
        capture: Capture,
        token: Vec<u8>,
        escaped: bool,
        hasher: Option<Box<blake3::Hasher>>,
    },
    SkipString {
        is_key: bool,
        escaped: bool,
    },
    SkipContainer {
        depth: usize,
        in_string: bool,
        escaped: bool,
    },
    Number {
        capture: Capture,
        raw: Vec<u8>,
        overflow: bool,
    },
    SkipNumber,
    Literal {
        capture: Capture,
        raw: Vec<u8>,
        overflow: bool,
    },
    SkipLiteral,
    Done,
}

enum Scalar {
    String(Option<String>),
    Number(Option<String>),
    Literal(Option<String>),
}

impl Scalar {
    fn id_key(self) -> Option<String> {
        match self {
            Scalar::String(Some(text)) => serde_json::to_string(&text).ok(),
            Scalar::Number(Some(raw)) => {
                serde_json::from_str::<serde_json::Value>(&raw).ok().and_then(|value| match value {
                    serde_json::Value::Null => None,
                    other => Some(other.to_string()),
                })
            }
            Scalar::Literal(Some(raw)) if raw != "null" => Some(raw),
            _ => None,
        }
    }

    fn method(self) -> Option<String> {
        match self {
            Scalar::String(Some(method)) => Some(method),
            _ => None,
        }
    }

    fn is_null(&self) -> bool {
        matches!(self, Scalar::Literal(Some(raw)) if raw == "null")
    }
}

/// Incrementally extracts the JSON-RPC heads of a message too large to buffer, including
/// each object of a batch array, while holding at most the bounded tokens of keys and values.
struct HeadScanner {
    state: ParseState,
    frames: Vec<JsonFrame>,
    capture: Capture,
    heads: Vec<ParsedHead>,
}

impl HeadScanner {
    fn new() -> Self {
        Self {
            state: ParseState::Value,
            frames: Vec::new(),
            capture: Capture::None,
            heads: Vec::new(),
        }
    }

    fn finish(self) -> Vec<ParsedHead> {
        // A complete frame has already closed its root object; anything still open is malformed.
        self.heads
    }

    fn after_scalar(&mut self) {
        self.state = if self.frames.is_empty() { ParseState::Done } else { ParseState::AfterValue };
    }

    fn finish_scalar(&mut self, capture: Capture, scalar: Scalar) {
        if let Some(JsonFrame::Object { kind, head }) = self.frames.last_mut() {
            match capture {
                Capture::Id => head.id = scalar.id_key(),
                Capture::Method if *kind == ObjectKind::Tracked => {
                    if !scalar.is_null() {
                        head.has_method = true;
                        head.method = scalar.method();
                    }
                }
                Capture::Method | Capture::Params | Capture::None => {}
            }
        }
        self.after_scalar();
    }

    fn mark_container_method(&mut self, capture: Capture) {
        if capture == Capture::Method {
            if let Some(JsonFrame::Object { kind: ObjectKind::Tracked, head }) =
                self.frames.last_mut()
            {
                head.has_method = true;
            }
        }
    }

    fn begin_value(&mut self, b: u8, from_array: bool) {
        let capture = std::mem::replace(&mut self.capture, Capture::None);
        match b {
            b'{' => {
                self.mark_container_method(capture);
                let kind = if self.frames.is_empty()
                    || (from_array
                        && matches!(self.frames.last(), Some(JsonFrame::Array { top_level: true })))
                {
                    Some(ObjectKind::Tracked)
                } else if capture == Capture::Params
                    && matches!(
                        self.frames.last(),
                        Some(JsonFrame::Object { kind: ObjectKind::Tracked, .. })
                    )
                {
                    Some(ObjectKind::Params)
                } else {
                    None
                };
                if let Some(kind) = kind {
                    self.frames.push(JsonFrame::Object { kind, head: ParsedHead::default() });
                    self.state = ParseState::ObjectKeyOrEnd;
                } else {
                    self.state =
                        ParseState::SkipContainer { depth: 1, in_string: false, escaped: false };
                }
            }
            b'[' => {
                self.mark_container_method(capture);
                if self.frames.is_empty() {
                    self.frames.push(JsonFrame::Array { top_level: true });
                    self.state = ParseState::ValueOrArrayEnd;
                } else {
                    self.state =
                        ParseState::SkipContainer { depth: 1, in_string: false, escaped: false };
                }
            }
            b'"' => {
                if capture == Capture::None {
                    self.state = ParseState::SkipString { is_key: false, escaped: false };
                } else {
                    self.state = ParseState::String {
                        is_key: false,
                        capture,
                        token: vec![b'"'],
                        escaped: false,
                        hasher: None,
                    };
                }
            }
            b'-' | b'0'..=b'9' => {
                if capture == Capture::None {
                    self.state = ParseState::SkipNumber;
                } else {
                    self.state = ParseState::Number { capture, raw: vec![b], overflow: false };
                }
            }
            b't' | b'f' | b'n' => {
                if capture == Capture::None {
                    self.state = ParseState::SkipLiteral;
                } else {
                    self.state = ParseState::Literal { capture, raw: vec![b], overflow: false };
                }
            }
            _ => self.state = ParseState::Done,
        }
    }

    fn start_key(&mut self, tracked: bool) {
        self.state = if tracked {
            ParseState::String {
                is_key: true,
                capture: Capture::None,
                token: vec![b'"'],
                escaped: false,
                hasher: None,
            }
        } else {
            ParseState::SkipString { is_key: true, escaped: false }
        };
    }

    fn finish_key(&mut self, key: Option<String>) {
        self.capture = match self.frames.last() {
            Some(JsonFrame::Object { kind: ObjectKind::Tracked, .. }) => match key.as_deref() {
                Some("id") => Capture::Id,
                Some("method") => Capture::Method,
                Some("params") => Capture::Params,
                _ => Capture::None,
            },
            Some(JsonFrame::Object { kind: ObjectKind::Params, .. }) => match key.as_deref() {
                Some("requestId") | Some("id") => Capture::Id,
                _ => Capture::None,
            },
            _ => Capture::None,
        };
        self.state = ParseState::Colon;
    }

    fn close_container(&mut self) {
        match self.frames.pop() {
            Some(JsonFrame::Object { kind: ObjectKind::Tracked, head }) => {
                if head.id.is_some() || head.has_method {
                    self.heads.push(head);
                }
            }
            Some(JsonFrame::Object { kind: ObjectKind::Params, head }) => {
                if let Some(JsonFrame::Object { kind: ObjectKind::Tracked, head: parent }) =
                    self.frames.last_mut()
                {
                    parent.cancel_id = head.id;
                }
            }
            _ => {}
        }
        self.capture = Capture::None;
        if self.frames.is_empty() {
            self.state = ParseState::Done;
        } else {
            self.state = ParseState::AfterValue;
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        let mut i = 0;
        while i < bytes.len() {
            let state = std::mem::replace(&mut self.state, ParseState::Done);
            let b = bytes[i];
            match state {
                ParseState::Done => break,
                ParseState::Value => {
                    i += 1;
                    if b.is_ascii_whitespace() {
                        self.state = ParseState::Value;
                    } else {
                        self.begin_value(b, false);
                    }
                }
                ParseState::ValueOrArrayEnd => {
                    i += 1;
                    if b.is_ascii_whitespace() {
                        self.state = ParseState::ValueOrArrayEnd;
                    } else if b == b']' {
                        if matches!(self.frames.last(), Some(JsonFrame::Array { .. })) {
                            self.close_container();
                        } else {
                            self.state = ParseState::Done;
                        }
                    } else {
                        self.begin_value(b, true);
                    }
                }
                ParseState::ObjectKeyOrEnd => {
                    i += 1;
                    if b.is_ascii_whitespace() {
                        self.state = ParseState::ObjectKeyOrEnd;
                    } else if b == b'}' {
                        if matches!(self.frames.last(), Some(JsonFrame::Object { .. })) {
                            self.close_container();
                        } else {
                            self.state = ParseState::Done;
                        }
                    } else if b == b'"' {
                        let decode = matches!(
                            self.frames.last(),
                            Some(JsonFrame::Object {
                                kind: ObjectKind::Tracked | ObjectKind::Params,
                                ..
                            })
                        );
                        self.start_key(decode);
                    } else {
                        self.state = ParseState::Done;
                    }
                }
                ParseState::Colon => {
                    i += 1;
                    if b.is_ascii_whitespace() {
                        self.state = ParseState::Colon;
                    } else if b == b':' {
                        self.state = ParseState::Value;
                    } else {
                        self.state = ParseState::Done;
                    }
                }
                ParseState::AfterValue => {
                    i += 1;
                    if b.is_ascii_whitespace() {
                        self.state = ParseState::AfterValue;
                    } else if b == b',' {
                        self.state = match self.frames.last() {
                            Some(JsonFrame::Object { .. }) => ParseState::ObjectKeyOrEnd,
                            Some(JsonFrame::Array { .. }) => ParseState::ValueOrArrayEnd,
                            None => ParseState::Done,
                        };
                    } else if matches!(
                        (b, self.frames.last()),
                        (b'}', Some(JsonFrame::Object { .. }))
                            | (b']', Some(JsonFrame::Array { .. }))
                    ) {
                        self.close_container();
                    } else {
                        self.state = ParseState::Done;
                    }
                }
                ParseState::String { is_key, capture, mut token, mut escaped, mut hasher } => {
                    i += 1;
                    if let Some(hasher) = hasher.as_mut() {
                        hasher.update(&[b]);
                    } else if token.len() < MAX_HEAD_TOKEN + 2 {
                        token.push(b);
                    } else {
                        let mut long = blake3::Hasher::new();
                        long.update(&token);
                        long.update(&[b]);
                        token.clear();
                        hasher = Some(Box::new(long));
                    }
                    let mut closed = false;
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        closed = true;
                    }
                    if !closed {
                        self.state = ParseState::String { is_key, capture, token, escaped, hasher };
                    } else {
                        let decoded = if let Some(hasher) = hasher {
                            Some(format!("long:{}", hasher.finalize().to_hex()))
                        } else {
                            serde_json::from_slice::<String>(&token).ok()
                        };
                        if is_key {
                            self.finish_key(decoded);
                        } else {
                            self.finish_scalar(capture, Scalar::String(decoded));
                        }
                    }
                }
                ParseState::SkipContainer { mut depth, mut in_string, mut escaped } => {
                    i += 1;
                    if in_string {
                        if escaped {
                            escaped = false;
                        } else if b == b'\\' {
                            escaped = true;
                        } else if b == b'"' {
                            in_string = false;
                        }
                        self.state = ParseState::SkipContainer { depth, in_string, escaped };
                    } else {
                        match b {
                            b'"' => {
                                in_string = true;
                                self.state =
                                    ParseState::SkipContainer { depth, in_string, escaped };
                            }
                            b'{' | b'[' => {
                                depth += 1;
                                self.state =
                                    ParseState::SkipContainer { depth, in_string, escaped };
                            }
                            b'}' | b']' => {
                                depth -= 1;
                                if depth == 0 {
                                    self.after_scalar();
                                } else {
                                    self.state =
                                        ParseState::SkipContainer { depth, in_string, escaped };
                                }
                            }
                            _ => {
                                self.state =
                                    ParseState::SkipContainer { depth, in_string, escaped };
                            }
                        }
                    }
                }
                ParseState::SkipString { is_key, mut escaped } => {
                    i += 1;
                    let mut closed = false;
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        closed = true;
                    }
                    if !closed {
                        self.state = ParseState::SkipString { is_key, escaped };
                    } else if is_key {
                        self.finish_key(None);
                    } else {
                        self.after_scalar();
                    }
                }
                ParseState::Number { capture, mut raw, mut overflow } => {
                    if b.is_ascii_whitespace() || matches!(b, b',' | b'}' | b']') {
                        let value = if overflow {
                            Scalar::Number(None)
                        } else {
                            Scalar::Number(String::from_utf8(raw).ok())
                        };
                        self.finish_scalar(capture, value);
                        continue;
                    }
                    i += 1;
                    if !overflow {
                        if raw.len() < MAX_HEAD_TOKEN && b.is_ascii_graphic() {
                            raw.push(b);
                        } else {
                            overflow = true;
                            raw.clear();
                        }
                    }
                    self.state = ParseState::Number { capture, raw, overflow };
                }
                ParseState::SkipNumber => {
                    if b.is_ascii_whitespace() || matches!(b, b',' | b'}' | b']') {
                        self.after_scalar();
                        continue;
                    }
                    i += 1;
                    self.state = ParseState::SkipNumber;
                }
                ParseState::Literal { capture, mut raw, mut overflow } => {
                    if b.is_ascii_whitespace() || matches!(b, b',' | b'}' | b']') {
                        let value = if overflow {
                            Scalar::Literal(None)
                        } else {
                            Scalar::Literal(String::from_utf8(raw).ok())
                        };
                        self.finish_scalar(capture, value);
                        continue;
                    }
                    i += 1;
                    if !overflow {
                        if raw.len() < 5 && b.is_ascii_alphabetic() {
                            raw.push(b);
                        } else {
                            overflow = true;
                            raw.clear();
                        }
                    }
                    self.state = ParseState::Literal { capture, raw, overflow };
                }
                ParseState::SkipLiteral => {
                    if b.is_ascii_whitespace() || matches!(b, b',' | b'}' | b']') {
                        self.after_scalar();
                        continue;
                    }
                    i += 1;
                    self.state = ParseState::SkipLiteral;
                }
            }
        }
    }
}

struct OpenBody {
    remaining: usize,
    content: BodyContent,
}

enum BodyContent {
    Buffer(Vec<u8>),
    Scan(Box<HeadScanner>),
}

struct Scanner {
    framing: Framing,
    buf: Vec<u8>,
    oversized_line: Option<HeadScanner>,
    content_body: Option<OpenBody>,
}

impl Scanner {
    fn new(framing: Framing) -> Self {
        Self { framing, buf: Vec::new(), oversized_line: None, content_body: None }
    }

    fn feed(&mut self, mut bytes: &[u8]) -> Vec<Scanned> {
        let mut out = Vec::new();
        match self.framing {
            Framing::Lines => {
                while let Some(at) = bytes.iter().position(|b| *b == b'\n') {
                    let (head, rest) = bytes.split_at(at);
                    bytes = &rest[1..];
                    if let Some(mut scanner) = self.oversized_line.take() {
                        scanner.feed(head);
                        let heads = scanner.finish();
                        if !heads.is_empty() {
                            out.push(Scanned::Heads(heads));
                        }
                    } else if self.buf.len() + head.len() > MAX_TRACKED_MESSAGE {
                        let mut scanner = HeadScanner::new();
                        scanner.feed(&self.buf);
                        self.buf.clear();
                        scanner.feed(head);
                        let heads = scanner.finish();
                        if !heads.is_empty() {
                            out.push(Scanned::Heads(heads));
                        }
                    } else {
                        self.buf.extend_from_slice(head);
                        let line = std::mem::take(&mut self.buf);
                        if !line.iter().all(u8::is_ascii_whitespace) {
                            out.push(Scanned::Body(line));
                        }
                    }
                }
                if !bytes.is_empty() {
                    if let Some(mut scanner) = self.oversized_line.take() {
                        scanner.feed(bytes);
                        self.oversized_line = Some(scanner);
                    } else if self.buf.len() + bytes.len() > MAX_TRACKED_MESSAGE {
                        let mut scanner = HeadScanner::new();
                        scanner.feed(&self.buf);
                        self.buf.clear();
                        scanner.feed(bytes);
                        self.oversized_line = Some(scanner);
                    } else {
                        self.buf.extend_from_slice(bytes);
                    }
                }
            }
            Framing::ContentLength => loop {
                if let Some(mut open) = self.content_body.take() {
                    let take = open.remaining.min(bytes.len());
                    let chunk = &bytes[..take];
                    bytes = &bytes[take..];
                    open.remaining -= take;
                    match &mut open.content {
                        BodyContent::Buffer(buf) => buf.extend_from_slice(chunk),
                        BodyContent::Scan(scanner) => scanner.feed(chunk),
                    }
                    if open.remaining == 0 {
                        match open.content {
                            BodyContent::Buffer(body) => {
                                if !body.is_empty() {
                                    out.push(Scanned::Body(body));
                                }
                            }
                            BodyContent::Scan(scanner) => {
                                let heads = scanner.finish();
                                if !heads.is_empty() {
                                    out.push(Scanned::Heads(heads));
                                }
                            }
                        }
                    } else {
                        self.content_body = Some(open);
                    }
                    if bytes.is_empty() {
                        break;
                    }
                    if self.content_body.is_some() {
                        break;
                    }
                    continue;
                }
                if bytes.is_empty() {
                    break;
                }
                self.buf.extend_from_slice(bytes);
                loop {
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
                    self.buf.drain(..end + 4);
                    let Some(length) = length else { continue };
                    if length > MAX_TRACKED_MESSAGE {
                        let mut scanner = HeadScanner::new();
                        let take = length.min(self.buf.len());
                        scanner.feed(&self.buf[..take]);
                        self.buf.drain(..take);
                        let remaining = length - take;
                        if remaining == 0 {
                            let heads = scanner.finish();
                            if !heads.is_empty() {
                                out.push(Scanned::Heads(heads));
                            }
                            continue;
                        }
                        self.content_body = Some(OpenBody {
                            remaining,
                            content: BodyContent::Scan(Box::new(scanner)),
                        });
                        break;
                    }
                    if self.buf.len() >= length {
                        let body: Vec<u8> = self.buf.drain(..length).collect();
                        if !body.is_empty() {
                            out.push(Scanned::Body(body));
                        }
                        continue;
                    }
                    let buffered = std::mem::take(&mut self.buf);
                    let take = buffered.len();
                    self.content_body = Some(OpenBody {
                        remaining: length - take,
                        content: BodyContent::Buffer(buffered),
                    });
                    break;
                }
                break;
            },
        }
        out
    }
}

fn heads_of(scanned: Scanned) -> Vec<ParsedHead> {
    match scanned {
        Scanned::Heads(heads) => heads,
        Scanned::Body(body) => {
            let mut scanner = HeadScanner::new();
            scanner.feed(&body);
            scanner.finish()
        }
    }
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
        for scanned in state.inbound.feed(bytes) {
            for head in heads_of(scanned) {
                let Some(method) = head.method.as_deref() else { continue };
                if method == "notifications/cancelled" || method == "$/cancelRequest" {
                    self.retire(&mut state, head.cancel_id);
                } else if let Some(id) = head.id {
                    if state.pending.insert(id) {
                        self.traffic.in_flight.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        }
    }

    pub(crate) fn outbound(&self, bytes: &[u8]) {
        self.traffic.touch();
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        for scanned in state.outbound.feed(bytes) {
            for head in heads_of(scanned) {
                if !head.has_method {
                    self.retire(&mut state, head.id);
                }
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

    #[test]
    fn an_oversized_request_and_answer_are_still_counted() {
        let (traffic, session) = session(Framing::ContentLength);
        let frame = |body: &str| format!("Content-Length: {}\r\n\r\n{body}", body.len());
        let mut request = String::from(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"pad\":\"",
        );
        request.push_str(&"x".repeat(MAX_TRACKED_MESSAGE + 10));
        request.push_str("\"}}");
        for chunk in frame(&request).as_bytes().chunks(64 * 1024) {
            session.inbound(chunk);
        }
        assert_eq!(traffic.in_flight(), 1);
        let mut response = String::from("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":[\"");
        response.push_str(&"x".repeat(MAX_TRACKED_MESSAGE + 10));
        response.push_str("\"]}");
        for chunk in frame(&response).as_bytes().chunks(64 * 1024) {
            session.outbound(chunk);
        }
        assert_eq!(traffic.in_flight(), 0);
        assert_eq!(session.pending(), 0);
    }

    #[test]
    fn an_oversized_mcp_line_is_counted_until_its_answer() {
        let (traffic, session) = session(Framing::Lines);
        let mut line = Vec::new();
        line.extend_from_slice(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"pad\":\"",
        );
        line.extend(std::iter::repeat_n(b'x', MAX_TRACKED_MESSAGE + 10));
        line.extend_from_slice(b"\"}}\n");
        for chunk in line.chunks(64 * 1024) {
            session.inbound(chunk);
        }
        assert_eq!(traffic.in_flight(), 1);
        session.outbound(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n");
        assert_eq!(traffic.in_flight(), 0);
    }

    #[test]
    fn an_oversized_cancel_notification_retires_its_request() {
        let (traffic, session) = session(Framing::Lines);
        session.inbound(b"{\"id\":1,\"method\":\"tools/call\"}\n");
        assert_eq!(traffic.in_flight(), 1);
        let cancel = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": 1, "reason": "x".repeat(MAX_TRACKED_MESSAGE)}
        });
        session.inbound(format!("{cancel}\n").as_bytes());
        assert_eq!(traffic.in_flight(), 0);
    }

    #[test]
    fn a_long_request_id_is_matched_across_the_streaming_threshold() {
        let (traffic, session) = session(Framing::Lines);
        let id = "a".repeat(MAX_HEAD_TOKEN + 1);
        session.inbound(
            format!("{}\n", serde_json::json!({"id": id, "method": "tools/call"})).as_bytes(),
        );
        assert_eq!(traffic.in_flight(), 1);
        let response = serde_json::json!({
            "id": id,
            "result": "x".repeat(MAX_TRACKED_MESSAGE)
        });
        session.outbound(format!("{response}\n").as_bytes());
        assert_eq!(traffic.in_flight(), 0);
    }

    #[test]
    fn a_deeply_nested_response_retires_its_request() {
        let (traffic, session) = session(Framing::ContentLength);
        let frame = |body: String| format!("Content-Length: {}\r\n\r\n{body}", body.len());
        session.inbound(
            frame(r#"{"jsonrpc":"2.0","id":1,"method":"textDocument/selectionRange"}"#.into())
                .as_bytes(),
        );
        let mut item = String::from("null");
        for _ in 0..130 {
            item = format!(
                r#"{{"range":{{"start":{{"line":0,"character":0}},"end":{{"line":0,"character":1}}}},"parent":{item}}}"#
            );
        }
        session
            .outbound(frame(format!(r#"{{"jsonrpc":"2.0","id":1,"result":[{item}]}}"#)).as_bytes());
        assert_eq!(traffic.in_flight(), 0);
    }

    #[test]
    fn a_batch_request_and_its_answers_are_counted() {
        let (traffic, session) = session(Framing::Lines);
        session.inbound(
            b"[{\"id\":1,\"method\":\"a\"},{\"id\":2,\"method\":\"b\"},{\"method\":\"notifications/ping\"}]\n",
        );
        assert_eq!(traffic.in_flight(), 2);
        session.outbound(b"[{\"id\":1,\"result\":{}},{\"id\":2,\"result\":{}}]\n");
        assert_eq!(traffic.in_flight(), 0);
        assert_eq!(session.pending(), 0);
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
