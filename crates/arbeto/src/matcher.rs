//! Packrat matcher with explicit call and backtracking stacks.
//!
//! This module owns the internal match arena, per-position packrat memo tables,
//! expression evaluation, direct left-recursion seed-and-grow matching,
//! top-level repetition recovery, and the public parser entry points.

mod arena;
mod events;
mod explain;
#[cfg(feature = "generated")]
#[doc(hidden)]
pub mod generated;
mod growth;
mod parser;
mod reads;
mod work;
pub use work::WorkBudget;
mod reduce;
mod retire;
mod syntax;
use arena::Record;
pub use events::{SyntaxElement, SyntaxEvent};
pub use explain::{ParseExplanation, RuleContext};
pub use parser::{Parser, RecoveryReport};
pub use reads::{RuleProfile, RuleRead};
pub use reduce::{CollectInto, ReduceError, Reducer, Reduction};
pub(crate) use syntax::LocalSyntax;
use syntax::reuse::Edit;
pub(crate) use syntax::reuse::{
    Index as SubtreeIndex, IndexedRule, Previous, Scratch as SubtreeWork,
};
pub use syntax::{Parse, SyntaxNode, SyntaxTree};

use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;
use core::num::NonZeroU32;
use core::ops::{ControlFlow, Range};

use crate::Span;
use crate::class::Class;
use crate::error::{ExpectedFragment, ParseError};
use crate::expr::RuleExpression;
use crate::grammar::program::{
    Application, Body, Call, CutTarget, Guard, Op, Program, Scan, ScanMode, Scope, Terminal,
    TerminalId, match_input,
};
use crate::grammar::{
    AlternativeId, DeclarationId, First, Grammar, ResolvedRule, RuleShape, TriviaMode, TriviaPolicy,
};
use crate::tree::{ParseMetrics, SyntaxKind};

/// Successful expression match.
///
/// The match's children are not stored here: they are the links that
/// [`execute_body`] left on [`MatchArena::pending`] above the
/// pending length the caller observed before the call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ExpressionMatch<'g> {
    branch: usize,
    alternative_name: Option<&'g str>,
    end: usize,
    /// Set when a [`RuleExpression::Cut`] inside this match has committed.
    /// Sequences propagate the commit. Choices, optionals, repetitions,
    /// predicates and rule calls contain it.
    committed: bool,
}

impl ExpressionMatch<'_> {
    fn at(end: usize) -> Self {
        Self {
            end,
            branch: 0,
            committed: false,
            alternative_name: None,
        }
    }
}

/// Memoized result of a parametric application: the match plus its
/// children, stored as a run of [`MatchArena::links`].
#[derive(Clone, Debug, Eq, PartialEq)]
struct ApplyMatch {
    end: usize,
    children: Range<usize>,
}

/// Index of a node in [`MatchArena::nodes`].
type NodeId = usize;

/// Keep only the winning branch ID and its label for named matches.
/// The declaration already holds the name. Recover it when emitting
/// syntax, after abandoned alternatives are out of the picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision<'g> {
    Rule(AlternativeId, Option<&'g str>),
    Token(AlternativeId, Option<&'g str>),
    /// A memoizable group whose children are spliced into the parent.
    Inline,
    Terminal(TerminalId),
    Leaf(SyntaxKind<'g>),
}

/// Reference from a parent to a child node, carrying the `name:expr`
/// binding the parent attached. Bindings live on the link rather than
/// on the node so one memoized node can be shared by parents that bind
/// it differently.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ChildLink<'g> {
    node: NodeId,
    binding: Option<&'g str>,
}

/// Per-parse storage for matched nodes.
///
/// Matching records nodes here and refers to them by [`NodeId`], so a
/// memo hit hands back an id instead of copying a subtree. Nodes are
/// immutable once recorded; nodes from abandoned alternatives stay
/// unreferenced until parser storage is cleared.
struct MatchArena<'g> {
    nodes: Vec<Record>,
    /// Full metadata for labeled alternatives, repairs and large child ranges.
    extra: Vec<(Decision<'g>, Range<usize>)>,
    /// Nested matches under a token contribute only their end position.
    in_token: bool,
    /// Children of finished nodes and memoized parametric applications.
    links: Vec<ChildLink<'g>>,
    /// Children of in-progress matches, innermost last. A successful
    /// [`execute_body`] leaves its children on top; a failed one
    /// leaves the stack as it found it.
    pending: Vec<ChildLink<'g>>,
    /// Ancestors of the current element during lossless output. Reused
    /// across regions, including after a visitor unwinds.
    ancestors: Vec<events::Ancestor>,
    // Named trivia already matched in a retired part of the input.
    trivia: VecDeque<NodeId>,
}

impl<'g> MatchArena<'g> {
    const fn new() -> Self {
        Self {
            nodes: Vec::new(),
            extra: Vec::new(),
            in_token: false,
            links: Vec::new(),
            pending: Vec::new(),
            ancestors: Vec::new(),
            trivia: VecDeque::new(),
        }
    }

    fn clear(&mut self) {
        self.nodes.clear();
        self.extra.clear();
        self.links.clear();
        self.pending.clear();
        self.ancestors.clear();
        self.trivia.clear();
        self.in_token = false;
    }

    /// Records a childless node and pushes it as a pending child.
    fn push_leaf(&mut self, decision: Decision<'g>, start: usize, end: usize) {
        if !self.in_token {
            let node = self.record(decision, start, end, 0..0);
            self.pending.push(ChildLink {
                node,
                binding: None,
            });
        }
    }

    fn push_child(&mut self, node: NodeId) {
        self.push_bound_child(node, None);
    }

    fn bind_children(&mut self, from: usize, name: &'g str) {
        for child in &mut self.pending[from..] {
            child.binding = Some(name);
        }
    }

    fn push_bound_child(&mut self, node: NodeId, binding: Option<&'g str>) {
        if self.inline(node) {
            let from = self.pending.len();
            self.push_stored_links(self.children(node));
            if let Some(name) = binding {
                self.bind_children(from, name);
            }
        } else {
            self.pending.push(ChildLink { node, binding });
        }
    }

    /// Seal a rule at the point where its children and metadata are known.
    /// Returning an existing child also makes memo hits reuse its node ID.
    fn finish(
        &mut self,
        target: &ResolvedRule<'_, 'g>,
        shape: RuleShape,
        start: usize,
        from: usize,
        matched: ExpressionMatch<'g>,
    ) -> NodeId {
        let ExpressionMatch {
            end,
            alternative_name,
            branch,
            ..
        } = matched;
        let (origin, needs_node) = target.branch(branch);
        if shape == RuleShape::Token {
            self.pending.truncate(from);
            return self.record(Decision::Token(origin, alternative_name), start, end, 0..0);
        }
        let elide = shape != RuleShape::Node && alternative_name.is_none() && !needs_node;
        if elide
            && let [child] = self.pending[from..]
            && child.binding.is_none()
            && self.nodes[child.node].start == start
            && self.nodes[child.node].end == end
        {
            self.pending.truncate(from);
            return child.node;
        }
        let children = self.store_links(from);
        self.pending.truncate(from);
        let decision = if elide && shape == RuleShape::Inline {
            Decision::Inline
        } else {
            Decision::Rule(origin, alternative_name)
        };
        self.record(decision, start, end, children)
    }

    /// Pushes a stored run of [`Self::links`] back as pending children.
    fn push_stored_links(&mut self, links: Range<usize>) {
        self.pending.extend_from_slice(&self.links[links]);
    }

    /// Copies the pending links above `from` into [`Self::links`].
    fn store_links(&mut self, from: usize) -> Range<usize> {
        let start = self.links.len();
        self.links.extend_from_slice(&self.pending[from..]);
        start..self.links.len()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ParseFailure<'g> {
    /// Head of the first expectation's path during explanation replay.
    path: Option<NonZeroU32>,
    span: Span,
    expected: Vec<ExpectedFragment<'g>>,
    // Primary alternatives precede the structural details covered by labels.
    primary: usize,
    /// Set when a [`RuleExpression::Cut`] earlier in the failing sequence has
    /// committed. [`RuleExpression::Choice`] returns the failure as the
    /// choice's failure (no fallthrough) and clears the flag so an outer
    /// choice can still try its alternatives.
    committed: bool,
}

/// Storage shared by independent parses of the same grammar. Only these
/// buffers survive between calls. Input borrows and work counters live in
/// a fresh ParseContext for each region.
struct ParseStorage<'p, 'g> {
    growth: Vec<growth::GroupFrame<'p, 'g>>,
    calls: Vec<Suspended<'p, 'g>>,
    bindings: Vec<CallFrame<'p, 'g>>,
    checkpoints: Vec<Checkpoint>,
    choices: Vec<Option<ParseFailure<'g>>>,
    arena: MatchArena<'g>,
    memo: MemoTables<'g>,
}

struct MemoTables<'g> {
    /// First live input position. Match spans stay region-relative.
    base: usize,
    frontier: Vec<usize>,
    rules: PositionMemo<MemoKey, RuleMatch>,
    applications: PositionMemo<ApplyMemoKey, Result<ApplyMatch, ParseFailure<'g>>>,
    // Only diagnostic passes retain detailed failures.
    failures: Vec<ParseFailure<'g>>,
    /// End of a custom trivia run by byte position, or usize::MAX if uncached.
    trivia: Vec<usize>,
}

impl MemoTables<'_> {
    fn len(&self) -> usize {
        self.rules.len() + self.applications.len()
    }

    // One high-water mark per entry slot. On any retry or backwards
    // call, memoize this rule for the rest of the parse. Even a loop
    // repeatedly probing one suffix can bypass its table only once.
    fn first_visit(&mut self, slot: usize, position: usize, slots: usize) -> bool {
        if self.frontier.is_empty() {
            self.frontier.resize(slots, 0);
        }
        let frontier = &mut self.frontier[slot];
        if position < *frontier {
            *frontier = usize::MAX;
            return false;
        }
        *frontier = position + 1;
        true
    }

    // Lookahead can have cached matches at or beyond the next iteration.
    // Keep them, along with the syntax they reference, until we pass them.
    fn can_retire_before(&self, end: usize) -> bool {
        let consumed = end - self.base;
        self.rules.heads.len() <= consumed
            && self.applications.heads.len() <= consumed
            && self.trivia.len() <= consumed
    }

    fn retire_before(&mut self, end: usize) {
        debug_assert!(self.can_retire_before(end));
        debug_assert!(self.failures.is_empty());
        self.base = end;
        self.rules.clear();
        self.applications.clear();
        self.trivia.clear();
    }

    fn clear(&mut self) {
        self.base = 0;
        self.frontier.clear();
        self.rules.clear();
        self.applications.clear();
        self.failures.clear();
        self.trivia.clear();
    }
}

impl<'p, 'g> ParseStorage<'p, 'g> {
    const fn new() -> Self {
        Self {
            growth: Vec::new(),
            calls: Vec::new(),
            bindings: Vec::new(),
            arena: MatchArena::new(),
            checkpoints: Vec::new(),
            choices: Vec::new(),
            memo: MemoTables {
                base: 0,
                frontier: Vec::new(),
                rules: PositionMemo::new(),
                applications: PositionMemo::new(),
                failures: Vec::new(),
                trivia: Vec::new(),
            },
        }
    }

    fn start<'a, 's>(
        &'a mut self,
        source: &'s str,
        source_offset: usize,
        root_lookup: &'p Grammar<'g>,
    ) -> ParseContext<'a, 'p, 'g, 's> {
        source_offset
            .checked_add(source.len())
            .expect("source offset overflow");
        self.start_with(source, source_offset, root_lookup, Tree::default())
    }

    fn start_with<'a, 's, O>(
        &'a mut self,
        source: &'s str,
        source_offset: usize,
        root_lookup: &'p Grammar<'g>,
        output: O,
    ) -> ParseContext<'a, 'p, 'g, 's, O> {
        ParseContext {
            output,
            budget: None,
            source,
            source_offset,
            root_lookup,
            trivia_first: root_lookup.trivia_first(),
            growth: &mut self.growth,
            calls: &mut self.calls,
            bindings: &mut self.bindings,
            arena: &mut self.arena,
            checkpoints: &mut self.checkpoints,
            choices: &mut self.choices,
            memo: &mut self.memo,
            next_frame_id: 0,
            metrics: ParseMetrics::default(),
            reads: None,
            edit: None,
            collect_expected: true,
            farthest: None,
            explanation: None,
            stream: None,
            lookahead_depth: 0,
            trivia_depth: 0,
        }
    }
}

struct ParseContext<'a, 'p, 'g, 's, O = Tree<'g>> {
    output: O,
    budget: Option<&'a WorkBudget<'a>>,
    growth: &'a mut Vec<growth::GroupFrame<'p, 'g>>,
    calls: &'a mut Vec<Suspended<'p, 'g>>,
    bindings: &'a mut Vec<CallFrame<'p, 'g>>,
    checkpoints: &'a mut Vec<Checkpoint>,
    choices: &'a mut Vec<Option<ParseFailure<'g>>>,
    source: &'s str,
    source_offset: usize,
    /// Entry grammar lookup for this parse. Custom trivia rules always
    /// resolve through this root grammar so a child grammar that overrides
    /// `trivia` (or sets an explicit [`TriviaPolicy`]) governs trivia skipping
    /// even inside rules inherited from an ancestor grammar.
    root_lookup: &'p Grammar<'g>,
    trivia_first: First,
    arena: &'a mut MatchArena<'g>,
    memo: &'a mut MemoTables<'g>,
    next_frame_id: usize,
    metrics: ParseMetrics,
    reads: Option<&'a mut reads::Trace<'a, 's>>,
    edit: Option<&'a mut Edit<'a, 'g>>,
    // Region matching first tests the grammar without allocating expectations.
    // Recovery also defers them until a skipped region needs a diagnostic.
    collect_expected: bool,
    explanation: Option<&'a mut explain::Trace<'g>>,
    stream: Option<events::Stream<'a, 'g, 's>>,
    /// The farthest failure during a diagnostic query.
    farthest: Option<Option<ParseFailure<'g>>>,
    /// How many lookaheads and raw (token) rules enclose the expression
    /// being matched. A failure inside a lookahead is how it succeeds or
    /// decides, and one inside a token is a detail of the token, so neither
    /// is what the source was expected to hold and neither is tracked.
    lookahead_depth: usize,
    /// Nesting depth of custom trivia evaluation. While non-zero, recursive
    /// trivia skipping is suppressed so a custom trivia rule (and any helper
    /// rule it calls) runs in raw mode and cannot re-enter trivia skipping.
    trivia_depth: usize,
}

// Neither a failed match nor an unwinding visitor should leave a previous
// region's entries (including owned diagnostic vectors) in reusable storage.
impl<O> Drop for ParseContext<'_, '_, '_, '_, O> {
    fn drop(&mut self) {
        self.clear_matches();
    }
}

impl<O> ParseContext<'_, '_, '_, '_, O> {
    fn clear_matches(&mut self) {
        self.growth.clear();
        self.calls.clear();
        self.bindings.clear();
        self.checkpoints.clear();
        self.choices.clear();
        self.arena.clear();
        self.memo.clear();
        self.next_frame_id = 0;
    }
}

impl<'a, 'p, 'g, 's, O: Output<'g, 's>> ParseContext<'a, 'p, 'g, 's, O> {
    #[inline]
    fn stopped(&self) -> bool {
        self.output.stopped() || self.budget.is_some_and(WorkBudget::stopped)
    }

    #[inline]
    fn charge(&mut self, position: usize, amount: usize) -> bool {
        self.output.charge(position, amount)
            && self
                .budget
                .is_none_or(|b| b.charge(self.source_offset + position, amount))
    }

    // Look ahead one scalar past the allowance so that a truncated scan
    // cannot be mistaken for a successful match at the end of input.
    fn scan_window(&self, start: usize, lookahead: usize) -> &'s str {
        let source = self.source;
        let limit = self.output.scan_limit();
        match self.budget {
            Some(b) => scan_window(source, start, limit.min(b.remaining()), lookahead),
            None if O::TREE => source,
            None => scan_window(source, start, limit, lookahead),
        }
    }
    fn mark(&self) -> usize {
        self.output.mark(self.arena)
    }
    fn rewind(&mut self, mark: usize) {
        self.output.rewind(self.arena, mark)
    }
    const fn in_trivia(&self) -> bool {
        self.trivia_depth > 0
    }

    // Reject impossible calls from the effective slot before resolving
    // their owner and body. A successful prediction also locates the
    // first non-trivia byte. Diagnostic replay always runs the body.
    #[inline]
    fn predict(
        &mut self,
        scope: &Grammar<'g>,
        id: crate::RuleId,
        position: usize,
    ) -> Result<Option<usize>, usize> {
        let (first, trivia) = scope.prediction(id, self.root_lookup);
        if self.collect_expected || first == First::ANY {
            return Ok(None);
        }
        let start = if trivia == TriviaMode::Raw {
            position
        } else {
            self.skip_trivia(position)
        };
        if first.allows(&self.source.as_bytes()[start..]) {
            return Ok(Some(start));
        }
        if let Some(reads) = &mut self.reads {
            reads.through(start + 1);
        }
        Err(start)
    }

    #[inline]
    fn rule_start(&mut self, raw: bool, position: usize, prediction: Option<usize>) -> usize {
        let start = if raw {
            position
        } else if let Some(start) = prediction
            && self.reads.is_none()
        {
            start
        } else {
            // A traced rule must include the dependency on its own leading trivia.
            self.skip_trivia(position)
        };
        if let Some(reads) = &mut self.reads
            && prediction.is_some()
        {
            reads.through(start + 1);
        }
        start
    }

    /// Skips trivia starting at `position` according to the root grammar's
    /// [`TriviaPolicy`].
    fn skip_trivia(&mut self, position: usize) -> usize {
        if self.trivia_depth > 0 {
            return position;
        }
        match self.root_lookup.trivia_policy() {
            TriviaPolicy::Default => {
                let end = skip_default_trivia(self.scan_window(position, 2), position);
                self.charge(position, end - position);
                if let Some(reads) = &mut self.reads {
                    // A lone slash tests the following byte for a line comment.
                    reads.through(
                        end + 1 + usize::from(self.source.as_bytes().get(end) == Some(&b'/')),
                    );
                }
                end
            }
            TriviaPolicy::None => position,
            TriviaPolicy::Rule(rule_name) => self.skip_rule_trivia(rule_name, position),
        }
    }

    fn skip_rule_trivia(&mut self, rule_name: &'g str, position: usize) -> usize {
        if let Some(reads) = &mut self.reads {
            reads.through(position + 1);
        }
        if position >= self.source.len() {
            return position;
        }
        if !self.collect_expected
            && !self
                .trivia_first
                .allows(&self.source.as_bytes()[position..])
        {
            return position;
        }
        let index = position - self.memo.base;
        if O::TREE
            && let Some(&cached) = self.memo.trivia.get(index)
            && cached != usize::MAX
        {
            if let Some(reads) = &mut self.reads {
                reads.through(reads.memo.trivia[position]);
            }
            return cached;
        }
        if let Some(reads) = &mut self.reads {
            reads.begin(position);
        }
        // A trivia run may precede the token whose body triggered the skip.
        // Keep its named pieces available for lossless output.
        let outer_token = core::mem::take(&mut self.arena.in_token);
        let pending_from = self.mark();
        self.trivia_depth += 1;
        self.lookahead_depth += 1;
        let mut current = position;
        while current < self.source.len() {
            let step_pending = self.mark();
            let matched =
                interpret_rule(self, self.root_lookup, rule_name, current, RuleUse::Trivia);
            self.rewind(step_pending);
            match matched {
                Ok(node) => {
                    let end = node.end(self.arena);
                    // Zero-progress guard: a nullable trivia rule must stop
                    // immediately instead of spinning at the same offset.
                    if end <= current {
                        break;
                    }
                    current = end;
                }
                Err(_) => break,
            }
        }
        self.rewind(pending_from);
        self.lookahead_depth -= 1;
        self.trivia_depth -= 1;
        self.arena.in_token = outer_token;
        if !O::TREE {
            return current;
        }
        if index >= self.memo.trivia.len() {
            self.memo.trivia.resize(index + 1, usize::MAX);
        }
        if let Some(reads) = &mut self.reads {
            // The loop probes for another piece even at the end of input.
            reads.through(current + 1);
            reads.finish_trivia(position);
        }
        self.memo.trivia[index] = current;
        current
    }

    fn missing_rule(&mut self, name: &'g str, position: usize) -> ParseFailure<'g> {
        self.metrics.rule_attempts = self.metrics.rule_attempts.saturating_add(1);
        self.expected_at_source(position, ExpectedFragment::Rule(name), self.in_trivia())
    }

    fn expected_at_source(
        &mut self,
        position: usize,
        expected: ExpectedFragment<'g>,
        raw: bool,
    ) -> ParseFailure<'g> {
        if !self.collect_expected {
            return ParseFailure::rejected(position);
        }
        let span = self.unexpected_fragment_span(position, raw);
        ParseFailure {
            path: None,
            span,
            expected: vec![expected],
            primary: 1,
            committed: false,
        }
    }

    fn unexpected_fragment_span(&mut self, position: usize, raw: bool) -> Span {
        let start = if raw {
            position
        } else {
            self.skip_trivia(position)
        };
        let Some(first) = self.source[start..].chars().next() else {
            return Span::new(start, start);
        };
        if is_delimiter_like(first) {
            return Span::new(start, start + first.len_utf8());
        }
        let end = self.source[start..]
            .char_indices()
            .skip(1)
            .find_map(|(index, ch)| {
                (ch.is_whitespace() || is_delimiter_like(ch)).then_some(start + index)
            })
            .unwrap_or(self.source.len());
        Span::new(start, end)
    }

    /// Records `failure` as a candidate farthest failure.
    fn note_failure(&mut self, failure: &ParseFailure<'g>) {
        if self.lookahead_depth > 0 {
            return;
        }
        if self.explanation.is_some() {
            self.capture_context(failure);
        }
        if let Some(farthest) = &mut self.farthest {
            merge_failure(farthest, failure.clone());
        }
    }

    /// Records that rule `name`, tried at `position` from a caller that
    /// skips trivia, failed at `failed`. When it failed without progress
    /// past any leading trivia, the source there was expected to hold the
    /// rule as a whole.
    fn note_rule_failure(&mut self, name: &'g str, position: usize, failed: usize, raw: bool) {
        if raw || self.lookahead_depth > 0 || self.farthest.is_none() {
            return;
        }
        let start = self.skip_trivia(position);
        if failed > start {
            return;
        }
        let failure = self.expected_at_source(start, ExpectedFragment::Rule(name), raw);
        self.note_failure(&failure);
    }

    /// Region-relative end of a recorded node.
    fn node_end(&self, node: NodeId) -> usize {
        self.arena.nodes[node].end
    }

    fn finish_metrics(&self) -> ParseMetrics {
        ParseMetrics {
            memo_entries: self.memo.len(),
            nodes_recorded: self
                .metrics
                .nodes_recorded
                .saturating_add(self.arena.nodes.len()),
            ..self.metrics
        }
    }
}

/// Packrat memo table indexed relative to the first live input position.
///
/// Every position owns a chain of entries threaded through `entries`
/// (most recent first), so a lookup compares only the entries recorded at
/// its own position. That chain is bounded by the number of distinct rule
/// keys tried at one position, which depends on the grammar, not on the
/// input size; a flat table would instead make every lookup linear in the
/// number of entries recorded so far, and the whole parse quadratic.
struct PositionMemo<K, V> {
    /// Head entry index per position, or [`PositionMemo::NO_ENTRY`].
    /// Grown on demand to cover the largest recorded position.
    heads: Vec<usize>,
    entries: Vec<PositionMemoEntry<K, V>>,
}

struct PositionMemoEntry<K, V> {
    key: K,
    value: V,
    /// Next (older) entry at the same position, or
    /// [`PositionMemo::NO_ENTRY`].
    next: usize,
}

impl<K: PartialEq, V> PositionMemo<K, V> {
    const NO_ENTRY: usize = usize::MAX;

    const fn new() -> Self {
        Self {
            heads: Vec::new(),
            entries: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.heads.clear();
        self.entries.clear();
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns the value recorded for `key` at `position`, adding the
    /// number of entries compared to `probes`.
    fn get(&self, position: usize, key: &K, probes: &mut usize) -> Option<(usize, &V)> {
        let mut index = self.heads.get(position).copied()?;
        while index != Self::NO_ENTRY {
            let entry = &self.entries[index];
            *probes = probes.saturating_add(1);
            if entry.key == *key {
                return Some((index, &entry.value));
            }
            index = entry.next;
        }
        None
    }

    /// Records `value` for `key` at `position`. Callers look the key up
    /// first, so a position never holds two entries for one key.
    fn insert(&mut self, position: usize, key: K, value: V) -> usize {
        if position >= self.heads.len() {
            self.heads.resize(position + 1, Self::NO_ENTRY);
        }
        let index = self.entries.len();
        self.entries.push(PositionMemoEntry {
            key,
            value,
            next: self.heads[position],
        });
        self.heads[position] = index;
        index
    }
}

/// Rule-memo key within one position of a [`PositionMemo`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MemoKey {
    id: DeclarationId,
    in_trivia: bool,
}

/// Reserve the slot before descending, so re-entry at the same byte
/// detects an unsupported cycle without walking the active call stack.
#[derive(Clone, Copy)]
enum RuleMatch {
    Active,
    Matched(Hit),
    Rejected,
    Diagnostic(usize),
}

/// Parametric-application memo key within one position of a
/// [`PositionMemo`].
#[derive(Clone, Debug, Eq, PartialEq)]
struct ApplyMemoKey {
    target: DeclarationId,
    caller_scope: NonZeroU32,
    program: NonZeroU32,
    arguments: usize,
    caller_frame: Option<usize>,
    in_trivia: bool,
    in_token: bool,
}

struct Repetition<'g> {
    root: NodeId,
    // Only consuming error runs can be retried with an editing layer.
    retry_item: Option<&'g str>,
    errors: Vec<ParseError<'g>>,
}

// Resolve a top-level repetition once, using the same dispatch rules
// for strict diagnostics, recovery and dialect overrides.
struct RepeatedItem<'a, 'g> {
    target: ResolvedRule<'a, 'g>,
    lookup: &'a Grammar<'g>,
    item: &'g str,
    required: bool,
    raw: bool,
    alternative_name: Option<&'g str>,
}

fn repeated_item<'a, 'g>(entry: &'a Grammar<'g>, root_rule: &str) -> Option<RepeatedItem<'a, 'g>> {
    let target = entry.resolve_rule(root_rule)?;
    let rule = target.rule;
    let lookup = target.owner;
    if !rule.params.is_empty() || !rule.excluded_text.is_empty() || rule.shape == RuleShape::Token {
        return None;
    }
    let [branch] = rule.expression.alternatives() else {
        return None;
    };
    let origins = lookup.origins(rule.name);
    let lookup = lookup.branch(origins, 0);
    let (body, alternative_name) = match_input(branch);
    let (inner, required) = match body {
        RuleExpression::ZeroOrMore(inner) => (inner, false),
        RuleExpression::OneOrMore(inner) => (inner, true),
        _ => return None,
    };
    let &RuleExpression::Rule(item) = inner.as_ref() else {
        return None;
    };
    // Resolve the body in its author's scope, while the entry grammar
    // supplies the trivia policy for the whole parse.
    let raw = matches!(rule.trivia, TriviaMode::Raw);
    let lookup = lookup.dispatch(entry, item);
    Some(RepeatedItem {
        target,
        lookup,
        item,
        required,
        raw,
        alternative_name,
    })
}

// Keep the winning items in the same arena as ordinary rule matches.
fn match_repetition<'g>(
    context: &mut ParseContext<'_, '_, 'g, '_>,
    root_rule: &'g str,
    recovery: &mut RecoveryReport<'g>,
) -> Option<Repetition<'g>> {
    let entry = context.root_lookup;
    let source = context.source;
    let source_offset = context.source_offset;
    let RepeatedItem {
        target,
        lookup,
        item,
        required,
        raw,
        alternative_name,
    } = repeated_item(entry, root_rule)?;
    let item_raw = lookup
        .rule(item)
        .is_some_and(|rule| matches!(rule.trivia, TriviaMode::Raw));
    let mut errors = Vec::new();
    let mut position = if raw { 0 } else { context.skip_trivia(0) };
    let mut skipped = None;
    let mut retry_item = None;
    // An inline item may succeed without emitting any children, even at
    // EOF. Its success still satisfies the first iteration of item+.
    let mut needs_first = required;
    loop {
        if !raw && !item_raw {
            position = context.skip_trivia(position);
        }
        if position == source.len() && !needs_first {
            break;
        }
        // Once a run has started, every additional candidate is speculative.
        // On exhaustion the pending run covers the rest of the region.
        if skipped.is_some() && !recovery.resync() {
            break;
        }
        context.collect_expected = false;
        let result = interpret_rule(context, lookup, item, position, RuleUse::Child);
        context.collect_expected = true;
        if let Ok(Hit::Node(node)) = result
            && (context.node_end(node) > position || position == source.len())
        {
            if let Some(start) = skipped.take() {
                context.arena.push_leaf(
                    Decision::Leaf(SyntaxKind::RecoveryError),
                    start,
                    context.arena.nodes[node].start,
                );
            }
            context.arena.push_child(node);
            needs_first = false;
            position = context.node_end(node);
            continue;
        }
        // A raw item gets first chance to consume trailing whitespace.
        if item_raw && !raw && !needs_first && context.skip_trivia(position) == source.len() {
            break;
        }
        if skipped.is_none() {
            // Only the first failure of a skipped region needs a tracking parse.
            let error = match result {
                Err(_) if recovery.replay() => interpret_rule_error_with(
                    entry,
                    lookup,
                    item,
                    source,
                    position,
                    source_offset,
                    context.budget,
                ),
                _ => context
                    .expected_at_source(position, ExpectedFragment::Rule(item), item_raw)
                    .into_error(source_offset),
            };
            errors.push(error);
            if position == source.len() {
                // Only the required first item can fail here. Mark the
                // insertion once and stop without advancing past EOF.
                context.arena.push_leaf(
                    Decision::Leaf(SyntaxKind::Missing { rule: item }),
                    position,
                    position,
                );
                break;
            }
            needs_first = false;
            retry_item = Some(item);
            skipped = Some(position);
        }
        position = next_char_boundary(source, position);
    }
    if let Some(start) = skipped {
        context.arena.push_leaf(
            Decision::Leaf(SyntaxKind::RecoveryError),
            start,
            source.len(),
        );
    }
    let root = context.arena.finish(
        &target,
        RuleShape::Node,
        0,
        0,
        ExpressionMatch {
            alternative_name,
            ..ExpressionMatch::at(source.len())
        },
    );
    Some(Repetition {
        root,
        retry_item,
        errors,
    })
}

fn next_char_boundary(source: &str, position: usize) -> usize {
    if position >= source.len() {
        return source.len();
    }
    let mut next = position + 1;
    while next < source.len() && !source.is_char_boundary(next) {
        next += 1;
    }
    next
}

// Probe a region without collecting expectations. An editing layer
// must cover the full run before any of its diagnostics can be used.
fn match_prefix<'g>(
    context: &mut ParseContext<'_, '_, 'g, '_>,
    root_rule: &'g str,
) -> Option<(NodeId, usize)> {
    let lookup = context.root_lookup;
    let root_raw = lookup
        .rule(root_rule)
        .is_some_and(|rule| matches!(rule.trivia, TriviaMode::Raw));
    context.collect_expected = false;
    let mut result = interpret_rule(context, lookup, root_rule, 0, RuleUse::Root);
    context.output.retire_at = usize::MAX;
    // Region completion and diagnostic replay are outside the root call.
    context.reads = None;
    // Breaking a same-position recursion cycle can depend on the active
    // callers. Discard all candidates and retry without substitutions.
    if context.edit.as_ref().is_some_and(|edit| edit.cyclic) {
        context.edit = None;
        context.metrics = context.finish_metrics();
        context.clear_matches();
        result = interpret_rule(context, lookup, root_rule, 0, RuleUse::Root);
    }
    context.collect_expected = true;
    let Hit::Node(root) = result.ok()? else {
        unreachable!("a syntax root always produces a node")
    };
    let end = context.node_end(root);
    let trailing = if root_raw {
        end
    } else {
        context.skip_trivia(end)
    };
    Some((root, trailing))
}

// The failure may be deep inside an incomplete item. All bytes from
// the start of the unmatched suffix still belong to the error leaf.
#[derive(Debug)]
struct RegionFailure<'g> {
    suffix: usize,
    error: ParseError<'g>,
}

fn match_region<'g>(
    context: &mut ParseContext<'_, '_, 'g, '_>,
    root_rule: &'g str,
) -> (Option<NodeId>, Option<RegionFailure<'g>>) {
    let Some((root, trailing)) = match_prefix(context, root_rule) else {
        context.edit = None;
        if context.stopped() {
            return (None, None);
        }
        // Replay only a failed root. Count both passes but retain only
        // the final memo table.
        context.metrics = context.finish_metrics();
        context.clear_matches();
        let error = interpret_rule(context, context.root_lookup, root_rule, 0, RuleUse::Root)
            .expect_err("diagnostics preserve matching")
            .into_error(context.source_offset);
        return (
            None,
            Some(RegionFailure {
                suffix: context.source_offset,
                error,
            }),
        );
    };
    // The prefix already includes any permitted trailing trivia.
    let error = (trailing != context.source.len()).then(|| {
        let suffix = context.source_offset + trailing;
        // Probe just the next item. A successful prefix has already committed,
        // so a failed alternative in a previous item cannot hide this error.
        if let Some(next) = repeated_item(context.root_lookup, root_rule) {
            let error = interpret_rule_error_with(
                context.root_lookup,
                next.lookup,
                next.item,
                context.source,
                trailing,
                context.source_offset,
                context.budget,
            );
            if error.span.start > suffix {
                return RegionFailure { suffix, error };
            }
        }
        let error = context
            .expected_at_source(trailing, ExpectedFragment::EndOfRegion, true)
            .into_error(context.source_offset);
        RegionFailure { suffix, error }
    });
    (Some(root), error)
}

impl<'g> Grammar<'g> {
    /// Diagnose a rule at a region-relative byte position using fresh scratch storage.
    ///
    /// This helper is for diagnostics and recovery. It does not require the full
    /// region to be consumed, and it returns the [`ParseError`] that matching
    /// `rule_name` at `position` would produce: the failure that got farthest
    /// into the source, with every fragment expected there. That is where the
    /// source stopped matching, which is often past where the rule itself gave
    /// up: a body's repetition stops before a broken statement, but the
    /// statement's own failure is inside it. A rule that failed there without
    /// consuming anything is expected there as a whole
    /// ([`ExpectedFragment::Rule`]), alongside its first fragments; failures
    /// inside a lookahead are not counted. Positions beyond the region refer
    /// to its end. A position within a UTF-8 scalar refers to its first byte.
    ///
    /// # Panics
    ///
    /// Panics if `source_offset + source.len()` exceeds [`usize::MAX`].
    #[must_use]
    pub fn diagnose(
        &self,
        rule_name: &'g str,
        source: &str,
        position: usize,
        source_offset: usize,
    ) -> ParseError<'g> {
        interpret_rule_error_with(self, self, rule_name, source, position, source_offset, None)
    }
}

fn interpret_rule_error_with<'g>(
    entry: &Grammar<'g>,
    lookup: &Grammar<'g>,
    rule_name: &'g str,
    source: &str,
    position: usize,
    source_offset: usize,
    budget: Option<&WorkBudget<'_>>,
) -> ParseError<'g> {
    let raw = lookup
        .rule(rule_name)
        .is_some_and(|rule| matches!(rule.trivia, TriviaMode::Raw));
    // A diagnostic query cannot read before its start. Keep memo positions
    // relative to that suffix so successive errors don't allocate a fresh
    // table for every preceding byte. Only the reported span is absolute.
    let start = source.floor_char_boundary(position);
    let source_offset = source_offset
        .checked_add(start)
        .expect("source offset overflow");
    let mut storage = ParseStorage::new();
    let mut context = storage.start(&source[start..], source_offset, entry);
    context.budget = budget;
    context.farthest = Some(None);
    let Err(failure) = interpret_rule(&mut context, lookup, rule_name, 0, RuleUse::Root) else {
        return context
            .expected_at_source(0, ExpectedFragment::Rule(rule_name), raw)
            .into_error(source_offset);
    };
    // Where a repetition or option stopped is only where the rule gave up;
    // the farthest failure is where the source stopped matching.
    // On a tie put the required operand ahead of incidental probes,
    // such as another digit before a missing delimiter.
    let mut selected = Some(failure);
    if let Some(mut probe) = context.farthest.take().flatten() {
        // Replaying incidental probes must not unhide a labeled rule's details.
        if let Some(required) = &selected
            && required.position() == probe.position()
            && required.primary < required.expected.len()
        {
            probe.primary = 0;
        }
        merge_failure(&mut selected, probe);
    }
    selected.expect("failed rule").into_error(source_offset)
}

// Region roots and individual trivia matches need their own name and span.
// Only a call inside another rule can splice children into a parent.
#[derive(Clone, Copy)]
enum RuleUse {
    Trivia,
    Root,
    Child,
}

/// A token's interior and a reducer both need only the next position.
/// Keep that case distinct from an index into the syntax arena.
#[derive(Clone, Copy, Debug)]
enum Hit {
    Node(NodeId),
    End(usize),
}

impl Hit {
    fn end(self, arena: &MatchArena<'_>) -> usize {
        match self {
            Self::Node(id) => arena.nodes[id].end,
            Self::End(end) => end,
        }
    }
}

type RuleResult<'g> = Result<Hit, ParseFailure<'g>>;

/// Output-specific rule calls. The instruction loop owns control flow and
/// restores the output mark saved with each backtracking position.
trait Output<'g, 's>: Sized {
    const TREE: bool;
    fn stopped(&self) -> bool {
        false
    }
    fn charge(&mut self, _position: usize, _amount: usize) -> bool {
        true
    }
    fn scan_limit(&self) -> usize {
        usize::MAX
    }
    fn reject(&mut self, _position: usize) {}
    fn commit_repeat(
        _ctx: &mut ParseContext<'_, '_, 'g, 's, Self>,
        _root: &RuleFrame<'_, 'g>,
        _end: usize,
    ) {
    }
    fn reduce_rule(
        &mut self,
        _target: &ResolvedRule<'_, 'g>,
        _from: usize,
        _start: usize,
        _matched: &ExpressionMatch<'g>,
    ) {
    }

    fn mark(&self, arena: &MatchArena<'g>) -> usize;
    fn rewind(&mut self, arena: &mut MatchArena<'g>, mark: usize);
    fn enter<'p>(
        ctx: &mut ParseContext<'_, 'p, 'g, 's, Self>,
        target: ResolvedRule<'p, 'g>,
        prediction: Option<usize>,
        position: usize,
        usage: RuleUse,
    ) -> Result<ControlFlow<Hit, RuleFrame<'p, 'g>>, ParseFailure<'g>>;
    fn complete<'p>(
        ctx: &mut ParseContext<'_, 'p, 'g, 's, Self>,
        rule: &RuleFrame<'p, 'g>,
        result: RuleResult<'g>,
    ) -> RuleResult<'g>;
}

struct Tree<'g> {
    retire_at: usize,
    flush_at: usize,
    batch: Option<alloc::boxed::Box<syntax::Batch<'g>>>,
}

impl Default for Tree<'_> {
    fn default() -> Self {
        Self {
            retire_at: usize::MAX,
            flush_at: usize::MAX,
            batch: None,
        }
    }
}

impl<'g, 's> Output<'g, 's> for Tree<'g> {
    fn commit_repeat(ctx: &mut ParseContext<'_, '_, 'g, 's>, root: &RuleFrame<'_, 'g>, end: usize) {
        // The root repetition itself must be the sole rollback point.
        // Custom trivia has its own runner, sometimes with no suspended calls.
        if ctx.arena.nodes.len() >= ctx.output.flush_at
            && ctx.calls.is_empty()
            && !ctx.in_trivia()
            && ctx.checkpoints.len() == 1
            && ctx.memo.can_retire_before(end)
        {
            if let Some(mut stream) = ctx.stream.take() {
                stream.commit(ctx, root.start, end);
                ctx.stream = Some(stream);
            } else {
                syntax::Batch::commit(ctx, root, end);
            }
            ctx.metrics = ctx.finish_metrics();
            ctx.arena.clear();
            ctx.memo.retire_before(end);
        } else if ctx.memo.len() >= ctx.output.retire_at {
            // The successful iteration moves its own checkpoint to end.
            ctx.retire(end, ctx.checkpoints.len() - 1);
        }
    }

    const TREE: bool = true;
    fn mark(&self, arena: &MatchArena<'g>) -> usize {
        arena.pending.len()
    }
    fn rewind(&mut self, arena: &mut MatchArena<'g>, mark: usize) {
        arena.pending.truncate(mark);
    }
    fn enter<'p>(
        ctx: &mut ParseContext<'_, 'p, 'g, 's>,
        target: ResolvedRule<'p, 'g>,
        prediction: Option<usize>,
        position: usize,
        usage: RuleUse,
    ) -> Result<ControlFlow<Hit, RuleFrame<'p, 'g>>, ParseFailure<'g>> {
        enter_rule(ctx, target, prediction, position, usage)
    }
    fn complete<'p>(
        ctx: &mut ParseContext<'_, 'p, 'g, 's>,
        rule: &RuleFrame<'p, 'g>,
        result: RuleResult<'g>,
    ) -> RuleResult<'g> {
        rule.complete_tree(ctx, result, None)
    }
}

fn interpret_rule<'p, 'g, 's, O: Output<'g, 's>>(
    context: &mut ParseContext<'_, 'p, 'g, 's, O>,
    lookup: &'p Grammar<'g>,
    name: &'g str,
    position: usize,
    usage: RuleUse,
) -> RuleResult<'g> {
    let Some(id) = lookup.rule_id(name) else {
        return Err(context.missing_rule(name, position));
    };
    let prediction = context
        .predict(lookup, id, position)
        .map_err(ParseFailure::rejected)?;
    let target = lookup.resolve_call(id).expect("bound rule");
    match O::enter(context, target, prediction, position, usage)? {
        ControlFlow::Break(node) => Ok(node),
        ControlFlow::Continue(rule) => execute_body(context, rule),
    }
}

type BodyResult<'g> = Result<ExpressionMatch<'g>, ParseFailure<'g>>;

// A verified nonrecursive prefix may run before this rule needs a memo slot.
const UNMEMOIZED: usize = usize::MAX;

/// A rule can occupy a memo slot or a direct reducer's active-call slot.
/// Restore the enclosing token state even on failure or text exclusion.
struct RuleFrame<'p, 'g> {
    target: ResolvedRule<'p, 'g>,
    slot: usize,
    start: usize,
    from: usize,
    shape: RuleShape,
    outer_token: bool,
    growing: bool,
}

fn enter_rule<'p, 'g>(
    context: &mut ParseContext<'_, 'p, 'g, '_>,
    target: ResolvedRule<'p, 'g>,
    prediction: Option<usize>,
    position: usize,
    usage: RuleUse,
) -> Result<ControlFlow<Hit, RuleFrame<'p, 'g>>, ParseFailure<'g>> {
    context.metrics.rule_attempts = context.metrics.rule_attempts.saturating_add(1);
    let ResolvedRule { id, rule, .. } = target;
    let name = rule.name;
    let in_trivia = context.in_trivia();
    if !rule.params.is_empty() {
        return Err(context.expected_at_source(position, ExpectedFragment::Rule(name), in_trivia));
    }
    let key = MemoKey { id, in_trivia };
    if let Some((slot, &cached)) =
        context
            .memo
            .rules
            .get(position - context.memo.base, &key, &mut context.metrics.memo_probes)
        // Backtracking may expose a helper that was first tried under
        // a token. Re-evaluate it once to obtain its full syntax.
        && (context.arena.in_token || !matches!(cached, RuleMatch::Matched(Hit::End(_))))
    {
        if let Some(reads) = &mut context.reads {
            reads.through(reads.memo.rules[slot]);
        }
        let result = match cached {
            RuleMatch::Active => {
                if let Some(edit) = &mut context.edit {
                    edit.cyclic = true;
                }
                return Err(context.expected_at_source(
                    position,
                    ExpectedFragment::Rule(name),
                    in_trivia,
                ));
            }
            RuleMatch::Matched(hit) if context.arena.in_token => {
                Ok(Hit::End(hit.end(context.arena)))
            }
            RuleMatch::Matched(hit) => Ok(hit),
            RuleMatch::Diagnostic(index) => Err(context.memo.failures[index].clone()),
            RuleMatch::Rejected => Err(ParseFailure::rejected(position)),
        };
        context.metrics.memo_hits = context.metrics.memo_hits.saturating_add(1);
        if let Some(reads) = &mut context.reads {
            reads.hit(id);
        }
        return result.map(ControlFlow::Break);
    }
    context.metrics.memo_misses = context.metrics.memo_misses.saturating_add(1);
    let slot = context
        .memo
        .rules
        .insert(position - context.memo.base, key, RuleMatch::Active);
    if let Some(reads) = &mut context.reads {
        debug_assert_eq!(slot, reads.memo.rules.len());
        reads.begin(position);
        reads.memo.rules.push(position);
    }
    let frame = RuleFrame::begin(context, target, prediction, position, usage, slot);
    let start = frame.start;
    // The caller still decides whether to enter the rule, skips its leading
    // trivia and supplies the binding. Only the body can be substituted.
    if let Some(reads) = &mut context.reads
        && let Some(edit) = &mut context.edit
        && !in_trivia
        && !frame.outer_token
        && matches!(usage, RuleUse::Child)
        && let Some((node, anchor, examined)) = edit.lookup(id, position, start, context.arena)
    {
        reads.through(examined);
        return frame
            .complete_tree(context, Ok(Hit::Node(node)), Some(anchor))
            .map(ControlFlow::Break);
    }
    Ok(ControlFlow::Continue(frame))
}

impl<'p, 'g> RuleFrame<'p, 'g> {
    fn begin<'s, O: Output<'g, 's>>(
        context: &mut ParseContext<'_, 'p, 'g, 's, O>,
        target: ResolvedRule<'p, 'g>,
        prediction: Option<usize>,
        position: usize,
        usage: RuleUse,
        slot: usize,
    ) -> Self {
        let rule = target.rule;
        // Only raw controls diagnostics. A token independently controls syntax.
        let raw = matches!(rule.trivia, TriviaMode::Raw);
        context.lookahead_depth += usize::from(raw);
        let shape = match usage {
            RuleUse::Trivia => RuleShape::Token,
            RuleUse::Root if rule.shape != RuleShape::Token => RuleShape::Node,
            _ => rule.shape,
        };
        let opaque = shape == RuleShape::Token || context.arena.in_token;
        let outer_token = core::mem::replace(&mut context.arena.in_token, opaque);
        let raw = raw || context.in_trivia();
        let start = context.rule_start(raw, position, prediction);
        Self {
            growing: target.program().1.growth.is_some(),
            target,
            slot,
            start,
            from: context.mark(),
            shape,
            outer_token,
        }
    }

    fn body<'s, O: Output<'g, 's>>(
        &self,
        context: &ParseContext<'_, 'p, 'g, 's, O>,
    ) -> BodyFrame<'p, 'g> {
        let (program, definition) = self.target.program();
        let env = Environment {
            owner: self.target.owner,
            program,
            bindings: None,
        };
        let raw = self.target.rule.trivia.raw_body() || context.in_trivia();
        BodyFrame::new(context, env, &definition.body, self.start, raw)
    }

    // A seed and each longer prefix are complete matches in their own right.
    fn emit<'s, O: Output<'g, 's>>(
        &self,
        context: &mut ParseContext<'_, 'p, 'g, 's, O>,
        matched: ExpressionMatch<'g>,
    ) -> Hit {
        if self.outer_token {
            return Hit::End(matched.end);
        }
        if O::TREE {
            Hit::Node(context.arena.finish(
                &self.target,
                self.shape,
                self.start,
                self.from,
                matched,
            ))
        } else {
            if !context.in_trivia() {
                context
                    .output
                    .reduce_rule(&self.target, self.from, self.start, &matched);
            }
            Hit::End(matched.end)
        }
    }

    /// Start or resume a rule. Only its final result can be memoized.
    #[inline]
    fn advance<'s, O: Output<'g, 's>>(
        &self,
        context: &mut ParseContext<'_, 'p, 'g, 's, O>,
        result: Option<BodyResult<'g>>,
    ) -> ControlFlow<RuleResult<'g>, BodyFrame<'p, 'g>> {
        if context.stopped() {
            return ControlFlow::Break(Err(ParseFailure::rejected(self.start)));
        }
        let result = if self.growing {
            match growth::advance(context, self, result) {
                ControlFlow::Continue(body) => return ControlFlow::Continue(body),
                ControlFlow::Break(node) => node.and_then(|node| {
                    self.check_text(context, node.end(context.arena))?;
                    Ok(node)
                }),
            }
        } else if let Some(result) = result {
            result.and_then(|matched| {
                self.check_text(context, matched.end)?;
                Ok(self.emit(context, matched))
            })
        } else {
            return ControlFlow::Continue(self.body(context));
        };
        ControlFlow::Break(O::complete(context, self, result))
    }

    fn check_text<'s, O: Output<'g, 's>>(
        &self,
        context: &mut ParseContext<'_, 'p, 'g, 's, O>,
        end: usize,
    ) -> Result<(), ParseFailure<'g>> {
        let rule = self.target.rule;
        if !rule.excluded_text.is_empty()
            && rule
                .excluded_text
                .contains(&&context.source[self.start..end])
        {
            context.rewind(self.from);
            return Err(context.expected_at_source(
                self.start,
                ExpectedFragment::Rule(rule.name),
                rule.trivia == TriviaMode::Raw || context.in_trivia(),
            ));
        }
        Ok(())
    }

    fn complete_tree(
        &self,
        context: &mut ParseContext<'_, 'p, 'g, '_>,
        mut result: RuleResult<'g>,
        reused: Option<usize>,
    ) -> RuleResult<'g> {
        // An expectation names the whole construct. Once it has consumed
        // input, keep the more precise failure inside the construct.
        if let Err(error) = &mut result
            && context.collect_expected
            && error.position() == self.start
            && let Some(key) = self.target.rule.annotation_value("expect")
        {
            let label = ExpectedFragment::Label(key);
            error.expected.retain(|item| *item != label);
            error.expected.insert(0, label);
            error.primary = 1;
        }
        if let Err(error) = &mut result
            && let Some(trace) = &mut context.explanation
        {
            trace.enclose(error, &self.target, self.start);
        }
        let raw = self.target.rule.trivia == TriviaMode::Raw;
        context.arena.in_token = self.outer_token;
        context.lookahead_depth -= usize::from(raw);
        if let Some(reads) = &mut context.reads {
            let end = result.as_ref().ok().map(|hit| hit.end(context.arena));
            let (position, examined) = reads.finish(self.target.id, end, context.trivia_depth != 0);
            if self.slot != UNMEMOIZED {
                reads.memo.rules[self.slot] = examined;
            }
            if let Some(edit) = &mut context.edit
                && edit.rule == self.target.id
                && context.trivia_depth == 0
                && reads.inside_call()
                && let Ok(Hit::Node(node)) = result
                && !context.arena.inline(node)
                && context.arena.nodes[node].end > self.start
                && context.arena.nodes[node].start == self.start
            {
                edit.record(node, position, examined, reused);
            }
        }
        if context.memo.len() >= context.output.retire_at
            && let Ok(hit) = &result
            && hit.end(context.arena) > self.start
        {
            context.retire(hit.end(context.arena), context.checkpoints.len());
        }
        // An enclosing rule can outlive its original memo slot.
        if self.slot == UNMEMOIZED || self.start < context.memo.base {
            return result;
        }
        context.memo.rules.entries[self.slot].value = match &result {
            Ok(node) => RuleMatch::Matched(*node),
            Err(_) if !context.collect_expected => RuleMatch::Rejected,
            Err(failure) => {
                let index = context.memo.failures.len();
                context.memo.failures.push(failure.clone());
                RuleMatch::Diagnostic(index)
            }
        };
        result
    }
}

struct Checkpoint {
    position: usize,
    output: usize,
    on_failure: Guard,
}

/// Code stays in the layer that compiled it. The lexical owner can change
/// within an edited choice, independently of the application bindings.
#[derive(Clone, Copy)]
struct Environment<'a, 'g> {
    owner: &'a Grammar<'g>,
    program: &'a Program<'g>,
    // Stack slots can be reused. Memo keys use the distinct frame ID.
    bindings: Option<usize>,
}

struct CallFrame<'a, 'g> {
    id: usize,
    position: usize,
    site: &'a Application,
    caller: Environment<'a, 'g>,
    resolved: ResolvedRule<'a, 'g>,
    key: ApplyMemoKey,
    start: usize,
    children_from: usize,
    raw: bool,
    outer_token: bool,
}

fn commit(checkpoints: &mut [Checkpoint], target: CutTarget, committed: &mut bool) {
    match target {
        CutTarget::Choice(offset) => {
            let index = checkpoints.len() - 1 - offset;
            checkpoints[index].on_failure = Guard::Committed;
        }
        CutTarget::Return(_) => *committed = true,
        CutTarget::Ignore => {}
    }
}

/// The instruction cursor and rollback boundary of one active body.
struct BodyFrame<'p, 'g> {
    env: Environment<'p, 'g>,
    author: &'p Grammar<'g>,
    pc: usize,
    end: usize,
    pos: usize,
    depth: usize,
    from: usize,
    branch: usize,
    alternative_name: Option<&'g str>,
    raw: bool,
    committed: bool,
}

struct Suspended<'p, 'g> {
    caller: BodyFrame<'p, 'g>,
    on_return: Return<'p, 'g>,
}

enum Return<'p, 'g> {
    Rule {
        rule: RuleFrame<'p, 'g>,
        is_super: bool,
    },
    Application,
    Argument(Scope),
}

/// Custom trivia can enter while another body is suspended. Its runner
/// must stop at its own base, leaving the interrupted caller untouched.
fn execute_body<'p, 'g, 's, O: Output<'g, 's>>(
    context: &mut ParseContext<'_, 'p, 'g, 's, O>,
    root: RuleFrame<'p, 'g>,
) -> RuleResult<'g> {
    let base = context.calls.len();
    let mut active = match root.advance(context, None) {
        ControlFlow::Break(node) => return node,
        ControlFlow::Continue(body) => body,
    };
    'run: loop {
        let mut result = active.run(context, &root);
        // Cancellation bypasses every PEG continuation, including negative
        // predicates. The region's owner restores the initial output mark.
        loop {
            if context.stopped() {
                return Err(ParseFailure::rejected(active.pos));
            }
            if context.calls.len() == base {
                active = match root.advance(context, Some(result)) {
                    ControlFlow::Break(node) => return node,
                    ControlFlow::Continue(body) => body,
                };
                continue 'run;
            }
            let Suspended { caller, on_return } = context.calls.pop().unwrap();
            active = caller;
            let next = match on_return {
                Return::Rule { rule, is_super } => {
                    let name = rule.target.rule.name;
                    match rule.advance(context, Some(result)) {
                        ControlFlow::Break(node) => active.receive(context, node, name, is_super),
                        ControlFlow::Continue(child) => {
                            active.suspend(context, child, Return::Rule { rule, is_super });
                            continue 'run;
                        }
                    }
                }
                Return::Application => finish_application(context, result),
                Return::Argument(scope) => active.receive_argument(context, result, scope),
            };
            match active.resume(context, next) {
                Ok(()) => break,
                Err(error) => result = Err(error),
            }
        }
    }
}

impl<'p, 'g> BodyFrame<'p, 'g> {
    fn new<'s, O: Output<'g, 's>>(
        context: &ParseContext<'_, 'p, 'g, 's, O>,
        env: Environment<'p, 'g>,
        body: &Body,
        start: usize,
        raw: bool,
    ) -> Self {
        Self {
            env,
            author: env.owner,
            pc: body.start,
            end: body.end,
            pos: start,
            depth: context.checkpoints.len(),
            from: context.mark(),
            branch: 0,
            alternative_name: None,
            raw,
            committed: false,
        }
    }

    fn suspend<'s, O: Output<'g, 's>>(
        &mut self,
        context: &mut ParseContext<'_, 'p, 'g, 's, O>,
        child: Self,
        on_return: Return<'p, 'g>,
    ) {
        let caller = core::mem::replace(self, child);
        context.calls.push(Suspended { caller, on_return });
    }

    // Substitution changes the lexical environment without crossing a
    // rule boundary. A cut in the argument can commit the caller's choice.
    fn receive_argument<'s, O: Output<'g, 's>>(
        &mut self,
        context: &mut ParseContext<'_, 'p, 'g, 's, O>,
        result: BodyResult<'g>,
        scope: Scope,
    ) -> Result<usize, ParseFailure<'g>> {
        let (end, cut) = match result {
            Ok(matched) => {
                if scope.forward_label {
                    self.alternative_name = matched.alternative_name;
                }
                (Ok(matched.end), matched.committed)
            }
            Err(mut error) => {
                let cut = core::mem::take(&mut error.committed);
                (Err(error), cut)
            }
        };
        if cut {
            commit(
                &mut context.checkpoints[self.depth..],
                scope.cut,
                &mut self.committed,
            );
        }
        end
    }

    #[inline]
    fn receive<'s, O: Output<'g, 's>>(
        &self,
        context: &mut ParseContext<'_, 'p, 'g, 's, O>,
        result: RuleResult<'g>,
        name: &'g str,
        is_super: bool,
    ) -> Result<usize, ParseFailure<'g>> {
        let node = result.map_err(|mut failure| {
            failure.committed = false;
            if !is_super {
                context.note_rule_failure(name, self.pos, failure.position(), self.raw);
            }
            failure
        })?;
        if let Hit::Node(id) = node {
            context.arena.push_child(id);
        }
        Ok(node.end(context.arena))
    }

    // Keep the success and single-checkpoint retry paths in the instruction
    // loop. Otherwise even a rejected prediction passes a full ParseFailure
    // across a call boundary before trying the next alternative.
    #[inline(always)]
    fn resume<'s, O: Output<'g, 's>>(
        &mut self,
        context: &mut ParseContext<'_, 'p, 'g, 's, O>,
        next: Result<usize, ParseFailure<'g>>,
    ) -> Result<(), ParseFailure<'g>> {
        if context.stopped() {
            return Err(ParseFailure::rejected(self.pos));
        }
        match next {
            Ok(end) => self.pos = end,
            Err(error) => {
                context.output.reject(error.position());
                // Recognition can resume an ordinary choice or optional
                // operand without building or merging failure information.
                if !context.collect_expected && context.checkpoints.len() > self.depth {
                    let mark = context.checkpoints.last().unwrap();
                    if let Guard::Retry(dest) | Guard::Optional(dest) = mark.on_failure {
                        self.pc = dest;
                        self.pos = mark.position;
                        context.rewind(mark.output);
                        context.checkpoints.pop();
                        return Ok(());
                    }
                }
                (self.pc, self.pos) = unwind(context, self, error).map_err(|mut failure| {
                    failure.committed = self.committed;
                    failure
                })?;
            }
        }
        Ok(())
    }

    fn run<'s, O: Output<'g, 's>>(
        &mut self,
        context: &mut ParseContext<'_, 'p, 'g, 's, O>,
        root: &RuleFrame<'p, 'g>,
    ) -> BodyResult<'g> {
        while self.pc < self.end {
            if !context.charge(self.pos, 1) {
                return Err(ParseFailure::rejected(self.pos));
            }
            let program = self.env.program;
            let op = program.op(self.pc);
            self.pc += 1;
            let next = match op {
                Op::Enter(_) | Op::Leave => continue,
                Op::Match(i) => {
                    match_terminal(context, program, i, self.pos, self.raw).map(|m| m.end)
                }
                Op::Branch(distance) => {
                    self.author = self.env.owner.author(distance);
                    continue;
                }
                Op::Missing(name) => Err(context.missing_rule(name, self.pos)),
                Op::MissingOperand(name) => Err(context.expected_at_source(
                    self.pos,
                    ExpectedFragment::Rule(name),
                    self.raw,
                )),
                Op::Call(call) | Op::TryCall { call, .. } => {
                    let (scope, index) = call
                        .target(context.root_lookup, self.author)
                        .expect("bound call");
                    let prediction = match context.predict(scope, index, self.pos) {
                        Ok(start) => start,
                        Err(start) => {
                            if let Op::TryCall { retry, .. } = op {
                                // Prediction already recorded the read. No
                                // child ran, so there is nothing to rewind.
                                context.output.reject(start);
                                self.pc = retry;
                                continue;
                            }
                            self.resume(context, Err(ParseFailure::rejected(start)))?;
                            continue;
                        }
                    };
                    if let Op::TryCall { retry, .. } = op {
                        self.pc += 1; // We are executing the following Call.
                        context.checkpoints.push(Checkpoint {
                            position: self.pos,
                            output: context.mark(),
                            on_failure: Guard::Retry(retry),
                        });
                    }
                    let target = scope.resolve_call(index).expect("bound rule");
                    // Keep diagnostic replay, custom trivia and the indexed
                    // edit rule on the ordinary memoized path.
                    let specialize = !context.collect_expected
                        && !context.in_trivia()
                        && core::ptr::eq(scope, context.root_lookup)
                        && !context
                            .edit
                            .as_ref()
                            .is_some_and(|edit| edit.rule == target.id);
                    if specialize
                        && target.rule.shape == RuleShape::Token
                        && let Some((program, scan)) = scope.scan(index)
                    {
                        let next = context.scan_token(&target, program, scan, self.pos, prediction);
                        self.resume(context, next)?;
                        continue;
                    }
                    let name = target.rule.name;
                    let is_super = matches!(call, Call::Super(_));
                    let entered = if O::TREE
                        && specialize
                        && let Some(slot) = scope.deferred_slot(index)
                        && context
                            .memo
                            .first_visit(slot, self.pos, scope.rules().len())
                    {
                        context.metrics.rule_attempts += 1;
                        if let Some(reads) = &mut context.reads {
                            reads.begin(self.pos);
                        }
                        Ok(ControlFlow::Continue(RuleFrame::begin(
                            context,
                            target,
                            prediction,
                            self.pos,
                            RuleUse::Child,
                            UNMEMOIZED,
                        )))
                    } else {
                        O::enter(context, target, prediction, self.pos, RuleUse::Child)
                    };
                    match entered {
                        Ok(ControlFlow::Continue(rule)) => match rule.advance(context, None) {
                            ControlFlow::Break(node) => self.receive(context, node, name, is_super),
                            ControlFlow::Continue(child) => {
                                self.suspend(context, child, Return::Rule { rule, is_super });
                                continue;
                            }
                        },
                        Ok(ControlFlow::Break(node)) => {
                            self.receive(context, Ok(node), name, is_super)
                        }
                        Err(error) => self.receive(context, Err(error), name, is_super),
                    }
                }
                Op::Apply(index) => {
                    let site = program.application(index);
                    self.pc = site.end;
                    let caller = Environment {
                        owner: self.author,
                        ..self.env
                    };
                    match enter_application(context, caller, site, self.pos) {
                        Ok(ControlFlow::Continue(child)) => {
                            self.suspend(context, child, Return::Application);
                            continue;
                        }
                        Ok(ControlFlow::Break(end)) => Ok(end),
                        Err(error) => Err(error),
                    }
                }
                Op::Parameter(parameter) => {
                    let (index, scope) = program.parameter(parameter);
                    let frame = &context.bindings
                        [self.env.bindings.expect("parameter outside application")];
                    let argument = BodyFrame::new(
                        context,
                        frame.caller,
                        &frame.site.args[index],
                        self.pos,
                        self.raw,
                    );
                    self.suspend(context, argument, Return::Argument(scope));
                    continue;
                }
                Op::Label(name) => {
                    self.alternative_name = Some(name);
                    continue;
                }
                Op::Bind(name) => {
                    let mark = context.checkpoints.pop().unwrap();
                    if O::TREE {
                        context.arena.bind_children(mark.output, name);
                    }
                    continue;
                }
                Op::Choice => {
                    if context.collect_expected {
                        context.choices.push(None);
                    }
                    continue;
                }
                Op::Accept => {
                    context.checkpoints.pop().unwrap();
                    continue;
                }
                Op::Try(on_failure) | Op::Run(on_failure) => {
                    if matches!(op, Op::Run(_))
                        && context.arena.in_token
                        && !context.collect_expected
                        && let Some(class) =
                            program.run_class(self.pc, self.author, context.root_lookup)
                    {
                        let next = context.scan_class(self.pos, class)?;
                        if next != self.pos || matches!(on_failure, Guard::Optional(_)) {
                            self.pos = next;
                            self.pc += 2; // Skip the operand and Repeat.
                            continue;
                        }
                    }
                    if matches!(on_failure, Guard::Positive | Guard::Negative(_)) {
                        context.lookahead_depth += 1;
                    }
                    context.checkpoints.push(Checkpoint {
                        position: self.pos,
                        output: context.mark(),
                        on_failure,
                    });
                    continue;
                }
                Op::Cut(target) => {
                    commit(
                        &mut context.checkpoints[self.depth..],
                        target,
                        &mut self.committed,
                    );
                    continue;
                }
                Op::Commit {
                    end,
                    branch: selected,
                } => {
                    if let Some(index) = selected {
                        self.branch = index;
                    }
                    if context.collect_expected {
                        context.choices.pop().unwrap();
                    }
                    context.checkpoints.pop().unwrap();
                    self.pc = end;
                    continue;
                }
                Op::Repeat(dest) => {
                    let mark = context.checkpoints.last_mut().unwrap();
                    // Keep the mandatory first match of +, even when empty.
                    // All optional zero-width iterations discard their children.
                    if self.pos == mark.position {
                        if matches!(mark.on_failure, Guard::Optional(_)) {
                            let saved = mark.output;
                            context.rewind(saved);
                        }
                        context.checkpoints.pop();
                    } else {
                        O::commit_repeat(context, root, self.pos);
                        let mark = context.checkpoints.last_mut().unwrap();
                        mark.position = self.pos;
                        mark.output = context.output.mark(context.arena);
                        mark.on_failure = Guard::Optional(self.pc);
                        self.pc = dest;
                    }
                    continue;
                }
                test @ (Op::Test(_) | Op::KeywordBoundary(_)) => {
                    let mark = context.checkpoints.pop().unwrap();
                    context.rewind(mark.output);
                    context.lookahead_depth -= 1;
                    if matches!(test, Op::Test(true)) {
                        Ok(mark.position)
                    } else if let Op::KeywordBoundary(text) = test {
                        Err(context.expected_at_source(
                            mark.position - text.len(),
                            ExpectedFragment::Literal(text),
                            self.raw,
                        ))
                    } else {
                        Err(context.expected_at_source(
                            mark.position,
                            ExpectedFragment::NegativeLookahead,
                            self.raw,
                        ))
                    }
                }
                Op::Fail => {
                    Err(context.expected_at_source(self.pos, ExpectedFragment::Choice, self.raw))
                }
            };
            self.resume(context, next)?;
        }
        if context.stopped() {
            return Err(ParseFailure::rejected(self.pos));
        }
        debug_assert_eq!(self.depth, context.checkpoints.len());
        Ok(ExpressionMatch {
            branch: self.branch,
            alternative_name: self.alternative_name,
            committed: self.committed,
            end: self.pos,
        })
    }
}

/// Unwind failed operands to the next retry. Only diagnostic passes need
/// to remember earlier alternatives, and only until their choice ends.
fn unwind<'g, 's, O: Output<'g, 's>>(
    context: &mut ParseContext<'_, '_, 'g, 's, O>,
    frame: &BodyFrame<'_, 'g>,
    mut error: ParseFailure<'g>,
) -> Result<(usize, usize), ParseFailure<'g>> {
    context.note_failure(&error);
    while context.checkpoints.len() > frame.depth {
        let mark = context.checkpoints.pop().unwrap();
        if context.checkpoints.len() == frame.depth
            && let Some(trace) = &mut context.explanation
        {
            trace.choice(&mut error, frame, mark.on_failure);
        }
        context.rewind(mark.output);
        match mark.on_failure {
            Guard::Retry(dest) => {
                if context.collect_expected {
                    merge_failure(context.choices.last_mut().unwrap(), error);
                }
                return Ok((dest, mark.position));
            }
            Guard::Last | Guard::Committed => {
                if context.collect_expected {
                    let mut previous = context.choices.pop().unwrap();
                    if matches!(mark.on_failure, Guard::Last) {
                        merge_failure(&mut previous, error);
                        error = previous.unwrap();
                    }
                }
            }
            Guard::Required => {}
            Guard::Positive => {
                context.lookahead_depth -= 1;
                context.note_failure(&error);
            }
            Guard::Negative(dest) => {
                context.lookahead_depth -= 1;
                return Ok((dest, mark.position));
            }
            Guard::Optional(dest) => return Ok((dest, mark.position)),
        }
    }
    context.rewind(frame.from);
    Err(error)
}

impl<'p, 'g, 's, O: Output<'g, 's>> ParseContext<'_, 'p, 'g, 's, O> {
    fn scan_class(&mut self, pos: usize, class: &Class) -> Result<usize, ParseFailure<'g>> {
        let len = class.prefix_len(&self.scan_window(pos, 1)[pos..]);
        if !self.charge(pos, len) {
            return Err(ParseFailure::rejected(pos));
        }
        if let Some(reads) = &mut self.reads {
            reads.through(pos + len + 1);
        }
        Ok(pos + len)
    }

    // Linked token parts cannot call another body or produce visible
    // children. Keep the caller active throughout the entire scan.
    fn scan_token(
        &mut self,
        target: &ResolvedRule<'p, 'g>,
        program: &Program<'g>,
        scan: &Scan,
        pos: usize,
        prediction: Option<usize>,
    ) -> Result<usize, ParseFailure<'g>> {
        self.metrics.rule_attempts += 1;
        if let Some(reads) = &mut self.reads {
            reads.begin(pos);
        }
        let start = self.rule_start(target.rule.trivia == TriviaMode::Raw, pos, prediction);
        let outer = core::mem::replace(&mut self.arena.in_token, true);
        let result = self.scan_parts(program, scan, start);
        self.arena.in_token = outer;
        if let Some(reads) = &mut self.reads {
            reads.finish(target.id, result.as_ref().ok().copied(), false);
        }
        let end = result?;
        if !outer {
            let from = self.mark();
            let matched = ExpressionMatch::at(end);
            if O::TREE {
                let node = self
                    .arena
                    .finish(target, RuleShape::Token, start, from, matched);
                self.arena.push_child(node);
            } else {
                self.output.reduce_rule(target, from, start, &matched);
            }
        }
        Ok(end)
    }

    fn scan_parts(
        &mut self,
        program: &Program<'g>,
        scan: &Scan,
        mut pos: usize,
    ) -> Result<usize, ParseFailure<'g>> {
        for part in program.parts(scan) {
            if !self.charge(pos, 1) {
                return Err(ParseFailure::rejected(pos));
            }
            if let ScanMode::Run { required } = part.mode {
                let (_, class) = program.terminal(part.terminal);
                let end = self.scan_class(pos, class.expect("class run"))?;
                if required && pos == end {
                    return Err(ParseFailure::rejected(pos));
                }
                pos = end;
                continue;
            }
            match match_terminal(self, program, part.terminal, pos, scan.raw) {
                Ok(matched) => pos = matched.end,
                Err(error) if part.mode == ScanMode::Optional && !self.stopped() => {
                    self.output.reject(error.position())
                }
                Err(error) => return Err(error),
            }
        }
        Ok(pos)
    }
}

fn match_terminal<'g, 's, O: Output<'g, 's>>(
    context: &mut ParseContext<'_, '_, 'g, 's, O>,
    program: &Program<'g>,
    index: usize,
    position: usize,
    raw: bool,
) -> Result<ExpressionMatch<'g>, ParseFailure<'g>> {
    let (terminal, class) = program.terminal(index);
    match terminal {
        Terminal::Literal(value) | Terminal::Caseless(value) => {
            let start = if raw {
                position
            } else {
                context.skip_trivia(position)
            };
            if !context.charge(start, value.len()) {
                return Err(ParseFailure::rejected(start));
            }
            let end = start + value.len();
            let caseless = matches!(terminal, Terminal::Caseless(_));
            let matched = matches_literal(context.source, start, value, caseless);
            if let Some(reads) = &mut context.reads {
                reads.literal(start, value, caseless, matched);
            }
            if !matched {
                return Err(context.expected_at_source(
                    start,
                    ExpectedFragment::Literal(value),
                    raw,
                ));
            }
            if O::TREE {
                context
                    .arena
                    .push_leaf(Decision::Terminal(program.terminal_id(index)), start, end);
            }
            Ok(ExpressionMatch::at(end))
        }
        Terminal::Class(value) => {
            let start = position;
            let first = context.source[start..].chars().next();
            if let Some(reads) = &mut context.reads {
                reads.through(start + first.map_or(1, char::len_utf8));
            }
            let matched_ch =
                first.filter(|&ch| class.expect("compiled character class").contains(ch));
            let Some(ch) = matched_ch else {
                return Err(context.expected_at_source(
                    start,
                    ExpectedFragment::CharacterClass(value),
                    raw,
                ));
            };
            let end = start + ch.len_utf8();
            if O::TREE {
                context
                    .arena
                    .push_leaf(Decision::Terminal(program.terminal_id(index)), start, end);
            }
            Ok(ExpressionMatch::at(end))
        }
        Terminal::Until(value) => {
            let start = position;
            let window = context.scan_window(start, value.len());
            let delimiter = window[start..].find(value).map(|i| start + i);
            if let Some(reads) = &mut context.reads {
                reads.through(delimiter.map_or(context.source.len() + 1, |pos| pos + value.len()));
            }
            let relative_end = delimiter.unwrap_or(context.source.len());
            if !context.charge(start, relative_end - start) {
                return Err(ParseFailure::rejected(start));
            }
            if O::TREE {
                context.arena.push_leaf(
                    Decision::Terminal(program.terminal_id(index)),
                    start,
                    relative_end,
                );
            }
            Ok(ExpressionMatch::at(relative_end))
        }
    }
}

fn enter_application<'p, 'g, 's, O: Output<'g, 's>>(
    context: &mut ParseContext<'_, 'p, 'g, 's, O>,
    caller: Environment<'p, 'g>,
    site: &'p Application,
    position: usize,
) -> Result<ControlFlow<usize, BodyFrame<'p, 'g>>, ParseFailure<'g>> {
    let (scope, index) = site
        .call
        .target(context.root_lookup, caller.owner)
        .expect("bound application");
    let resolved = scope.resolve_call(index).expect("bound rule");
    let (program, definition) = resolved.program();
    let target = resolved.rule;
    let active = resolved.owner;
    let rule = target.name;
    let raw = matches!(target.trivia, TriviaMode::Raw) || context.in_trivia();
    if target.params.len() != site.args.len() {
        return Err(context.expected_at_source(position, ExpectedFragment::Rule(rule), raw));
    }
    // The same application site cannot expand itself again without progress,
    // even if each expansion wraps the arguments in a new expression.
    // Following lexical callers permits finite nesting such as id<id<digit>>.
    let mut ancestor = caller.bindings;
    while let Some(index) = ancestor {
        let frame = &context.bindings[index];
        if frame.position != position {
            break;
        }
        if core::ptr::eq(frame.site, site) {
            if let Some(edit) = &mut context.edit {
                edit.cyclic = true;
            }
            return Err(context.expected_at_source(position, ExpectedFragment::Rule(rule), raw));
        }
        ancestor = frame.caller.bindings;
    }
    let key = ApplyMemoKey {
        target: resolved.id,
        caller_scope: caller.owner.layer_id(),
        program: site.layer,
        arguments: site.key,
        caller_frame: caller.bindings.map(|index| context.bindings[index].id),
        in_token: context.arena.in_token,
        in_trivia: context.in_trivia(),
    };
    if O::TREE
        && let Some((slot, result)) = context.memo.applications.get(
            position - context.memo.base,
            &key,
            &mut context.metrics.memo_probes,
        )
    {
        context.metrics.memo_hits = context.metrics.memo_hits.saturating_add(1);
        if let Some(reads) = &mut context.reads {
            reads.hit(resolved.id);
            reads.through(reads.memo.applications[slot]);
        }
        let applied = result.as_ref().map_err(Clone::clone)?;
        context.arena.push_stored_links(applied.children.clone());
        return Ok(ControlFlow::Break(applied.end));
    }
    context.metrics.memo_misses = context.metrics.memo_misses.saturating_add(1);
    if let Some(reads) = &mut context.reads {
        reads.begin(position);
    }
    let children_from = context.mark();
    let start = if raw {
        position
    } else {
        context.skip_trivia(position)
    };
    if context.stopped() {
        return Err(ParseFailure::rejected(position));
    }
    context.lookahead_depth += usize::from(raw);
    let opaque = target.shape == RuleShape::Token || context.arena.in_token;
    let outer_token = core::mem::replace(&mut context.arena.in_token, opaque);
    let index = context.bindings.len();
    context.bindings.push(CallFrame {
        id: context.next_frame_id,
        position,
        site,
        caller,
        resolved,
        key,
        start,
        children_from,
        raw,
        outer_token,
    });
    context.next_frame_id += 1;
    let env = Environment {
        owner: active,
        program,
        bindings: Some(index),
    };
    Ok(ControlFlow::Continue(BodyFrame::new(
        context,
        env,
        &definition.body,
        start,
        target.trivia.raw_body() || context.in_trivia(),
    )))
}

fn finish_application<'g, 's, O: Output<'g, 's>>(
    context: &mut ParseContext<'_, '_, 'g, 's, O>,
    result: BodyResult<'g>,
) -> Result<usize, ParseFailure<'g>> {
    let CallFrame {
        position,
        resolved,
        key,
        start,
        children_from,
        raw,
        outer_token,
        ..
    } = context.bindings.pop().expect("active application");
    let target = resolved.rule;
    let rule = target.name;
    context.arena.in_token = outer_token;
    context.lookahead_depth -= usize::from(raw);
    // Plain applications splice their children unless metadata needs a node.
    let mut result = match result {
        Ok(matched)
            if target
                .excluded_text
                .contains(&&context.source[start..matched.end]) =>
        {
            context.rewind(children_from);
            Err(context.expected_at_source(start, ExpectedFragment::Rule(rule), raw))
        }
        Ok(matched) if outer_token => Ok(matched.end),
        Ok(matched) => {
            if !O::TREE {
                if !context.in_trivia() {
                    context
                        .output
                        .reduce_rule(&resolved, children_from, start, &matched);
                }
            } else if matched.alternative_name.is_some()
                || resolved.branch(matched.branch).1
                || matches!(target.shape, RuleShape::Token | RuleShape::Collapse)
            {
                let node =
                    context
                        .arena
                        .finish(&resolved, target.shape, start, children_from, matched);
                context.arena.push_child(node);
            }
            Ok(matched.end)
        }
        Err(mut failure) => {
            failure.committed = false;
            context.note_rule_failure(rule, position, failure.position(), raw);
            Err(failure)
        }
    };
    if let Err(error) = &mut result
        && let Some(trace) = &mut context.explanation
    {
        trace.enclose(error, &resolved, start);
    }
    if !O::TREE || position < context.memo.base {
        return result;
    }
    let memoized = match &result {
        Ok(end) => Ok(ApplyMatch {
            end: *end,
            children: context.arena.store_links(children_from),
        }),
        Err(failure) => Err(failure.clone()),
    };
    if let Some(reads) = &mut context.reads {
        let end = reads
            .finish(resolved.id, result.as_ref().ok().copied(), key.in_trivia)
            .1;
        debug_assert_eq!(
            context.memo.applications.entries.len(),
            reads.memo.applications.len()
        );
        reads.memo.applications.push(end);
    }
    context
        .memo
        .applications
        .insert(position - context.memo.base, key, memoized);
    result
}

impl<'g> Program<'g> {
    fn run_class<'a>(
        &'a self,
        pc: usize,
        owner: &'a Grammar<'g>,
        entry: &'a Grammar<'g>,
    ) -> Option<&'a Class> {
        let (program, op) = match self.op(pc) {
            Op::Call(call) => {
                let (scope, index) = call.target(entry, owner)?;
                let target = scope.resolve_call(index)?;
                let rule = target.rule;
                if rule.trivia != TriviaMode::Raw
                    || !rule.params.is_empty()
                    || !rule.excluded_text.is_empty()
                    || !matches!(rule.expression, RuleExpression::CharacterClass(_))
                {
                    return None;
                }
                let (program, def) = target.program();
                (program, program.op(def.body.start))
            }
            op => (self, op),
        };
        let Op::Match(index) = op else {
            return None;
        };
        program.terminal(index).1
    }
}

impl<'g> ParseFailure<'g> {
    const fn position(&self) -> usize {
        self.span.start
    }

    fn rejected(position: usize) -> Self {
        Self {
            path: None,
            span: Span::new(position, position),
            expected: Vec::new(),
            primary: 0,
            committed: false,
        }
    }

    fn into_error(self, source_offset: usize) -> ParseError<'g> {
        ParseError {
            span: Span::new(
                source_offset + self.span.start,
                source_offset + self.span.end,
            ),
            expected: self.expected,
            primary: self.primary,
        }
    }
}

fn merge_failure<'g>(failure: &mut Option<ParseFailure<'g>>, next: ParseFailure<'g>) {
    match failure {
        Some(current) if current.position() > next.position() => {}
        Some(current) if current.position() == next.position() => {
            if next.span.end > current.span.end {
                current.span.end = next.span.end;
            }
            for (i, expected) in next.expected.into_iter().enumerate() {
                if i < next.primary {
                    if current.expected[..current.primary].contains(&expected) {
                        continue;
                    }
                    if let Some(index) = current.expected[current.primary..]
                        .iter()
                        .position(|e| *e == expected)
                    {
                        current.expected.remove(current.primary + index);
                    }
                    current.expected.insert(current.primary, expected);
                    current.primary += 1;
                } else if !current.expected.contains(&expected) {
                    current.expected.push(expected);
                }
            }
        }
        _ => *failure = Some(next),
    }
}

fn is_delimiter_like(ch: char) -> bool {
    matches!(
        ch,
        '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':' | '.' | '"' | '\'' | '`'
    )
}

#[inline]
fn scan_window(source: &str, start: usize, limit: usize, lookahead: usize) -> &str {
    if limit >= source.len() {
        return source;
    }
    let mut end = start
        .saturating_add(limit)
        .saturating_add(lookahead)
        .min(source.len());
    while !source.is_char_boundary(end) {
        end += 1;
    }
    &source[..end]
}

fn reduction_budget(len: usize) -> usize {
    4096usize.saturating_add(len.saturating_mul(256))
}

fn skip_default_trivia(source: &str, mut position: usize) -> usize {
    // Reducers only need the end, so avoid building a trivia piece and
    // probing again after every ASCII separator. Keep the same handling
    // of comments and Unicode whitespace as lossless parsing.
    let bytes = source.as_bytes();
    while matches!(bytes.get(position), Some(b' ' | b'\t'..=b'\r')) {
        position += 1;
    }
    if !matches!(bytes.get(position), Some(b'/' | 0x80..)) {
        return position;
    }
    while let Some((len, _)) = default_trivia_piece(&source[position..]) {
        position += len;
    }
    position
}

#[inline]
fn default_trivia_piece(source: &str) -> Option<(usize, &'static str)> {
    // Most probes are already at the next token. Scan ASCII whitespace
    // directly, including vertical tab, then let str handle Unicode.
    let bytes = source.as_bytes();
    let mut len = 0;
    loop {
        match bytes.get(len) {
            Some(b' ' | b'\t'..=b'\r') => len += 1,
            Some(0x80..) => {
                len = source.len() - source[len..].trim_start().len();
                break;
            }
            Some(b'/') if len == 0 && bytes.get(1) == Some(&b'/') => {
                let line = source.split_once('\n').map_or(source, |(line, _)| line);
                return Some((line.trim_end_matches('\r').len(), "comment"));
            }
            _ => break,
        }
    }
    (len > 0).then_some((len, "whitespace"))
}

#[inline]
fn matches_literal(source: &str, start: usize, value: &str, caseless: bool) -> bool {
    let rest = &source[start..];
    if caseless {
        rest.get(..value.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(value))
    } else {
        rest.starts_with(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_trivia_preserves_piece_boundaries() {
        let text = " \t\x0b\u{a0} // λ\r\n/word";
        let (space, label) = default_trivia_piece(text).unwrap();
        assert_eq!((&text[..space], label), (" \t\x0b\u{a0} ", "whitespace"));
        let (comment, label) = default_trivia_piece(&text[space..]).unwrap();
        assert_eq!((&text[space..space + comment], label), ("// λ", "comment"));
        assert_eq!(&text[skip_default_trivia(text, 0)..], "/word");
        assert_eq!(default_trivia_piece("λ"), None);
    }

    #[test]
    fn skipping_trivia_agrees_with_reading_each_piece() {
        let parts = [
            "", " ", "\t\n\r", "\x0b\x0c", "/", "//λ\r\n", "\u{a0}", "β", "a",
        ];
        for a in parts {
            for b in parts {
                for c in parts {
                    let text = alloc::format!("!{a}{b}{c}");
                    let mut end = 1;
                    while let Some((len, _)) = default_trivia_piece(&text[end..]) {
                        end += len;
                    }
                    assert_eq!(skip_default_trivia(&text, 1), end, "{text:?}");
                }
            }
        }
    }

    #[test]
    fn only_capacity_survives_between_regions() {
        let g = Grammar::compile(
            "rule trivia raw = [_]+
             rule root = pair<digit>+ `!`
             rule pair<x> = x x
             rule digit token = [0-9]",
        )
        .unwrap();
        let mut storage = ParseStorage::new();
        let large = "_12".repeat(512) + "!";
        let cases = [
            (large.as_str(), 0, true),
            ("_12?", 90, false), // replay with detailed expectations
            ("34!", 7, true),
            ("34!?", 0, false), // successful prefix with trailing input
            ("_56!", 1, true),
        ];
        let mut capacity = None;
        for (source, offset, valid) in cases {
            let report = syntax::parse(&mut storage.start(source, offset, &g), "root", None);
            assert_eq!(report.errors.is_empty(), valid);
            // Includes work counters, diagnostic expectations and absolute spans.
            assert_eq!(report, g.parser().inspect("root", source, offset));

            assert!(storage.arena.nodes.is_empty());
            assert!(storage.growth.is_empty());
            assert!(storage.calls.is_empty());
            assert!(storage.bindings.is_empty());
            assert!(storage.choices.is_empty());
            assert!(storage.arena.trivia.is_empty());
            assert!(storage.memo.frontier.is_empty());
            assert!(storage.memo.rules.entries.is_empty());
            assert!(storage.memo.applications.entries.is_empty());
            assert!(storage.memo.trivia.is_empty());
            assert!(storage.memo.failures.is_empty());
            let current = [
                storage.calls.capacity(),
                storage.bindings.capacity(),
                storage.arena.nodes.capacity(),
                storage.memo.rules.entries.capacity(),
                storage.memo.applications.entries.capacity(),
                storage.memo.trivia.capacity(),
            ];
            assert!(current.iter().all(|&n| n > 0));
            assert_eq!(current, *capacity.get_or_insert(current));
        }
    }
}
