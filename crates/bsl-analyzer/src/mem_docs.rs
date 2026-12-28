use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::Result;
use line_index::LineIndex;
use lsp_types::{TextDocumentContentChangeEvent, Url};
use parking_lot::RwLock;
use rustc_hash::FxHashMap;

use crate::lsp::PositionEncoding;

#[derive(Debug, Clone, Default)]
pub struct MemDocs {
    docs: Arc<RwLock<Arc<FxHashMap<Url, DocumentData>>>>,
    next_identity: Arc<AtomicU64>,
}

#[derive(Debug, Clone)]
struct DocumentData {
    revision: FrozenDocument,
    identity: u64,
}

#[derive(Debug, Clone)]
pub struct FrozenDocument(Arc<DocumentRevision>);

struct DocumentRevision {
    text: String,
    version: i32,
    line_index: LineIndex,
    _charge: Option<mcp_server::worktree::EditorReservation>,
}

impl std::fmt::Debug for DocumentRevision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DocumentRevision")
            .field("version", &self.version)
            .field("bytes", &self.text.len())
            .finish_non_exhaustive()
    }
}

// Editor text, in-progress edits, VFS/Salsa overlays and line offsets. A lone CR
// per byte needs two u32 offset arrays; frozen request views share the revision.
pub(crate) fn document_bytes(uri: &Url, length: usize) -> usize {
    length.saturating_mul(16).saturating_add(uri.as_str().len()).saturating_add(1024)
}

impl FrozenDocument {
    pub fn text(&self) -> &str {
        &self.0.text
    }

    pub fn version(&self) -> i32 {
        self.0.version
    }

    pub fn line_index(&self) -> &LineIndex {
        &self.0.line_index
    }
}

#[derive(Debug, Clone, Default)]
pub struct FrozenMemDocs {
    docs: Arc<FxHashMap<Url, DocumentData>>,
}

impl FrozenMemDocs {
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&Url, &FrozenDocument)> {
        self.docs.iter().map(|(uri, doc)| (uri, &doc.revision))
    }

    pub fn get(&self, uri: &Url) -> Option<&FrozenDocument> {
        self.docs.get(uri).map(|d| &d.revision)
    }

    pub fn len(&self) -> usize {
        self.docs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }
}

impl MemDocs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, uri: Url, text: String, version: i32) {
        self.insert_reserved(uri, text, version, None);
    }

    pub(crate) fn insert_reserved(
        &mut self,
        uri: Url,
        text: String,
        version: i32,
        charge: Option<mcp_server::worktree::EditorReservation>,
    ) {
        let line_index = LineIndex::new(&text);
        let identity = self.next_identity.fetch_add(1, Ordering::Relaxed) + 1;
        let revision = FrozenDocument(Arc::new(DocumentRevision {
            text,
            version,
            line_index,
            _charge: charge,
        }));
        let data = DocumentData { revision, identity };
        Arc::make_mut(&mut self.docs.write()).insert(uri, data);
    }

    pub fn update(&mut self, uri: &Url, changes: Vec<TextDocumentContentChangeEvent>) {
        if let Err(err) = self.update_with_encoding(uri, changes, PositionEncoding::Utf16) {
            tracing::error!(%uri, error = %err, "failed to apply document changes");
        }
    }

    pub fn update_with_encoding(
        &mut self,
        uri: &Url,
        changes: Vec<TextDocumentContentChangeEvent>,
        encoding: PositionEncoding,
    ) -> Result<()> {
        self.apply_changes(uri, changes, encoding, None, None)
    }

    pub fn update_versioned(
        &mut self,
        uri: &Url,
        changes: Vec<TextDocumentContentChangeEvent>,
        encoding: PositionEncoding,
        version: i32,
    ) -> Result<()> {
        self.apply_changes(uri, changes, encoding, Some(version), None)
    }

    pub(crate) fn apply_changes(
        &mut self,
        uri: &Url,
        changes: Vec<TextDocumentContentChangeEvent>,
        encoding: PositionEncoding,
        version: Option<i32>,
        mut charge: Option<mcp_server::worktree::EditorReservation>,
    ) -> Result<()> {
        let mut docs = self.docs.write();

        if let Some(data) = Arc::make_mut(&mut docs).get_mut(uri) {
            if version.is_some_and(|version| version <= data.revision.0.version) {
                anyhow::bail!("document version did not advance");
            }
            // The batch lands whole or not at all: on an error the caller leaves
            // the VFS untouched, so a half-applied batch would split the two.
            let mut text = data.revision.0.text.clone();
            let mut line_index = data.revision.0.line_index.clone();
            for change in changes {
                if let Some(range) = change.range {
                    let start = lsp_position_to_offset(&line_index, &text, range.start, encoding)?;
                    let end = lsp_position_to_offset(&line_index, &text, range.end, encoding)?;

                    text.replace_range(start..end, &change.text);
                } else {
                    text = change.text;
                }

                line_index = LineIndex::new(&text);
            }
            if let Some(charge) = &mut charge {
                charge.resize(document_bytes(uri, text.capacity()))?;
            }
            let version = version.unwrap_or_else(|| data.revision.0.version + 1);
            data.revision = FrozenDocument(Arc::new(DocumentRevision {
                text,
                version,
                line_index,
                _charge: charge,
            }));
            data.identity = self.next_identity.fetch_add(1, Ordering::Relaxed) + 1;
        } else {
            tracing::warn!("Attempted to update non-existent document: {}", uri);
        }

        Ok(())
    }

    pub fn remove(&mut self, uri: &Url) {
        Arc::make_mut(&mut self.docs.write()).remove(uri);
    }

    pub fn get(&self, uri: &Url) -> Option<String> {
        self.docs.read().get(uri).map(|data| data.revision.0.text.clone())
    }

    /// Peak candidate length before applying a wire batch, including transient edits.
    pub(crate) fn edit_bytes(
        &self,
        uri: &Url,
        changes: &[TextDocumentContentChangeEvent],
    ) -> usize {
        let mut length = self.docs.read().get(uri).map_or(0, |d| d.revision.0.text.len());
        let mut peak = length;
        for change in changes {
            length = if change.range.is_some() {
                length.saturating_add(change.text.len())
            } else {
                change.text.len()
            };
            peak = peak.max(length);
        }
        document_bytes(uri, peak)
    }

    pub fn get_version(&self, uri: &Url) -> Option<i32> {
        self.docs.read().get(uri).map(|data| data.revision.0.version)
    }

    pub fn identity(&self, uri: &Url) -> Option<u64> {
        self.docs.read().get(uri).map(|data| data.identity)
    }

    /// Invalidate a request origin while keeping its authoritative editor buffer.
    pub fn invalidate_identity(&mut self, uri: &Url) {
        if let Some(data) = Arc::make_mut(&mut self.docs.write()).get_mut(uri) {
            data.identity = self.next_identity.fetch_add(1, Ordering::Relaxed) + 1;
        }
    }

    pub fn get_line_index(&self, uri: &Url) -> Option<LineIndex> {
        self.docs.read().get(uri).map(|data| data.revision.0.line_index.clone())
    }

    pub fn contains(&self, uri: &Url) -> bool {
        self.docs.read().contains_key(uri)
    }

    pub fn len(&self) -> usize {
        self.docs.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.docs.read().is_empty()
    }

    pub fn uris(&self) -> Vec<Url> {
        self.docs.read().keys().cloned().collect()
    }

    pub fn freeze(&self) -> FrozenMemDocs {
        FrozenMemDocs { docs: Arc::clone(&self.docs.read()) }
    }
}

/// Byte offset of an LSP position inside the document text.
///
/// The bounds and the character boundary are proven by
/// [`crate::lsp::edit_offset_with_encoding`], which refuses a column past the
/// line end: clamping an edit would silently rewrite the span between the line
/// end and the column the client actually named. A cursor position on a request
/// clamps there instead (LSP 3.17). The document is kept exactly as the client sent it,
/// so a byte order mark in it is counted here — and in every other open-buffer position —
/// as the client counts it; only closed files read from disk give a leading BOM no column.
fn lsp_position_to_offset(
    line_index: &LineIndex,
    text: &str,
    position: lsp_types::Position,
    encoding: PositionEncoding,
) -> Result<usize> {
    crate::lsp::edit_offset_with_encoding(line_index, text, position, encoding).map(usize::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use line_index::{LineCol, TextSize};

    #[test]
    fn test_insert_and_get() {
        let mut mem_docs = MemDocs::new();
        let uri = crate::test_uri::file_uri("test.bsl");
        let text = "Процедура Тест()\nКонецПроцедуры".to_string();

        mem_docs.insert(uri.clone(), text.clone(), 1);

        assert_eq!(mem_docs.get(&uri), Some(text));
        assert_eq!(mem_docs.get_version(&uri), Some(1));
        assert!(mem_docs.contains(&uri));
    }

    #[test]
    fn wire_versions_may_skip_and_rejected_edits_preserve_text_and_version() {
        let mut docs = MemDocs::new();
        let uri = crate::test_uri::file_uri("version.bsl");
        docs.insert(uri.clone(), "old".into(), 17);
        let edit = |text: &str| TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: text.into(),
        };
        docs.update_versioned(&uri, vec![edit("new")], PositionEncoding::Utf16, 42).unwrap();
        let identity = docs.identity(&uri);
        assert_eq!(docs.get_version(&uri), Some(42));
        assert_eq!(docs.freeze().get(&uri).unwrap().version(), 42);
        assert!(docs
            .update_versioned(&uri, vec![edit("stale")], PositionEncoding::Utf16, 41)
            .is_err());
        let invalid = TextDocumentContentChangeEvent {
            range: Some(lsp_types::Range::new(
                lsp_types::Position::new(0, 99),
                lsp_types::Position::new(0, 100),
            )),
            range_length: None,
            text: "invalid".into(),
        };
        assert!(docs.update_versioned(&uri, vec![invalid], PositionEncoding::Utf16, 50).is_err());
        assert_eq!(docs.get(&uri).as_deref(), Some("new"));
        assert_eq!(docs.get_version(&uri), Some(42));
        assert_eq!(docs.identity(&uri), identity);
    }

    #[test]
    fn test_update_full() {
        let mut mem_docs = MemDocs::new();
        let uri = crate::test_uri::file_uri("test.bsl");

        mem_docs.insert(uri.clone(), "old text".to_string(), 1);

        let changes = vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "new text".to_string(),
        }];

        mem_docs.update(&uri, changes);

        assert_eq!(mem_docs.get(&uri), Some("new text".to_string()));
        assert_eq!(mem_docs.get_version(&uri), Some(2));
    }

    #[test]
    fn g1_document_identity_changes_on_edit_and_same_version_reopen() {
        let mut mem_docs = MemDocs::new();
        let uri = crate::test_uri::file_uri("test.bsl");
        let text = "Процедура Тест() КонецПроцедуры".to_owned();

        mem_docs.insert(uri.clone(), text.clone(), 7);
        let opened = mem_docs.identity(&uri).unwrap();
        mem_docs.update(
            &uri,
            vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: text.clone(),
            }],
        );
        let edited = mem_docs.identity(&uri).unwrap();
        assert_ne!(opened, edited, "an accepted edit advances origin identity even if bytes match");

        mem_docs.remove(&uri);
        mem_docs.insert(uri.clone(), text, 7);
        assert_ne!(edited, mem_docs.identity(&uri).unwrap());
    }

    #[test]
    fn test_update_incremental() {
        let mut mem_docs = MemDocs::new();
        let uri = crate::test_uri::file_uri("test.bsl");

        mem_docs.insert(uri.clone(), "hello world".to_string(), 1);

        let changes = vec![TextDocumentContentChangeEvent {
            range: Some(lsp_types::Range {
                start: lsp_types::Position { line: 0, character: 6 },
                end: lsp_types::Position { line: 0, character: 11 },
            }),
            range_length: Some(5),
            text: "rust".to_string(),
        }];

        mem_docs.update(&uri, changes);

        assert_eq!(mem_docs.get(&uri), Some("hello rust".to_string()));
        assert_eq!(mem_docs.get_version(&uri), Some(2));
    }

    /// Правка с колонкой за концом строки отвергается: усечение молча
    /// переписало бы не тот участок буфера — ради этого у правок и у позиций
    /// запросов разные политики (github#91).
    #[test]
    fn an_edit_range_past_the_line_end_is_refused_and_changes_nothing() {
        let mut mem_docs = MemDocs::new();
        let uri = Url::parse("file:///test.bsl").unwrap();

        mem_docs.insert(uri.clone(), "Процедура\nТест".to_string(), 1);

        let changes = vec![TextDocumentContentChangeEvent {
            range: Some(lsp_types::Range {
                start: lsp_types::Position { line: 0, character: 40 },
                end: lsp_types::Position { line: 0, character: 40 },
            }),
            range_length: None,
            text: "X".to_string(),
        }];

        assert!(mem_docs.update_with_encoding(&uri, changes, PositionEncoding::Utf16).is_err());
        assert_eq!(mem_docs.get(&uri), Some("Процедура\nТест".to_string()));
        assert_eq!(mem_docs.get_version(&uri), Some(1));
    }

    #[test]
    fn an_edit_on_the_carriage_return_of_a_crlf_line_is_refused_and_changes_nothing() {
        let mut mem_docs = MemDocs::new();
        let uri = Url::parse("file:///test.bsl").unwrap();

        mem_docs.insert(uri.clone(), "a\r\nb".to_string(), 1);

        let changes = vec![TextDocumentContentChangeEvent {
            range: Some(lsp_types::Range {
                start: lsp_types::Position { line: 0, character: 2 },
                end: lsp_types::Position { line: 0, character: 2 },
            }),
            range_length: None,
            text: "X".to_string(),
        }];

        assert!(mem_docs.update_with_encoding(&uri, changes, PositionEncoding::Utf16).is_err());
        assert_eq!(mem_docs.get(&uri), Some("a\r\nb".to_string()));
        assert_eq!(mem_docs.get_version(&uri), Some(1));
    }

    #[test]
    fn a_refused_change_rolls_back_the_changes_before_it_in_the_batch() {
        let mut mem_docs = MemDocs::new();
        let uri = Url::parse("file:///test.bsl").unwrap();

        mem_docs.insert(uri.clone(), "abc\ndef".to_string(), 1);

        let change =
            |start: (u32, u32), end: (u32, u32), text: &str| TextDocumentContentChangeEvent {
                range: Some(lsp_types::Range {
                    start: lsp_types::Position { line: start.0, character: start.1 },
                    end: lsp_types::Position { line: end.0, character: end.1 },
                }),
                range_length: None,
                text: text.to_string(),
            };
        // The caller skips the VFS on an error, so a half-applied batch would
        // leave the two holding different texts.
        let changes = vec![change((0, 0), (0, 1), "X"), change((1, 0), (1, 99), "Y")];

        assert!(mem_docs.update_with_encoding(&uri, changes, PositionEncoding::Utf16).is_err());
        assert_eq!(mem_docs.get(&uri), Some("abc\ndef".to_string()));
        assert_eq!(mem_docs.get_version(&uri), Some(1));
    }

    #[test]
    fn test_remove() {
        let mut mem_docs = MemDocs::new();
        let uri = crate::test_uri::file_uri("test.bsl");

        mem_docs.insert(uri.clone(), "test".to_string(), 1);
        assert!(mem_docs.contains(&uri));

        mem_docs.remove(&uri);
        assert!(!mem_docs.contains(&uri));
        assert_eq!(mem_docs.get(&uri), None);
    }

    #[test]
    fn test_line_index() {
        let mut mem_docs = MemDocs::new();
        let uri = crate::test_uri::file_uri("test.bsl");
        let text = "line1\nline2\nline3".to_string();

        mem_docs.insert(uri.clone(), text, 1);

        let line_index = mem_docs.get_line_index(&uri).unwrap();

        let pos = line_index.line_col(TextSize::from(6));
        assert_eq!(pos, LineCol { line: 1, col: 0 });
    }

    #[test]
    fn test_update_incremental_cyrillic() {
        let mut mem_docs = MemDocs::new();
        let uri = crate::test_uri::file_uri("test.bsl");

        mem_docs.insert(uri.clone(), "Процедура Тест()\nКонецПроцедуры".to_string(), 1);

        let changes = vec![TextDocumentContentChangeEvent {
            range: Some(lsp_types::Range {
                start: lsp_types::Position { line: 0, character: 10 },
                end: lsp_types::Position { line: 0, character: 10 },
            }),
            range_length: Some(0),
            text: "Новая".to_string(),
        }];

        mem_docs.update(&uri, changes);

        assert_eq!(mem_docs.get(&uri), Some("Процедура НоваяТест()\nКонецПроцедуры".to_string()));
        assert_eq!(mem_docs.get_version(&uri), Some(2));
    }

    #[test]
    fn test_update_incremental_replace_cyrillic() {
        let mut mem_docs = MemDocs::new();
        let uri = crate::test_uri::file_uri("test.bsl");

        mem_docs.insert(uri.clone(), "Функция Старый()\nКонецФункции".to_string(), 1);

        let changes = vec![TextDocumentContentChangeEvent {
            range: Some(lsp_types::Range {
                start: lsp_types::Position { line: 0, character: 8 },
                end: lsp_types::Position { line: 0, character: 14 },
            }),
            range_length: Some(6),
            text: "Новый".to_string(),
        }];

        mem_docs.update(&uri, changes);

        assert_eq!(mem_docs.get(&uri), Some("Функция Новый()\nКонецФункции".to_string()));
    }

    #[test]
    fn test_update_incremental_cyrillic_utf8_encoding() {
        let mut mem_docs = MemDocs::new();
        let uri = crate::test_uri::file_uri("test.bsl");

        mem_docs.insert(uri.clone(), "Процедура Тест()\nКонецПроцедуры".to_string(), 1);

        let changes = vec![TextDocumentContentChangeEvent {
            range: Some(lsp_types::Range {
                start: lsp_types::Position { line: 0, character: 19 },
                end: lsp_types::Position { line: 0, character: 19 },
            }),
            range_length: Some(0),
            text: "Новая".to_string(),
        }];

        mem_docs.update_with_encoding(&uri, changes, PositionEncoding::Utf8).unwrap();

        assert_eq!(mem_docs.get(&uri), Some("Процедура НоваяТест()\nКонецПроцедуры".to_string()));
        assert_eq!(mem_docs.get_version(&uri), Some(2));
    }

    #[test]
    fn an_edit_counts_the_byte_order_mark_the_client_sent() {
        let uri = crate::test_uri::file_uri("test.bsl");
        // (what is replaced, by what, what the client holds afterwards); an empty target is
        // the end of the first line.
        let edits = [
            ("1", "2", "\u{feff}А = 2;\n"),
            ("", " // Б", "\u{feff}А = 1; // Б\n"),
            ("\u{feff}", "", "А = 1;\n"),
        ];

        for encoding in [PositionEncoding::Utf8, PositionEncoding::Utf16] {
            let position = |before: &str| lsp_types::Position {
                line: 0,
                character: match encoding {
                    PositionEncoding::Utf8 => before.len(),
                    PositionEncoding::Utf16 => before.encode_utf16().count(),
                } as u32,
            };
            for (old, new, expected) in edits {
                let line = "\u{feff}А = 1;";
                let start = if old.is_empty() { line.len() } else { line.find(old).unwrap() };
                let mut mem_docs = MemDocs::new();
                mem_docs.insert(uri.clone(), format!("{line}\n"), 1);
                let change = TextDocumentContentChangeEvent {
                    range: Some(lsp_types::Range {
                        start: position(&line[..start]),
                        end: position(&line[..start + old.len()]),
                    }),
                    range_length: None,
                    text: new.to_string(),
                };

                mem_docs.update_with_encoding(&uri, vec![change], encoding).unwrap();

                assert_eq!(mem_docs.get(&uri).as_deref(), Some(expected), "{encoding:?} {old:?}");
            }
        }
    }

    #[test]
    fn test_update_incremental_utf8_rejects_non_char_boundary() {
        let mut mem_docs = MemDocs::new();
        let uri = crate::test_uri::file_uri("test.bsl");

        mem_docs.insert(uri.clone(), "Функция Старый()\nКонецФункции".to_string(), 1);

        let changes = vec![TextDocumentContentChangeEvent {
            range: Some(lsp_types::Range {
                start: lsp_types::Position { line: 0, character: 1 },
                end: lsp_types::Position { line: 0, character: 1 },
            }),
            range_length: Some(0),
            text: "X".to_string(),
        }];

        let result = mem_docs.update_with_encoding(&uri, changes, PositionEncoding::Utf8);

        assert!(result.is_err());
        assert_eq!(mem_docs.get(&uri), Some("Функция Старый()\nКонецФункции".to_string()));
        assert_eq!(mem_docs.get_version(&uri), Some(1));
    }

    #[test]
    fn freeze_is_independent_of_mutation() {
        let mut mem_docs = MemDocs::new();
        let uri = crate::test_uri::file_uri("test.bsl");
        mem_docs.insert(uri.clone(), "original".to_string(), 1);

        let frozen = mem_docs.freeze();

        let changes = vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "mutated".to_string(),
        }];
        mem_docs.update(&uri, changes);

        assert_eq!(frozen.get(&uri).map(|d| d.text()), Some("original"));
        assert_eq!(frozen.get(&uri).map(|d| d.version()), Some(1));
        assert_eq!(mem_docs.get(&uri), Some("mutated".to_string()));
        assert_eq!(mem_docs.get_version(&uri), Some(2));

        mem_docs.remove(&uri);
        assert!(frozen.get(&uri).is_some(), "frozen view must survive removal");
    }

    #[test]
    fn test_update_incremental_multiline_cyrillic() {
        let mut mem_docs = MemDocs::new();
        let uri = crate::test_uri::file_uri("test.bsl");

        mem_docs.insert(uri.clone(), "Процедура\nТест()\nКонецПроцедуры".to_string(), 1);

        let changes = vec![TextDocumentContentChangeEvent {
            range: Some(lsp_types::Range {
                start: lsp_types::Position { line: 0, character: 9 },
                end: lsp_types::Position { line: 1, character: 0 },
            }),
            range_length: Some(1),
            text: " ".to_string(),
        }];

        mem_docs.update(&uri, changes);

        assert_eq!(mem_docs.get(&uri), Some("Процедура Тест()\nКонецПроцедуры".to_string()));
    }
}
