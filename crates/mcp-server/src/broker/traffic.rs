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

use std::collections::HashMap;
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
    gate: Mutex<()>,
    accepting: std::sync::atomic::AtomicBool,
}

impl Traffic {
    pub(crate) fn new() -> Self {
        Self {
            base: Instant::now(),
            last_ms: AtomicU64::new(0),
            in_flight: AtomicU64::new(0),
            gate: Mutex::new(()),
            accepting: std::sync::atomic::AtomicBool::new(true),
        }
    }

    pub(crate) fn gate(&self) -> std::sync::MutexGuard<'_, ()> {
        self.gate.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn close_accepting(&self) {
        self.accepting.store(false, Ordering::SeqCst);
    }

    pub(crate) fn is_accepting(&self) -> bool {
        self.accepting.load(Ordering::SeqCst)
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

#[derive(Clone, Copy, PartialEq, Eq)]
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
    String { is_key: bool, capture: Capture, decoder: Box<StringDecoder> },
    SkipString { is_key: bool, escaped: bool },
    SkipContainer { depth: usize, in_string: bool, escaped: bool },
    Number { capture: Capture, raw: Vec<u8>, overflow: bool },
    SkipNumber,
    Literal { capture: Capture, raw: Vec<u8>, overflow: bool },
    SkipLiteral,
    Done,
}

#[derive(Clone, Copy)]
enum Escape {
    None,
    AfterBackslash,
    Unicode { high: Option<u16>, code: u16, digits: u8 },
    ExpectLowBackslash(u16),
    ExpectLowU(u16),
}

/// Decodes one JSON string value incrementally. Up to `MAX_HEAD_TOKEN` decoded bytes are
/// kept as the string itself; a longer value is replaced by a digest of its decoded bytes,
/// so equal ids have equal keys whichever representation they arrived in.
enum DecodedString {
    Text(String),
    Hashed(String),
}

struct StringDecoder {
    decoded: Vec<u8>,
    hasher: Option<Box<blake3::Hasher>>,
    escape: Escape,
    invalid: bool,
}

impl StringDecoder {
    fn new() -> Self {
        Self { decoded: Vec::new(), hasher: None, escape: Escape::None, invalid: false }
    }

    fn emit_byte(&mut self, b: u8) {
        if self.invalid {
            return;
        }
        if let Some(hasher) = self.hasher.as_mut() {
            hasher.update(&[b]);
        } else if self.decoded.len() < MAX_HEAD_TOKEN {
            self.decoded.push(b);
        } else {
            let mut hasher = blake3::Hasher::new();
            hasher.update(&self.decoded);
            hasher.update(&[b]);
            self.decoded.clear();
            self.hasher = Some(Box::new(hasher));
        }
    }

    fn emit_char(&mut self, code: u32) {
        let Some(ch) = char::from_u32(code) else {
            self.invalid = true;
            return;
        };
        let mut buf = [0u8; 4];
        for byte in ch.encode_utf8(&mut buf).bytes() {
            self.emit_byte(byte);
        }
    }

    /// Feeds one raw byte inside a string; returns `true` when the closing quote arrived.
    fn feed(&mut self, b: u8) -> bool {
        match self.escape {
            Escape::None => {
                if b == b'\\' {
                    self.escape = Escape::AfterBackslash;
                } else if b == b'"' {
                    return true;
                } else {
                    self.emit_byte(b);
                }
            }
            Escape::AfterBackslash => {
                self.escape = Escape::None;
                match b {
                    b'"' => self.emit_byte(b'"'),
                    b'\\' => self.emit_byte(b'\\'),
                    b'/' => self.emit_byte(b'/'),
                    b'b' => self.emit_byte(0x08),
                    b'f' => self.emit_byte(0x0c),
                    b'n' => self.emit_byte(b'\n'),
                    b'r' => self.emit_byte(b'\r'),
                    b't' => self.emit_byte(b'\t'),
                    b'u' => self.escape = Escape::Unicode { high: None, code: 0, digits: 0 },
                    _ => self.invalid = true,
                }
            }
            Escape::Unicode { high, mut code, mut digits } => {
                let Some(value) = (b as char).to_digit(16) else {
                    self.invalid = true;
                    self.escape = Escape::None;
                    return false;
                };
                code = (code << 4) | value as u16;
                digits += 1;
                if digits < 4 {
                    self.escape = Escape::Unicode { high, code, digits };
                    return false;
                }
                self.escape = Escape::None;
                match high {
                    None if (0xD800..=0xDBFF).contains(&code) => {
                        self.escape = Escape::ExpectLowBackslash(code);
                    }
                    None if (0xDC00..=0xDFFF).contains(&code) => self.invalid = true,
                    None => self.emit_char(u32::from(code)),
                    Some(high) => {
                        if (0xDC00..=0xDFFF).contains(&code) {
                            let combined = 0x10000
                                + (u32::from(high - 0xD800) << 10)
                                + u32::from(code - 0xDC00);
                            self.emit_char(combined);
                        } else {
                            self.invalid = true;
                        }
                    }
                }
            }
            Escape::ExpectLowBackslash(high) => {
                if b == b'\\' {
                    self.escape = Escape::ExpectLowU(high);
                } else {
                    self.invalid = true;
                    self.escape = Escape::None;
                }
            }
            Escape::ExpectLowU(high) => {
                if b == b'u' {
                    self.escape = Escape::Unicode { high: Some(high), code: 0, digits: 0 };
                } else {
                    self.invalid = true;
                    self.escape = Escape::None;
                }
            }
        }
        false
    }

    fn finish(self) -> Option<DecodedString> {
        if self.invalid {
            return None;
        }
        if let Some(hasher) = self.hasher {
            return Some(DecodedString::Hashed(hasher.finalize().to_hex().to_string()));
        }
        String::from_utf8(self.decoded).ok().map(DecodedString::Text)
    }
}

enum Scalar {
    String(Option<String>),
    Hashed(String),
    Number(Option<String>),
    Literal(Option<String>),
}

fn normalized_number_id(raw: &str) -> Option<String> {
    match serde_json::from_str::<serde_json::Value>(raw).ok()? {
        serde_json::Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                return Some(value.to_string());
            }
            if let Some(value) = number.as_u64() {
                return Some(value.to_string());
            }
            let value = number.as_f64()?;
            if value.fract() == 0.0 && value >= i64::MIN as f64 && value <= i64::MAX as f64 {
                Some((value as i64).to_string())
            } else {
                Some(serde_json::Value::Number(number).to_string())
            }
        }
        serde_json::Value::Null => None,
        other => Some(other.to_string()),
    }
}

impl Scalar {
    fn id_key(self) -> Option<String> {
        match self {
            Scalar::String(Some(text)) => serde_json::to_string(&text).ok(),
            Scalar::Hashed(digest) => Some(format!("\0{digest}")),
            Scalar::Number(Some(raw)) => normalized_number_id(&raw),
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
    framing: Framing,
}

impl HeadScanner {
    fn new(framing: Framing) -> Self {
        Self {
            state: ParseState::Value,
            frames: Vec::new(),
            capture: Capture::None,
            heads: Vec::new(),
            framing,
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
                Capture::Id => {
                    let id = match scalar {
                        Scalar::Number(Some(raw)) if self.framing == Framing::ContentLength => {
                            raw.parse::<i64>().ok().map(|value| value.to_string())
                        }
                        other => other.id_key(),
                    };
                    head.id = id;
                }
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
                    if self.framing == Framing::Lines {
                        self.state = ParseState::Done;
                        return;
                    }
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
                        decoder: Box::new(StringDecoder::new()),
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
                decoder: Box::new(StringDecoder::new()),
            }
        } else {
            ParseState::SkipString { is_key: true, escaped: false }
        };
    }

    fn finish_key(&mut self, key: Option<DecodedString>) {
        let key = match key {
            Some(DecodedString::Text(text)) => Some(text),
            Some(DecodedString::Hashed(_)) | None => None,
        };
        self.capture = match self.frames.last() {
            Some(JsonFrame::Object { kind: ObjectKind::Tracked, .. }) => match key.as_deref() {
                Some("id") => Capture::Id,
                Some("method") => Capture::Method,
                Some("params") => Capture::Params,
                _ => Capture::None,
            },
            Some(JsonFrame::Object { kind: ObjectKind::Params, .. }) => {
                let cancel_field = match self.framing {
                    Framing::Lines => "requestId",
                    Framing::ContentLength => "id",
                };
                match key.as_deref() {
                    Some(field) if field == cancel_field => Capture::Id,
                    _ => Capture::None,
                }
            }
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
                ParseState::String { is_key, capture, mut decoder } => {
                    i += 1;
                    let closed = decoder.feed(b);
                    if !closed {
                        self.state = ParseState::String { is_key, capture, decoder };
                    } else {
                        let decoded = decoder.finish();
                        if is_key {
                            self.finish_key(decoded);
                        } else {
                            let scalar = match decoded {
                                Some(DecodedString::Text(text)) => Scalar::String(Some(text)),
                                Some(DecodedString::Hashed(digest)) => Scalar::Hashed(digest),
                                None => Scalar::String(None),
                            };
                            self.finish_scalar(capture, scalar);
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
    stream_oversized: bool,
    /// Raw bytes of the current line, including its newline when complete.
    line_len: usize,
    /// First bytes of the line, kept until a UTF-8 BOM can be ruled out or stripped.
    line_start: Vec<u8>,
    line_prefix_done: bool,
    discarding_line: bool,
    line_limit: Option<usize>,
    oversized_line: Option<HeadScanner>,
    content_body: Option<OpenBody>,
}

impl Scanner {
    fn new(framing: Framing) -> Self {
        Self::with_line_limit(framing, None)
    }

    fn with_line_limit(framing: Framing, line_limit: Option<usize>) -> Self {
        Self {
            framing,
            buf: Vec::new(),
            stream_oversized: true,
            line_len: 0,
            line_start: Vec::new(),
            line_prefix_done: false,
            discarding_line: false,
            line_limit,
            oversized_line: None,
            content_body: None,
        }
    }

    fn buffer_over_messages(mut self) -> Self {
        self.stream_oversized = false;
        self
    }

    fn reset_line(&mut self) {
        self.buf.clear();
        self.line_len = 0;
        self.line_start.clear();
        self.line_prefix_done = false;
        self.discarding_line = false;
        self.oversized_line = None;
    }

    fn feed_line_body(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if let Some(scanner) = self.oversized_line.as_mut() {
            scanner.feed(bytes);
        } else if self.stream_oversized && self.buf.len() + bytes.len() > MAX_TRACKED_MESSAGE {
            let mut scanner = HeadScanner::new(self.framing);
            scanner.feed(&self.buf);
            self.buf.clear();
            scanner.feed(bytes);
            self.oversized_line = Some(scanner);
        } else {
            self.buf.extend_from_slice(bytes);
        }
    }

    fn feed_line_part(&mut self, part: &[u8], complete: bool, out: &mut Vec<Scanned>) {
        self.line_len = self.line_len.saturating_add(part.len() + usize::from(complete));
        if self.discarding_line {
            if complete {
                self.reset_line();
            }
            return;
        }
        if self.line_limit.is_some_and(|limit| self.line_len > limit) {
            self.buf.clear();
            self.line_start.clear();
            self.oversized_line = None;
            if complete {
                self.reset_line();
            } else {
                self.discarding_line = true;
            }
            return;
        }
        if !self.line_prefix_done {
            let take = (3 - self.line_start.len()).min(part.len());
            self.line_start.extend_from_slice(&part[..take]);
            let rest = &part[take..];
            if self.line_start.len() < 3 && !complete {
                return;
            }
            self.line_prefix_done = true;
            let is_bom = self.line_start == [0xEF, 0xBB, 0xBF];
            let start = if is_bom { Vec::new() } else { std::mem::take(&mut self.line_start) };
            if is_bom {
                self.line_start.clear();
            }
            self.feed_line_body(&start);
            self.feed_line_body(rest);
        } else {
            self.feed_line_body(part);
        }
        if complete {
            if let Some(scanner) = self.oversized_line.take() {
                let heads = scanner.finish();
                if !heads.is_empty() {
                    out.push(Scanned::Heads(heads));
                }
            } else {
                let line = std::mem::take(&mut self.buf);
                if !line.iter().all(u8::is_ascii_whitespace) {
                    out.push(Scanned::Body(line));
                }
            }
            self.reset_line();
        }
    }

    fn feed(&mut self, mut bytes: &[u8]) -> Vec<Scanned> {
        let mut out = Vec::new();
        match self.framing {
            Framing::Lines => {
                while let Some(at) = bytes.iter().position(|b| *b == b'\n') {
                    let (head, rest) = bytes.split_at(at);
                    bytes = &rest[1..];
                    self.feed_line_part(head, true, &mut out);
                }
                if !bytes.is_empty() {
                    self.feed_line_part(bytes, false, &mut out);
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
                        let mut scanner = HeadScanner::new(self.framing);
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

fn heads_of(scanned: Scanned, framing: Framing) -> Vec<ParsedHead> {
    match scanned {
        Scanned::Heads(heads) => heads,
        Scanned::Body(body) => {
            let mut scanner = HeadScanner::new(framing);
            scanner.feed(&body);
            scanner.finish()
        }
    }
}

fn key_for_string(value: &str) -> String {
    if value.len() <= MAX_HEAD_TOKEN {
        serde_json::to_string(value).unwrap_or_default()
    } else {
        format!("\0{}", blake3::hash(value.as_bytes()).to_hex())
    }
}

fn key_for_request_id(id: &rmcp::model::RequestId) -> String {
    match id {
        rmcp::model::NumberOrString::Number(number) => number.to_string(),
        rmcp::model::NumberOrString::String(text) => key_for_string(text),
    }
}

struct SessionState {
    inbound: Scanner,
    outbound: Scanner,
    pending: HashMap<String, u64>,
}

/// One session's side of the accounting. Dropping it (the session is over) gives back
/// whatever the client never got an answer to.
pub(crate) struct SessionTraffic {
    traffic: Arc<Traffic>,
    framing: Framing,
    state: Mutex<SessionState>,
}

impl SessionTraffic {
    pub(crate) fn new(traffic: Arc<Traffic>, framing: Framing) -> Arc<Self> {
        let inbound_limit = match framing {
            Framing::Lines => Some(rmcp::transport::async_rw::DEFAULT_MAX_LINE_LENGTH),
            Framing::ContentLength => None,
        };
        Arc::new(Self {
            traffic,
            framing,
            state: Mutex::new(SessionState {
                inbound: {
                    let scanner = Scanner::with_line_limit(framing, inbound_limit);
                    if framing == Framing::Lines {
                        scanner.buffer_over_messages()
                    } else {
                        scanner
                    }
                },
                outbound: Scanner::new(framing),
                pending: HashMap::new(),
            }),
        })
    }

    pub(crate) fn touch(&self) {
        self.traffic.touch();
    }

    pub(crate) fn inbound(&self, bytes: &[u8]) -> bool {
        let _gate = self.traffic.gate();
        if !self.traffic.is_accepting() {
            return false;
        }
        self.inbound_locked(bytes);
        true
    }

    fn inbound_locked(&self, bytes: &[u8]) {
        if !self.traffic.is_accepting() {
            return;
        }
        self.traffic.touch();
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        for scanned in state.inbound.feed(bytes) {
            if self.framing == Framing::Lines {
                let Scanned::Body(body) = scanned else { continue };
                let Ok(message) = serde_json::from_slice::<
                    rmcp::service::RxJsonRpcMessage<rmcp::RoleServer>,
                >(&body) else {
                    continue;
                };
                match message {
                    rmcp::model::JsonRpcMessage::Request(request) => {
                        let id = key_for_request_id(&request.id);
                        if let std::collections::hash_map::Entry::Vacant(entry) =
                            state.pending.entry(id)
                        {
                            entry.insert(1);
                            self.traffic.in_flight.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    rmcp::model::JsonRpcMessage::Notification(notification) => {
                        if let rmcp::model::ClientNotification::CancelledNotification(cancelled) =
                            notification.notification
                        {
                            if let Some(id) = cancelled.params.request_id {
                                self.retire(&mut state, Some(key_for_request_id(&id)));
                            }
                        }
                    }
                    _ => {}
                }
                continue;
            }
            if let Scanned::Body(body) = &scanned {
                if serde_json::from_slice::<serde_json::Value>(body).is_err() {
                    continue;
                }
            }
            for head in heads_of(scanned, self.framing) {
                if head.method.as_deref() == Some("$/cancelRequest") && head.id.is_none() {
                    self.retire(&mut state, head.cancel_id);
                } else if let Some(id) = head.id {
                    if head.has_method || head.method.is_some() {
                        *state.pending.entry(id).or_insert(0) += 1;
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
            for head in heads_of(scanned, self.framing) {
                if !head.has_method {
                    self.retire(&mut state, head.id);
                }
            }
        }
    }

    pub(crate) fn clear_pending(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let left = state.pending.drain().map(|(_, count)| count).sum::<u64>();
        if left > 0 {
            self.traffic.in_flight.fetch_sub(left, Ordering::SeqCst);
        }
    }

    fn retire(&self, state: &mut SessionState, id: Option<String>) {
        let Some(id) = id else { return };
        let mut remove = false;
        if let Some(count) = state.pending.get_mut(&id) {
            *count -= 1;
            remove = *count == 0;
            self.traffic.in_flight.fetch_sub(1, Ordering::SeqCst);
        }
        if remove {
            state.pending.remove(&id);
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
        let left = state.pending.values().sum::<u64>();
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
    retirement: CancellationToken,
    retirement_wait: Pin<Box<WaitForCancellationFutureOwned>>,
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
            retirement_wait: Box::pin(retirement.clone().cancelled_owned()),
            retirement,
            retirement_seen: false,
            farewell: Some((farewell, 0)),
            at_message_boundary: true,
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> crate::broker::daemon::BrokerIo
    for TrafficProbe<S>
{
    fn touch(&self) {
        self.session.touch();
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> TrafficProbe<S> {
    fn send_farewell(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if let Some((bytes, written)) = self.farewell.as_mut() {
            while *written < bytes.len() {
                match Pin::new(&mut self.inner).poll_write(cx, &bytes[*written..]) {
                    Poll::Ready(Ok(n)) if n > 0 => *written += n,
                    Poll::Ready(_) => {
                        self.farewell = None;
                        return Poll::Ready(());
                    }
                    Poll::Pending => return Poll::Pending,
                }
            }
            match Pin::new(&mut self.inner).poll_flush(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(_) => self.farewell = None,
            }
        }
        Poll::Ready(())
    }

    fn observe_retirement_read(&mut self, cx: &mut Context<'_>) {
        if !self.retirement_seen && self.retirement_wait.as_mut().poll(cx).is_ready() {
            self.finish_retirement();
        }
    }

    fn observe_retirement_write(&mut self) {
        if !self.retirement_seen && self.retirement.is_cancelled() {
            self.finish_retirement();
        }
    }

    fn finish_retirement(&mut self) {
        self.retirement_seen = true;
        // A farewell written into the middle of a message would corrupt it: say it only
        // between messages, and otherwise just close.
        if !self.at_message_boundary {
            self.farewell = None;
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
        let gate_traffic = Arc::clone(&this.session.traffic);
        let _gate = gate_traffic.gate();
        if !gate_traffic.is_accepting() {
            this.observe_retirement_read(cx);
            if !this.retirement_seen {
                return Poll::Pending;
            }
        }
        this.observe_retirement_read(cx);
        if this.retirement_seen {
            if this.send_farewell(cx).is_pending() {
                return Poll::Pending;
            }
            return Poll::Ready(Ok(()));
        }
        let before = buf.filled().len();
        let poll = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll {
            if buf.filled().len() > before {
                this.session.inbound_locked(&buf.filled()[before..]);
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
        this.observe_retirement_write();
        if this.retirement_seen && this.send_farewell(cx).is_pending() {
            return Poll::Pending;
        }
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
        first.inbound(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"x\"}\n");
        first.inbound(
            b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1}}\n",
        );
        assert_eq!(traffic.in_flight(), 0);
        let second = SessionTraffic::new(Arc::clone(&traffic), Framing::Lines);
        second.inbound(
            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"x\"}\n{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"y\"}\n",
        );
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
        session.inbound(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\"}\n");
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
            format!(
                "{}\n",
                serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call"})
            )
            .as_bytes(),
        );
        assert_eq!(traffic.in_flight(), 1);
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": "x".repeat(MAX_TRACKED_MESSAGE)
        });
        session.outbound(format!("{response}\n").as_bytes());
        assert_eq!(traffic.in_flight(), 0);
    }

    #[test]
    fn an_rmcp_line_that_exceeds_its_limit_is_not_counted() {
        let (traffic, session) = session(Framing::Lines);
        let long = format!(
            "{} {}\n",
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            " ".repeat(rmcp::transport::async_rw::DEFAULT_MAX_LINE_LENGTH)
        );
        session.inbound(long.as_bytes());
        assert_eq!(traffic.in_flight(), 0);
        session.inbound(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n");
        assert_eq!(traffic.in_flight(), 1);
    }

    #[test]
    fn a_bom_prefixed_request_is_counted() {
        let (traffic, session) = session(Framing::Lines);
        session.inbound(b"\xef\xbb\xbf{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\"}\n");
        assert_eq!(traffic.in_flight(), 1);
    }

    #[test]
    fn an_escaped_long_request_id_matches_its_unescaped_answer() {
        let (traffic, session) = session(Framing::Lines);
        session.inbound(
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":\"{}\",\"method\":\"ping\"}}\n",
                "\\u0061".repeat(11_000)
            )
            .as_bytes(),
        );
        assert_eq!(traffic.in_flight(), 1);
        session.outbound(
            format!("{{\"jsonrpc\":\"2.0\",\"id\":\"{}\",\"result\":{{}}}}\n", "a".repeat(11_000))
                .as_bytes(),
        );
        assert_eq!(traffic.in_flight(), 0);
    }

    #[test]
    fn cancellation_uses_the_field_of_its_own_protocol() {
        let (traffic, session) = session(Framing::Lines);
        session.inbound(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n",
        );
        assert_eq!(session.pending(), 2);
        session.inbound(
            b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1,\"id\":2}}\n",
        );
        assert_eq!(traffic.in_flight(), 1);
        assert_eq!(session.pending(), 1);
        session.outbound(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\n");
        assert_eq!(traffic.in_flight(), 0);
    }

    #[test]
    fn a_custom_cancellation_does_not_retire_a_running_request() {
        let (traffic, session) = session(Framing::Lines);
        session.inbound(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n");
        session
            .inbound(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1,\"reason\":42}}\n");
        assert_eq!(traffic.in_flight(), 1);
    }

    #[test]
    fn an_oversized_invalid_mcp_line_is_not_counted() {
        let (traffic, session) = session(Framing::Lines);
        let line =
            format!("{}{}\n", r#"{"id":7,"method":"ping"}"#, " ".repeat(MAX_TRACKED_MESSAGE));
        session.inbound(line.as_bytes());
        assert_eq!(traffic.in_flight(), 0);
        let line = format!(
            "{}{}\n",
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            "x".repeat(MAX_TRACKED_MESSAGE + 1)
        );
        session.inbound(line.as_bytes());
        assert_eq!(traffic.in_flight(), 0);
    }

    #[test]
    fn an_oversized_valid_mcp_request_is_counted() {
        let (traffic, session) = session(Framing::Lines);
        let mut line =
            String::from(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"pad":""#);
        line.push_str(&"x".repeat(MAX_TRACKED_MESSAGE + 10));
        line.push_str("\"}}\n");
        session.inbound(line.as_bytes());
        assert_eq!(traffic.in_flight(), 1);
        session.outbound(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n");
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
    fn a_batch_request_is_not_counted_over_rmcp() {
        let (traffic, session) = session(Framing::Lines);
        let line = br#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","id":2,"method":"ping"}]"#;
        assert!(serde_json::from_slice::<rmcp::service::RxJsonRpcMessage<rmcp::RoleServer>>(line)
            .is_err());
        session.inbound(b"[{\"id\":1,\"method\":\"a\"},{\"id\":2,\"method\":\"b\"} ]\n");
        assert_eq!(traffic.in_flight(), 0);
        session.outbound(
            b"{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32600,\"message\":\"Invalid request\"}}\n",
        );
        assert_eq!(traffic.in_flight(), 0);
    }

    #[test]
    fn an_integral_float_id_matches_its_normalized_answer() {
        let (traffic, session) = session(Framing::Lines);
        session.inbound(b"{\"jsonrpc\":\"2.0\",\"id\":1.0,\"method\":\"ping\"}\n");
        assert_eq!(traffic.in_flight(), 1);
        session.outbound(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n");
        assert_eq!(traffic.in_flight(), 0);
    }

    #[test]
    fn a_hashed_long_id_does_not_collide_with_its_literal_form() {
        let (traffic, session) = session(Framing::Lines);
        let long = "a".repeat(MAX_HEAD_TOKEN + 1);
        let literal = format!("long:{}", blake3::hash(long.as_bytes()).to_hex());
        for id in [&long, &literal] {
            session.inbound(
                format!("{}\n", serde_json::json!({"jsonrpc":"2.0","id":id,"method":"ping"}))
                    .as_bytes(),
            );
        }
        assert_eq!(traffic.in_flight(), 2);
        session.outbound(
            format!("{}\n", serde_json::json!({"jsonrpc":"2.0","id":literal,"result":{}}))
                .as_bytes(),
        );
        assert_eq!(traffic.in_flight(), 1);
    }

    #[test]
    fn a_bom_inside_a_line_is_not_stripped_on_the_next_fragment() {
        let (traffic, session) = session(Framing::Lines);
        session.inbound(b"{\"jsonrpc\":\"2.0\",\"id\":\"a");
        session.inbound(b"\xef\xbb\xbfb\",\"method\":\"ping\"}\n");
        session.outbound(b"{\"jsonrpc\":\"2.0\",\"id\":\"a\xef\xbb\xbfb\",\"result\":{}}\n");
        assert_eq!(traffic.in_flight(), 0);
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
    async fn a_farewell_in_progress_precedes_the_next_write() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (_traffic, session) = session(Framing::Lines);
        let retirement = CancellationToken::new();
        let (mut peer, io) = tokio::io::duplex(4);
        let mut probe =
            TrafficProbe::new(io, session, || {}, retirement.clone(), b"abcdef\n".to_vec());
        retirement.cancel();
        let mut b = [0u8; 1];
        assert!(tokio::time::timeout(Duration::from_millis(10), probe.read(&mut b)).await.is_err());
        let mut got = [0u8; 4];
        peer.read_exact(&mut got).await.unwrap();
        let drain = async {
            let mut extra = [0u8; 5];
            peer.read_exact(&mut extra).await.unwrap();
            extra
        };
        let (written, extra) = tokio::join!(probe.write_all(b"X\n"), drain);
        written.unwrap();
        assert_eq!(probe.read(&mut b).await.unwrap(), 0);
        assert_eq!([&got[..], &extra[..]].concat(), b"abcdef\nX\n");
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
