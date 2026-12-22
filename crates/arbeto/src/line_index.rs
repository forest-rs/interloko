use crate::Span;
use alloc::{vec, vec::Vec};
use core::ops::Range;

/// Zero-based line and column. The caller chooses the column encoding.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Position {
    /// Line number, starting at zero.
    pub line: usize,
    /// Code units since the beginning of the line, excluding its terminator.
    pub column: usize,
}

/// Unit used for the column of a [`Position`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PositionEncoding {
    /// UTF-8 bytes.
    Utf8,
    /// UTF-16 code units, the default for the Language Server Protocol.
    Utf16,
    /// Unicode scalar values. A combining mark counts as its own scalar.
    Utf32,
}

/// Convert byte spans to editor ranges in one immutable source snapshot.
///
/// Index the entire file when parsing regions at absolute offsets. Rebuild
/// when the text changes. Keep the file identity and revision with the index.
/// LF, CRLF and lone CR each terminate a line. The byte between CR and LF
/// has no editor position. A trailing terminator begins an empty final line.
///
/// All conversions are exact. Reversed ranges, positions outside the file,
/// and offsets inside UTF-8 scalars or UTF-16 surrogate pairs return `None`.
/// Columns count code units, without expanding tabs or measuring display width.
///
/// ```
/// use arbeto::{LineIndex, Position, PositionEncoding::Utf16, Span};
///
/// let index = LineIndex::new("x\r\n🦀 = 42");
/// let bytes = Span::new(10, 12);
/// let range = index.range(bytes, Utf16).unwrap();
/// assert_eq!(range.start, Position { line: 1, column: 5 });
/// assert_eq!(index.span(range, Utf16), Some(bytes));
/// ```
#[derive(Debug)]
pub struct LineIndex<'s> {
    source: &'s str,
    starts: Vec<usize>,
    checkpoints: Vec<Checkpoint>,
}

// Short lines need only the line-start table. On long lines bound the
// amount of text decoded after a binary search, even for minified files.
const STRIDE: usize = 128;

#[derive(Clone, Copy, Debug)]
struct Checkpoint {
    byte: usize,
    utf16: usize,
    utf32: usize,
}

impl Checkpoint {
    fn start(byte: usize) -> Self {
        Self {
            byte,
            utf16: 0,
            utf32: 0,
        }
    }

    fn column(self, encoding: PositionEncoding) -> usize {
        match encoding {
            PositionEncoding::Utf8 => unreachable!("UTF-8 uses byte offsets directly"),
            PositionEncoding::Utf16 => self.utf16,
            PositionEncoding::Utf32 => self.utf32,
        }
    }
}

impl<'s> LineIndex<'s> {
    /// Scan the text once. The index borrows the source without copying it.
    #[must_use]
    pub fn new(source: &'s str) -> Self {
        let mut starts = vec![0];
        let mut checkpoints = Vec::new();
        let mut at = Checkpoint::start(0);
        let mut last = 0;
        let mut chars = source.char_indices().peekable();
        while let Some((byte, ch)) = chars.next() {
            if matches!(ch, '\r' | '\n') {
                let crlf = ch == '\r' && chars.next_if(|&(_, c)| c == '\n').is_some();
                last = byte + 1 + usize::from(crlf);
                starts.push(last);
                at = Checkpoint::start(last);
            } else {
                if byte - last >= STRIDE {
                    last = byte;
                    at.byte = byte;
                    checkpoints.push(at);
                }
                at.utf16 += ch.len_utf16();
                at.utf32 += 1;
            }
        }
        Self {
            source,
            starts,
            checkpoints,
        }
    }

    /// Number of lines, including the empty line of an empty file.
    #[must_use]
    pub fn line_count(&self) -> usize {
        self.starts.len()
    }

    /// Byte span of a zero-based line, excluding its terminator.
    #[must_use]
    pub fn line_span(&self, line: usize) -> Option<Span> {
        let start = *self.starts.get(line)?;
        let end = self.starts.get(line + 1).map_or(self.source.len(), |next| {
            let last = next - 1;
            if last > start && &self.source.as_bytes()[last - 1..=last] == b"\r\n" {
                last - 1
            } else {
                last
            }
        });
        Some(Span::new(start, end))
    }

    fn checkpoint(&self, start: usize, before: impl Fn(&Checkpoint) -> bool) -> Checkpoint {
        let count = self.checkpoints.partition_point(before);
        self.checkpoints[..count]
            .last()
            .copied()
            .filter(|c| c.byte >= start)
            .unwrap_or_else(|| Checkpoint::start(start))
    }

    /// Locate a byte boundary. EOF is a valid position.
    #[must_use]
    pub fn position(&self, byte: usize, encoding: PositionEncoding) -> Option<Position> {
        if !self.source.is_char_boundary(byte) {
            return None;
        }
        let line = self.starts.partition_point(|&b| b <= byte) - 1;
        let span = self.line_span(line)?;
        if byte > span.end {
            return None;
        }
        let column = if encoding == PositionEncoding::Utf8 {
            byte - span.start
        } else {
            let cp = self.checkpoint(span.start, |c| c.byte <= byte);
            let tail = &self.source[cp.byte..byte];
            cp.column(encoding)
                + match encoding {
                    PositionEncoding::Utf16 => tail.encode_utf16().count(),
                    _ => tail.chars().count(),
                }
        };
        Some(Position { line, column })
    }

    /// Convert an editor position to an absolute byte offset.
    #[must_use]
    pub fn offset(&self, position: Position, encoding: PositionEncoding) -> Option<usize> {
        let Position { line, column } = position;
        let span = self.line_span(line)?;
        if column > span.end - span.start {
            return None;
        }
        if encoding == PositionEncoding::Utf8 {
            let byte = span.start + column;
            return self.source.is_char_boundary(byte).then_some(byte);
        }
        let cp = self.checkpoint(span.start, |c| {
            c.byte < span.start || (c.byte <= span.end && c.column(encoding) <= column)
        });
        let mut remaining = column - cp.column(encoding);
        for (i, ch) in self.source[cp.byte..span.end].char_indices() {
            if remaining == 0 {
                return Some(cp.byte + i);
            }
            remaining = remaining.checked_sub(if encoding == PositionEncoding::Utf16 {
                ch.len_utf16()
            } else {
                1
            })?;
        }
        (remaining == 0).then_some(span.end)
    }

    /// Convert both endpoints of a half-open byte span.
    #[must_use]
    pub fn range(&self, span: Span, encoding: PositionEncoding) -> Option<Range<Position>> {
        if span.start > span.end {
            return None;
        }
        Some(self.position(span.start, encoding)?..self.position(span.end, encoding)?)
    }

    /// Convert both endpoints of a half-open editor range.
    #[must_use]
    pub fn span(&self, range: Range<Position>, encoding: PositionEncoding) -> Option<Span> {
        if range.start > range.end {
            return None;
        }
        Some(Span::new(
            self.offset(range.start, encoding)?,
            self.offset(range.end, encoding)?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{PositionEncoding::*, *};

    #[test]
    fn round_trips_every_boundary_across_long_lines_and_mixed_breaks() {
        let long = "a\t🦀e\u{301}木".repeat(100);
        let source = alloc::format!("\r\n{long}\rπ\n{long}\r\n");
        let index = LineIndex::new(&source);
        assert_eq!(index.line_count(), 5);
        for (line, text) in ["", long.as_str(), "π", long.as_str(), ""]
            .into_iter()
            .enumerate()
        {
            let span = index.line_span(line).unwrap();
            assert_eq!(&source[span.start..span.end], text);
            for i in 0..=text.len() {
                for encoding in [Utf8, Utf16, Utf32] {
                    let pos = index.position(span.start + i, encoding);
                    let Some(prefix) = text.get(..i) else {
                        assert_eq!(pos, None);
                        continue;
                    };
                    let column = match encoding {
                        Utf8 => i,
                        Utf16 => prefix.encode_utf16().count(),
                        Utf32 => prefix.chars().count(),
                    };
                    let expected = Position { line, column };
                    assert_eq!(pos, Some(expected));
                    assert_eq!(index.offset(expected, encoding), Some(span.start + i));
                }
            }
        }
    }

    #[test]
    fn invalid_editor_coordinates_never_round_or_clamp() {
        let index = LineIndex::new("🦀\r\nx");
        let one = Position { line: 0, column: 1 };
        assert_eq!(index.offset(one, Utf16), None);
        assert_eq!(index.offset(one, Utf8), None);
        assert_eq!(index.position(5, Utf8), None);
        assert_eq!(index.position(8, Utf16), None);
        assert_eq!(index.offset(Position { line: 0, column: 3 }, Utf16), None);
        assert_eq!(index.line_span(2), None);
        assert_eq!(index.range(Span::new(7, 0), Utf16), None);
        let all = index.range(Span::new(0, 7), Utf16).unwrap();
        assert_eq!(index.span(all.end..all.start, Utf16), None);
        assert_eq!(index.span(all, Utf16), Some(Span::new(0, 7)));
        assert_eq!(
            LineIndex::new("").position(0, Utf16),
            Some(Position::default())
        );
    }
}
