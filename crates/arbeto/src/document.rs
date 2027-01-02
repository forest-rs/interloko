//! Incremental parsing of framed regions and growing inputs.

mod anchor;
mod append;
mod batch;
mod diff;
#[cfg(feature = "generated")]
pub(crate) mod generated;
mod pages;
#[cfg(test)]
mod splice_tests;
use crate::grammar::symbols::Shared;
pub use anchor::RegionAnchor;
pub use append::{AppendChange, AppendSession};
pub use batch::RegionBatch;
use diff::Replacement;
pub use diff::{SyntaxChange, SyntaxChangeKind};
use pages::{Pages, Row};

use alloc::{boxed::Box, vec::Vec};
use core::{fmt, ops::Range};

use crate::WorkBudget;
use crate::matcher::{IndexedRule, LocalSyntax, SubtreeIndex, SubtreeWork};
use crate::{
    Parse, ParseError, ParseErrorRef, ParseMetrics, Parser, RecoveryReport, Span, SyntaxNode,
};

/// The current parses of independently delimited regions in one source file.
///
/// The host supplies the ordered region map to [`Self::update`]. For a
/// change confined to one record, use [`Self::replace_region`]. Each
/// region sees its own end of input. Include any delimiter, trivia or lookahead
/// required by the root rule. Gaps belong to the host. If a boundary moves,
/// reframe the affected records with [`Self::splice_regions`]. Never split a single parse
/// where one side could depend on the other.
///
/// For a runtime name, use [`Grammar::root_rule`](crate::Grammar::root_rule)
/// before constructing the document. This distinguishes a configuration
/// error from invalid text in a region.
///
/// A document keeps one parser, one root rule and one parsing mode. Start a new
/// document for a different grammar or dialect. Only syntax is reusable here.
/// A host must still invalidate any semantics that depend on other regions.
///
/// ```rust
/// use arbeto::{Document, Grammar, Span};
///
/// let grammar = Grammar::compile("rule word = [a-z]+").unwrap();
/// let mut doc = Document::new(grammar.parser(), "word");
/// let first = doc.update(0, "oak|?", &[Span::new(0, 3), Span::new(4, 5)]).unwrap();
/// let edit = doc.replace_region(first.revision, 0, "cedar").unwrap();
/// assert_eq!(edit.parsed, 0..1);
/// assert_eq!(edit.reused_bytes, 1);
///
/// // The second record was reused. Its diagnostic moved with it.
/// let tail = doc.region(1).unwrap();
/// assert_eq!(tail.errors().next().unwrap().span, Span::new(6, 7));
/// assert_eq!(doc.regions().filter(|r| r.has_errors()).count(), 1);
/// ```
#[doc = ""]
#[doc = include_str!("../doc/edits.md")]
pub struct Document<'a, 'g> {
    parser: Parser<'a, 'g>,
    rule: &'g str,
    mode: Mode,
    #[cfg(feature = "generated")]
    generated: Option<alloc::boxed::Box<dyn generated::RegionParser>>,
    scratch: SubtreeWork,
    revision: u64,
    identity: Option<Shared<()>>,
    // Keep whole-region reuse accounting independent of unchanged input.
    bytes: usize,
    nodes: usize,
    source_len: usize,
    regions: Pages<'g>,
}

#[derive(Clone, Copy)]
enum Mode {
    Inspect,
    Recover,
    Subtrees(IndexedRule),
}

/// An owned region, returned by [`AppendSession::finish`].
#[derive(Debug)]
pub struct Region<'g> {
    tree: LocalSyntax<'g>,
    index: SubtreeIndex,
    /// Diagnostics in source order, including any unparsed suffix.
    pub errors: Vec<ParseError<'g>>,
    /// Work when this region was last parsed, even if it has since moved.
    pub metrics: ParseMetrics,
    /// Recovery work when this region was last parsed.
    pub recovery: RecoveryReport<'g>,
}

impl<'g> Region<'g> {
    /// The entire region, including trivia and damaged bytes.
    #[must_use]
    pub fn root(&self) -> SyntaxNode<'_, 'g, '_> {
        self.tree.root_at(0)
    }

    fn from_parse(parse: Parse<'g, '_>, index: SubtreeIndex) -> Self {
        let (tree, errors, metrics, recovery) = parse.into_parts();
        Self {
            tree,
            index,
            errors,
            metrics,
            recovery,
        }
    }
}

// Ordinary records have neither diagnostics nor a subtree index. Keep
// their page slots small even if a grammar error carries rich context.
#[derive(Debug)]
struct Record<'g> {
    tree: LocalSyntax<'g>,
    metrics: ParseMetrics,
    details: Option<Box<Details<'g>>>,
}

#[derive(Debug)]
struct Details<'g> {
    errors: Vec<ParseError<'g>>,
    recovery: RecoveryReport<'g>,
    index: SubtreeIndex,
}

static CLEAN: RecoveryReport<'static> = RecoveryReport::new(usize::MAX);

impl<'g> Record<'g> {
    fn from_parse(parse: Parse<'g, '_>, index: Option<SubtreeIndex>) -> Self {
        let (tree, errors, metrics, recovery) = parse.into_parts();
        let details = (index.is_some() || !errors.is_empty() || recovery != CLEAN).then(|| {
            Box::new(Details {
                errors,
                recovery,
                index: index.unwrap_or_default(),
            })
        });
        Self {
            tree,
            metrics,
            details,
        }
    }

    fn root(&self) -> SyntaxNode<'_, 'g, '_> {
        self.tree.root_at(0)
    }

    fn errors(&self) -> &[ParseError<'g>] {
        self.details.as_ref().map_or(&[], |d| &d.errors)
    }

    fn has_errors(&self) -> bool {
        !self.errors().is_empty()
    }

    fn view(&self, end: usize) -> RegionView<'_, 'g> {
        RegionView {
            region: self,
            offset: end - self.root().text().len(),
        }
    }
}

/// One region at its file position in the current document revision.
///
/// Copying a view borrows the same syntax and diagnostics. Reading a span
/// never changes the document or allocates a new tree.
#[derive(Clone, Copy, Debug)]
pub struct RegionView<'a, 'g> {
    region: &'a Record<'g>,
    offset: usize,
}

impl<'a, 'g> RegionView<'a, 'g> {
    /// The entire region, including trivia and damaged bytes, in file coordinates.
    #[must_use]
    pub fn root(self) -> SyntaxNode<'a, 'g, 'a> {
        self.region.tree.root_at(self.offset)
    }

    /// Whether any input in this region was rejected or recovered.
    #[must_use]
    pub fn has_errors(self) -> bool {
        self.region.has_errors()
    }

    /// Diagnostics in source order. Only the span is translated. The
    /// expected fragments borrow the stored error without cloning it.
    pub fn errors(
        self,
    ) -> impl ExactSizeIterator<Item = ParseErrorRef<'a, 'g>> + DoubleEndedIterator {
        self.region.errors().iter().map(move |error| {
            let Span { start, end } = error.span;
            ParseErrorRef {
                span: Span::new(self.offset + start, self.offset + end),
                expected: &error.expected,
                primary: error.primary,
            }
        })
    }

    /// Parser work when this region was last parsed.
    #[must_use]
    pub fn metrics(self) -> &'a ParseMetrics {
        &self.region.metrics
    }

    /// Recovery work when this region was last parsed.
    #[must_use]
    pub fn recovery(self) -> &'a RecoveryReport<'g> {
        self.region.details.as_ref().map_or(&CLEAN, |d| &d.recovery)
    }
}

/// Work performed by one accepted document update. Ranges count regions.
/// Unchanged syntax outside the parsed window can still have new file offsets.
/// Read its current span before updating any external source maps.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DocumentChange {
    // Only explicit, identity-preserving edits carry the document token.
    identity: Option<Shared<()>>,
    /// Revision to supply to the next update.
    pub revision: u64,
    /// Region indices retired from the previous revision.
    pub replaced: Range<usize>,
    /// Region indices parsed in the new revision. Empty for a pure deletion or relocation.
    pub parsed: Range<usize>,
    /// Total source bytes submitted to the parser.
    pub parsed_bytes: usize,
    /// Total source bytes kept without parsing.
    pub reused_bytes: usize,
    /// Complete subtrees copied inside changed regions, excluding whole-region reuse.
    pub reused_subtrees: usize,
    /// Indexed elements reused, including entire regions and copied subtrees.
    pub reused_nodes: usize,
}

/// An update rejected before changing the document. Syntax errors belong
/// to [`RegionView::errors`] and do not reject an update.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DocumentError {
    /// The proposed change was based on another revision.
    StaleRevision {
        /// Revision supplied by the caller.
        supplied: u64,
        /// Current document revision.
        current: u64,
    },
    /// The span overlaps an earlier region, is reversed, extends beyond
    /// the file, or splits a UTF-8 scalar.
    InvalidRegion {
        /// Zero-based position in the proposed region map.
        index: usize,
        /// Offending file byte range.
        span: Span,
    },
    /// A single-region replacement named a missing record.
    UnknownRegion {
        /// Zero-based position in the current region map.
        index: usize,
    },
    /// The old region range and removed byte window disagree.
    InvalidSplice {
        /// First region to replace.
        start: usize,
        /// Exclusive region bound.
        end: usize,
        /// Old file bytes to replace.
        removed: Span,
    },
    /// Growing a record would overflow the document's byte coordinates.
    OffsetOverflow,
    /// The revision counter cannot advance. Start a new document.
    RevisionExhausted,
    /// The shared operation budget was exhausted before publication.
    WorkLimit {
        /// Absolute byte position of the denied operation.
        offset: usize,
    },
    /// The host cancelled this update before publication.
    Cancelled {
        /// Absolute byte position where the parser polled.
        offset: usize,
    },
    /// A generated parser stopped before the update could commit.
    /// Ordinary mismatches instead produce region diagnostics.
    #[cfg(feature = "generated")]
    Generated(crate::ReduceError<core::convert::Infallible>),
}

impl DocumentError {
    fn interruption(error: crate::ReduceError<core::convert::Infallible>) -> Self {
        match error {
            crate::ReduceError::WorkLimit { offset } => Self::WorkLimit { offset },
            crate::ReduceError::Cancelled { offset } => Self::Cancelled { offset },
            crate::ReduceError::OffsetOverflow => Self::OffsetOverflow,
            _ => unreachable!("budget checks cannot report a grammar error"),
        }
    }
}

impl fmt::Display for DocumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleRevision { supplied, current } => {
                write!(f, "expected revision {current}, got {supplied}")
            }
            Self::InvalidRegion { index, span } => {
                write!(f, "invalid region {index} at {}..{}", span.start, span.end)
            }
            Self::UnknownRegion { index } => write!(f, "unknown region {index}"),
            Self::InvalidSplice {
                start,
                end,
                removed,
            } => write!(
                f,
                "cannot replace regions {start}..{end} at bytes {}..{}",
                removed.start, removed.end
            ),
            Self::WorkLimit { offset } => write!(f, "work limit reached at byte {offset}"),
            Self::Cancelled { offset } => write!(f, "edit cancelled at byte {offset}"),
            Self::OffsetOverflow => f.write_str("document offset overflow"),
            #[cfg(feature = "generated")]
            Self::Generated(error) => error.fmt(f),
            Self::RevisionExhausted => f.write_str("document revision exhausted"),
        }
    }
}

impl core::error::Error for DocumentError {
    #[cfg(feature = "generated")]
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Generated(error) => Some(error),
            _ => None,
        }
    }
}

impl<'a, 'g> Document<'a, 'g> {
    /// Start at revision zero. Each new region uses [`Parser::inspect`].
    #[must_use]
    pub fn new(parser: Parser<'a, 'g>, rule: &'g str) -> Self {
        Self {
            parser,
            rule,
            mode: Mode::Inspect,
            #[cfg(feature = "generated")]
            generated: None,
            scratch: SubtreeWork::default(),
            revision: 0,
            identity: None,
            bytes: 0,
            nodes: 0,
            source_len: 0,
            regions: Pages::default(),
        }
    }

    /// Track successful calls to `item` for reuse within changed regions.
    ///
    /// Pick a meaningful unit such as a statement or a declaration. Only
    /// calls that produce one nonempty subtree can be reused. A rule that
    /// inlines several children has no single subtree to retain. Returns
    /// `None` if either rule is unknown or requires arguments.
    ///
    /// This enables read tracing and stores an index per region. Matching
    /// still starts at the root. The parser can skip the body of a call
    /// when its examined input, including any EOF probe, is unchanged.
    /// It copies the corresponding entries into the new flat syntax tree.
    /// The document keeps buffer capacity across updates. [`Self::compact`]
    /// releases unused capacity after a large edit. If the matcher has to break
    /// a recursion cycle at the same position, it falls back to full
    /// inspection and discards the region's index.
    #[must_use]
    pub fn with_subtrees(parser: Parser<'a, 'g>, rule: &str, item: &str) -> Option<Self> {
        Self::indexed(parser, rule, item, false)
    }

    /// Recover incomplete input while reusing intact calls to `item`.
    ///
    /// This combines [subtree indexing](Self::with_subtrees) with
    /// [recovery](Self::recovering). The parser revisits any enclosing
    /// subtree containing a missing or skipped token, even when its text
    /// is unchanged. Each revision therefore diagnoses it with the current
    /// offsets and the same per-region allowance as a fresh parse.
    #[must_use]
    pub fn recovering_with_subtrees(
        parser: Parser<'a, 'g>,
        rule: &str,
        item: &str,
    ) -> Option<Self> {
        Self::indexed(parser, rule, item, true)
    }

    fn indexed(parser: Parser<'a, 'g>, rule: &str, item: &str, recover: bool) -> Option<Self> {
        let rule = parser.grammar().root_rule(rule).ok()?;
        let target = parser.grammar().effective_rule(item)?;
        if !target.rule.params.is_empty() {
            return None;
        }
        Some(Self {
            mode: Mode::Subtrees(IndexedRule {
                id: target.declaration_id,
                recover,
            }),
            ..Self::new(parser, rule)
        })
    }

    /// Use [`Parser::parse_recovering`] instead. The parser's configured
    /// recovery allowance applies independently to each region.
    #[must_use]
    pub fn recovering(parser: Parser<'a, 'g>, rule: &'g str) -> Self {
        Self {
            mode: Mode::Recover,
            ..Self::new(parser, rule)
        }
    }

    /// Current revision, starting at zero. Each accepted update advances it once.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// File length in bytes after the last accepted edit, including all gaps.
    /// An empty document starts at zero before its first update.
    #[must_use]
    pub fn source_len(&self) -> usize {
        self.source_len
    }

    /// Look up a region by its index in this revision in logarithmic time.
    #[must_use]
    pub fn region(&self, index: usize) -> Option<RegionView<'_, 'g>> {
        let (region, end) = self.regions.get(index)?;
        Some(region.view(end))
    }

    /// Visit every region in source order in linear time, including gaps
    /// in the offsets. For random access use [`Self::region`].
    pub fn regions(&self) -> impl ExactSizeIterator<Item = RegionView<'_, 'g>> {
        let mut end = 0;
        self.regions.iter::<false>().map(move |row| {
            end += row.width;
            row.region.view(end)
        })
    }

    /// Visit regions with diagnostics in source order, skipping clean subtrees.
    ///
    /// The iterator's length is the number of affected regions, even when
    /// one region has several errors. Reading it takes constant time.
    /// Use [`RegionView::errors`] for the diagnostics at current file offsets.
    pub fn error_regions(&self) -> impl ExactSizeIterator<Item = RegionView<'_, 'g>> {
        let mut matches = self.regions.selected(pages::Query::Errors);
        (0..self.regions.error_count()).map(move |_| matches.next().expect("counted error region"))
    }

    /// Visit complete regions overlapping a byte window in source order.
    ///
    /// The window can start or end in a gap or outside the file. Only
    /// regions sharing bytes with it are returned, as in [`Span::intersect`].
    /// Empty windows and empty regions never match. The search skips
    /// subtrees outside the window, so a viewport near the end of the file
    /// does not require walking all preceding records.
    pub fn regions_in(&self, window: Span) -> impl Iterator<Item = RegionView<'_, 'g>> {
        self.regions.selected(pages::Query::Window(window))
    }

    /// Release spare region, source, syntax and index capacity and drop
    /// parser and edit scratch space. Current syntax stays valid.
    pub fn compact(&mut self) {
        self.regions.compact();
        #[cfg(feature = "generated")]
        if let Some(parser) = &mut self.generated {
            parser.release();
        }
        self.parser.release_storage();
        self.scratch = SubtreeWork::default();
    }

    /// Replace the framed input at `revision`. The source and spans are borrowed
    /// for this call only. Spans are absolute UTF-8 byte ranges into `source`.
    ///
    /// Reuse the longest byte-identical prefix and suffix of whole regions,
    /// shifting their diagnostics and roots. [`Self::with_subtrees`] also
    /// pairs changed regions by position when the window has the same number
    /// of regions in both revisions. Other regions are parsed from scratch.
    /// Rebuilding the position index takes linear time in the number of
    /// regions. Comparison can read all framed bytes. Gaps are never copied.
    /// Rejected updates leave the revision, syntax and diagnostics unchanged.
    pub fn update(
        &mut self,
        revision: u64,
        source: &str,
        spans: &[Span],
    ) -> Result<DocumentChange, DocumentError> {
        self.update_inner(revision, source, spans, None)
    }

    /// Update a snapshot under one work allowance for all changed records.
    /// Matching, recovery and diagnostics share this budget. Framing,
    /// snapshot comparison and position maintenance are outside it.
    pub fn update_with_budget(
        &mut self,
        revision: u64,
        source: &str,
        spans: &[Span],
        work: &WorkBudget<'_>,
    ) -> Result<DocumentChange, DocumentError> {
        self.update_inner(revision, source, spans, Some(work))
    }

    fn update_inner(
        &mut self,
        revision: u64,
        source: &str,
        spans: &[Span],
        work: Option<&WorkBudget<'_>>,
    ) -> Result<DocumentChange, DocumentError> {
        if let Some(work) = work {
            work.check().map_err(DocumentError::interruption)?;
        }
        let revision = self.next_revision(revision)?;
        validate(source, spans)?;
        if self.regions.len() == 0 {
            return self.load_snapshot(revision, source, spans, work);
        }
        let same = |(old, span): &(&Row<'g>, &Span)| {
            old.region.root().text() == &source[span.start..span.end]
        };
        let mut end = 0;
        let mut same_positions = true;
        let prefix = self
            .regions
            .iter::<false>()
            .zip(spans)
            .take_while(|pair| {
                end += pair.0.width;
                same_positions &= pair.1.end == end;
                same(pair)
            })
            .count();
        if same_positions && prefix == self.regions.len() && prefix == spans.len() {
            self.source_len = source.len();
            let change = self.begin_change(revision, prefix..prefix, 0);
            return Ok(self.finish_change(change));
        }
        let suffix = self
            .regions
            .iter::<true>()
            .take(self.regions.len() - prefix)
            .zip(spans[prefix..].iter().rev())
            .take_while(same)
            .count();
        let replaced = prefix..self.regions.len() - suffix;
        let changed = &spans[prefix..spans.len() - suffix];
        // Even reused regions may have new gaps. Set all widths together
        // after successful parsing to avoid mixing old and new coordinates.
        let change = self.replace_window(
            revision,
            replaced,
            changed
                .iter()
                .map(|s| (0, s.start, &source[s.start..s.end])),
            None,
            work,
        )?;
        let mut prev = 0;
        let mut spans = spans.iter();
        self.regions.edit(0..self.regions.len(), &mut |row| {
            let end = spans.next().unwrap().end;
            row.width = end - prev;
            prev = end;
        });
        self.source_len = source.len();
        Ok(change)
    }

    /// Insert, delete, split or join complete regions without a full snapshot.
    ///
    /// `range` selects old region indices. `removed` is the old file byte
    /// range, including any separators being replaced. It must cover all
    /// selected regions and cannot cut into their neighbors. For an
    /// insertion both ranges may be empty. The new `spans` are relative
    /// to `inserted`, not to the file. Bytes between them are host-owned gaps.
    ///
    /// The host guarantees that edits in gaps respect UTF-8 boundaries and
    /// that the new regions are independent. Only supplied regions are
    /// parsed. Index work is logarithmic plus the size of the changed window.
    /// A bad range, stale revision or generated parser stop leaves the
    /// document unchanged. Syntax errors stay attached to their regions.
    ///
    /// ```rust
    /// use arbeto::{Document, Grammar, Span};
    /// let grammar = Grammar::compile("rule word = [a-z]+")?;
    /// let mut doc = Document::new(grammar.parser(), "word");
    /// doc.update(0, "oak|?", &[Span::new(0, 3), Span::new(4, 5)])?;
    /// let edit = doc.splice_regions(1, 1..1, Span::new(4, 4), "elm|", &[Span::new(0, 3)])?;
    /// assert_eq!(edit.parsed, 1..2);
    /// assert_eq!(doc.source_len(), 9);
    /// assert_eq!(doc.region(2).unwrap().errors().next().unwrap().span, Span::new(8, 9));
    /// doc.splice_regions(2, 1..2, Span::new(4, 8), "", &[])?;
    /// assert_eq!(doc.region(1).unwrap().root().span(), Span::new(4, 5));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn splice_regions(
        &mut self,
        revision: u64,
        range: Range<usize>,
        removed: Span,
        inserted: &str,
        spans: &[Span],
    ) -> Result<DocumentChange, DocumentError> {
        self.splice(revision, range, removed, inserted, spans, None)
    }

    /// Like [`Self::splice_regions`] with a shared parser budget. Stage all
    /// incoming records before publication, even for a same-size splice.
    pub fn splice_regions_with_budget(
        &mut self,
        revision: u64,
        range: Range<usize>,
        removed: Span,
        inserted: &str,
        spans: &[Span],
        work: &WorkBudget<'_>,
    ) -> Result<DocumentChange, DocumentError> {
        self.splice(revision, range, removed, inserted, spans, Some(work))
    }

    fn splice(
        &mut self,
        revision: u64,
        range: Range<usize>,
        removed: Span,
        inserted: &str,
        spans: &[Span],
        work: Option<&WorkBudget<'_>>,
    ) -> Result<DocumentChange, DocumentError> {
        if let Some(work) = work {
            work.check().map_err(DocumentError::interruption)?;
        }
        let revision = self.next_revision(revision)?;
        let invalid = DocumentError::InvalidSplice {
            start: range.start,
            end: range.end,
            removed,
        };
        if range.start > range.end
            || range.end > self.regions.len()
            || removed.start > removed.end
            || removed.end > self.source_len
        {
            return Err(invalid);
        }
        let before = range
            .start
            .checked_sub(1)
            .map_or(0, |i| self.regions.get(i).unwrap().1);
        let after = self.region(range.end).map(|r| r.root().span());
        if removed.start < before
            || after.is_some_and(|s| removed.end > s.start)
            || (!range.is_empty()
                && (removed.start > self.region(range.start).unwrap().root().span().start
                    || removed.end < self.regions.get(range.end - 1).unwrap().1))
        {
            return Err(invalid);
        }
        validate(inserted, spans)?;
        let len = (self.source_len - (removed.end - removed.start))
            .checked_add(inserted.len())
            .ok_or(DocumentError::OffsetOverflow)?;
        let last = spans.last().map_or(before, |s| removed.start + s.end);
        // Include any trailing gap in the unchanged neighbor's weight.
        let following =
            after.map(|s| (removed.start + inserted.len() - last) + (s.end - removed.end));
        let mut prev = before;
        let inputs = spans.iter().map(|s| {
            let end = removed.start + s.end;
            let width = end - prev;
            prev = end;
            (width, removed.start + s.start, &inserted[s.start..s.end])
        });
        let mut change = self.replace_window(revision, range, inputs, following, work)?;
        change.identity = self.identity.clone();
        self.source_len = len;
        Ok(change)
    }

    /// Find the unique region that contains an edit in the current revision.
    ///
    /// `removed` is the file byte range to replace, empty for an insertion.
    /// An insertion can belong to either endpoint of a region. Returns `None`
    /// at shared insertion points, in gaps, across regions or for invalid
    /// UTF-8 ranges. Searches the ordered region spans in logarithmic time.
    ///
    /// This checks coordinates only. Use [`Self::replace_region`] if the edit
    /// preserves framing, or [`Self::splice_regions`] when boundaries move.
    #[must_use]
    pub fn region_for_edit(&self, removed: Span) -> Option<usize> {
        // A deletion starting at a shared boundary belongs to the right
        // region. For an insertion keep the left candidate to detect ties.
        let index = self.regions.candidate(removed);
        let root = self.region(index)?.root();
        let start = root.span().start;
        root.text()
            .get(removed.start.checked_sub(start)?..removed.end.checked_sub(start)?)?;
        if removed.is_empty()
            && self
                .region(index + 1)
                .is_some_and(|next| next.root().span().start == removed.start)
        {
            return None;
        }
        Some(index)
    }

    /// Replace one complete region at its current file offset.
    ///
    /// The host guarantees that all gaps, other records and delimiters outside
    /// the region are unchanged. If the edit may change framing, use
    /// [`Self::splice_regions`] with the new framing. A length change shifts later
    /// spans and diagnostics by updating a logarithmic number of index
    /// entries. No later records or diagnostics are visited.
    /// Generated parsers also look up the region start for absolute errors.
    /// A same-length edit leaves the position index unchanged. Identical text
    /// advances the revision without parsing.
    pub fn replace_region(
        &mut self,
        revision: u64,
        index: usize,
        text: &str,
    ) -> Result<DocumentChange, DocumentError> {
        self.replace(revision, index, text, false, None)
            .map(|(change, _)| change)
    }

    /// Replace one record under a shared work allowance. A generated
    /// mismatch uses the remaining allowance for interpreted diagnostics
    /// and recovery. A stop leaves the previous revision and anchors intact.
    pub fn replace_region_with_budget(
        &mut self,
        revision: u64,
        index: usize,
        text: &str,
        work: &WorkBudget<'_>,
    ) -> Result<DocumentChange, DocumentError> {
        self.replace(revision, index, text, false, Some(work))
            .map(|(change, _)| change)
    }

    /// Like [`Self::replace_region`], also compare the old and new syntax.
    ///
    /// Identical text returns `None`. Otherwise the comparison walks only
    /// this record, in linear time with temporary space proportional to tree
    /// depth. It borrows both trees before overwriting the old buffers.
    pub fn replace_region_with_diff(
        &mut self,
        revision: u64,
        index: usize,
        text: &str,
    ) -> Result<(DocumentChange, Option<SyntaxChange>), DocumentError> {
        self.replace(revision, index, text, true, None)
    }

    fn replace(
        &mut self,
        revision: u64,
        index: usize,
        text: &str,
        compare: bool,
        work: Option<&WorkBudget<'_>>,
    ) -> Result<(DocumentChange, Option<SyntaxChange>), DocumentError> {
        let revision = self.next_revision(revision)?;
        let (region, end) = self
            .regions
            .get(index)
            .ok_or(DocumentError::UnknownRegion { index })?;
        let old = region.root();
        if let Some(work) = work {
            work.check().map_err(DocumentError::interruption)?;
        }
        if old.text() == text {
            let end = self.regions.len();
            let mut change = self.begin_change(revision, end..end, 0);
            change.identity = self.identity.clone();
            return Ok((self.finish_change(change), None));
        }
        let len = old.text().len();
        let new_len = (self.source_len - len)
            .checked_add(text.len())
            .ok_or(DocumentError::OffsetOverflow)?;
        let reused_nodes = self.nodes - old.subtree_len();
        self.scratch.nodes = 0;
        self.scratch.reused = 0;
        let edit = Replacement {
            text,
            start: end - len,
            compare,
            work,
        };
        let (nodes, difference) = self.regions.edit_one(index, |row| {
            #[cfg(feature = "generated")]
            if let Some(engine) = self.generated.as_mut() {
                let difference = generated::replace(
                    self.mode,
                    &mut **engine,
                    &mut self.parser,
                    self.rule,
                    &mut row.region,
                    &edit,
                )?;
                row.width = row.width - len + text.len();
                return Ok::<_, DocumentError>((row.region.root().subtree_len(), difference));
            }
            let difference = self.mode.replace(
                &mut self.parser,
                self.rule,
                &mut self.scratch,
                &mut row.region,
                &edit,
            )?;
            row.width = row.width - len + text.len();
            Ok::<_, DocumentError>((row.region.root().subtree_len(), difference))
        })?;
        self.source_len = new_len;
        let reused_bytes = self.bytes - len;
        self.revision = revision;
        self.bytes = reused_bytes + text.len();
        self.nodes = reused_nodes + nodes;
        Ok((
            DocumentChange {
                identity: self.identity.clone(),
                revision,
                replaced: index..index + 1,
                parsed: index..index + 1,
                parsed_bytes: text.len(),
                reused_bytes,
                reused_nodes: reused_nodes + self.scratch.nodes,
                reused_subtrees: self.scratch.reused,
            },
            difference,
        ))
    }

    fn next_revision(&self, revision: u64) -> Result<u64, DocumentError> {
        if revision != self.revision {
            return Err(DocumentError::StaleRevision {
                supplied: revision,
                current: self.revision,
            });
        }
        revision
            .checked_add(1)
            .ok_or(DocumentError::RevisionExhausted)
    }

    fn parse_record(
        &mut self,
        text: &str,
        start: usize,
        work: Option<&WorkBudget<'_>>,
    ) -> Result<Record<'g>, DocumentError> {
        #[cfg(feature = "generated")]
        if self.generated.is_some() {
            return self.generate(text, start, work);
        }
        self.mode.parse(
            &mut self.parser,
            self.rule,
            &mut self.scratch,
            text,
            work.map(|w| (start, w)),
        )
    }

    fn replace_window<'s>(
        &mut self,
        revision: u64,
        replaced: Range<usize>,
        mut inputs: impl ExactSizeIterator<Item = (usize, usize, &'s str)>,
        following: Option<usize>,
        work: Option<&WorkBudget<'_>>,
    ) -> Result<DocumentChange, DocumentError> {
        let change = self.begin_change(revision, replaced.clone(), inputs.len());
        if work.is_none()
            && matches!(self.mode, Mode::Subtrees(_))
            && inputs.len() == replaced.len()
        {
            let end = replaced.end + usize::from(following.is_some());
            self.regions.edit(replaced.start..end, &mut |row| {
                if let Some((width, _, input)) = inputs.next() {
                    self.mode
                        .replace(
                            &mut self.parser,
                            self.rule,
                            &mut self.scratch,
                            &mut row.region,
                            &Replacement {
                                text: input,
                                start: 0,
                                compare: false,
                                work: None,
                            },
                        )
                        .expect("unbudgeted indexed replacement");
                    row.width = width;
                } else {
                    row.width = following.unwrap();
                }
            });
        } else if !replaced.is_empty() || inputs.len() != 0 {
            // Stage before splitting the old tree. A late parser stop must
            // leave every earlier record and its coordinates untouched.
            let added = Pages::build(inputs.len(), &mut || {
                let (width, start, text) = inputs.next().unwrap();
                let region = self.parse_record(text, start, work)?;
                Ok::<_, DocumentError>(Row { width, region })
            })?;
            self.regions.splice(replaced, added, following);
        } else if let Some(width) = following {
            self.regions.edit_one(replaced.end, |row| row.width = width);
        }
        Ok(self.finish_change(change))
    }

    // Measure the retiring window before replacing any of its trees.
    fn begin_change(
        &mut self,
        revision: u64,
        replaced: Range<usize>,
        count: usize,
    ) -> DocumentChange {
        let mut reused_bytes = self.bytes;
        let mut reused_nodes = self.nodes;
        self.regions.edit(replaced.clone(), &mut |row| {
            reused_bytes -= row.region.root().text().len();
            reused_nodes -= row.region.root().subtree_len();
        });
        self.scratch.nodes = 0;
        self.scratch.reused = 0;
        DocumentChange {
            identity: None,
            revision,
            parsed: replaced.start..replaced.start + count,
            replaced,
            parsed_bytes: 0,
            reused_bytes,
            reused_nodes,
            reused_subtrees: 0,
        }
    }

    fn finish_change(&mut self, mut change: DocumentChange) -> DocumentChange {
        self.revision = change.revision;
        self.nodes = change.reused_nodes;
        self.regions.edit(change.parsed.clone(), &mut |row| {
            change.parsed_bytes += row.region.root().text().len();
            self.nodes += row.region.root().subtree_len();
        });
        self.bytes = change.reused_bytes + change.parsed_bytes;
        change.reused_nodes += self.scratch.nodes;
        change.reused_subtrees = self.scratch.reused;
        change
    }
}

// Validated regions are disjoint, so their total cannot exceed the file length.
fn validate(source: &str, spans: &[Span]) -> Result<usize, DocumentError> {
    let mut bytes = 0;
    let mut end = 0;
    for (index, &span) in spans.iter().enumerate() {
        if span.start < end || source.get(span.start..span.end).is_none() {
            return Err(DocumentError::InvalidRegion { index, span });
        }
        bytes += span.end - span.start;
        end = span.end;
    }
    Ok(bytes)
}

// Work stops need absolute positions. Retained diagnostics move with the record.
fn local<'g, 's>(
    mut parse: Parse<'g, 's>,
    work: Option<(usize, &WorkBudget<'_>)>,
) -> Parse<'g, 's> {
    if let Some((start, _)) = work {
        for error in &mut parse.errors {
            error.span.start -= start;
            error.span.end -= start;
        }
    }
    parse
}

impl Mode {
    fn parse<'g>(
        self,
        parser: &mut Parser<'_, 'g>,
        rule: &'g str,
        scratch: &mut SubtreeWork,
        text: &str,
        work: Option<(usize, &WorkBudget<'_>)>,
    ) -> Result<Record<'g>, DocumentError> {
        let (parse, index) = match self {
            Self::Subtrees(item) => {
                let (parse, index) = parser
                    .inspect_edit(rule, text, work, item, scratch, None)
                    .map_err(DocumentError::interruption)?;
                (parse, Some(index))
            }
            Self::Inspect | Self::Recover => (self.inspect(parser, rule, text, work)?, None),
        };
        Ok(Record::from_parse(local(parse, work), index))
    }

    fn inspect<'g, 's>(
        self,
        parser: &mut Parser<'_, 'g>,
        rule: &'g str,
        text: &'s str,
        work: Option<(usize, &WorkBudget<'_>)>,
    ) -> Result<Parse<'g, 's>, DocumentError> {
        match (self, work) {
            (Self::Inspect, None) => Ok(parser.inspect(rule, text, 0)),
            (Self::Recover, None) => Ok(parser.parse_recovering(rule, text, 0)),
            (Self::Inspect, Some((start, w))) => parser
                .inspect_with_budget(rule, text, start, w)
                .map_err(DocumentError::interruption),
            (Self::Recover, Some((start, w))) => parser
                .parse_recovering_with_budget(rule, text, start, w)
                .map_err(DocumentError::interruption),
            (Self::Subtrees(_), _) => unreachable!("indexed records require an edit index"),
        }
    }

    fn replace<'g>(
        self,
        parser: &mut Parser<'_, 'g>,
        rule: &'g str,
        scratch: &mut SubtreeWork,
        region: &mut Record<'g>,
        edit: &Replacement<'_>,
    ) -> Result<Option<SyntaxChange>, DocumentError> {
        let text = edit.text;
        let work = edit.work.map(|w| (edit.start, w));
        if let Self::Subtrees(item) = self {
            let details = region.details.as_mut().expect("indexed record");
            let previous = crate::matcher::Previous::edit(&region.tree, &details.index, text);
            let (parse, index) = parser
                .inspect_edit(rule, text, work, item, scratch, Some(previous))
                .map_err(DocumentError::interruption)?;
            let parse = local(parse, work);
            let difference = edit.difference(region.tree.root_at(0), parse.root());
            (details.errors, region.metrics, details.recovery) =
                scratch.replace(&mut region.tree, &mut details.index, parse, index);
            Ok(difference)
        } else {
            let next = self.parse(parser, rule, scratch, text, work)?;
            let difference = edit.difference(region.root(), next.root());
            *region = next;
            Ok(difference)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Grammar, SyntaxKind};
    use alloc::vec;

    pub(super) fn compare(doc: &Document<'_, '_>, source: &str, spans: &[Span]) {
        assert_eq!(
            doc.bytes,
            spans.iter().map(|s| s.end - s.start).sum::<usize>()
        );
        assert_eq!(
            doc.nodes,
            doc.regions().map(|r| r.root().subtree_len()).sum::<usize>()
        );
        let mut fresh = doc.parser.grammar().parser();
        assert_eq!(doc.regions().len(), spans.len());
        for (region, span) in doc.regions().zip(spans) {
            let input = &source[span.start..span.end];
            fresh.set_recovery_limit(region.recovery().limit);
            let expected = if matches!(
                doc.mode,
                Mode::Recover | Mode::Subtrees(IndexedRule { recover: true, .. })
            ) {
                fresh.parse_recovering(doc.rule, input, span.start)
            } else {
                fresh.inspect(doc.rule, input, span.start)
            };
            assert_eq!(region.root(), expected.root());
            assert!(region.errors().eq(&expected.errors));
            if !matches!(doc.mode, Mode::Subtrees(_)) {
                assert_eq!(region.metrics(), &expected.metrics);
            }
            assert_eq!(region.recovery(), &expected.recovery);
            for node in region.root().walk() {
                assert_eq!(node.subtree_len(), node.walk().count());
            }
        }
    }

    #[test]
    fn clean_records_share_the_empty_report_but_keep_configured_limits() {
        let grammar = Grammar::compile("rule word = [a-z]+").unwrap();
        let mut doc = Document::new(grammar.parser(), "word");
        doc.update(0, "a?", &[Span::new(0, 1), Span::new(1, 2)])
            .unwrap();
        assert!(doc.regions.get(0).unwrap().0.details.is_none());
        assert!(doc.regions.get(1).unwrap().0.details.is_some());
        doc.replace_region(1, 1, "ok").unwrap();
        assert!(doc.regions.get(1).unwrap().0.details.is_none());
        assert!(core::ptr::eq(
            doc.region(0).unwrap().recovery(),
            doc.region(1).unwrap().recovery()
        ));
        let mut parser = grammar.parser();
        parser.set_recovery_limit(7);
        let mut recovering = Document::recovering(parser, "word");
        recovering.update(0, "a", &[Span::new(0, 1)]).unwrap();
        assert_eq!(recovering.region(0).unwrap().recovery().limit, 7);
    }

    #[test]
    fn changed_region_reuses_siblings_and_keeps_their_metadata() {
        let grammar = Grammar::compile(
            "rule root = item+
             rule item = value:word `;` #decl => take()
             rule word token = [a-z]+
             rule trivia raw = [ ]+ #space | `/*` until(`*/`) `*/` #comment",
        )
        .unwrap();
        let mut doc = Document::with_subtrees(grammar.parser(), "root", "item").unwrap();
        for (source, expected) in [
            ("a; b; c /*π*/;", 0),
            ("a; longer; c /*π*/;", 2),
            ("a; b; c /*π*/;", 2),
            ("a; b; c /*λ*/;", 2),
        ] {
            let spans = [Span::new(0, source.len())];
            let change = doc.update(doc.revision(), source, &spans).unwrap();
            compare(&doc, source, &spans);
            assert_eq!(change.reused_subtrees, expected);
            doc.compact();
        }
    }

    fn edit(doc: &mut Document<'_, '_>, source: &str) -> DocumentChange {
        let spans = [Span::new(0, source.len())];
        let change = doc.update(doc.revision(), source, &spans).unwrap();
        compare(doc, source, &spans);
        change
    }

    #[test]
    fn relocated_tokens_keep_the_branch_from_their_authoring_layer() {
        let base = crate::parse_grammar_source(
            "grammar base
             rule root = item (`,` item)*
             rule item token = [a-z]+ #word
             end",
        );
        let child = crate::parse_grammar_source(
            "grammar child extends base
             rule item += [0-9]+ #number
             end",
        );
        let grammar = Grammar::compose(base, [child]).unwrap();
        let mut doc = Document::with_subtrees(grammar.parser(), "root", "item").unwrap();
        edit(&mut doc, "a,123,abc");
        assert_eq!(edit(&mut doc, "longer,123,abc").reused_subtrees, 2);

        let root = doc.region(0).unwrap().root().find_rule("root").unwrap();
        let mut items = root.named_children().skip(1);
        let number = items.next().unwrap().element();
        let word = items.next().unwrap().element();
        assert_eq!(number.kind, SyntaxKind::Token { name: "item" });
        assert_eq!(number.alternative_name, Some("number"));
        assert_eq!(word.alternative_name, Some("word"));
        assert_ne!(
            number.origin.unwrap().declaration,
            word.origin.unwrap().declaration
        );
    }

    #[test]
    fn warming_edit_buffers_preserves_the_region_storage_on_undo() {
        let grammar = Grammar::compile(
            "rule root = item*
             rule item = [a-z]+ `;`",
        )
        .unwrap();
        let mut doc = Document::with_subtrees(grammar.parser(), "root", "item").unwrap();
        edit(&mut doc, "a;b;");
        edit(&mut doc, "a;b;c;");
        let source = doc.region(0).unwrap().root().text().as_ptr();
        edit(&mut doc, "a;b;");
        assert_eq!(doc.region(0).unwrap().root().text().as_ptr(), source);
        doc.compact();
        edit(&mut doc, "a;b;c;");
        edit(&mut doc, "!");
        edit(&mut doc, "a;b;");
    }

    #[test]
    fn changing_the_caller_rebinds_a_shared_subtree() {
        let grammar = Grammar::compile(
            "rule root = [a] left:item | [b] right:item
             rule item = name:word `;` => take(value: name)
             rule word token = [a-z]+",
        )
        .unwrap();
        let mut doc = Document::with_subtrees(grammar.parser(), "root", "item").unwrap();
        edit(&mut doc, "afoo;");
        let change = edit(&mut doc, "bfoo;");
        assert_eq!(change.reused_subtrees, 1);
        let root = doc.region(0).unwrap().root().find_rule("root").unwrap();
        let item = root.child_by_binding("right").unwrap();
        let action = item.action(&grammar).unwrap();
        assert_eq!(action.name, "take");
        assert_eq!(
            item.captures(action, "value")
                .unwrap()
                .next()
                .unwrap()
                .text(),
            "foo"
        );
    }

    #[test]
    fn nested_calls_survive_a_copy_then_an_edit_inside_the_copy() {
        let grammar = Grammar::compile(
            "rule root = item+
             rule item = `(` item+ `)` | [a-z]",
        )
        .unwrap();
        let mut doc = Document::with_subtrees(grammar.parser(), "root", "item").unwrap();
        edit(&mut doc, "a(bcd)");
        assert_eq!(edit(&mut doc, "xx(bcd)").reused_subtrees, 1);
        // Both x siblings and b,d in the relocated group.
        assert_eq!(edit(&mut doc, "xx(bed)").reused_subtrees, 4);
        assert_eq!(edit(&mut doc, "xx(bcd)").reused_subtrees, 4);
    }

    #[test]
    fn failed_longer_choices_and_eof_probes_invalidate_the_whole_call() {
        let grammar = Grammar::compile(
            "rule root = item [!?]?
             rule item = name `(` `)` | name
             rule name token raw = [a-z]+",
        )
        .unwrap();
        let mut doc = Document::with_subtrees(grammar.parser(), "root", "item").unwrap();
        for source in [
            "foo", "foo()", "foo!", "foo()", "foo(", "foo", "foobar", "?", "foo",
        ] {
            assert_eq!(edit(&mut doc, source).reused_subtrees, 0, "{source}");
        }
    }

    #[test]
    fn a_common_utf8_leading_byte_is_not_a_complete_predicate_read() {
        let grammar = Grammar::compile(
            "rule root raw = item [πρ]
             rule item raw = [a] &[π] #pi | [a] #other",
        )
        .unwrap();
        let mut doc = Document::with_subtrees(grammar.parser(), "root", "item").unwrap();
        edit(&mut doc, "aπ");
        assert_eq!(edit(&mut doc, "aρ").reused_subtrees, 0);
    }

    #[test]
    fn active_cycle_results_are_never_seeded_in_a_different_context() {
        let grammar = Grammar::compile(
            "rule root = [a] x | [b] y
             rule x = y [x] | [z]
             rule y = x [y] | [z]",
        )
        .unwrap();
        let mut doc = Document::with_subtrees(grammar.parser(), "root", "y").unwrap();
        edit(&mut doc, "azx");
        assert_eq!(edit(&mut doc, "bzx").reused_subtrees, 0);
        assert_eq!(edit(&mut doc, "bzy").reused_subtrees, 0);
    }

    #[test]
    fn speculative_imports_do_not_appear_in_the_winning_tree_or_counts() {
        let grammar = Grammar::compile(
            "rule root = item [!] | word [?]
             rule item = word
             rule word token = [a-z]
             rule apply<t> = t",
        )
        .unwrap();
        assert!(Document::with_subtrees(grammar.parser(), "root", "missing").is_none());
        assert!(Document::with_subtrees(grammar.parser(), "root", "apply").is_none());
        let mut doc = Document::with_subtrees(grammar.parser(), "root", "item").unwrap();
        edit(&mut doc, "x!");
        let change = edit(&mut doc, "x?");
        assert_eq!(change.reused_nodes, 0);
        assert_eq!(edit(&mut doc, "x!").reused_subtrees, 0);
    }

    #[test]
    fn updates_match_fresh_regions_across_insertion_deletion_and_undo() {
        let grammar = Grammar::compile(
            "rule item = value:word `;` => take()
             rule word token = [a-z]+",
        )
        .unwrap();
        let mut doc = Document::new(grammar.parser(), "item");
        let mut revision = 0;
        for (source, old, new) in [
            ("a;|bb;|?", 0..0, 0..3),
            ("a;|β|bb;|?", 1..1, 1..2),
            ("a;|bb;|?", 1..2, 1..1),
            ("a;|b|?", 1..2, 1..2),
            ("a;|b|?", 3..3, 3..3),
            ("|a;|b|?", 0..0, 0..1),
            ("|a;|b|", 3..4, 3..4),
            ("a;|bb;|?", 0..4, 0..3),
        ] {
            let mut offset = 0;
            let spans: Vec<_> = source
                .split('|')
                .map(|part| {
                    let start = offset;
                    offset += part.len() + 1;
                    Span::new(start, start + part.len())
                })
                .collect();
            let change = doc.update(revision, source, &spans).unwrap();
            revision += 1;
            assert_eq!((change.revision, doc.revision()), (revision, revision));
            assert_eq!(change.replaced, old);
            assert_eq!(change.parsed, new);
            assert_eq!(
                change.parsed_bytes + change.reused_bytes,
                source.len() + 1 - spans.len()
            );
            compare(&doc, source, &spans);
            doc.compact();
        }
        let deleted = doc.update(revision, "", &[]).unwrap();
        assert_eq!(deleted.replaced, 0..3);
        assert_eq!(doc.regions().len(), 0);
    }

    #[test]
    fn edit_lookup_follows_relocations_and_rejects_ambiguous_insertions() {
        let grammar = Grammar::compile("rule root = [a-z]*").unwrap();
        let mut doc = Document::new(grammar.parser(), "root");
        assert_eq!(doc.region_for_edit(Span::new(0, 0)), None);
        doc.update(
            0,
            "πa|b||",
            &[
                Span::new(0, 2),
                Span::new(2, 3),
                Span::new(4, 5),
                Span::new(6, 6),
            ],
        )
        .unwrap();
        for (start, end, expected) in [
            (0, 0, Some(0)),
            (0, 2, Some(0)),
            (1, 1, None),
            (0, 1, None),
            (2, 2, None),
            (2, 3, Some(1)),
            (3, 3, Some(1)),
            (0, 3, None),
            (3, 4, None),
            (5, 4, None),
            (6, 6, Some(3)),
            (7, 7, None),
        ] {
            assert_eq!(
                doc.region_for_edit(Span::new(start, end)),
                expected,
                "{start}..{end}"
            );
        }
        doc.replace_region(1, 0, "oak").unwrap();
        assert_eq!(doc.region_for_edit(Span::new(5, 6)), Some(2));
        doc.update(2, "x", &[Span::new(0, 0), Span::new(0, 0), Span::new(0, 1)])
            .unwrap();
        assert_eq!(doc.region_for_edit(Span::new(0, 0)), None);
        assert_eq!(doc.region_for_edit(Span::new(0, 1)), Some(2));
    }

    #[test]
    fn direct_replacements_match_snapshots_in_all_modes() {
        let grammar = Grammar::compile("rule root = word+\nrule word = [a-z]+ `;`").unwrap();
        for mode in [
            Mode::Inspect,
            Mode::Subtrees(IndexedRule {
                id: grammar.effective_rule("word").unwrap().declaration_id,
                recover: false,
            }),
            Mode::Subtrees(IndexedRule {
                id: grammar.effective_rule("word").unwrap().declaration_id,
                recover: true,
            }),
            Mode::Recover,
        ] {
            let make = || Document {
                mode,
                ..Document::new(grammar.parser(), "root")
            };
            let mut direct = make();
            let mut snapshot = make();
            for text in ["a;b;", "ax;b;", "π;", "hi;", "ok;", "ok;", "", "a;b;"] {
                let file = alloc::format!("|z;|{text}||?");
                let spans = [
                    Span::new(1, 3),
                    Span::new(4, 4 + text.len()),
                    Span::new(file.len() - 1, file.len()),
                ];
                let revision = snapshot.revision();
                let expected = snapshot.update(revision, &file, &spans).unwrap();
                let actual = if revision == 0 {
                    direct.update(0, &file, &spans)
                } else {
                    direct.replace_region(revision, 1, text)
                };
                assert_eq!(actual.unwrap(), expected);
                compare(&direct, &file, &spans);
            }
            assert_eq!(
                direct.replace_region(0, 1, ""),
                Err(DocumentError::StaleRevision {
                    supplied: 0,
                    current: 8
                })
            );
            assert_eq!(
                direct.replace_region(8, 3, ""),
                Err(DocumentError::UnknownRegion { index: 3 })
            );
            assert_eq!(direct.revision(), 8);
            assert_eq!(direct.region(1).unwrap().root().text(), "a;b;");
        }
    }

    #[test]
    fn rejected_updates_leave_the_previous_revision_intact() {
        let grammar = Grammar::compile("rule root = `a`").unwrap();
        let mut doc = Document::new(grammar.parser(), "root");
        doc.update(0, "a", &[Span::new(0, 1)]).unwrap();
        assert_eq!(
            doc.update(0, "", &[]),
            Err(DocumentError::StaleRevision {
                supplied: 0,
                current: 1
            })
        );
        for span in [
            Span::new(0, 1),
            Span::new(1, 2),
            Span::new(3, 2),
            Span::new(2, 5),
        ] {
            let spans = vec![Span::new(0, 1), span];
            assert_eq!(
                doc.update(1, "aβ", &spans),
                Err(DocumentError::InvalidRegion { index: 1, span })
            );
            assert_eq!(doc.revision(), 1);
            compare(&doc, "a", &[Span::new(0, 1)]);
        }
        doc.revision = u64::MAX;
        assert_eq!(
            doc.update(u64::MAX, "", &[]),
            Err(DocumentError::RevisionExhausted)
        );
        compare(&doc, "a", &[Span::new(0, 1)]);
    }

    #[test]
    fn region_views_follow_width_changes_without_rewriting_retained_errors() {
        let grammar = Grammar::compile(
            "rule file = pair+
             rule pair = `(` [a-zλ] (close | bad | missing)
             rule close = `)`
             rule bad @recover=close = `?`
             rule missing @recover=close = ![a-z]",
        )
        .unwrap();
        let mut doc = Document::recovering_with_subtrees(grammar.parser(), "file", "pair").unwrap();
        let mut records = ["(a)", "(λ?", "(a)(b)", "(c)", "(x?(y?(z"];
        let snapshot = |records: &[&str]| {
            let mut source = alloc::string::String::new();
            let mut spans = Vec::new();
            for &record in records {
                source.push_str("π\r\n");
                let start = source.len();
                source.push_str(record);
                spans.push(Span::new(start, source.len()));
            }
            (source, spans)
        };
        let (source, spans) = snapshot(&records);
        doc.update(0, &source, &spans).unwrap();
        let last = records.len() - 1;
        let stored = doc.regions.get(last).unwrap().0.errors().to_vec();
        assert!(stored.len() > 1);
        let expected = stored[0].expected.as_slice();
        let fragments = doc.regions.get(last).unwrap().0.errors()[0]
            .expected
            .as_ptr();
        for (index, text) in [
            (0, "(λ)(a)"),
            (2, ""),
            (1, "(a)"),
            (0, "(a)"),
            (3, "(λ?"),
            (2, "(a)(b)"),
        ] {
            records[index] = text;
            let change = doc.replace_region(doc.revision(), index, text).unwrap();
            assert_eq!(change.parsed, index..index + 1);
            let (source, spans) = snapshot(&records);
            compare(&doc, &source, &spans);
            assert_eq!(doc.regions.get(last).unwrap().0.errors(), stored);
            let tail = doc.region(last).unwrap();
            let error = tail.errors().next().unwrap();
            assert_eq!(error.expected.as_ptr(), fragments);
            assert_eq!(error.expected, expected);
            assert_eq!(error.span.start, stored[0].span.start + spans[last].start);
            let owned = ParseError::from(error);
            assert_eq!(error, &owned);
            assert_eq!(alloc::format!("{owned}"), alloc::format!("{error}"));
            for (i, &span) in spans.iter().enumerate() {
                assert_eq!(doc.region(i).unwrap().root().span(), span);
                assert_eq!(doc.regions().nth(i).unwrap().root().span(), span);
                assert_eq!(doc.region_for_edit(span), Some(i));
            }
            assert!(doc.region(records.len()).is_none());
        }
        doc.compact();
        let (source, spans) = snapshot(&records[1..]);
        doc.update(doc.revision(), &source, &spans).unwrap();
        compare(&doc, &source, &spans);
    }

    #[test]
    fn offset_overflow_does_not_commit_an_edit() {
        let grammar = Grammar::compile("rule word = [a-z]+").unwrap();
        let mut doc = Document::new(grammar.parser(), "word");
        doc.update(0, "a?", &[Span::new(0, 1), Span::new(1, 2)])
            .unwrap();
        // Model a host-owned gap too large to materialize in a string.
        doc.regions
            .edit(1..2, &mut |row| row.width = usize::MAX - 1);
        doc.source_len = usize::MAX;
        assert_eq!(
            doc.replace_region(1, 0, "aa"),
            Err(DocumentError::OffsetOverflow)
        );
        assert_eq!(doc.revision(), 1);
        assert_eq!(doc.region(0).unwrap().root().text(), "a");
        assert_eq!(doc.region(0).unwrap().root().span(), Span::new(0, 1));
        assert_eq!(
            doc.region(1).unwrap().errors().next().unwrap().span.end,
            usize::MAX
        );
        doc.replace_region(1, 0, "").unwrap();
        assert_eq!(doc.region(1).unwrap().root().span().end, usize::MAX - 1);
    }

    #[test]
    fn indexed_recovery_follows_typing_relocation_and_undo() {
        let grammar = Grammar::compile(
            "rule file = pair+
             rule pair = `(` (pair | [a-zλ]) (close | bad | missing)
             rule close = `)`
             rule bad @recover=close = `?`
             rule missing @recover=close = ![a-z]",
        )
        .unwrap();
        for limit in [0, 1, 8] {
            let mut parser = grammar.parser();
            parser.set_recovery_limit(limit);
            let mut doc = Document::recovering_with_subtrees(parser, "file", "pair").unwrap();
            let mut previous = "";
            for text in [
                "(a)(b)(c)(d)",
                "(a)(b(c)(d)",
                "(a)(b(c?(d)",
                "(λ)(b(c?(d)",
                "(λ)(b)(c?(d)",
                "(λ)(b)(c)(d)",
                "(a)(b)(c)(d)",
                "(a)((b?)(c)(d)",
                "(λ)((b?)(c)(d)",
                "(λ)((b))(c)(d)",
            ] {
                let file = alloc::format!("π {text}");
                let spans = [Span::new(3, file.len())];
                let change = doc.update(doc.revision(), &file, &spans).unwrap();
                if !previous.is_empty() {
                    assert!(change.reused_subtrees > 0, "{previous} -> {text}");
                }
                compare(&doc, &file, &spans);
                previous = text;
            }
        }
    }

    #[test]
    fn a_gap_edit_relocates_fallbacks_without_rebuilding_syntax() {
        let grammar = Grammar::compile(
            "rule pair = `(` [a-z] (close | missing)
             rule close = `)`
             rule missing @recover=close = ![a-z]",
        )
        .unwrap();
        let mut parser = grammar.parser();
        parser.set_recovery_limit(0);
        let mut doc = Document::recovering(parser, "pair");
        doc.update(0, "(x", &[Span::new(0, 2)]).unwrap();
        let old = doc.region(0).unwrap().root().text().as_ptr();
        let change = doc.update(1, "λ (x", &[Span::new(3, 5)]).unwrap();
        assert!(change.parsed.is_empty());
        let region = doc.region(0).unwrap();
        assert_eq!(region.root().text().as_ptr(), old);
        assert_eq!(change.reused_nodes, region.root().walk().count());
        assert_eq!(region.errors().next().unwrap().span, Span::new(5, 5));
        assert!(region.recovery().limited);
        let last = region.root().leaves().last().unwrap();
        assert_eq!(last.element().kind, SyntaxKind::Missing { rule: "close" });
        assert_eq!(last.span(), Span::new(5, 5));
        compare(&doc, "λ (x", &[Span::new(3, 5)]);
    }
}
