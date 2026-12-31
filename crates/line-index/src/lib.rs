pub use text_size::{TextRange, TextSize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct LineCol {
    pub line: u32,
    pub col: u32,
}

/// A text span as line/character pairs: 0-based, end-exclusive, characters counted
/// in UTF-16 code units.
///
/// The unit is not a matter of taste here: `LineCol::col` is a byte column and
/// [`LineIndexExt::byte_col_to_char_col`] counts code points, so a span crossing a
/// non-BMP character has three different "columns" depending on who is asked. This
/// type carries the one an external protocol may rely on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct LineColRange {
    pub start_line: u32,
    pub start_character: u32,
    pub end_line: u32,
    pub end_character: u32,
}

/// Line starts of a text, with line breaks as LSP counts them: `\n`, `\r\n` and a lone `\r`.
///
/// A lone `\r` is a line break for every LSP client (the specification names all three
/// terminators), and an editor that normalises mixed line endings on load turns it into
/// one. Counting `\n` only puts every position below such a `\r` one line too high, so a
/// file with `\r\r\n` sequences drifts by one line per sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineIndex {
    /// Offset just past each line terminator, i.e. the start of every line but the first.
    newlines: Box<[TextSize]>,
    /// Lines whose terminator is a lone `\r`, ascending: git and every other `\n`-only
    /// line counter see each of them joined with the line below.
    lone_cr_lines: Box<[u32]>,
    /// Lines that are the `\r\n` half of a `\r\r\n`, ascending: an empty line for an LSP
    /// client, but no line of the module for the platform, which reads the whole sequence
    /// as one line break.
    cr_crlf_tail_lines: Box<[u32]>,
    len: TextSize,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let mut newlines = Vec::new();
        let mut lone_cr_lines = Vec::new();
        let mut cr_crlf_tail_lines = Vec::new();
        let bytes = text.as_bytes();

        for (idx, &byte) in bytes.iter().enumerate() {
            let breaks = match byte {
                b'\n' => true,
                // `\r\n` is one terminator: the line starts after its `\n`.
                b'\r' => bytes.get(idx + 1) != Some(&b'\n'),
                _ => false,
            };
            if breaks {
                if byte == b'\r' {
                    lone_cr_lines.push(newlines.len() as u32);
                } else if idx >= 2 && bytes[idx - 1] == b'\r' && bytes[idx - 2] == b'\r' {
                    // `\r\r\n`: the platform reads the whole sequence as one line break, so
                    // the line this `\r\n` ends is no line of the module for it.
                    cr_crlf_tail_lines.push(newlines.len() as u32);
                }
                newlines.push(TextSize::from((idx + 1) as u32));
            }
        }

        Self {
            newlines: newlines.into_boxed_slice(),
            lone_cr_lines: lone_cr_lines.into_boxed_slice(),
            cr_crlf_tail_lines: cr_crlf_tail_lines.into_boxed_slice(),
            len: TextSize::of(text),
        }
    }

    /// Line index for the sub-slice covering `first_line..=last_line` (inclusive,
    /// 0-based), matching `LineIndex::new` on that slice without rescanning its bytes.
    pub fn slice_lines(&self, first_line: u32, last_line: u32) -> Self {
        let start = self.line_start(first_line);
        let end = self.try_line_start(last_line + 1).unwrap_or(self.len);
        let nl_start = (first_line as usize).min(self.newlines.len());
        let nl_end = ((last_line as usize) + 1).min(self.newlines.len());
        let newlines: Box<[TextSize]> =
            self.newlines[nl_start..nl_end].iter().map(|&offset| offset - start).collect();

        let slice_line_nums = |lines: &[u32], min_line: u32| -> Box<[u32]> {
            let from = lines.partition_point(|&line| line < min_line);
            let to = lines.partition_point(|&line| line <= last_line);
            lines[from..to].iter().map(|&line| line - first_line).collect()
        };
        let lone_cr_lines = slice_line_nums(&self.lone_cr_lines, first_line);
        // Line 0 of the slice starts at byte 0 and therefore cannot have a preceding `\r`
        // inside the slice to form `\r\r\n`.
        let cr_crlf_tail_lines =
            slice_line_nums(&self.cr_crlf_tail_lines, first_line.saturating_add(1));

        Self { newlines, lone_cr_lines, cr_crlf_tail_lines, len: end - start }
    }

    #[inline]
    pub fn len_lines(&self) -> u32 {
        (self.newlines.len() + 1) as u32
    }

    /// The number `line` has when only `\n` breaks a line, as git counts lines for blame
    /// and diff hunks: every lone `\r` above it stops counting. 0-based, like `line`.
    pub fn lf_line(&self, line: u32) -> u32 {
        line - self.lone_cr_lines.partition_point(|&lone_cr| lone_cr < line) as u32
    }

    /// Whether `line` is the `\r\n` half of a `\r\r\n`: an empty line for an LSP client,
    /// but no line of the module for the platform, which reads the whole sequence as one
    /// line break.
    pub fn is_cr_crlf_tail(&self, line: u32) -> bool {
        self.cr_crlf_tail_lines.binary_search(&line).is_ok()
    }

    /// The number `line` has in the platform compiler's count of module lines. A lone `\r`
    /// breaks a line for the platform as well, and `\r\r` breaks two; the one sequence the
    /// platform and an LSP client read differently is `\r\r\n`, one break for the platform
    /// and two for the client, so every such sequence above `line` lowers the number by
    /// one. 0-based, like `line`; the platform's own logs print it 1-based. A line that is
    /// itself the `\r\n` half of a `\r\r\n` holds no module text and gets the number of the
    /// line below it.
    pub fn platform_line(&self, line: u32) -> u32 {
        line - self.cr_crlf_tail_lines.partition_point(|&tail| tail < line) as u32
    }

    /// Approximate live heap bytes for Salsa's `memory_usage` report: the boxed
    /// `newlines` slice (one `TextSize` per line break in the file) and the boxed
    /// `lone_cr_lines` and `cr_crlf_tail_lines` slices. The `len` field is inline and owns
    /// no heap.
    pub fn estimated_heap(&self) -> usize {
        self.newlines.len() * std::mem::size_of::<TextSize>()
            + self.lone_cr_lines.len() * std::mem::size_of::<u32>()
            + self.cr_crlf_tail_lines.len() * std::mem::size_of::<u32>()
    }

    pub fn line_col(&self, offset: TextSize) -> LineCol {
        self.try_line_col(offset)
            .unwrap_or_else(|| panic!("offset {:?} exceeds text length {:?}", offset, self.len))
    }

    pub fn try_line_col(&self, offset: TextSize) -> Option<LineCol> {
        if offset > self.len {
            return None;
        }

        let line = self.newlines.partition_point(|&nl| nl <= offset) as u32;

        let line_start = self.line_start(line);
        let col = u32::from(offset) - u32::from(line_start);

        Some(LineCol { line, col })
    }

    #[inline]
    pub fn offset(&self, line_col: LineCol) -> Option<TextSize> {
        let line_start = self.try_line_start(line_col.line)?;
        Some(line_start + TextSize::from(line_col.col))
    }

    #[inline]
    pub fn line_start(&self, line: u32) -> TextSize {
        self.try_line_start(line).expect("line index out of bounds")
    }

    #[inline]
    pub fn try_line_start(&self, line: u32) -> Option<TextSize> {
        if line == 0 {
            Some(TextSize::from(0))
        } else {
            self.newlines.get((line - 1) as usize).copied()
        }
    }

    pub fn line_range(&self, line: u32) -> Option<TextRange> {
        let start = self.try_line_start(line)?;
        let end = if (line as usize) < self.newlines.len() {
            self.newlines[line as usize] - TextSize::from(1)
        } else {
            self.len
        };
        Some(TextRange::new(start, end))
    }

    pub fn line_len(&self, line: u32) -> Option<u32> {
        self.line_range(line).map(|r| u32::from(r.len()))
    }

    #[inline]
    pub fn text_len(&self) -> TextSize {
        self.len
    }

    #[inline]
    pub fn safe_line_str<'a>(&self, text: &'a str, line: u32) -> Option<&'a str> {
        let range = self.line_range(line)?;
        let start: usize = range.start().into();
        let end: usize = range.end().into();

        let start = text.floor_char_boundary(start.min(text.len()));
        let end = text.floor_char_boundary(end.min(text.len()));

        Some(&text[start..end])
    }

    pub fn utf16_len(text: &str, range: TextRange) -> u32 {
        let start: usize = range.start().into();
        let end: usize = range.end().into();
        let end = end.min(text.len());

        let start = text.floor_char_boundary(start);
        let end = text.floor_char_boundary(end);

        text[start..end].encode_utf16().count() as u32
    }

    /// The bytes of `line` taken by the byte order mark the file starts with.
    ///
    /// The mark says how the file is encoded and is no character of its text: an editor drops
    /// it on load, so a client counts the columns of the first line from the letter after it.
    /// Byte offsets still count it, because they index the text as it was read.
    pub fn bom_len(text: &str, line: u32) -> u32 {
        const BOM: char = '\u{feff}';
        if line == 0 && text.starts_with(BOM) {
            BOM.len_utf8() as u32
        } else {
            0
        }
    }

    /// [`Self::line_range`] without a leading byte order mark ([`Self::bom_len`]): the part of
    /// the line its columns index.
    pub fn line_text_range(&self, text: &str, line: u32) -> Option<TextRange> {
        let range = self.line_range(line)?;
        let start = range.start() + TextSize::from(Self::bom_len(text, line));
        Some(TextRange::new(start, range.end()))
    }

    /// The column a client counting bytes gives `byte_col` of `line`: the two differ on a
    /// first line that starts with a byte order mark ([`Self::bom_len`]).
    pub fn utf8_col(text: &str, line: u32, byte_col: u32) -> u32 {
        byte_col.saturating_sub(Self::bom_len(text, line))
    }

    /// The UTF-16 column of `byte_col` of `line`. A leading byte order mark takes no column
    /// ([`Self::bom_len`]).
    pub fn utf16_col(&self, text: &str, line: u32, byte_col: u32) -> u32 {
        let Some(line_range) = self.line_range(line) else {
            return 0;
        };

        let line_start: usize = line_range.start().into();
        let col_end = line_start + byte_col as usize;
        let col_end = col_end.min(text.len()).min(line_range.end().into());

        let line_start = text.floor_char_boundary(line_start + Self::bom_len(text, line) as usize);
        let col_end = text.floor_char_boundary(col_end).max(line_start);

        text[line_start..col_end].encode_utf16().count() as u32
    }

    /// A byte range as a 0-based, end-exclusive [`LineColRange`] with UTF-16 columns.
    ///
    /// `None` when either endpoint is past the end of the text, so a caller holding a
    /// range built against different text emits nothing rather than a plausible-looking
    /// wrong span.
    pub fn utf16_line_col_range(&self, text: &str, range: TextRange) -> Option<LineColRange> {
        let start = self.try_line_col(range.start())?;
        let end = self.try_line_col(range.end())?;

        Some(LineColRange {
            start_line: start.line,
            start_character: self.utf16_col(text, start.line, start.col),
            end_line: end.line,
            end_character: self.utf16_col(text, end.line, end.col),
        })
    }

    /// The inverse of [`Self::utf16_col`]: column 0 of a line that starts with a byte order
    /// mark is the first byte after the mark.
    pub fn utf16_col_to_byte_col(&self, text: &str, line: u32, utf16_col: u32) -> Option<u32> {
        let bom_len = Self::bom_len(text, line);
        let line_text = self.safe_line_str(text, line)?.get(bom_len as usize..)?;
        Some(bom_len + Self::utf16_units_to_bytes(line_text, utf16_col)?)
    }

    /// The bytes the first `units` UTF-16 code units of `text` take, every character counted.
    /// `None` when `text` is shorter; a count inside a surrogate pair takes the whole pair.
    pub fn utf16_units_to_bytes(text: &str, units: u32) -> Option<u32> {
        let mut utf16_offset = 0u32;
        let mut byte_offset = 0usize;

        for ch in text.chars() {
            if utf16_offset >= units {
                return Some(byte_offset as u32);
            }

            let utf16_len = ch.len_utf16() as u32;
            utf16_offset += utf16_len;
            byte_offset += ch.len_utf8();
        }

        if utf16_offset >= units {
            Some(byte_offset as u32)
        } else {
            None
        }
    }

    pub fn lines(&self) -> impl Iterator<Item = (u32, TextRange)> + '_ {
        (0..self.len_lines()).filter_map(|line| self.line_range(line).map(|range| (line, range)))
    }
}

/// The lines of `text` without their terminators, split exactly where [`LineIndex`]
/// starts a new line, so the `n`-th item is the text of [`LineIndex`] line `n`.
///
/// Unlike [`str::lines`] a lone `\r` ends a line too; otherwise the two agree, including
/// that a terminator at the very end does not open an empty last line.
pub fn split_lines(text: &str) -> impl Iterator<Item = &str> + '_ {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let line = match rest.find(['\n', '\r']) {
            Some(at) => {
                let terminator = if rest[at..].starts_with("\r\n") { 2 } else { 1 };
                let line = &rest[..at];
                rest = &rest[at + terminator..];
                line
            }
            None => std::mem::take(&mut rest),
        };
        Some(line)
    })
}

pub trait LineIndexExt {
    fn byte_col_to_char_col(&self, text: &str, line: u32, byte_col: u32) -> u32;

    fn char_col_to_byte_col(&self, text: &str, line: u32, char_col: u32) -> Option<u32>;

    fn line_char_len(&self, text: &str, line: u32) -> Option<u32>;
}

impl LineIndexExt for LineIndex {
    fn byte_col_to_char_col(&self, text: &str, line: u32, byte_col: u32) -> u32 {
        let Some(line_range) = self.line_range(line) else {
            return 0;
        };

        let line_start: usize = line_range.start().into();
        let col_end = line_start + byte_col as usize;
        let col_end = col_end.min(text.len());

        let line_start = text.floor_char_boundary(line_start);
        let col_end = text.floor_char_boundary(col_end);

        text[line_start..col_end].chars().count() as u32
    }

    fn char_col_to_byte_col(&self, text: &str, line: u32, char_col: u32) -> Option<u32> {
        let line_text = self.safe_line_str(text, line)?;

        let mut byte_col = 0u32;
        for (i, ch) in line_text.chars().enumerate() {
            if i as u32 == char_col {
                return Some(byte_col);
            }
            byte_col += ch.len_utf8() as u32;
        }

        Some(byte_col)
    }

    fn line_char_len(&self, text: &str, line: u32) -> Option<u32> {
        let line_text = self.safe_line_str(text, line)?;

        Some(line_text.chars().count() as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cyrillic (2 bytes, 1 code point, 1 UTF-16 unit) plus a non-BMP character
    /// (4 bytes, 1 code point, 2 UTF-16 units) before the target token, so all three
    /// candidate units differ and a range built on the wrong one cannot pass.
    const MIXED: &str = "Перем 𝕏Итог;\nПроцедура Тест()\nКонецПроцедуры\n";

    #[test]
    fn utf16_range_counts_code_units_not_bytes_or_code_points() {
        let index = LineIndex::new(MIXED);
        let start = MIXED.find("Итог").unwrap();
        let range = TextRange::new(
            TextSize::from(start as u32),
            TextSize::from((start + "Итог".len()) as u32),
        );

        let got = index.utf16_line_col_range(MIXED, range).unwrap();

        assert_eq!(
            got,
            LineColRange { start_line: 0, start_character: 8, end_line: 0, end_character: 12 }
        );

        // The two units this must not be: bytes (15) and code points (7).
        assert_eq!(index.line_col(range.start()).col, 15);
        assert_eq!(index.byte_col_to_char_col(MIXED, 0, 15), 7);
    }

    #[test]
    fn utf16_range_is_zero_based_and_end_exclusive() {
        let index = LineIndex::new(MIXED);
        let line1 = MIXED.find("Процедура").unwrap();
        let line2 = MIXED.find("КонецПроцедуры").unwrap();
        let range = TextRange::new(TextSize::from(line1 as u32), TextSize::from(line2 as u32));

        let got = index.utf16_line_col_range(MIXED, range).unwrap();

        // The whole of line 1 spans to the start of line 2, not to the last character
        // of line 1: the end is exclusive and lines count from zero.
        assert_eq!(
            got,
            LineColRange { start_line: 1, start_character: 0, end_line: 2, end_character: 0 }
        );
    }

    #[test]
    fn a_leading_byte_order_mark_takes_no_column() {
        let bare = "Функция Курс(Код)\nКонецФункции";
        let marked = format!("\u{feff}{bare}");
        let (bare_index, index) = (LineIndex::new(bare), LineIndex::new(&marked));

        for (at, _) in bare.char_indices().chain([(bare.len(), ' ')]) {
            let expected = bare_index.line_col(TextSize::from(at as u32));
            let expected_utf16 = bare_index.utf16_col(bare, expected.line, expected.col);

            let got = index.line_col(TextSize::from(at as u32 + 3));
            assert_eq!(got.line, expected.line);
            assert_eq!(index.utf16_col(&marked, got.line, got.col), expected_utf16, "at {at}");
            assert_eq!(LineIndex::utf8_col(&marked, got.line, got.col), expected.col, "at {at}");
            assert_eq!(
                index.utf16_col_to_byte_col(&marked, got.line, expected_utf16),
                Some(got.col),
                "at {at}",
            );
        }

        // The mark itself stands where the first letter does.
        assert_eq!(index.utf16_col(&marked, 0, 0), 0);
        assert_eq!(LineIndex::utf8_col(&marked, 0, 0), 0);
        assert_eq!(index.utf16_col_to_byte_col(&marked, 0, 18), None);
    }

    #[test]
    fn a_byte_order_mark_counts_as_a_character_anywhere_else() {
        let text = "А\u{feff}Б\n\u{feff}В";
        let index = LineIndex::new(text);

        assert_eq!(index.utf16_col(text, 0, 5), 2);
        assert_eq!(index.utf16_col(text, 1, 3), 1);
        assert_eq!(index.utf16_col_to_byte_col(text, 1, 1), Some(3));
    }

    #[test]
    fn a_file_of_a_byte_order_mark_alone_has_one_empty_line() {
        let text = "\u{feff}";
        let index = LineIndex::new(text);

        assert!(index.line_text_range(text, 0).is_some_and(|range| range.is_empty()));
        assert_eq!(index.utf16_col(text, 0, 3), 0);
        assert_eq!(index.utf16_col_to_byte_col(text, 0, 0), Some(3));
        assert_eq!(index.utf16_col_to_byte_col(text, 0, 1), None);
    }

    #[test]
    fn utf16_range_past_the_end_yields_nothing() {
        let index = LineIndex::new(MIXED);
        let past = TextSize::from(MIXED.len() as u32 + 1);

        assert_eq!(index.utf16_line_col_range(MIXED, TextRange::new(past, past)), None);
    }

    #[test]
    fn test_empty_text() {
        let index = LineIndex::new("");
        assert_eq!(index.len_lines(), 1);
        assert_eq!(index.line_col(TextSize::from(0)), LineCol { line: 0, col: 0 });
    }

    #[test]
    fn test_single_line() {
        let index = LineIndex::new("hello");
        assert_eq!(index.len_lines(), 1);
        assert_eq!(index.line_col(TextSize::from(0)), LineCol { line: 0, col: 0 });
        assert_eq!(index.line_col(TextSize::from(3)), LineCol { line: 0, col: 3 });
        assert_eq!(index.line_col(TextSize::from(5)), LineCol { line: 0, col: 5 });
    }

    #[test]
    fn test_multiple_lines() {
        let text = "hello\nworld\ntest";
        let index = LineIndex::new(text);

        assert_eq!(index.len_lines(), 3);

        assert_eq!(index.line_col(TextSize::from(0)), LineCol { line: 0, col: 0 });
        assert_eq!(index.line_col(TextSize::from(5)), LineCol { line: 0, col: 5 });

        assert_eq!(index.line_col(TextSize::from(6)), LineCol { line: 1, col: 0 });
        assert_eq!(index.line_col(TextSize::from(7)), LineCol { line: 1, col: 1 });

        assert_eq!(index.line_col(TextSize::from(12)), LineCol { line: 2, col: 0 });
        assert_eq!(index.line_col(TextSize::from(16)), LineCol { line: 2, col: 4 });
    }

    #[test]
    fn test_trailing_newline() {
        let text = "hello\nworld\n";
        let index = LineIndex::new(text);

        assert_eq!(index.len_lines(), 3);
        assert_eq!(index.line_col(TextSize::from(12)), LineCol { line: 2, col: 0 });
    }

    #[test]
    fn test_offset_roundtrip() {
        let text = "hello\nworld\ntest";
        let index = LineIndex::new(text);

        for offset in 0..=text.len() {
            let offset = TextSize::from(offset as u32);
            let line_col = index.line_col(offset);
            let recovered = index.offset(line_col).unwrap();
            assert_eq!(offset, recovered, "roundtrip failed for offset {:?}", offset);
        }
    }

    #[test]
    fn test_line_start() {
        let text = "hello\nworld\ntest";
        let index = LineIndex::new(text);

        assert_eq!(index.line_start(0), TextSize::from(0));
        assert_eq!(index.line_start(1), TextSize::from(6));
        assert_eq!(index.line_start(2), TextSize::from(12));
    }

    #[test]
    fn test_line_range() {
        let text = "hello\nworld\ntest";
        let index = LineIndex::new(text);

        assert_eq!(index.line_range(0), Some(TextRange::new(TextSize::from(0), TextSize::from(5))));
        assert_eq!(
            index.line_range(1),
            Some(TextRange::new(TextSize::from(6), TextSize::from(11)))
        );
        assert_eq!(
            index.line_range(2),
            Some(TextRange::new(TextSize::from(12), TextSize::from(16)))
        );
        assert_eq!(index.line_range(3), None);
    }

    #[test]
    fn test_line_len() {
        let text = "hello\nworld\ntest";
        let index = LineIndex::new(text);

        assert_eq!(index.line_len(0), Some(5));
        assert_eq!(index.line_len(1), Some(5));
        assert_eq!(index.line_len(2), Some(4));
        assert_eq!(index.line_len(3), None);
    }

    #[test]
    fn test_utf8_text() {
        let text = "Привет\nМир";
        let index = LineIndex::new(text);

        assert_eq!(index.len_lines(), 2);

        assert_eq!(index.line_col(TextSize::from(0)), LineCol { line: 0, col: 0 });
        assert_eq!(index.line_col(TextSize::from(2)), LineCol { line: 0, col: 2 });
        assert_eq!(index.line_col(TextSize::from(12)), LineCol { line: 0, col: 12 });
        assert_eq!(index.line_col(TextSize::from(13)), LineCol { line: 1, col: 0 });
    }

    #[test]
    fn test_char_column_conversion() {
        let text = "Привет\nМир";
        let index = LineIndex::new(text);

        assert_eq!(index.byte_col_to_char_col(text, 0, 12), 6);
        assert_eq!(index.byte_col_to_char_col(text, 0, 2), 1);
        assert_eq!(index.char_col_to_byte_col(text, 0, 6), Some(12));
        assert_eq!(index.char_col_to_byte_col(text, 0, 1), Some(2));
    }

    #[test]
    fn test_line_char_len() {
        let text = "Привет\nWorld";
        let index = LineIndex::new(text);

        assert_eq!(index.line_char_len(text, 0), Some(6));
        assert_eq!(index.line_char_len(text, 1), Some(5));
    }

    #[test]
    fn test_lines_iterator() {
        let text = "hello\nworld\ntest";
        let index = LineIndex::new(text);

        let lines: Vec<_> = index.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], (0, TextRange::new(TextSize::from(0), TextSize::from(5))));
        assert_eq!(lines[1], (1, TextRange::new(TextSize::from(6), TextSize::from(11))));
        assert_eq!(lines[2], (2, TextRange::new(TextSize::from(12), TextSize::from(16))));
    }

    #[test]
    fn test_utf16_len() {
        let text = "hello";
        let range = TextRange::new(TextSize::from(0), TextSize::from(5));
        assert_eq!(LineIndex::utf16_len(text, range), 5);

        let text = "ПрограммныйИнтерфейс";
        let range = TextRange::new(TextSize::from(0), TextSize::from(40));
        assert_eq!(LineIndex::utf16_len(text, range), 20);

        let text = "Функция";
        let range = TextRange::new(TextSize::from(0), TextSize::from(14));
        assert_eq!(LineIndex::utf16_len(text, range), 7);

        let text = "hello😀world";
        let range = TextRange::new(TextSize::from(5), TextSize::from(9));
        assert_eq!(LineIndex::utf16_len(text, range), 2);
    }

    #[test]
    fn test_utf16_col() {
        let text = "    Перем ЛокальнаяПеременная;";
        let index = LineIndex::new(text);

        assert_eq!(index.utf16_col(text, 0, 4), 4);
        assert_eq!(index.utf16_col(text, 0, 14), 9);
        assert_eq!(index.utf16_col(text, 0, 15), 10);

        let text = "Привет Мир";
        let index = LineIndex::new(text);

        assert_eq!(index.utf16_col(text, 0, 12), 6);
        assert_eq!(index.utf16_col(text, 0, 13), 7);
    }

    #[test]
    fn test_utf16_col_invalid_offset() {
        let text = "ВладимирБондаревский";
        let index = LineIndex::new(text);

        let utf16_col = index.utf16_col(text, 0, 1);
        assert_eq!(utf16_col, 0, "Should round down to char boundary");

        let utf16_col = index.utf16_col(text, 0, 3);
        assert_eq!(utf16_col, 1, "Should round down to start of 'л'");
    }

    #[test]
    fn test_utf16_len_invalid_range() {
        let text = "ПрограммныйИнтерфейс";

        let valid_range = TextRange::new(0.into(), 4.into());
        assert_eq!(LineIndex::utf16_len(text, valid_range), 2);

        let invalid_range = TextRange::new(0.into(), 3.into());
        let len = LineIndex::utf16_len(text, invalid_range);
        assert_eq!(len, 1, "Should handle invalid range endpoint");
    }

    #[test]
    fn test_utf16_col_to_byte_col_ascii() {
        let text = "hello world";
        let index = LineIndex::new(text);

        assert_eq!(index.utf16_col_to_byte_col(text, 0, 0), Some(0));
        assert_eq!(index.utf16_col_to_byte_col(text, 0, 6), Some(6));
        assert_eq!(index.utf16_col_to_byte_col(text, 0, 11), Some(11));
        assert_eq!(index.utf16_col_to_byte_col(text, 0, 12), None);
    }

    #[test]
    fn test_utf16_col_to_byte_col_cyrillic() {
        let text = "Процедура Тест";
        let index = LineIndex::new(text);

        assert_eq!(index.utf16_col_to_byte_col(text, 0, 0), Some(0));
        assert_eq!(index.utf16_col_to_byte_col(text, 0, 1), Some(2));
        assert_eq!(index.utf16_col_to_byte_col(text, 0, 9), Some(18));
        assert_eq!(index.utf16_col_to_byte_col(text, 0, 10), Some(19));
        assert_eq!(index.utf16_col_to_byte_col(text, 0, 14), Some(27));
    }

    #[test]
    fn test_utf16_col_to_byte_col_mixed() {
        let text = "Функция Test";
        let index = LineIndex::new(text);

        assert_eq!(index.utf16_col_to_byte_col(text, 0, 0), Some(0));
        assert_eq!(index.utf16_col_to_byte_col(text, 0, 7), Some(14));
        assert_eq!(index.utf16_col_to_byte_col(text, 0, 8), Some(15));
        assert_eq!(index.utf16_col_to_byte_col(text, 0, 12), Some(19));
    }

    #[test]
    fn test_utf16_col_to_byte_col_multiline() {
        let text = "Процедура\nТест()";
        let index = LineIndex::new(text);

        assert_eq!(index.utf16_col_to_byte_col(text, 0, 0), Some(0));
        assert_eq!(index.utf16_col_to_byte_col(text, 0, 9), Some(18));

        assert_eq!(index.utf16_col_to_byte_col(text, 1, 0), Some(0));
        assert_eq!(index.utf16_col_to_byte_col(text, 1, 4), Some(8));
        assert_eq!(index.utf16_col_to_byte_col(text, 1, 6), Some(10));
    }

    #[test]
    fn test_utf16_col_to_byte_col_emoji() {
        let text = "hello😀world";
        let index = LineIndex::new(text);

        assert_eq!(index.utf16_col_to_byte_col(text, 0, 0), Some(0));
        assert_eq!(index.utf16_col_to_byte_col(text, 0, 5), Some(5));
        assert_eq!(index.utf16_col_to_byte_col(text, 0, 7), Some(9));
        assert_eq!(index.utf16_col_to_byte_col(text, 0, 12), Some(14));
    }

    #[test]
    fn test_utf16_col_to_byte_col_roundtrip() {
        let text = "Процедура Тест";
        let index = LineIndex::new(text);

        for byte_col in [0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 19, 21, 23, 25, 27] {
            let utf16_col = index.utf16_col(text, 0, byte_col);
            let recovered = index.utf16_col_to_byte_col(text, 0, utf16_col);
            assert_eq!(
                recovered,
                Some(byte_col),
                "roundtrip failed for byte_col {}: utf16_col={}, recovered={:?}",
                byte_col,
                utf16_col,
                recovered
            );
        }
    }

    #[test]
    fn slice_lines_matches_fresh_line_index_across_all_line_endings() {
        for text in [
            "",
            "single line",
            "a\nb\nc\n",
            "a\r\nb\rc\r\r\nd\r\r\r\ne",
            "Процедура А()\r\r\n\r\r\n\tХ = 1;\rКонецПроцедуры\n",
        ] {
            let full = LineIndex::new(text);
            let total = full.len_lines();
            for first in 0..total {
                for last in first..total {
                    let start: usize = full.line_start(first).into();
                    let end: usize =
                        full.try_line_start(last + 1).unwrap_or(full.text_len()).into();
                    let expected = LineIndex::new(&text[start..end]);
                    assert_eq!(
                        full.slice_lines(first, last),
                        expected,
                        "mismatch for {text:?} lines {first}..={last}"
                    );
                }
            }
        }
    }
}
