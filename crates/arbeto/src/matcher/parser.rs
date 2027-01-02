//! Reuse match storage while keeping the result independent of the parser.

use super::reads::{RuleProfile, Sink, Trace};
use alloc::{boxed::Box, vec::Vec};

use super::{ParseContext, ParseStorage, ReduceError, SyntaxEvent, WorkBudget, events};
use crate::{Grammar, GrammarError, ParseError, ParseMetrics};
use core::convert::Infallible;

/// Recovery work for one region, including unsuccessful editing attempts.
///
/// The three counters count parser invocations. Ordinary matching, including
/// the strict root's own failure diagnostics, is independent of this limit.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecoveryReport<'g> {
    /// Editing root tried after a generated document's strict entry failed.
    /// This is set even if the editing rule accepts without an error leaf.
    /// Direct parser calls and strict generated matches leave it unset.
    pub editing_root: Option<&'g str>,
    /// Attempts to match an item after skipping input.
    pub resync_attempts: usize,
    /// Skipped runs retried with an editing layer.
    pub layer_retries: usize,
    /// Fresh queries for expected fragments at skipped runs or `@recover` leaves.
    pub diagnostic_replays: usize,
    /// True only when the limit prevented at least one attempt.
    pub limited: bool,
    /// Why an editing layer was rejected. The base parse remains available.
    pub layer_error: Option<GrammarError<'g>>,
    /// Maximum attempts configured for this region.
    pub limit: usize,
}

impl RecoveryReport<'_> {
    pub(crate) const fn new(limit: usize) -> Self {
        Self {
            editing_root: None,
            resync_attempts: 0,
            layer_retries: 0,
            diagnostic_replays: 0,
            limited: false,
            layer_error: None,
            limit,
        }
    }

    /// Total recovery attempts charged to this parse.
    #[must_use]
    pub fn attempts(&self) -> usize {
        self.resync_attempts + self.layer_retries + self.diagnostic_replays
    }

    pub(super) fn available(&mut self) -> bool {
        self.limited = self.attempts() >= self.limit;
        !self.limited
    }

    pub(super) fn resync(&mut self) -> bool {
        let allowed = self.available();
        self.resync_attempts += usize::from(allowed);
        allowed
    }

    pub(super) fn retry(&mut self) -> bool {
        let allowed = self.available();
        self.layer_retries += usize::from(allowed);
        allowed
    }

    pub(super) fn replay(&mut self) -> bool {
        let allowed = self.available();
        self.diagnostic_replays += usize::from(allowed);
        allowed
    }
}

/// A compiled grammar and scratch space for parsing independent source regions.
///
/// Choose by what you want to keep.
///
/// - [`parse`](Self::parse) gives you a tree to explore and revisit.
/// - [`visit`](Self::visit) sends the final syntax to a visitor in source
///   order, including comments and whitespace.
/// - [`reduce`](Self::reduce) builds your own values, such as an index of
///   references. Your output must support undoing a failed choice.
///
/// Create one with [`Grammar::parser`]. Each call starts with empty
/// memo tables and fresh metrics. The parser retains buffer capacity across
/// calls. Use [`Self::release_storage`] to give it back after a large input.
///
/// Results can borrow grammar data and source text. They remain valid across
/// subsequent calls, even when parsing different inputs or root rules.
///
/// Pass the absolute byte offset of the first byte of each region. Its end
/// (`source_offset + source.len()`) must fit in [`usize`]. Tree and visitor
/// methods panic before matching on overflow. [`Self::reduce`] returns
/// [`crate::ReduceError::OffsetOverflow`] instead.
///
/// ```
/// use arbeto::{Grammar, Span};
///
/// let grammar = Grammar::compile(
///     "rule name token = [a-z]+
///      rule number token = [0-9]+",
/// ).unwrap();
/// let mut parser = grammar.parser();
/// let name = parser.parse("name", "one", 5).unwrap();
/// assert!(parser.parse("number", "?", 9).is_err());
/// let number = parser.parse("number", "1", 9).unwrap();
/// assert_eq!(name.root().span(), Span::new(5, 8));
/// assert_eq!(number.root().span(), Span::new(9, 10));
/// ```
#[doc = ""]
#[doc = include_str!("../../doc/parsing.md")]
pub struct Parser<'a, 'g> {
    grammar: &'a Grammar<'g>,
    storage: ParseStorage<'a, 'g>,
    reduction: super::reduce::Buffers,
    reads: Option<Box<super::reads::Buffers>>,
    recovery_limit: usize,
    reduction_limit: Option<usize>,
    visit_batch_size: Option<usize>,
}

impl<'g> Grammar<'g> {
    /// Creates a parser that can reuse its buffers across calls.
    /// Buffers are allocated on demand. Independent parsers can share this grammar.
    #[must_use]
    pub const fn parser(&self) -> Parser<'_, 'g> {
        Parser {
            grammar: self,
            storage: ParseStorage::new(),
            reduction: super::reduce::Buffers::new(),
            reads: None,
            recovery_limit: usize::MAX,
            reduction_limit: None,
            visit_batch_size: None,
        }
    }
}

impl<'a, 'g> Parser<'a, 'g> {
    /// Returns the grammar used for matching and resolving action descriptors.
    #[must_use]
    pub const fn grammar(&self) -> &'a Grammar<'g> {
        self.grammar
    }

    // Share configuration with a worker without copying parser scratch.
    pub(crate) fn fresh(&self) -> Self {
        Self {
            recovery_limit: self.recovery_limit,
            reduction_limit: self.reduction_limit,
            visit_batch_size: self.visit_batch_size,
            ..self.grammar.parser()
        }
    }

    /// Sets the maximum number of recovery attempts per region, shared by
    /// resynchronization, editing retries and diagnostic queries. The default
    /// (`usize::MAX`) leaves recovery unrestricted. Zero disables all three.
    ///
    /// When the limit prevents a search, the remaining skipped bytes stay
    /// in one error leaf. Fallbacks keep their syntax and use a rule-level
    /// diagnostic if detailed replay is unavailable. See [`crate::Parse::recovery`].
    /// This bounds additional attempts. A single match can still be expensive.
    /// Strict parsing, inspection and event traversal are unaffected.
    pub fn set_recovery_limit(&mut self, limit: usize) {
        self.recovery_limit = limit;
    }

    /// Releases all retained match buffers. Already returned trees remain valid.
    pub fn release_storage(&mut self) {
        self.storage = ParseStorage::new();
        self.reduction = super::reduce::Buffers::new();
        self.reads = None;
    }

    fn start<'s>(&mut self, source: &'s str, offset: usize) -> ParseContext<'_, 'a, 'g, 's> {
        self.storage.start(source, offset, self.grammar)
    }

    /// Trade a second pass for less scratch storage on large [visits](Self::visit).
    ///
    /// With `Some(n)`, the parser can recycle a batch after recording at
    /// least `n` match nodes in a top-level repetition. Zero requests every
    /// safe boundary. The default `None` keeps the single-pass visitor.
    ///
    /// This is a target, not a memory limit. An iteration or lookahead can
    /// exceed it, and other root shapes use ordinary storage. A successful
    /// visit that discarded batches replays the region to emit events.
    /// Metrics include both passes. Failed visits still emit nothing.
    pub fn set_visit_batch_size(&mut self, nodes: Option<usize>) {
        self.visit_batch_size = nodes;
    }

    /// Override the work limit for each [`reduce`](Self::reduce) call.
    /// `None` restores the default of 4,096 units plus 256 per input byte.
    ///
    /// Each instruction costs one unit. Literal comparisons and bulk scans
    /// charge additional bytes. Counts may change with grammar compilation.
    /// This limits backtracking work, including unsuccessful paths. It does
    /// not bound elapsed time, memory or the cost of user callbacks.
    pub fn set_reduction_limit(&mut self, limit: Option<usize>) {
        self.reduction_limit = limit;
    }

    /// Build your own values from named rules, children first.
    ///
    /// Use [`CollectInto`](crate::CollectInto) to gather values or implement
    /// [`Reducer`](crate::Reducer) to combine children into a parent.
    /// Direct left recursion produces each growing prefix in turn.
    ///
    /// Backtracking can undo callbacks. If you need to write output once
    /// in source order, use [`visit`](Self::visit).
    ///
    /// Returns the work spent. All errors restore the initial output mark,
    /// including exhaustion of the [work limit](Self::set_reduction_limit).
    /// For detailed syntax errors use [`parse`](Self::parse).
    ///
    /// Pass `&mut ()` for recognition alone.
    ///
    /// ```
    /// use arbeto::{Grammar, ReduceError};
    /// let g = Grammar::compile("rule item = [a-z]+").unwrap();
    /// let mut parser = g.parser();
    /// assert!(parser.reduce("item", "oak", 10, &mut ()).is_ok());
    /// parser.set_reduction_limit(Some(0));
    /// assert_eq!(parser.reduce("item", "oak", 10, &mut ()),
    ///            Err(ReduceError::WorkLimit { offset: 10 }));
    /// ```
    pub fn reduce<'s, R: crate::Reducer<'g, 's>>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
        reducer: &mut R,
    ) -> Result<usize, crate::ReduceError<R::Error>> {
        self.reduce_inner(root_rule, source, source_offset, reducer, None)
    }

    /// Reduce under a shared work allowance. Denial or cancellation rolls
    /// back the reducer to its entry mark, including speculative callbacks.
    pub fn reduce_with_budget<'s, R: crate::Reducer<'g, 's>>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
        reducer: &mut R,
        work: &WorkBudget<'_>,
    ) -> Result<usize, ReduceError<R::Error>> {
        self.reduce_inner(root_rule, source, source_offset, reducer, Some(work))
    }

    fn reduce_inner<'s, R: crate::Reducer<'g, 's>>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
        reducer: &mut R,
        work: Option<&WorkBudget<'_>>,
    ) -> Result<usize, ReduceError<R::Error>> {
        if let Some(w) = work {
            w.begin(source_offset, source.len())?;
        }
        let budget = self
            .reduction_limit
            .unwrap_or_else(|| super::reduction_budget(source.len()));
        let mut direct = super::reduce::Direct::new(
            &mut self.reduction,
            source,
            source_offset,
            budget,
            reducer,
        )?;
        direct.budget = work;
        let mut context = self
            .storage
            .start_with(source, source_offset, self.grammar, direct);
        context.budget = work;
        super::reduce::run(&mut context, root_rule)
    }

    /// Explain a strict failure with the enclosing rules, or return `None`
    /// for valid input. This replays the failed rule to capture one path.
    /// Ordinary parsing does not collect a trace.
    ///
    /// ```
    /// use arbeto::{Grammar, Span};
    /// let g = Grammar::compile("
    ///     rule file = entry+
    ///     rule entry = [a-z] `=` value `;`
    ///     rule value = `(` [0-9]+ `)`
    /// ").unwrap();
    /// let report = g.parser().explain("file", "a=(1); b=(?);", 20).unwrap();
    /// assert_eq!(report.error.span, Span::new(30, 31));
    /// assert_eq!(report.context[1].rule, "entry");
    /// assert_eq!(report.context[2].span, Span::new(29, 30));
    /// ```
    #[must_use]
    pub fn explain(
        &mut self,
        root_rule: &'g str,
        source: &str,
        source_offset: usize,
    ) -> Option<super::ParseExplanation<'g>> {
        super::explain::explain(
            &mut self.storage,
            self.grammar,
            root_rule,
            source,
            source_offset,
            None,
        )
    }

    /// Explain a mismatch using the caller's remaining work allowance.
    /// Both strict recognition and the replay for context charge this budget.
    pub fn explain_with_budget(
        &mut self,
        root_rule: &'g str,
        source: &str,
        source_offset: usize,
        work: &WorkBudget<'_>,
    ) -> Result<Option<super::ParseExplanation<'g>>, ReduceError<Infallible>> {
        work.begin(source_offset, source.len())?;
        let report = super::explain::explain(
            &mut self.storage,
            self.grammar,
            root_rule,
            source,
            source_offset,
            Some(work),
        );
        work.check()?;
        Ok(report)
    }

    /// Parse the entire region into a tree you can navigate more than once.
    ///
    /// Offsets are absolute byte positions. For partial syntax and diagnostics
    /// on failure, use [`inspect`](Self::inspect). If a top-level `item*` or
    /// `item+` stops inside a malformed item, the error points to the
    /// deeper failure. The unmatched syntax still covers the entire suffix.
    pub fn parse<'s>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
    ) -> Result<super::Parse<'g, 's>, ParseError<'g>> {
        self.inspect(root_rule, source, source_offset).into_result()
    }

    /// Parses an immutable, indexed [`Parse`](crate::Parse).
    ///
    /// Emitting the winning tree uses an explicit stack in parser storage.
    /// Nested rule calls and left-recursive growth also use parser storage.
    /// The parser can recycle memo storage once it can no longer backtrack
    /// into a prefix. A repeated root can also recycle its syntax scratch
    /// space as it builds the tree.
    ///
    /// Use `tree.root()` for the region, `cursor.children()` for its children and
    /// `cursor.element()` for text, spans and metadata. Check `tree.errors`
    /// before relying on a complete match. The tree preserves damaged input.
    ///
    /// ```
    /// use arbeto::{Grammar, Span};
    ///
    /// let grammar = Grammar::compile(
    ///     "rule name token = [a-z]+",
    /// ).unwrap();
    /// let tree = grammar.parser().inspect("name", "oak ", 5);
    /// assert!(tree.errors.is_empty());
    /// let name = tree.root().children().next().unwrap().element();
    /// assert_eq!(name.text, "oak");
    /// assert_eq!(name.span, Span::new(5, 8));
    /// let moved = tree.root_at(20).unwrap();
    /// assert_eq!(moved.element().span, Span::new(20, 24));
    /// ```
    #[must_use]
    pub fn inspect<'s>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
    ) -> super::Parse<'g, 's> {
        super::syntax::parse(&mut self.start(source, source_offset), root_rule, None)
    }

    /// Inspect under a shared work allowance, including diagnostic replay.
    /// Syntax errors belong to the parse. An interrupted parse returns no tree.
    pub fn inspect_with_budget<'s>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
        work: &WorkBudget<'_>,
    ) -> Result<super::Parse<'g, 's>, ReduceError<Infallible>> {
        self.tree_with_budget(root_rule, source, source_offset, work, None)
    }

    /// Like [`Self::parse_recovering`] with one work allowance for recognition
    /// and all recovery queries. The recovery attempt limit also applies.
    pub fn parse_recovering_with_budget<'s>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
        work: &WorkBudget<'_>,
    ) -> Result<super::Parse<'g, 's>, ReduceError<Infallible>> {
        self.tree_with_budget(
            root_rule,
            source,
            source_offset,
            work,
            Some(self.recovery_limit),
        )
    }

    fn tree_with_budget<'s>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
        work: &WorkBudget<'_>,
        recovery: Option<usize>,
    ) -> Result<super::Parse<'g, 's>, ReduceError<Infallible>> {
        work.begin(source_offset, source.len())?;
        let mut context = self.start(source, source_offset);
        context.budget = Some(work);
        super::syntax::try_parse(&mut context, root_rule, recovery)
    }

    /// Inspect a region and observe input dependencies in completion order.
    ///
    /// The callback receives one [`crate::RuleRead`] per completed evaluation
    /// during recognition, including failed and abandoned alternatives.
    /// Simple tokens may run as one scan. Their internal helpers have no
    /// separate reads. Both a token scan and a rule evaluated without
    /// memoization can report another read on retry.
    /// A rejected first-byte prediction or memo hit contributes to its
    /// caller without emitting another event. The region's trailing-input
    /// check, syntax emission and diagnostic replay are outside this trace.
    /// A root rejected by prediction can therefore yield no events.
    ///
    /// Trace buffers grow with the memo tables and are retained for later
    /// calls until [`Self::release_storage`]. Ordinary inspection never
    /// allocates them.
    pub fn inspect_with_reads<'s>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
        mut emit: impl FnMut(super::RuleRead),
    ) -> super::Parse<'g, 's> {
        let buffers = self.reads.get_or_insert_with(Default::default);
        let mut trace = Trace::new(source, source_offset, Sink::Reads(&mut emit), buffers);
        let mut context = self.storage.start(source, source_offset, self.grammar);
        context.reads = Some(&mut trace);
        super::syntax::parse(&mut context, root_rule, None)
    }

    /// Inspect a sample and summarize recognition work by declaration.
    ///
    /// Returns the same parse as [`Self::inspect`], including on failure.
    /// Rows follow declaration order and omit unused rules. Storage for the
    /// counters scales with the grammar, independent of the number of calls.
    /// The same trace buffers and exclusions as [`Self::inspect_with_reads`]
    /// apply. This profiles the interpreter, including speculative matches.
    /// Generated parsers can make different decisions about caching and scans.
    pub fn profile<'s>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
    ) -> (super::Parse<'g, 's>, Vec<RuleProfile>) {
        let mut rows: Vec<_> = (0..self.grammar.symbols().declarations)
            .map(RuleProfile::new)
            .collect();
        let parse = {
            let buffers = self.reads.get_or_insert_with(Default::default);
            let mut trace = Trace::new(source, source_offset, Sink::Profile(&mut rows), buffers);
            let mut context = self.storage.start(source, source_offset, self.grammar);
            context.reads = Some(&mut trace);
            super::syntax::parse(&mut context, root_rule, None)
        };
        rows.retain(|row| row.evaluations != 0 || row.memo_hits != 0);
        (parse, rows)
    }

    pub(crate) fn inspect_edit<'s>(
        &mut self,
        root: &'g str,
        source: &'s str,
        work: Option<(usize, &WorkBudget<'_>)>,
        rule: super::IndexedRule,
        scratch: &mut super::SubtreeWork,
        previous: Option<super::Previous<'_, 'g>>,
    ) -> Result<(super::Parse<'g, 's>, super::SubtreeIndex), ReduceError<Infallible>> {
        let offset = work.map_or(0, |(start, _)| start);
        if let Some((_, w)) = work {
            w.begin(offset, source.len())?;
        }
        let buffers = self.reads.get_or_insert_with(Default::default);
        let mut index = if previous.is_some() {
            scratch.take_index()
        } else {
            super::SubtreeIndex::default()
        };
        let parse = {
            let mut edit = super::Edit::new(rule.id, scratch, previous, &mut index);
            let mut trace = Trace::new(source, offset, Sink::Index, buffers);
            let mut context = self.storage.start(source, offset, self.grammar);
            context.budget = work.map(|(_, w)| w);
            context.reads = Some(&mut trace);
            context.edit = Some(&mut edit);
            super::syntax::try_parse(
                &mut context,
                root,
                rule.recover.then_some(self.recovery_limit),
            )?
        };
        index.finish(&parse);
        Ok((parse, index))
    }

    /// Parse a top-level `item*` or `item+`, resuming at the next consuming
    /// item after a failure. The named root spans the whole input. Each
    /// skipped run becomes a single error leaf and produces one diagnostic
    /// where matching stopped. A missing first item at EOF produces one
    /// zero-width [`crate::SyntaxKind::Missing`] leaf.
    ///
    /// Other root shapes, including tokens, unapplied parameterized rules
    /// and whole-text exclusions, use [`Self::inspect`].
    #[must_use]
    pub fn parse_repetition<'s>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
    ) -> super::Parse<'g, 's> {
        super::syntax::repetition(
            self.recovery_limit,
            &mut self.start(source, source_offset),
            root_rule,
            None::<fn() -> _>,
        )
    }

    /// Retry only the runs skipped by [`Self::parse_repetition`] with an
    /// additional editing layer. The layer is built at most once, on failure.
    /// A rejected layer, partial match or match without an `@recover` fallback
    /// leaves the original skipped text and diagnostic intact. Check
    /// [`RecoveryReport::layer_error`] for a rejected grammar.
    ///
    /// The returned tree retains original declaration IDs. Declarations from
    /// the temporary layer have no origin in the base grammar. Work counters
    /// include retries, while `memo_entries` counts only the primary parser.
    #[must_use]
    pub fn parse_repetition_with<'s>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
        layer: impl FnOnce() -> crate::ParsedGrammarSource<'g>,
    ) -> super::Parse<'g, 's> {
        super::syntax::repetition(
            self.recovery_limit,
            &mut self.start(source, source_offset),
            root_rule,
            Some(layer),
        )
    }

    /// Parse with a grammar that explicitly marks fallback rules with
    /// `@recover=target`. Each winning fallback becomes one error leaf with
    /// its exact spelling and origin. An empty fallback produces a zero-width
    /// [`crate::SyntaxKind::Missing`] naming `target`. Nested failures in an
    /// error leaf are hidden.
    ///
    /// Diagnostics for the target rule precede any final region error.
    /// Unmarked rules behave as in [`Self::inspect`]. Use a separate
    /// grammar without fallback rules for strict validation.
    #[must_use]
    pub fn parse_recovering<'s>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
    ) -> super::Parse<'g, 's> {
        let limit = self.recovery_limit;
        super::syntax::parse(
            &mut self.start(source, source_offset),
            root_rule,
            Some(limit),
        )
    }

    /// Visit the lossless syntax in source order without building an Arbeto tree.
    ///
    /// Use this to feed a Rowan tree builder or rewrite tokens while preserving
    /// comments and whitespace. The visitor runs only after the whole region
    /// matches, so it never has to undo a write. On failure it receives nothing.
    /// For long lists, [batching](Self::set_visit_batch_size) can reduce peak memory.
    ///
    /// ```
    /// use arbeto::{Grammar, SyntaxEvent};
    ///
    /// let grammar = Grammar::compile("rule name token = [a-z]+").unwrap();
    /// let mut output = String::new();
    /// grammar.parser().visit("name", "  old // old", 0, |event| {
    ///     if let SyntaxEvent::Token(t) = event {
    ///         output.push_str(if t.kind.name() == Some("name") { "new" } else { t.text });
    ///     }
    /// }).unwrap();
    /// assert_eq!(output, "  new // old");
    /// ```
    pub fn visit<'s>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
        mut emit: impl FnMut(SyntaxEvent<'g, 's>),
    ) -> Result<ParseMetrics, ParseError<'g>> {
        let batch_size = self.visit_batch_size;
        events::visit(
            &mut self.start(source, source_offset),
            root_rule,
            batch_size,
            &mut emit,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batched_visits_emit_identical_events_and_never_publish_a_failed_prefix() {
        let grammar = Grammar::compile(
            "rule trivia raw = [_]+ #spaces
             rule root = item+ #records
             rule item = key:word `=` number `;`
             rule word token = [λ]+
             rule number token = [0-9]+",
        )
        .unwrap();
        let source = alloc::format!("___{}__", "λ_=12;_".repeat(300));
        let mut expected = alloc::vec::Vec::new();
        let ordinary = grammar
            .parser()
            .visit("root", &source, 57, |e| expected.push(e))
            .unwrap();
        let mut parser = grammar.parser();
        parser.set_visit_batch_size(Some(128));
        let mut seen = expected.iter();
        let metrics = parser
            .visit("root", &source, 57, |event| {
                assert_eq!(Some(&event), seen.next())
            })
            .unwrap();
        assert!(seen.next().is_none());
        assert_eq!(metrics.nodes_recorded, 2 * ordinary.nodes_recorded);
        let capacity = parser.storage.arena.nodes.capacity();
        let bigger = source.repeat(3);
        parser.visit("root", &bigger, 57, |_| {}).unwrap();
        assert_eq!(capacity, parser.storage.arena.nodes.capacity());
        let damaged = alloc::format!("{source}λ_=?;");
        let error = parser
            .visit("root", &damaged, 57, |_| {
                panic!("failed visit emitted an event")
            })
            .unwrap_err();
        assert_eq!(
            error,
            grammar.parser().parse("root", &damaged, 57).unwrap_err()
        );
        parser.visit("root", "λ=1;", 0, |_| {}).unwrap();
        parser.set_visit_batch_size(None);
        assert_eq!(parser.visit("root", &source, 57, |_| {}).unwrap(), ordinary);
    }

    #[test]
    fn visit_batches_wait_for_lookahead_and_respect_backtracking() {
        let g = Grammar::compile(
            "
            rule root = item*
            rule item raw = &(part part?) part
            rule part raw = [λ]
            rule fallback = item* `!` | item*
        ",
        )
        .unwrap();
        let src = "λλλ";
        for name in ["root", "fallback"] {
            let mut expected = alloc::vec::Vec::new();
            let ordinary = g
                .parser()
                .visit(name, src, 5, |e| expected.push(e))
                .unwrap();
            let mut parser = g.parser();
            parser.set_visit_batch_size(Some(0));
            let mut actual = alloc::vec::Vec::new();
            let metrics = parser.visit(name, src, 5, |e| actual.push(e)).unwrap();
            assert_eq!(actual, expected);
            if name == "fallback" {
                assert_eq!(metrics, ordinary);
            }
        }
    }

    #[test]
    fn reduction_storage_is_independent_of_flat_list_length() {
        let grammar = Grammar::compile(
            "rule trivia raw = [ ]+
             rule root = list<item>
             rule list<x> = x (`,` x)*
             rule item token = [a-z]+",
        )
        .unwrap();
        let mut parser = grammar.parser();
        let mut capacities = |input: &str| {
            parser.reduce("root", input, 0, &mut ()).unwrap();
            let storage = &parser.storage;
            assert_eq!(storage.arena.nodes.capacity(), 0);
            assert_eq!(storage.arena.links.capacity(), 0);
            assert_eq!(storage.arena.pending.capacity(), 0);
            assert_eq!(storage.memo.frontier.capacity(), 0);
            assert_eq!(storage.memo.rules.entries.capacity(), 0);
            assert_eq!(storage.memo.applications.entries.capacity(), 0);
            assert_eq!(storage.memo.trivia.capacity(), 0);
            (
                storage.calls.capacity(),
                storage.checkpoints.capacity(),
                storage.bindings.capacity(),
                parser.reduction.capacities(),
            )
        };
        assert_eq!(
            capacities("a, b"),
            capacities(&("a, ".repeat(10_000) + "b"))
        );
        parser.release_storage();
        assert_eq!(parser.reduction.capacities(), (0, 0));
    }

    #[test]
    fn releasing_capacity_preserves_results_and_allows_further_parses() {
        let grammar = Grammar::compile("rule item = [a-z]+").unwrap();
        let mut parser = grammar.parser();
        let first = parser.inspect("item", "first", 0);
        assert!(parser.storage.arena.nodes.capacity() > 0);
        assert!(parser.storage.memo.rules.entries.capacity() > 0);
        parser.release_storage();
        assert_eq!(parser.storage.arena.nodes.capacity(), 0);
        assert_eq!(parser.storage.memo.rules.entries.capacity(), 0);
        assert_eq!(parser.inspect("item", "first", 0), first);
    }
}

#[cfg(test)]
mod recovery_tests {
    use crate::{ExpectedFragment, Grammar, GrammarError, Span, SyntaxKind, parse_grammar_source};
    use alloc::string::String;

    #[test]
    fn one_allowance_covers_every_run_and_resets_per_region() {
        let grammar = Grammar::compile(
            "rule file = item+
             rule item = [0-9]",
        )
        .unwrap();
        let mut parser = grammar.parser();
        parser.set_recovery_limit(3);
        let source = "é1🐾2";
        let tree = parser.parse_repetition("file", source, 7);
        assert_eq!(tree.recovery.diagnostic_replays, 2);
        assert_eq!(tree.recovery.resync_attempts, 1);
        assert_eq!(tree.recovery.attempts(), 3);
        assert!(tree.recovery.limited);
        assert_eq!(tree.errors.len(), 2);
        let tail = tree.root().leaves().last().unwrap();
        assert_eq!(tail.text(), "🐾2");
        assert_eq!(tail.span(), Span::new(10, 15));
        assert_eq!(tail.element().kind, SyntaxKind::RecoveryError);
        assert_eq!(
            tree.root().leaves().map(|n| n.text()).collect::<String>(),
            source
        );
        assert!(tree.into_result().is_err());

        let exact = parser.parse_repetition("file", "é🐾1", 0);
        assert_eq!(exact.recovery.attempts(), 3);
        assert!(!exact.recovery.limited);
        assert_eq!(exact.root().leaves().last().unwrap().text(), "1");

        let long = "?".repeat(100_000);
        let damaged = parser.parse_repetition("file", &long, 0);
        assert_eq!(damaged.recovery.resync_attempts, 2);
        assert_eq!(damaged.errors.len(), 1);
        assert_eq!(damaged.root().leaves().next().unwrap().text(), long);
        parser.release_storage();
        let valid = parser.parse_repetition("file", "123", 0);
        assert_eq!(valid.recovery.limit, 3);
        assert_eq!(valid.recovery.attempts(), 0);
        assert!(!valid.recovery.limited);
        assert!(valid.errors.is_empty());
    }

    #[test]
    fn retries_and_fallback_queries_share_the_primary_limit() {
        let grammar = Grammar::compile(
            "grammar base
             rule file = item+
             rule item = digit
             rule digit = [0-9]",
        )
        .unwrap();
        let mut parser = grammar.parser();
        let layer = || {
            parse_grammar_source(
                "grammar editing extends base
             rule item @recover=digit := `?`",
            )
        };
        for limit in 0..=4 {
            parser.set_recovery_limit(limit);
            let tree = parser.parse_repetition_with("file", "? 2", 15, || {
                assert!(limit >= 3, "no allowance to build an editing layer");
                layer()
            });
            assert_eq!(tree.recovery.limited, limit < 4);
            assert_eq!(tree.recovery.attempts(), limit);
            assert_eq!(tree.recovery.layer_retries, usize::from(limit >= 3));
            assert_eq!(tree.errors.len(), 1);
            assert_eq!(
                tree.root().leaves().map(|n| n.text()).collect::<String>(),
                "? 2"
            );
            if limit == 3 {
                assert_eq!(tree.errors[0].expected, [ExpectedFragment::Rule("digit")]);
                assert_eq!(tree.errors[0].span, Span::new(15, 16));
            }
        }
        parser.set_recovery_limit(0);
        let missing = parser.parse_repetition("file", "", 9);
        assert!(missing.recovery.limited);
        assert_eq!(missing.errors[0].span, Span::new(9, 9));
        assert!(matches!(
            missing.root().leaves().next().unwrap().element().kind,
            SyntaxKind::Missing { .. }
        ));
        assert_eq!(
            parser.parse("item", "?", 1),
            grammar.parser().parse("item", "?", 1)
        );
    }

    #[test]
    fn a_rejected_layer_is_distinct_from_an_unsuccessful_repair() {
        let grammar =
            Grammar::compile("grammar base\nrule file = item*\nrule item = [0-9]").unwrap();
        let mut parser = grammar.parser();
        let bad = parser.parse_repetition_with("file", "?", 0, || {
            parse_grammar_source("grammar editing extends base\nrule item := absent")
        });
        let miss = parser.parse_repetition_with("file", "?", 0, || {
            parse_grammar_source("grammar editing extends base\nrule item := `!`")
        });
        assert_eq!(bad.errors, miss.errors);
        assert_eq!(bad.root(), miss.root());
        assert_eq!(bad.recovery.layer_retries, 0);
        assert_eq!(miss.recovery.layer_retries, 1);
        assert!(miss.recovery.layer_error.is_none());
        let Some(GrammarError::ValidationFailed { diagnostics, .. }) = bad.recovery.layer_error
        else {
            panic!("missing editing-layer validation failure")
        };
        assert_eq!(diagnostics[0].reference(), Some("absent"));
    }

    #[test]
    fn exhausted_replays_preserve_every_explicit_fallback() {
        let grammar = Grammar::compile(
            "rule list = (digit | bad)+
             rule digit = [0-9]
             rule bad @recover=digit = `?`",
        )
        .unwrap();
        let mut parser = grammar.parser();
        parser.set_recovery_limit(1);
        let tree = parser.parse_recovering("list", "?1??", 20);
        assert!(tree.recovery.limited);
        assert_eq!(tree.recovery.diagnostic_replays, 1);
        assert_eq!(tree.errors.len(), 3);
        assert_eq!(tree.errors[0], grammar.diagnose("digit", "?", 0, 20));
        assert_eq!(tree.errors[1].expected, [ExpectedFragment::Rule("digit")]);
        assert_eq!(tree.errors[2].span, Span::new(23, 24));
        assert_eq!(
            tree.root().leaves().map(|n| n.text()).collect::<String>(),
            "?1??"
        );
    }
}
