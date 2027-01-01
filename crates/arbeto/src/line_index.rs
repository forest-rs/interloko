//! The host keeps the text. A run records only what matters to coordinates.
//! Balanced pages sum four coordinate measures over blocks of runs. Splitting
//! a CRLF between blocks would break additivity, so it is always one run.

use crate::{
    Span,
    pages::{Body, Measured, Tree},
};
use alloc::vec::Vec;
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

/// Convert byte spans and editor ranges without retaining the source text.
///
/// Keep one index per source. After opening the file, apply the same byte
/// edits to the host text and the index in the same order. The index stores
/// character widths and line breaks. The host tracks revision and identity.
///
/// LF, CRLF and lone CR each terminate a line. The byte between CR and LF
/// has no editor position. A trailing terminator begins an empty final line.
///
/// All conversions are exact. Reversed ranges, positions outside the file,
/// and offsets inside UTF-8 scalars or UTF-16 surrogate pairs return `None`.
/// Columns count code units, without expanding tabs or measuring display width.
///
/// ```rust
/// use arbeto::{LineIndex, Position, PositionEncoding::Utf16, Span};
///
/// let mut index = LineIndex::new("a🦀\r\nb");
/// let from = Position { line: 0, column: 1 };
/// let to = Position { line: 0, column: 3 };
/// let removed = index.span(from..to, Utf16).unwrap();
/// assert_eq!(removed, Span::new(1, 5));
/// index.replace(removed, "x\ny").unwrap();
/// assert_eq!(index.line_span(2), Some(Span::new(6, 7)));
/// ```
#[derive(Debug)]
pub struct LineIndex {
    blocks: Tree<Block>,
    scratch: Vec<Run>,
}

// Store up to 255 consecutive characters of equal width in two bytes.
// Each line terminator is separate so a lookup can stop at either side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Ascii,
    Two,
    Three,
    Four,
    Cr,
    Lf,
    CrLf,
}

#[derive(Clone, Copy, Debug)]
struct Run {
    kind: Kind,
    count: u8,
}

#[derive(Clone, Copy, Debug, Default)]
struct Counts {
    bytes: usize,
    utf16: usize,
    scalars: usize,
    breaks: usize,
}

impl Counts {
    fn units(self, encoding: PositionEncoding) -> usize {
        match encoding {
            PositionEncoding::Utf8 => self.bytes,
            PositionEncoding::Utf16 => self.utf16,
            PositionEncoding::Utf32 => self.scalars,
        }
    }

    fn plus(self, other: Self) -> Self {
        Self {
            bytes: self.bytes + other.bytes,
            utf16: self.utf16 + other.utf16,
            scalars: self.scalars + other.scalars,
            breaks: self.breaks + other.breaks,
        }
    }

    fn minus(self, other: Self) -> Self {
        Self {
            bytes: self.bytes - other.bytes,
            utf16: self.utf16 - other.utf16,
            scalars: self.scalars - other.scalars,
            breaks: self.breaks - other.breaks,
        }
    }
}

impl Kind {
    fn from_byte(b: u8) -> Self {
        match b {
            b'\r' => Self::Cr,
            b'\n' => Self::Lf,
            0..=127 => Self::Ascii,
            128..=223 => Self::Two,
            224..=239 => Self::Three,
            _ => Self::Four,
        }
    }

    fn width(self) -> Counts {
        let (bytes, utf16, scalars, breaks) = match self {
            Self::Ascii => (1, 1, 1, 0),
            Self::Two => (2, 1, 1, 0),
            Self::Three => (3, 1, 1, 0),
            Self::Four => (4, 2, 1, 0),
            Self::Cr | Self::Lf => (1, 1, 1, 1),
            Self::CrLf => (2, 2, 2, 1),
        };
        Counts {
            bytes,
            utf16,
            scalars,
            breaks,
        }
    }
}

impl Run {
    const fn one(kind: Kind) -> Self {
        Self { kind, count: 1 }
    }

    fn counts(self) -> Counts {
        let width = self.kind.width();
        let n = usize::from(self.count);
        Counts {
            bytes: width.bytes * n,
            utf16: width.utf16 * n,
            scalars: width.scalars * n,
            breaks: width.breaks,
        }
    }

    fn push(self, runs: &mut Vec<Self>) {
        if let Some(last) = runs.last_mut() {
            if last.kind == Kind::Cr && self.kind == Kind::Lf {
                last.kind = Kind::CrLf;
                return;
            }
            if last.kind == self.kind
                && self.kind.width().breaks == 0
                && let Some(n) = last.count.checked_add(self.count)
            {
                last.count = n;
                return;
            }
        }
        runs.push(self);
    }

    fn scan(text: &str) -> impl Iterator<Item = Self> + '_ {
        let mut bytes = text.as_bytes();
        core::iter::from_fn(move || {
            let mut run = Self::one(Kind::from_byte(*bytes.first()?));
            if run.kind == Kind::Cr && bytes.get(1) == Some(&b'\n') {
                run.kind = Kind::CrLf;
            }
            let width = run.kind.width();
            let mut end = width.bytes;
            // Advancing by a complete scalar keeps every probe at a UTF-8
            // boundary, including after four-byte characters.
            if width.breaks == 0 {
                while run.count < u8::MAX
                    && end < bytes.len()
                    && Kind::from_byte(bytes[end]) == run.kind
                {
                    end += width.bytes;
                    run.count += 1;
                }
            }
            bytes = &bytes[end..];
            Some(run)
        })
    }

    // A column inside a surrogate pair or a CRLF has no position.
    fn boundary(self, units: usize, encoding: PositionEncoding) -> Option<usize> {
        let width = self.kind.width().units(encoding);
        units.is_multiple_of(width).then_some(units / width)
    }

    fn slice(self, start: usize, end: usize) -> Option<Self> {
        if self.kind == Kind::CrLf && end - start == 1 {
            return Some(Self::one(if start == 0 { Kind::Cr } else { Kind::Lf }));
        }
        let left = self.boundary(start, PositionEncoding::Utf8)?;
        let right = self.boundary(end, PositionEncoding::Utf8)?;
        Some(Self {
            kind: self.kind,
            count: u8::try_from(right - left).ok()?,
        })
    }
}

// Leave room for typing into a block without immediately splitting it.
const TARGET: usize = 48;
const CAPACITY: usize = 64;

#[derive(Debug)]
struct Block {
    runs: [Run; CAPACITY],
    len: usize,
    size: Counts,
}

impl Block {
    fn new(runs: impl Iterator<Item = Run>) -> Self {
        let mut block = Self {
            runs: [Run::one(Kind::Ascii); CAPACITY],
            len: 0,
            size: Counts::default(),
        };
        for run in runs {
            block.runs[block.len] = run;
            block.len += 1;
            block.size = block.size.plus(run.counts());
        }
        block
    }

    fn runs(&self) -> &[Run] {
        &self.runs[..self.len]
    }

    // Keep bytes [start, end) from one boundary block. A byte edit may
    // split a CRLF, but never a multi-byte character.
    fn copy(&self, start: usize, end: usize, out: &mut Vec<Run>) -> Option<()> {
        let mut at = 0;
        for &run in self.runs() {
            let next = at + run.counts().bytes;
            let left = at.max(start);
            let right = next.min(end);
            if left < right {
                let part = if left == at && right == next {
                    run
                } else {
                    run.slice(left - at, right - at)?
                };
                part.push(out);
            }
            at = next;
            if at >= end {
                break;
            }
        }
        Some(())
    }
}

// With 64 blocks, a full page holds roughly 1,500 short ASCII lines.
// Allow a few extra splits in the page before touching its neighbors.
const PAGE: usize = 64;

impl Measured for Block {
    type Sum = Counts;
    const CAPACITY: usize = PAGE + 8;

    fn measure(blocks: &[Self]) -> Counts {
        blocks
            .iter()
            .fold(Counts::default(), |sum, block| sum.plus(block.size))
    }

    fn combine(left: Counts, right: Counts) -> Counts {
        left.plus(right)
    }
}

fn pack(blocks: impl Iterator<Item = Block>) -> Tree<Block> {
    let mut blocks = blocks.peekable();
    Tree::from_leaves(core::iter::from_fn(move || {
        let first = blocks.next()?;
        if blocks.peek().is_none() {
            return Some(alloc::vec![first]);
        }
        let mut rows = Vec::with_capacity(PAGE);
        rows.push(first);
        rows.extend(blocks.by_ref().take(PAGE - 1));
        rows.shrink_to_fit();
        Some(rows)
    }))
}

impl Tree<Block> {
    // Find the first block whose inclusive total passes the target.
    // EOF belongs to the last block, even for the empty document.
    fn locate(&self, passed: impl Fn(Counts) -> bool) -> (usize, Counts, &Block) {
        let mut node = self;
        let mut index = 0;
        let mut base = Counts::default();
        loop {
            match &node.body {
                Body::Branch(children) => {
                    let [left, right] = children.as_ref();
                    let next = base.plus(left.sum);
                    if passed(next) {
                        node = left;
                    } else {
                        base = next;
                        index += left.count;
                        node = right;
                    }
                }
                Body::Leaf(blocks) => {
                    for (i, block) in blocks.iter().enumerate() {
                        let next = base.plus(block.size);
                        if passed(next) || i + 1 == blocks.len() {
                            return (index + i, base, block);
                        }
                        base = next;
                    }
                    unreachable!("the line index always has a block")
                }
            }
        }
    }

    fn replace_blocks(&mut self, range: Range<usize>, runs: &[Run]) {
        // Spread the runs evenly after a split so typing at either end
        // has room to grow. Always keep one block, even for empty text.
        let width = if runs.len() <= CAPACITY {
            CAPACITY
        } else if runs.len() <= 2 * CAPACITY {
            runs.len().div_ceil(2)
        } else {
            TARGET
        };
        let count = runs.len().div_ceil(width).max(1);
        let replacement = || {
            (0..count).map(|i| {
                let part = &runs[i * width..runs.len().min((i + 1) * width)];
                Block::new(part.iter().copied())
            })
        };

        // A keystroke may touch two adjacent pages. Update their paths
        // independently when neither block needs to split or merge.
        if count <= 2 && count == range.len() {
            for (index, new) in range.zip(replacement()) {
                let edited = self.edit_leaf(index..index + 1, |blocks, slot, sum| {
                    let old = &mut blocks[slot.start];
                    *sum = sum.minus(old.size).plus(new.size);
                    *old = new;
                    true
                });
                debug_assert!(edited);
            }
            return;
        }

        let fits = self.edit_leaf(range.clone(), |blocks, range, sum| {
            let len = blocks.len() - range.len() + count;
            if len > Block::CAPACITY {
                return false;
            }
            Self::reserve_leaf(blocks, len);
            blocks.splice(range, replacement());
            *sum = Block::measure(blocks);
            true
        });
        if !fits {
            let (before, rest) = core::mem::take(self).split(range.start);
            let (_, after) = rest.split(range.len());
            let added = pack(replacement());
            *self = Tree::join(Tree::join(before, added), after);
        }
    }
}

impl LineIndex {
    /// Scan an initial snapshot. No reference to the text is kept.
    #[must_use]
    pub fn new(source: &str) -> Self {
        let mut runs = Run::scan(source);
        // The first block also represents EOF in an empty document.
        let first = Block::new(runs.by_ref().take(TARGET));
        let rest = core::iter::from_fn(|| {
            let block = Block::new(runs.by_ref().take(TARGET));
            (block.len != 0).then_some(block)
        });
        let blocks = pack(core::iter::once(first).chain(rest));
        Self {
            blocks,
            scratch: Vec::new(),
        }
    }

    /// Replace a byte span in the current revision. Returns `None` without
    /// changing the index for reversed, out-of-bounds or non-scalar boundaries.
    /// Unlike editor positions, byte edits may split an existing CRLF.
    ///
    /// A local edit updates a logarithmic number of page totals, even
    /// when it splits a block. Unchanged source text is never scanned again.
    pub fn replace(&mut self, removed: Span, inserted: &str) -> Option<()> {
        if removed.start > removed.end || removed.end > self.blocks.sum.bytes {
            return None;
        }
        let kept = self.blocks.sum.bytes - (removed.end - removed.start);
        // Even an all-newline file has one more line than terminators.
        kept.checked_add(inserted.len())?.checked_add(1)?;
        // Include the byte on either side to catch newly joined CR + LF.
        let (first, left, prefix) = self.blocks.locate(|s| s.bytes >= removed.start);
        let (last, right, suffix) = if removed.end < left.bytes + prefix.size.bytes {
            (first, left, prefix)
        } else {
            self.blocks.locate(|s| s.bytes > removed.end)
        };
        let mut scratch = core::mem::take(&mut self.scratch);
        scratch.clear();
        prefix.copy(0, removed.start - left.bytes, &mut scratch)?;
        for run in Run::scan(inserted) {
            run.push(&mut scratch);
        }
        suffix.copy(removed.end - right.bytes, suffix.size.bytes, &mut scratch)?;
        self.blocks.replace_blocks(first..last + 1, &scratch);
        if scratch.capacity() <= 4 * CAPACITY {
            self.scratch = scratch;
        }
        Some(())
    }

    /// Number of lines, including the final line even when empty.
    #[must_use]
    pub fn line_count(&self) -> usize {
        self.blocks.sum.breaks + 1
    }

    // Return both sides of the nth terminator. Line zero begins at byte zero.
    fn start(&self, line: usize) -> Option<(usize, Counts)> {
        if line == 0 {
            return Some((0, Counts::default()));
        }
        let (_, mut base, block) = self.blocks.locate(|s| s.breaks >= line);
        for run in block.runs() {
            let next = base.plus(run.counts());
            if next.breaks == line {
                return Some((base.bytes, next));
            }
            base = next;
        }
        None
    }

    /// Absolute byte span of one line, excluding its terminator.
    #[must_use]
    pub fn line_span(&self, line: usize) -> Option<Span> {
        let start = self.start(line)?.1.bytes;
        let end = self
            .start(line + 1)
            .map_or(self.blocks.sum.bytes, |(end, _)| end);
        Some(Span::new(start, end))
    }

    fn prefix(&self, units: usize, enc: PositionEncoding) -> Option<Counts> {
        let (_, mut base, block) = self.blocks.locate(|s| s.units(enc) > units);
        for &run in block.runs() {
            let next = base.plus(run.counts());
            if next.units(enc) > units {
                let tail = units - base.units(enc);
                if tail == 0 {
                    return Some(base);
                }
                let count = u8::try_from(run.boundary(tail, enc)?).ok()?;
                return Some(base.plus(Run { count, ..run }.counts()));
            }
            base = next;
        }
        (base.units(enc) == units).then_some(base)
    }

    /// Convert a byte boundary to an editor position. EOF is valid.
    #[must_use]
    pub fn position(&self, byte: usize, encoding: PositionEncoding) -> Option<Position> {
        let at = self.prefix(byte, PositionEncoding::Utf8)?;
        let line = at.breaks;
        let column = at.units(encoding) - self.start(line)?.1.units(encoding);
        Some(Position { line, column })
    }

    /// Convert an editor position to an absolute byte offset.
    #[must_use]
    pub fn offset(&self, position: Position, encoding: PositionEncoding) -> Option<usize> {
        let start = self.start(position.line)?.1.units(encoding);
        let at = self.prefix(start.checked_add(position.column)?, encoding)?;
        (at.breaks == position.line).then_some(at.bytes)
    }

    /// Convert a half-open byte span to editor positions.
    #[must_use]
    pub fn range(&self, span: Span, encoding: PositionEncoding) -> Option<Range<Position>> {
        if span.start > span.end {
            return None;
        }
        Some(self.position(span.start, encoding)?..self.position(span.end, encoding)?)
    }

    /// Convert a half-open editor range to a byte span.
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
mod tests;
