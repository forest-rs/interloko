//! Incremental parsing at boundaries supplied by the host.

use alloc::vec::Vec;
use core::{fmt, ops::Range};

use crate::matcher::{SubtreeIndex, SubtreeWork};
use crate::{
    Parse, ParseError, ParseMetrics, Parser, RecoveryReport, Span, SyntaxNode, SyntaxTree,
};

/// The current parses of independently delimited regions in one source file.
///
/// The host supplies the complete, ordered region map on every update. Each
/// region sees its own end of input. Include any delimiter, trivia or lookahead
/// required by the root rule. Gaps belong to the host. If a boundary moves,
/// reframe the affected records before updating. Never split a single parse
/// where one side could depend on the other.
///
/// A document keeps one parser, one root rule and one parsing mode. Start a new
/// document for a different grammar or dialect. Only syntax is reusable here.
/// A host must still invalidate any semantics that depend on other regions.
///
/// ```
/// use arbeto::{Document, Grammar, Span};
///
/// let grammar = Grammar::compile("rule word = [a-z]+").unwrap();
/// let mut doc = Document::new(grammar.parser(), "word");
/// let first = doc.update(0, "oak|?", &[Span::new(0, 3), Span::new(4, 5)]).unwrap();
/// let edit = doc.update(first.revision, "cedar|?", &[Span::new(0, 5), Span::new(6, 7)]).unwrap();
/// assert_eq!(edit.parsed, 0..1);
/// assert_eq!(edit.reused_bytes, 1);
/// assert_eq!(doc.regions()[1].errors[0].span, Span::new(6, 7));
/// ```
pub struct Document<'a, 'g> {
    parser: Parser<'a, 'g>,
    rule: &'g str,
    mode: Mode,
    scratch: SubtreeWork<'g>,
    revision: u64,
    regions: Vec<Region<'g>>,
}

#[derive(Clone, Copy)]
enum Mode {
    Inspect,
    Recover,
    Subtrees(crate::DeclarationId),
}

/// A region in the current revision. Syntax and errors share file coordinates.
#[derive(Debug)]
pub struct Region<'g> {
    tree: SyntaxTree<'g>,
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
        self.tree.root()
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

    fn relocate(&mut self, offset: usize) {
        let old = self.root().span().start;
        if old != offset {
            for error in &mut self.errors {
                error.span.start = offset + (error.span.start - old);
                error.span.end = offset + (error.span.end - old);
            }
            self.tree.relocate(offset);
        }
    }
}

/// Work performed by one accepted [`Document::update`]. Ranges count regions.
/// Unchanged syntax outside the parsed window can still have new file offsets.
/// Read its current span before updating any external source maps.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DocumentChange {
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
/// to [`Region::errors`] and do not reject an update.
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
    /// The revision counter cannot advance. Start a new document.
    RevisionExhausted,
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
            Self::RevisionExhausted => f.write_str("document revision exhausted"),
        }
    }
}

impl core::error::Error for DocumentError {}

impl<'a, 'g> Document<'a, 'g> {
    /// Start at revision zero. Each new region uses [`Parser::inspect`].
    #[must_use]
    pub fn new(parser: Parser<'a, 'g>, rule: &'g str) -> Self {
        Self {
            parser,
            rule,
            mode: Mode::Inspect,
            scratch: SubtreeWork::default(),
            revision: 0,
            regions: Vec::new(),
        }
    }

    /// Track successful calls to `item` for reuse within changed regions.
    ///
    /// Pick a meaningful unit such as a statement or a declaration. Only
    /// calls that produce one nonempty subtree can be reused. A rule that
    /// inlines several children has no single subtree to retain. Returns
    /// `None` for an unknown item or one requiring arguments.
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
    pub fn with_subtrees(parser: Parser<'a, 'g>, rule: &'g str, item: &str) -> Option<Self> {
        let target = parser.grammar().effective_rule(item)?;
        if !target.rule.params.is_empty() {
            return None;
        }
        Some(Self {
            mode: Mode::Subtrees(target.declaration_id),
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

    /// Current regions in source order. Indices are valid for this revision only.
    #[must_use]
    pub fn regions(&self) -> &[Region<'g>] {
        &self.regions
    }

    /// Release spare region, source, syntax and index capacity and drop
    /// parser and edit scratch space. Current syntax stays valid.
    pub fn compact(&mut self) {
        self.regions.shrink_to_fit();
        for region in &mut self.regions {
            region.index.compact();
            region.tree.compact();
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
    /// Comparison can read all framed bytes. Gaps are never copied.
    /// Rejected updates leave the revision, syntax and diagnostics unchanged.
    pub fn update(
        &mut self,
        revision: u64,
        source: &str,
        spans: &[Span],
    ) -> Result<DocumentChange, DocumentError> {
        if revision != self.revision {
            return Err(DocumentError::StaleRevision {
                supplied: revision,
                current: self.revision,
            });
        }
        let revision = revision
            .checked_add(1)
            .ok_or(DocumentError::RevisionExhausted)?;
        let mut end = 0;
        for (index, &span) in spans.iter().enumerate() {
            if span.start < end || source.get(span.start..span.end).is_none() {
                return Err(DocumentError::InvalidRegion { index, span });
            }
            end = span.end;
        }

        let text = |span: &Span| &source[span.start..span.end];
        let same = |(old, span): &(&Region<'g>, &Span)| old.root().text() == text(span);
        let prefix = self.regions.iter().zip(spans).take_while(same).count();
        let suffix = self.regions[prefix..]
            .iter()
            .rev()
            .zip(spans[prefix..].iter().rev())
            .take_while(same)
            .count();
        let replaced = prefix..self.regions.len() - suffix;
        let parsed = prefix..spans.len() - suffix;
        let mut parsed_bytes = 0;
        let mut reused_bytes = 0;
        let mut reused_nodes = 0;
        let scratch = &mut self.scratch;
        scratch.nodes = 0;
        scratch.reused = 0;
        if let Mode::Subtrees(item) = self.mode
            && parsed.len() == replaced.len()
        {
            for (region, span) in self.regions[replaced.clone()]
                .iter_mut()
                .zip(&spans[parsed.clone()])
            {
                let input = text(span);
                parsed_bytes += input.len();
                let (parse, index) = self.parser.inspect_edit(
                    self.rule,
                    input,
                    span.start,
                    item,
                    scratch,
                    Some((&region.tree, &region.index)),
                );
                (region.errors, region.metrics, region.recovery) =
                    scratch.replace(&mut region.tree, &mut region.index, parse, index);
            }
        } else {
            let added = spans[parsed.clone()].iter().map(|span| {
                let input = text(span);
                parsed_bytes += input.len();
                let (parse, index) = match self.mode {
                    Mode::Subtrees(item) => self
                        .parser
                        .inspect_edit(self.rule, input, span.start, item, scratch, None),
                    Mode::Inspect => (
                        self.parser.inspect(self.rule, input, span.start),
                        SubtreeIndex::default(),
                    ),
                    Mode::Recover => (
                        self.parser.parse_recovering(self.rule, input, span.start),
                        SubtreeIndex::default(),
                    ),
                };
                Region::from_parse(parse, index)
            });
            self.regions.splice(replaced.clone(), added);
        }
        let (before, rest) = self.regions.split_at_mut(prefix);
        let after = &mut rest[parsed.len()..];
        let unchanged = before
            .iter_mut()
            .zip(&spans[..prefix])
            .chain(after.iter_mut().zip(&spans[parsed.end..]));
        for (region, span) in unchanged {
            region.relocate(span.start);
            reused_bytes += region.root().text().len();
            reused_nodes += region.root().subtree_len();
        }
        self.revision = revision;
        Ok(DocumentChange {
            revision,
            replaced,
            parsed,
            parsed_bytes,
            reused_bytes,
            reused_nodes: reused_nodes + scratch.nodes,
            reused_subtrees: scratch.reused,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Grammar, SyntaxKind};
    use alloc::vec;

    fn compare(doc: &Document<'_, '_>, source: &str, spans: &[Span]) {
        let mut fresh = doc.parser.grammar().parser();
        assert_eq!(doc.regions().len(), spans.len());
        for (region, span) in doc.regions().iter().zip(spans) {
            let input = &source[span.start..span.end];
            fresh.set_recovery_limit(region.recovery.limit);
            let expected = if matches!(doc.mode, Mode::Recover) {
                fresh.parse_recovering(doc.rule, input, span.start)
            } else {
                fresh.inspect(doc.rule, input, span.start)
            };
            assert_eq!(region.root(), expected.root());
            assert_eq!(region.errors, expected.errors);
            if !matches!(doc.mode, Mode::Subtrees(_)) {
                assert_eq!(region.metrics, expected.metrics);
            }
            assert_eq!(region.recovery, expected.recovery);
            for node in region.root().walk() {
                assert_eq!(node.subtree_len(), node.walk().count());
            }
        }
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
    fn warming_edit_buffers_preserves_the_region_storage_on_undo() {
        let grammar = Grammar::compile(
            "rule root = item*
             rule item = [a-z]+ `;`",
        )
        .unwrap();
        let mut doc = Document::with_subtrees(grammar.parser(), "root", "item").unwrap();
        edit(&mut doc, "a;b;");
        edit(&mut doc, "a;b;c;");
        let source = doc.regions()[0].root().text().as_ptr();
        edit(&mut doc, "a;b;");
        assert_eq!(doc.regions()[0].root().text().as_ptr(), source);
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
        let root = doc.regions()[0].root().find_rule("root").unwrap();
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
        assert!(doc.regions().is_empty());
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
        let old = doc.regions()[0].root().text().as_ptr();
        let change = doc.update(1, "λ (x", &[Span::new(3, 5)]).unwrap();
        assert!(change.parsed.is_empty());
        let region = &doc.regions()[0];
        assert_eq!(region.root().text().as_ptr(), old);
        assert_eq!(change.reused_nodes, region.root().walk().count());
        assert_eq!(region.errors[0].span, Span::new(5, 5));
        assert!(region.recovery.limited);
        let last = region.root().leaves().last().unwrap();
        assert_eq!(last.element().kind, SyntaxKind::Missing { rule: "close" });
        assert_eq!(last.span(), Span::new(5, 5));
        compare(&doc, "λ (x", &[Span::new(3, 5)]);
    }
}
