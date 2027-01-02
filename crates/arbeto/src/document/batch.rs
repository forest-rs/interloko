//! Load disjoint runs of framed records with host-scheduled workers.

use super::{Document, DocumentChange, DocumentError, Pages, Row, Span, validate};
use alloc::vec::Vec;

#[derive(Default)]
struct Part<'g> {
    pages: Pages<'g>,
    bytes: usize,
    nodes: usize,
}

/// An independent run of records supplied by [`Document::load_with`].
///
/// The host chooses where each batch runs. The document owns the order
/// of the results, even when workers finish out of order.
pub struct RegionBatch<'a, 'g> {
    document: &'a Document<'a, 'g>,
    source: &'a str,
    spans: &'a [Span],
    preceding_end: usize,
    ordinal: usize,
    bytes: usize,
    result: Option<Result<Part<'g>, DocumentError>>,
}

impl<'g> RegionBatch<'_, 'g> {
    /// Number of source bytes to parse, excluding gaps between records.
    /// A scheduler can use this to start the largest batches first.
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.bytes
    }

    /// Parse this batch once and save its result for the document.
    /// Repeated calls have no effect.
    pub fn parse(&mut self) {
        if self.result.is_none() {
            self.result = Some(self.run());
        }
    }

    fn run(&self) -> Result<Part<'g>, DocumentError> {
        self.document
            .worker()
            .build_part(self.source, self.spans, self.preceding_end, None)
    }
}

// Aim for the average remaining byte count. Stop on the nearer side of
// the crossing record, always reserving one record per later batch.
fn batch_size(spans: &[Span], bytes: usize, batches: usize) -> (usize, usize) {
    if batches == 1 {
        return (spans.len(), bytes);
    }
    if bytes == 0 {
        return (spans.len().div_ceil(batches), 0);
    }
    let target = bytes.div_ceil(batches);
    let limit = spans.len() - (batches - 1);
    let mut used = 0;
    for (i, span) in spans[..limit].iter().enumerate() {
        let next = used + (span.end - span.start);
        if next >= target {
            return if i > 0 && target - used < next - target {
                (i, used)
            } else {
                (i + 1, next)
            };
        }
        used = next;
    }
    (limit, used)
}

impl<'g> Document<'_, 'g> {
    fn worker(&self) -> Self {
        let mut worker = Self::new(self.parser.fresh(), self.rule);
        worker.mode = self.mode;
        #[cfg(feature = "generated")]
        {
            worker.generated = self.generated.as_ref().map(|engine| engine.fresh());
        }
        worker
    }

    // Measure a page as we fill it. The first gap starts at the end of
    // the preceding batch so a join never has to rebase individual rows.
    fn build_part(
        &mut self,
        source: &str,
        spans: &[Span],
        mut previous: usize,
        work: Option<&crate::WorkBudget<'_>>,
    ) -> Result<Part<'g>, DocumentError> {
        let mut spans = spans.iter();
        let mut bytes = 0;
        let mut nodes = 0;
        let pages = Pages::build(spans.len(), &mut || {
            let span = spans.next().unwrap();
            let text = &source[span.start..span.end];
            let region = self.parse_record(text, span.start, work)?;
            bytes += text.len();
            nodes += region.root().subtree_len();
            let width = span.end - previous;
            previous = span.end;
            Ok::<_, DocumentError>(Row { width, region })
        })?;
        Ok(Part {
            pages,
            bytes,
            nodes,
        })
    }

    pub(super) fn load_snapshot(
        &mut self,
        revision: u64,
        source: &str,
        spans: &[Span],
        work: Option<&crate::WorkBudget<'_>>,
    ) -> Result<DocumentChange, DocumentError> {
        let part = self.build_part(source, spans, 0, work)?;
        Ok(self.install(revision, source.len(), part))
    }

    /// Load a complete snapshot in up to `max_batches` independent parts.
    ///
    /// Use this when opening a large file. Every record is parsed again.
    /// For incremental changes use [`Self::update`] or [`Self::splice_regions`].
    /// The host schedules the work. Run [`RegionBatch::parse`] on each batch
    /// in a scoped thread or an existing pool. Any remaining work runs on
    /// the calling thread. The scheduler is called only when there are
    /// at least two batches. A maximum of zero or one loads sequentially.
    /// Batches aim for equal numbers of input bytes, ignoring gaps and
    /// keeping each record intact. If similarly sized records have very
    /// different parsing costs, give a pool more batches than threads.
    ///
    /// Spans are absolute byte ranges. Invalid framing or a generated
    /// parser stop leaves the previous revision intact. Stops are reported
    /// in source order. Unscheduled batches after a stop are skipped.
    /// Syntax errors are retained on their records.
    ///
    /// ```rust
    /// use arbeto::{Document, Grammar, Span};
    /// let grammar = Grammar::compile("rule word = [a-z]+")?;
    /// let mut doc = Document::new(grammar.parser(), "word");
    /// let spans = [Span::new(0, 3), Span::new(4, 7)];
    /// doc.load_with(0, "oak|elm", &spans, 2, |batches| {
    ///     std::thread::scope(|scope| {
    ///         for batch in batches {
    ///             scope.spawn(|| batch.parse());
    ///         }
    ///     });
    /// })?;
    /// assert_eq!(doc.region(1).unwrap().root().span(), spans[1]);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn load_with(
        &mut self,
        revision: u64,
        source: &str,
        spans: &[Span],
        max_batches: usize,
        schedule: impl FnOnce(&mut [RegionBatch<'_, 'g>]),
    ) -> Result<DocumentChange, DocumentError> {
        let revision = self.next_revision(revision)?;
        let mut bytes = validate(source, spans)?;
        let count = max_batches.min(spans.len());
        if count <= 1 {
            return self.load_snapshot(revision, source, spans, None);
        }
        let mut jobs = Vec::with_capacity(count);
        let mut remaining = spans;
        let mut preceding_end = 0;
        for ordinal in 0..count {
            let (records, batch_bytes) = batch_size(remaining, bytes, count - ordinal);
            let (batch, rest) = remaining.split_at(records);
            jobs.push(RegionBatch {
                document: self,
                source,
                spans: batch,
                preceding_end,
                ordinal,
                bytes: batch_bytes,
                result: None,
            });
            preceding_end = batch.last().unwrap().end;
            remaining = rest;
            bytes -= batch_bytes;
        }
        schedule(&mut jobs);
        // Resolve unfinished jobs and errors in source order even if the
        // host moved a later failure to the front of the queue.
        jobs.sort_unstable_by_key(|job| job.ordinal);
        let mut snapshot = Part::default();
        for mut job in jobs {
            let part = job.result.take().unwrap_or_else(|| job.run())?;
            snapshot.pages = Pages::join(snapshot.pages, part.pages);
            snapshot.bytes += part.bytes;
            snapshot.nodes += part.nodes;
        }
        Ok(self.install(revision, source.len(), snapshot))
    }

    fn install(&mut self, revision: u64, source_len: usize, part: Part<'g>) -> DocumentChange {
        let Part {
            pages,
            bytes,
            nodes,
        } = part;
        let replaced = 0..self.regions.len();
        self.regions = pages;
        self.revision = revision;
        self.source_len = source_len;
        self.bytes = bytes;
        self.nodes = nodes;
        DocumentChange {
            identity: None,
            revision,
            replaced,
            parsed: 0..self.regions.len(),
            parsed_bytes: bytes,
            reused_bytes: 0,
            reused_nodes: 0,
            reused_subtrees: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Grammar, document::tests::compare};
    use alloc::string::String;

    #[test]
    fn adjacent_large_records_can_run_apart_even_after_a_large_gap() {
        let grammar = Grammar::compile("rule word = [a-z]+").unwrap();
        let mut doc = Document::new(grammar.parser(), "word");
        let source = "a                  b c d e f xxxxxxxxxxxx yyyyyyyyyyyy";
        let spans = [
            Span::new(0, 1),
            Span::new(19, 20),
            Span::new(21, 22),
            Span::new(23, 24),
            Span::new(25, 26),
            Span::new(27, 28),
            Span::new(29, 41),
            Span::new(42, 54),
        ];
        doc.load_with(0, source, &spans, 4, |jobs| {
            assert_eq!(jobs.len(), 4);
            assert_eq!(jobs.iter().map(RegionBatch::byte_len).sum::<usize>(), 30);
            jobs.sort_unstable_by_key(|job| core::cmp::Reverse(job.byte_len()));
            assert_eq!((jobs[0].byte_len(), jobs[1].byte_len()), (12, 12));
            jobs[0].parse();
        })
        .unwrap();
        compare(&doc, source, &spans);
    }

    #[test]
    fn empty_records_share_batches_and_keep_their_order() {
        let grammar = Grammar::compile("rule word = [a-z]+").unwrap();
        let mut doc = Document::new(grammar.parser(), "word");
        let spans = [Span::new(1, 1); 7];
        doc.load_with(0, "  ", &spans, 3, |jobs| {
            assert!(jobs.iter().all(|job| job.byte_len() == 0));
            assert!(jobs.iter().map(|job| job.spans.len()).eq([3, 2, 2]));
            jobs.reverse();
        })
        .unwrap();
        compare(&doc, "  ", &spans);
    }

    #[test]
    fn batch_order_does_not_change_positions_diagnostics_or_later_edits() {
        let grammar = Grammar::compile("rule word = [a-z]+").unwrap();
        let mut source = String::new();
        let mut spans = Vec::new();
        for i in 0..513 {
            source.push_str("π|");
            let start = source.len();
            source.push_str(match i % 11 {
                0 => "?",
                1 => "",
                _ => "oak",
            });
            spans.push(Span::new(start, source.len()));
        }
        source.push_str("   ");
        let mut baseline = Document::new(grammar.parser(), "word");
        let expected = baseline.update(0, &source, &spans).unwrap();
        for batches in [0, 1, 2, 7, 16, 33, usize::MAX] {
            let mut doc = Document::new(grammar.parser(), "word");
            let change = doc
                .load_with(0, &source, &spans, batches, |jobs| {
                    assert!(batches > 1);
                    jobs.reverse();
                    for job in jobs.iter_mut().step_by(2) {
                        job.parse();
                        job.parse();
                    }
                    // Leave the other batches for the caller.
                })
                .unwrap();
            assert_eq!(change, expected);
            assert_eq!(doc.source_len(), source.len());
            compare(&doc, &source, &spans);
            assert!(
                doc.error_regions()
                    .map(|r| r.root())
                    .eq(baseline.error_regions().map(|r| r.root()))
            );
            let at = spans[256].start;
            let edit = doc
                .splice_regions(1, 256..256, Span::new(at, at), "x ", &[Span::new(0, 1)])
                .unwrap();
            assert_eq!(edit.reused_bytes, expected.parsed_bytes);
            assert_eq!(doc.region(257).unwrap().root().span().start, at + 2);
            let change = doc
                .load_with(2, "  ", &[], 4, |_| panic!("empty input"))
                .unwrap();
            assert_eq!(change.replaced, 0..514);
            assert_eq!(doc.source_len(), 2);
            assert_eq!(doc.regions().len(), 0);
        }
    }

    #[test]
    fn workers_keep_recovery_limits_and_reusable_subtrees() {
        let grammar = Grammar::compile(
            "rule file = pair+
             rule pair = `(` [a-z] (close | missing)
             rule close = `)`
             rule missing @recover=close = ![a-z]",
        )
        .unwrap();
        let mut parser = grammar.parser();
        parser.set_recovery_limit(1);
        let mut doc = Document::recovering_with_subtrees(parser, "file", "pair").unwrap();
        let source = "(a)(b)(c) | (x";
        let spans = [Span::new(0, 9), Span::new(12, 14)];
        doc.load_with(0, source, &spans, 2, |jobs| {
            jobs.iter_mut().rev().for_each(RegionBatch::parse);
        })
        .unwrap();
        assert!(doc.regions().all(|r| r.recovery().limit == 1));
        compare(&doc, source, &spans);
        let change = doc.replace_region(1, 0, "(a)(d)(c)").unwrap();
        assert!(change.reused_subtrees > 0);
        compare(&doc, "(a)(d)(c) | (x", &spans);
    }

    #[test]
    fn invalid_framing_and_stale_revisions_never_schedule_work() {
        let grammar = Grammar::compile("rule word = [a-z]+").unwrap();
        let mut doc = Document::new(grammar.parser(), "word");
        let spans = [Span::new(0, 1), Span::new(2, 3)];
        doc.update(0, "a b", &spans).unwrap();
        for (revision, source) in [(0, "a b"), (1, "aπ"), (1, "a")] {
            assert!(
                doc.load_with(revision, source, &spans, 2, |_| panic!("invalid input"))
                    .is_err()
            );
        }
        assert_eq!(doc.revision(), 1);
        compare(&doc, "a b", &spans);
    }
}
