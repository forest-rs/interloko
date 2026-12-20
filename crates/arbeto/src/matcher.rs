//! Packrat-memoized recursive-descent matcher, left recursion, and recovery.
//!
//! This module owns the internal match arena, per-position packrat memo tables,
//! expression evaluation, direct left-recursion seed-and-grow matching,
//! top-level repetition recovery, and the public interpretation entry points.

mod events;
mod lossless;
mod parser;
pub use events::{SyntaxElement, SyntaxEvent, visit_region_lossless};
pub use lossless::{inspect_region_lossless, interpret_region_lossless};
pub use parser::Parser;

use alloc::vec;
use alloc::vec::Vec;
use core::num::NonZeroU32;
use core::ops::Range;

use crate::Span;
use crate::class::character_class_contains;
use crate::error::{ExpectedFragment, ParseError};
use crate::expr::RuleExpression;
use crate::grammar::program::{Body, Call, Guard, Op, Program, Terminal};
use crate::grammar::{
    CompiledGrammar, DeclarationId, First, Origin, ResolvedRule, RuleLookup, RuleShape,
    SourceAuthoredRule, TriviaMode, TriviaPolicy,
};
use crate::tree::{Parse, ParseMetrics, ParseReport, RecoveryReport, RuleNode, RuleNodeKind};

/// Successful expression match.
///
/// The match's children are not stored here: they are the links that
/// [`interpret_expression`] left on [`MatchArena::pending`] above the
/// pending length the caller observed before the call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ExpressionMatch<'g> {
    action_layer: Option<NonZeroU32>,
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
            action_layer: None,
            committed: false,
            alternative_name: None,
        }
    }
}

/// Memoized result of a parametric application: the match plus its
/// children, stored as a run of [`MatchArena::links`].
#[derive(Clone, Debug, Eq, PartialEq)]
struct ApplyMatch<'g> {
    matched: ExpressionMatch<'g>,
    children: Range<usize>,
}

/// Index of a node in [`MatchArena::nodes`].
type NodeId = usize;

/// One node matched during a parse, before materialization as a
/// [`RuleNode`].
struct MatchNode<'g> {
    /// Inline groups with multiple children share a run of links on memo hits.
    inline: bool,
    alternative_name: Option<&'g str>,
    kind: RuleNodeKind<'g>,
    /// Region-relative matched byte range.
    start: usize,
    end: usize,
    /// This node's children as a run of [`MatchArena::links`].
    children: Range<usize>,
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
/// unreferenced until the arena is dropped with the parse. The public
/// [`RuleNode`] tree is materialized once, from the final root.
struct MatchArena<'g> {
    nodes: Vec<MatchNode<'g>>,
    /// Direct terminals of a token have no independent syntax. Nested rule
    /// calls still build their own memoizable result for other alternatives.
    in_token: bool,
    /// Children of finished nodes and memoized parametric applications.
    links: Vec<ChildLink<'g>>,
    /// Children of in-progress matches, innermost last. A successful
    /// [`interpret_expression`] leaves its children on top; a failed one
    /// leaves the stack as it found it.
    pending: Vec<ChildLink<'g>>,
}

impl<'g> MatchArena<'g> {
    const fn new() -> Self {
        Self {
            nodes: Vec::new(),
            in_token: false,
            links: Vec::new(),
            pending: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.nodes.clear();
        self.links.clear();
        self.pending.clear();
        self.in_token = false;
    }

    /// Records a childless node and pushes it as a pending child.
    fn push_leaf(&mut self, kind: RuleNodeKind<'g>, start: usize, end: usize) {
        if self.in_token {
            return;
        }
        let node = self.record(kind, start, end, 0..0, None);
        self.push_child(node);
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
        if self.nodes[node].inline {
            let from = self.pending.len();
            self.push_stored_links(self.nodes[node].children.clone());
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
        rule: &SourceAuthoredRule<'g>,
        shape: RuleShape,
        start: usize,
        from: usize,
        matched: ExpressionMatch<'g>,
    ) -> NodeId {
        let ExpressionMatch {
            end,
            alternative_name,
            action_layer,
            ..
        } = matched;
        let name = rule.name;
        if shape == RuleShape::Token {
            self.pending.truncate(from);
            return self.record(
                RuleNodeKind::Token { name, action_layer },
                start,
                end,
                0..0,
                alternative_name,
            );
        }
        let elide = shape != RuleShape::Node
            && alternative_name.is_none()
            && action_layer.is_none()
            && rule.annotations.is_empty();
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
        let node = self.record(
            RuleNodeKind::Rule { name, action_layer },
            start,
            end,
            children,
            alternative_name,
        );
        self.nodes[node].inline = elide && shape == RuleShape::Inline;
        node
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

    fn record(
        &mut self,
        kind: RuleNodeKind<'g>,
        start: usize,
        end: usize,
        children: Range<usize>,
        alternative_name: Option<&'g str>,
    ) -> NodeId {
        let id = self.nodes.len();
        self.nodes.push(MatchNode {
            inline: false,
            alternative_name,
            kind,
            start,
            end,
            children,
        });
        id
    }

    fn materialize<'s>(
        &self,
        link: ChildLink<'g>,
        source: &'s str,
        source_offset: usize,
    ) -> RuleNode<'g, 's> {
        let node = &self.nodes[link.node];
        RuleNode {
            kind: node.kind,
            span: Span::new(source_offset + node.start, source_offset + node.end),
            text: &source[node.start..node.end],
            children: self.links[node.children.clone()]
                .iter()
                .map(|child| self.materialize(*child, source, source_offset))
                .collect(),
            binding_name: link.binding,
            alternative_name: node.alternative_name,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ParseFailure<'g> {
    span: Span,
    expected: Vec<ExpectedFragment<'g>>,
    /// Set when a [`RuleExpression::Cut`] earlier in the failing sequence has
    /// committed. [`RuleExpression::Choice`] returns the failure as the
    /// choice's failure (no fallthrough) and clears the flag so an outer
    /// choice can still try its alternatives.
    committed: bool,
}

/// Storage shared by independent parses of the same grammar. Only these
/// buffers survive between calls. Input borrows and work counters live in
/// a fresh ParseContext for each region.
struct ParseStorage<'g> {
    checkpoints: Vec<Checkpoint>,
    choices: Vec<Option<ParseFailure<'g>>>,
    arena: MatchArena<'g>,
    memo: MemoTables<'g>,
}

struct MemoTables<'g> {
    rules: PositionMemo<MemoKey, RuleMatch>,
    applications: PositionMemo<ApplyMemoKey<'g>, Result<ApplyMatch<'g>, ParseFailure<'g>>>,
    // Only diagnostic passes retain detailed failures.
    failures: Vec<ParseFailure<'g>>,
    /// End of a custom trivia run by byte position, or usize::MAX if uncached.
    trivia: Vec<usize>,
}

impl MemoTables<'_> {
    fn clear(&mut self) {
        self.rules.clear();
        self.applications.clear();
        self.failures.clear();
        self.trivia.clear();
    }
}

impl<'g> ParseStorage<'g> {
    const fn new() -> Self {
        Self {
            arena: MatchArena::new(),
            checkpoints: Vec::new(),
            choices: Vec::new(),
            memo: MemoTables {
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
        root_lookup: RuleLookup<'a, 'g>,
    ) -> ParseContext<'a, 'g, 's> {
        ParseContext {
            source,
            source_offset,
            root_lookup,
            trivia_first: match root_lookup.trivia_policy() {
                TriviaPolicy::Rule(name) => root_lookup
                    .resolve_rule(name)
                    .map_or(First::ANY, |target| target.first),
                _ => First::ANY,
            },
            arena: &mut self.arena,
            checkpoints: &mut self.checkpoints,
            choices: &mut self.choices,
            memo: &mut self.memo,
            next_frame_id: 0,
            metrics: ParseMetrics::default(),
            collect_expected: true,
            farthest: None,
            lookahead_depth: 0,
            trivia_depth: 0,
        }
    }
}

struct ParseContext<'a, 'g, 's> {
    checkpoints: &'a mut Vec<Checkpoint>,
    choices: &'a mut Vec<Option<ParseFailure<'g>>>,
    source: &'s str,
    source_offset: usize,
    /// Entry grammar lookup for this parse. Custom trivia rules always
    /// resolve through this root grammar so a child grammar that overrides
    /// `trivia` (or sets an explicit [`TriviaPolicy`]) governs trivia skipping
    /// even inside rules inherited from an ancestor grammar.
    root_lookup: RuleLookup<'a, 'g>,
    trivia_first: First,
    arena: &'a mut MatchArena<'g>,
    memo: &'a mut MemoTables<'g>,
    next_frame_id: usize,
    metrics: ParseMetrics,
    // Region matching first tests the grammar without allocating expectations.
    // Recovery also defers them until a skipped region needs a diagnostic.
    collect_expected: bool,
    /// The farthest failure, tracked only for [`interpret_rule_error`].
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
impl Drop for ParseContext<'_, '_, '_> {
    fn drop(&mut self) {
        self.clear_matches();
    }
}

impl<'a, 'g, 's> ParseContext<'a, 'g, 's> {
    fn clear_matches(&mut self) {
        self.checkpoints.clear();
        self.choices.clear();
        self.arena.clear();
        self.memo.clear();
        self.next_frame_id = 0;
    }

    const fn in_trivia(&self) -> bool {
        self.trivia_depth > 0
    }

    /// Skips trivia starting at `position` according to the root grammar's
    /// [`TriviaPolicy`].
    fn skip_trivia(&mut self, position: usize) -> usize {
        if self.trivia_depth > 0 {
            return position;
        }
        match self.root_lookup.trivia_policy() {
            TriviaPolicy::Default => skip_default_trivia(self.source, position),
            TriviaPolicy::None => position,
            TriviaPolicy::Rule(rule_name) => self.skip_rule_trivia(rule_name, position),
        }
    }

    fn skip_rule_trivia(&mut self, rule_name: &'g str, position: usize) -> usize {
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
        if let Some(&cached) = self.memo.trivia.get(position)
            && cached != usize::MAX
        {
            return cached;
        }
        let pending_from = self.arena.pending.len();
        self.trivia_depth += 1;
        self.lookahead_depth += 1;
        let mut current = position;
        while current < self.source.len() {
            let step_pending = self.arena.pending.len();
            let matched =
                interpret_rule(self, self.root_lookup, rule_name, current, RuleUse::Trivia);
            self.arena.pending.truncate(step_pending);
            match matched {
                Ok(node) => {
                    let end = self.node_end(node);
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
        self.arena.pending.truncate(pending_from);
        self.lookahead_depth -= 1;
        self.trivia_depth -= 1;
        if position >= self.memo.trivia.len() {
            self.memo.trivia.resize(position + 1, usize::MAX);
        }
        self.memo.trivia[position] = current;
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
            span,
            expected: vec![expected],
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

    /// Builds the public tree for a recorded node.
    fn rule_node(&self, node: NodeId) -> RuleNode<'g, 's> {
        let link = ChildLink {
            node,
            binding: None,
        };
        self.arena
            .materialize(link, self.source, self.source_offset)
    }

    fn finish_metrics(&self) -> ParseMetrics {
        ParseMetrics {
            memo_entries: self
                .memo
                .rules
                .len()
                .saturating_add(self.memo.applications.len()),
            nodes_recorded: self
                .metrics
                .nodes_recorded
                .saturating_add(self.arena.nodes.len()),
            ..self.metrics
        }
    }
}

/// Per-parse packrat memo table indexed by region-relative position.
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
    fn get(&self, position: usize, key: &K, probes: &mut usize) -> Option<&V> {
        let mut index = self.heads.get(position).copied()?;
        while index != Self::NO_ENTRY {
            let entry = &self.entries[index];
            *probes = probes.saturating_add(1);
            if entry.key == *key {
                return Some(&entry.value);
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
    Matched(NodeId),
    Rejected,
    Diagnostic(usize),
}

/// Parametric-application memo key within one position of a
/// [`PositionMemo`].
#[derive(Clone, Debug, Eq, PartialEq)]
struct ApplyMemoKey<'g> {
    scope: usize,
    caller_scope: usize,
    name: &'g str,
    args: Vec<RuleExpression<'g>>,
    caller_frame: Option<usize>,
    in_trivia: bool,
}

/// Interprets `root_rule` over a complete source region.
///
/// `rules` normally comes from [`parse_grammar_source`](crate::parse_grammar_source). On success, returns a
/// [`Parse`] tree rooted at `root_rule`. On failure, returns a [`ParseError`].
/// `source_offset` is added to every reported [`Span`], which lets callers
/// parse an embedded region while preserving outer source coordinates.
///
/// Use [`interpret_region_compiled`] with a pre-built [`CompiledGrammar`] for
/// repeated calls against the same rules. This slice entry point builds a
/// temporary program for each call.
pub fn interpret_region<'g, 's>(
    rules: &[SourceAuthoredRule<'g>],
    root_rule: &'g str,
    source: &'s str,
    source_offset: usize,
) -> Result<Parse<'g, 's>, ParseError<'g>> {
    inspect_region(rules, root_rule, source, source_offset).into_result()
}

/// Same as [`interpret_region`] but accepts a pre-built [`CompiledGrammar`].
///
/// Reuses the grammar's program and name index across calls.
pub fn interpret_region_compiled<'g, 's>(
    grammar: &CompiledGrammar<'g>,
    root_rule: &'g str,
    source: &'s str,
    source_offset: usize,
) -> Result<Parse<'g, 's>, ParseError<'g>> {
    inspect_region_compiled(grammar, root_rule, source, source_offset).into_result()
}

/// Interprets `root_rule` and returns the matched root plus any complete-region
/// failure.
///
/// This is the inspection-oriented sibling of [`interpret_region`]. Use it when
/// a caller wants to display a partial tree after the root rule matched but
/// trailing input prevented a complete parse.
#[must_use]
pub fn inspect_region<'g, 's>(
    rules: &[SourceAuthoredRule<'g>],
    root_rule: &'g str,
    source: &'s str,
    source_offset: usize,
) -> ParseReport<'g, 's> {
    let lookup = RuleLookup::from_slice(rules);
    let program = Program::compile(lookup);
    inspect_region_with(
        &mut ParseStorage::new().start(source, source_offset, lookup.with_program(&program)),
        root_rule,
    )
}

/// Same as [`inspect_region`] but accepts a pre-built [`CompiledGrammar`].
#[must_use]
pub fn inspect_region_compiled<'g, 's>(
    grammar: &CompiledGrammar<'g>,
    root_rule: &'g str,
    source: &'s str,
    source_offset: usize,
) -> ParseReport<'g, 's> {
    grammar.parser().parse(root_rule, source, source_offset)
}

/// Recovering parse over a top-level repetition.
///
/// Editor-style entry point: when the root rule's body is
/// `Rule(inner)*` or `Rule(inner)+`, the matcher repeatedly tries
/// `inner` and skips forward past per-iteration failures, emitting a
/// [`RuleNodeKind::RecoveryError`] child for each skipped region.
/// Returns a [`RecoveryReport`] with a root that always spans the
/// whole input plus a list of every recovered failure, each reported as
/// [`interpret_rule_error`] reports it: where the source stopped matching.
///
/// A required first item is checked even at EOF. Only consuming matches can
/// resynchronize the parser. For other root shapes, including unapplied
/// parameterized rules, tokens and rules with whole-text exclusions, this falls back to
/// [`inspect_region_compiled`] and wraps the result in a
/// [`RecoveryReport`] — the report's root may be missing if the root
/// rule itself failed to match at all.
#[must_use]
pub fn interpret_region_recovering<'g, 's>(
    grammar: &CompiledGrammar<'g>,
    root_rule: &'g str,
    source: &'s str,
    source_offset: usize,
) -> RecoveryReport<'g, 's> {
    let entry = grammar.lookup();
    let fallback = || {
        RecoveryReport::from_inspect(inspect_region_compiled(
            grammar,
            root_rule,
            source,
            source_offset,
        ))
    };
    let Some(ResolvedRule {
        rule,
        owner: lookup,
        ..
    }) = entry.resolve_rule(root_rule)
    else {
        return fallback();
    };
    if !rule.params.is_empty() || !rule.excluded_text.is_empty() || rule.shape == RuleShape::Token {
        return fallback();
    }
    let [branch] = rule.expression.alternatives() else {
        return fallback();
    };
    let origins = lookup.origins(rule);
    let action_layer = origins
        .first()
        .map_or_else(|| lookup.action_layer(rule), |o| o.action_layer);
    let lookup = lookup.branch(origins, 0);
    let (body, alternative_name) = match_input(branch);
    let (inner, required) = match body {
        RuleExpression::ZeroOrMore(inner) => (inner, false),
        RuleExpression::OneOrMore(inner) => (inner, true),
        _ => return fallback(),
    };
    let RuleExpression::Rule(item) = inner.as_ref() else {
        return fallback();
    };
    // Resolve the body in its author's scope, while the entry grammar
    // supplies the trivia policy for the whole parse.
    let raw = matches!(rule.trivia, TriviaMode::Raw);
    let lookup = lookup.dispatch(entry, item);
    let item_raw = lookup
        .rule(item)
        .is_some_and(|rule| matches!(rule.trivia, TriviaMode::Raw));
    let mut storage = ParseStorage::new();
    let mut context = storage.start(source, source_offset, entry);
    let mut children = Vec::new();
    let mut errors = Vec::new();
    let mut position = if raw { 0 } else { context.skip_trivia(0) };
    let mut skipped = None;
    loop {
        if !raw && !item_raw {
            position = context.skip_trivia(position);
        }
        let needs_first = required && children.is_empty() && skipped.is_none();
        if position == source.len() && !needs_first {
            break;
        }
        // Only the first failure in a skipped region needs diagnostic storage.
        // It gets a fresh tracking parse below.
        context.collect_expected = false;
        let result = interpret_rule(&mut context, lookup, item, position, RuleUse::Child);
        context.collect_expected = true;
        if let Ok(node) = result
            && (context.node_end(node) > position || position == source.len())
        {
            if let Some(start) = skipped.take() {
                children.push(recovery_node(
                    source,
                    source_offset,
                    start,
                    context.arena.nodes[node].start,
                ));
            }
            let item = &context.arena.nodes[node];
            if item.inline {
                children.extend(
                    context.arena.links[item.children.clone()]
                        .iter()
                        .map(|&link| context.arena.materialize(link, source, source_offset)),
                );
            } else {
                children.push(context.rule_node(node));
            }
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
                Ok(_) => context
                    .expected_at_source(position, ExpectedFragment::Rule(item), item_raw)
                    .into_error(source_offset),
                Err(_) => {
                    interpret_rule_error_with(entry, lookup, item, source, position, source_offset)
                }
            };
            errors.push(error);
            if position == source.len() {
                break;
            }
            skipped = Some(position);
        }
        position = next_char_boundary(source, position);
    }
    if let Some(start) = skipped {
        children.push(recovery_node(source, source_offset, start, source.len()));
    }

    let root = RuleNode {
        kind: RuleNodeKind::Rule {
            name: root_rule,
            action_layer,
        },
        span: Span::new(source_offset, source_offset + source.len()),
        text: source,
        children,
        binding_name: None,
        alternative_name,
    };
    RecoveryReport {
        root: Some(root),
        errors,
        metrics: context.finish_metrics(),
    }
}

fn recovery_node<'s>(
    source: &'s str,
    offset: usize,
    start: usize,
    end: usize,
) -> RuleNode<'static, 's> {
    RuleNode {
        kind: RuleNodeKind::RecoveryError,
        span: Span::new(offset + start, offset + end),
        text: &source[start..end],
        children: Vec::new(),
        binding_name: None,
        alternative_name: None,
    }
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

fn inspect_region_with<'g, 's>(
    context: &mut ParseContext<'_, 'g, 's>,
    root_rule: &'g str,
) -> ParseReport<'g, 's> {
    let (root, error) = match_region(context, root_rule);
    ParseReport {
        root: root.map(|id| context.rule_node(id)),
        error,
        metrics: context.finish_metrics(),
    }
}

// An unsuccessful alternative is normal, including the final iteration
// of every repetition. Only replay when the root itself failed. Keep the
// first pass metrics for the work done, with memo_entries describing the
// final live table.
fn match_region<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    root_rule: &'g str,
) -> (Option<NodeId>, Option<ParseError<'g>>) {
    let lookup = context.root_lookup;
    let root_raw = lookup
        .rule(root_rule)
        .is_some_and(|rule| matches!(rule.trivia, TriviaMode::Raw));
    context.collect_expected = false;
    let result = interpret_rule(context, lookup, root_rule, 0, RuleUse::Root);
    context.collect_expected = true;
    let root = match result {
        Ok(id) => id,
        Err(_) => {
            context.metrics = context.finish_metrics();
            context.clear_matches();
            let error = interpret_rule(context, lookup, root_rule, 0, RuleUse::Root)
                .expect_err("diagnostics preserve matching")
                .into_error(context.source_offset);
            return (None, Some(error));
        }
    };
    let end = context.node_end(root);
    let trailing = if root_raw {
        end
    } else {
        context.skip_trivia(end)
    };
    let error = (trailing != context.source.len()).then(|| {
        context
            .expected_at_source(trailing, ExpectedFragment::EndOfRegion, root_raw)
            .into_error(context.source_offset)
    });
    (Some(root), error)
}

/// Interprets one rule and returns the failure that rule would produce.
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
#[must_use]
pub fn interpret_rule_error<'g>(
    rules: &[SourceAuthoredRule<'g>],
    rule_name: &'g str,
    source: &str,
    position: usize,
    source_offset: usize,
) -> ParseError<'g> {
    let lookup = RuleLookup::from_slice(rules);
    let program = Program::compile(lookup);
    let lookup = lookup.with_program(&program);
    interpret_rule_error_with(lookup, lookup, rule_name, source, position, source_offset)
}

/// Same as [`interpret_rule_error`] but accepts a pre-built [`CompiledGrammar`].
#[must_use]
pub fn interpret_rule_error_compiled<'g>(
    grammar: &CompiledGrammar<'g>,
    rule_name: &'g str,
    source: &str,
    position: usize,
    source_offset: usize,
) -> ParseError<'g> {
    interpret_rule_error_with(
        grammar.lookup(),
        grammar.lookup(),
        rule_name,
        source,
        position,
        source_offset,
    )
}

fn interpret_rule_error_with<'g>(
    entry: RuleLookup<'_, 'g>,
    lookup: RuleLookup<'_, 'g>,
    rule_name: &'g str,
    source: &str,
    position: usize,
    source_offset: usize,
) -> ParseError<'g> {
    let raw = lookup
        .rule(rule_name)
        .is_some_and(|rule| matches!(rule.trivia, TriviaMode::Raw));
    let position = source.floor_char_boundary(position);
    let mut storage = ParseStorage::new();
    let mut context = storage.start(source, source_offset, entry);
    context.farthest = Some(None);
    let Err(failure) = interpret_rule(&mut context, lookup, rule_name, position, RuleUse::Root)
    else {
        return context
            .expected_at_source(position, ExpectedFragment::Rule(rule_name), raw)
            .into_error(source_offset);
    };
    // Where a repetition or option stopped is only where the rule gave up;
    // the farthest failure is where the source stopped matching.
    let mut farthest = context.farthest.take().flatten();
    merge_failure(&mut farthest, failure);
    farthest
        .unwrap_or_else(|| {
            context.expected_at_source(position, ExpectedFragment::Rule(rule_name), raw)
        })
        .into_error(source_offset)
}

// Region roots and individual trivia matches need their own name and span.
// Only a call inside another rule can splice children into a parent.
#[derive(Clone, Copy)]
enum RuleUse {
    Trivia,
    Root,
    Child,
}

fn interpret_rule<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    lookup: RuleLookup<'_, 'g>,
    name: &'g str,
    position: usize,
    usage: RuleUse,
) -> Result<NodeId, ParseFailure<'g>> {
    let Some(target) = lookup.resolve_rule(name) else {
        return Err(context.missing_rule(name, position));
    };
    call_rule(context, lookup, target, position, usage)
}

fn call_rule<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    lookup: RuleLookup<'_, 'g>,
    target: ResolvedRule<'_, 'g>,
    position: usize,
    usage: RuleUse,
) -> Result<NodeId, ParseFailure<'g>> {
    // Only the entry table has predictions for this composition. A
    // local or super call can still dispatch back into the entry grammar.
    if !context.collect_expected
        && target.first != First::ANY
        && lookup.memo_scope() == context.root_lookup.memo_scope()
    {
        let start = if target.rule.trivia == TriviaMode::Raw {
            position
        } else {
            context.skip_trivia(position)
        };
        if !target.first.allows(&context.source.as_bytes()[start..]) {
            return Err(ParseFailure::rejected(start));
        }
    }
    interpret_resolved_rule(context, target, position, usage)
}

fn interpret_resolved_rule<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    target: ResolvedRule<'_, 'g>,
    position: usize,
    usage: RuleUse,
) -> Result<NodeId, ParseFailure<'g>> {
    context.metrics.rule_attempts = context.metrics.rule_attempts.saturating_add(1);
    let ResolvedRule { id, rule, .. } = target;
    let name = rule.name;
    let in_trivia = context.in_trivia();
    if !rule.params.is_empty() {
        return Err(context.expected_at_source(position, ExpectedFragment::Rule(name), in_trivia));
    }
    let key = MemoKey { id, in_trivia };
    if let Some(&cached) = context
        .memo
        .rules
        .get(position, &key, &mut context.metrics.memo_probes)
    {
        let result = match cached {
            RuleMatch::Active => {
                return Err(context.expected_at_source(
                    position,
                    ExpectedFragment::Rule(name),
                    in_trivia,
                ));
            }
            RuleMatch::Matched(node) => Ok(node),
            RuleMatch::Diagnostic(index) => Err(context.memo.failures[index].clone()),
            RuleMatch::Rejected => Err(ParseFailure::rejected(position)),
        };
        context.metrics.memo_hits = context.metrics.memo_hits.saturating_add(1);
        return result;
    }
    context.metrics.memo_misses = context.metrics.memo_misses.saturating_add(1);
    let slot = context.memo.rules.insert(position, key, RuleMatch::Active);
    // Only raw controls diagnostics. A token independently controls syntax.
    let raw = matches!(rule.trivia, TriviaMode::Raw);
    context.lookahead_depth += usize::from(raw);
    let shape = match usage {
        RuleUse::Trivia => RuleShape::Token,
        RuleUse::Root if rule.shape != RuleShape::Token => RuleShape::Node,
        _ => rule.shape,
    };
    let outer_token = core::mem::replace(&mut context.arena.in_token, shape == RuleShape::Token);
    let result = interpret_rule_definition(context, target, position, shape);
    context.arena.in_token = outer_token;
    context.lookahead_depth -= usize::from(raw);
    context.memo.rules.entries[slot].value = match &result {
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

/// Runs `rule`'s body using `lookup` for inner rule references.
///
/// The authoring lookup binds local helpers and explicit `super` calls.
/// Ordinary calls use the entry grammar held by the parse context.
fn interpret_rule_definition<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    target: ResolvedRule<'_, 'g>,
    position: usize,
    shape: RuleShape,
) -> Result<NodeId, ParseFailure<'g>> {
    let program = target.program();
    let ResolvedRule {
        owner: lookup,
        rule,
        left_recursive,
        ..
    } = target;
    let name = rule.name;
    let raw = matches!(rule.trivia, TriviaMode::Raw) || context.in_trivia();
    let start = if raw {
        position
    } else {
        context.skip_trivia(position)
    };
    if left_recursive.unwrap_or_else(|| has_direct_left_recursion(rule)) {
        let node = interpret_left_recursive_choice(
            context,
            lookup,
            (rule, shape, lookup.action_layer(rule)),
            start,
            raw,
            &rule.expression,
            lookup.origins(rule),
        )?;
        // Exclusions apply to the complete rule, after all groups have grown.
        if rule
            .excluded_text
            .iter()
            .any(|excluded| *excluded == &context.source[start..context.node_end(node)])
        {
            return Err(context.expected_at_source(start, ExpectedFragment::Rule(name), raw));
        }
        return Ok(node);
    }
    let children_from = context.arena.pending.len();
    let matched = if let Some((program, body)) = program {
        let matched = execute_body(context, lookup, program, body, start, raw)?;
        ExpressionMatch {
            action_layer: matched.action_layer.or_else(|| lookup.action_layer(rule)),
            ..matched
        }
    } else {
        interpret_body(context, lookup, None, rule, start, raw)?
    };
    let end = matched.end;
    if rule
        .excluded_text
        .iter()
        .any(|excluded| *excluded == &context.source[start..end])
    {
        context.arena.pending.truncate(children_from);
        return Err(context.expected_at_source(start, ExpectedFragment::Rule(name), raw));
    }
    Ok(context
        .arena
        .finish(rule, shape, start, children_from, matched))
}

struct Checkpoint {
    position: usize,
    children: usize,
    on_failure: Guard,
}

/// Backtracking belongs to the current body. Calls still cross the
/// ordinary memoized rule boundary and can re-enter with checkpoints
/// already on the stack. Never pop the caller's checkpoint.
fn execute_body<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    owner: RuleLookup<'_, 'g>,
    program: &Program<'g>,
    body: &Body,
    start: usize,
    raw: bool,
) -> Result<ExpressionMatch<'g>, ParseFailure<'g>> {
    let mut author = owner;
    let mut action_layer = None;
    let mut alternative_name = None;
    let depth = context.checkpoints.len();
    let from = context.arena.pending.len();
    let mut pos = start;
    let mut pc = body.start;
    while pc < body.end {
        let op = program.op(pc);
        pc += 1;
        let next = match op {
            Op::Match(i) => {
                let (terminal, ascii) = program.terminal(i);
                match_terminal(context, terminal, ascii, pos, raw).map(|m| m.end)
            }
            Op::Branch(origin) => {
                author = owner.author(origin);
                action_layer = origin.action_layer;
                continue;
            }
            Op::Missing(name) => Err(context.missing_rule(name, pos)),
            Op::MissingOperand(name) => {
                Err(context.expected_at_source(pos, ExpectedFragment::Rule(name), raw))
            }
            Op::Call(call) => execute_call(context, author, call, pos, raw),
            Op::Label(name) => {
                alternative_name = Some(name);
                continue;
            }
            Op::Bind(name) => {
                let mark = context.checkpoints.pop().unwrap();
                context.arena.bind_children(mark.children, name);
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
                    && let Some(class) = program.run_class(pc, author, context.root_lookup)
                {
                    let next = scan_class(context.source, pos, class);
                    if next != pos || matches!(on_failure, Guard::Optional(_)) {
                        pos = next;
                        pc += 2; // Skip the operand and Repeat.
                        continue;
                    }
                }
                if matches!(on_failure, Guard::Positive | Guard::Negative(_)) {
                    context.lookahead_depth += 1;
                }
                context.checkpoints.push(Checkpoint {
                    position: pos,
                    children: context.arena.pending.len(),
                    on_failure,
                });
                continue;
            }
            Op::Cut(offset) => {
                // Keep the checkpoint for normal success and child rollback.
                // On failure, unwind past this choice instead of retrying.
                let target = context.checkpoints.len() - 1 - offset;
                debug_assert!(target >= depth);
                context.checkpoints[target].on_failure = Guard::Committed;
                continue;
            }
            Op::Commit(dest) => {
                if context.collect_expected {
                    context.choices.pop().unwrap();
                }
                context.checkpoints.pop().unwrap();
                pc = dest;
                continue;
            }
            Op::Repeat(dest) => {
                let mark = context.checkpoints.last_mut().unwrap();
                // Keep the mandatory first match of +, even when empty.
                // All optional zero-width iterations discard their children.
                if pos == mark.position {
                    if matches!(mark.on_failure, Guard::Optional(_)) {
                        context.arena.pending.truncate(mark.children);
                    }
                    context.checkpoints.pop();
                } else {
                    mark.position = pos;
                    mark.children = context.arena.pending.len();
                    mark.on_failure = Guard::Optional(pc);
                    pc = dest;
                }
                continue;
            }
            Op::Test(positive) => {
                let mark = context.checkpoints.pop().unwrap();
                context.arena.pending.truncate(mark.children);
                context.lookahead_depth -= 1;
                if positive {
                    Ok(mark.position)
                } else {
                    Err(context.expected_at_source(
                        mark.position,
                        ExpectedFragment::NegativeLookahead,
                        raw,
                    ))
                }
            }
            Op::Fail => Err(context.expected_at_source(pos, ExpectedFragment::Choice, raw)),
        };
        match next {
            Ok(end) => pos = end,
            Err(error) => {
                (pc, pos) = unwind(context, depth, from, error)?;
            }
        }
    }
    debug_assert_eq!(depth, context.checkpoints.len());
    Ok(ExpressionMatch {
        action_layer,
        alternative_name,
        ..ExpressionMatch::at(pos)
    })
}

/// Unwind failed operands to the next retry. Only diagnostic passes need
/// to remember earlier alternatives, and only until their choice ends.
fn unwind<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    depth: usize,
    from: usize,
    mut error: ParseFailure<'g>,
) -> Result<(usize, usize), ParseFailure<'g>> {
    context.note_failure(&error);
    while context.checkpoints.len() > depth {
        let mark = context.checkpoints.pop().unwrap();
        context.arena.pending.truncate(mark.children);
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
    context.arena.pending.truncate(from);
    Err(error)
}

fn execute_call<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    owner: RuleLookup<'_, 'g>,
    call: Call,
    position: usize,
    raw: bool,
) -> Result<usize, ParseFailure<'g>> {
    let (scope, index) = call.target(context.root_lookup, owner).expect("bound call");
    let target = scope.resolve_call(index).expect("bound rule");
    let name = target.rule.name;
    let node =
        call_rule(context, scope, target, position, RuleUse::Child).map_err(|mut failure| {
            failure.committed = false;
            if !matches!(call, Call::Super(_)) {
                context.note_rule_failure(name, position, failure.position(), raw);
            }
            failure
        })?;
    context.arena.push_child(node);
    Ok(context.node_end(node))
}

/// Labels and transforms do not change the shape used to recognize
/// repeated roots or direct left recursion.
fn match_input<'r, 'g>(
    mut expression: &'r RuleExpression<'g>,
) -> (&'r RuleExpression<'g>, Option<&'g str>) {
    let mut label = None;
    loop {
        match expression {
            RuleExpression::Transform { input, .. } => expression = input,
            RuleExpression::Alternative { name, inner } => {
                label = Some(*name);
                expression = inner;
            }
            _ => return (expression, label),
        }
    }
}

pub(crate) fn has_direct_left_recursion(rule: &SourceAuthoredRule<'_>) -> bool {
    recursive_choice(&rule.expression, rule.name)
}

fn recursive_choice(expression: &RuleExpression<'_>, name: &str) -> bool {
    matches!(match_input(expression).0, RuleExpression::Choice(items)
        if items.iter().any(|alt| lr_alternative_tail(alt, name).is_some()
            || recursive_choice(alt, name)))
}

type LrTail<'r, 'g> = (Option<&'g str>, &'r [RuleExpression<'g>]);

/// Detects whether `alt` is a left-recursive alternative for
/// `rule_name`. Returns `(binding, tail)` where `binding` carries the
/// `name:expr` label applied to the leading self-reference (if any) and
/// `tail` is the rest of the sequence after that self-reference.
///
/// Shapes recognized as LR:
/// - bare `Rule(self)` → `(None, [])`
/// - `Named { name, inner: Rule(self) }` → `(Some(name), [])`
/// - `Sequence([Rule(self), tail...])` → `(None, [tail...])`
/// - `Sequence([Named { name, inner: Rule(self) }, tail...])`
///   → `(Some(name), [tail...])`
///
/// Other shapes — including a `Named` wrapper around an entire
/// sequence whose first item is the self-reference — fall through so
/// the caller treats them as non-LR. Those forms are rare and the
/// binding semantics are ambiguous; users who hit them should rewrite
/// to one of the supported shapes.
fn lr_alternative_tail<'r, 'g>(
    alt: &'r RuleExpression<'g>,
    rule_name: &str,
) -> Option<LrTail<'r, 'g>> {
    let (alt, _) = match_input(alt);
    if let Some(binding) = peel_self_reference(alt, rule_name) {
        return Some((binding, &[]));
    }
    let items = match alt {
        RuleExpression::Sequence(items) => items.as_slice(),
        _ => return None,
    };
    let first = items.first()?;
    let binding = peel_self_reference(first, rule_name)?;
    Some((binding, &items[1..]))
}

/// Returns `Some(binding_name)` when `expr` is `Rule(rule_name)` or a
/// `Named { inner: Rule(rule_name) }` wrapper around it. `binding_name`
/// is `None` for the bare reference and `Some(name)` for the
/// `name:expr` wrapper.
fn peel_self_reference<'g>(expr: &RuleExpression<'g>, rule_name: &str) -> Option<Option<&'g str>> {
    match expr {
        RuleExpression::Rule(name) if *name == rule_name => Some(None),
        RuleExpression::Named { name, inner } => match inner.as_ref() {
            RuleExpression::Rule(inner_name) if *inner_name == rule_name => Some(Some(*name)),
            _ => None,
        },
        _ => None,
    }
}

fn interpret_left_recursive_choice<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    lookup: RuleLookup<'_, 'g>,
    (rule, shape, action_layer): (&SourceAuthoredRule<'g>, RuleShape, Option<NonZeroU32>),
    start: usize,
    raw: bool,
    expression: &RuleExpression<'g>,
    origins: &[Origin],
) -> Result<NodeId, ParseFailure<'g>> {
    let name = rule.name;
    let (RuleExpression::Choice(alternatives), label) = match_input(expression) else {
        unreachable!("left recursion requires a choice");
    };
    let children_from = context.arena.pending.len();
    let action_at = |index: usize| origins.get(index).map_or(action_layer, |o| o.action_layer);
    let mut accumulated = None;
    let mut seed = None;
    for (index, alt) in alternatives.iter().enumerate() {
        if lr_alternative_tail(alt, name).is_some() {
            continue;
        }
        let owner = lookup.branch(origins, index);
        // A labeled group stays one branch when another layer edits the
        // choice. Grow the group in its own scope before using it as a seed.
        let result = if recursive_choice(alt, name) {
            interpret_left_recursive_choice(
                context,
                owner,
                (rule, shape, action_at(index)),
                start,
                raw,
                alt,
                &[],
            )
        } else {
            interpret_expression(context, owner, None, alt, start, raw).map(|matched| {
                context.arena.finish(
                    rule,
                    shape,
                    start,
                    children_from,
                    ExpressionMatch {
                        action_layer: action_at(index),
                        alternative_name: label.or(matched.alternative_name),
                        ..matched
                    },
                )
            })
        };
        match result {
            Ok(node) => {
                // A successful seed wins over recursive alternatives after it.
                seed = Some((node, &alternatives[..index]));
                break;
            }
            Err(failure) if failure.committed => {
                return Err(ParseFailure {
                    committed: false,
                    ..failure
                });
            }
            Err(failure) => merge_failure(&mut accumulated, failure),
        }
    }
    let Some((seed, candidates)) = seed else {
        return Err(accumulated.unwrap_or_else(|| {
            context.expected_at_source(start, ExpectedFragment::Rule(name), raw)
        }));
    };
    let mut current_node = seed;
    let mut current_end = context.node_end(seed);
    'grow: loop {
        for (index, alt) in candidates.iter().enumerate() {
            let Some((binding, tail)) = lr_alternative_tail(alt, name) else {
                continue;
            };
            context.arena.push_bound_child(current_node, binding);
            match interpret_sequence(
                context,
                lookup.branch(origins, index),
                None,
                tail,
                current_end,
                raw,
            ) {
                Ok(matched) if matched.end > current_end => {
                    current_end = matched.end;
                    current_node = context.arena.finish(
                        rule,
                        shape,
                        start,
                        children_from,
                        ExpressionMatch {
                            action_layer: action_at(index),
                            alternative_name: label.or(match_input(alt).1),
                            ..matched
                        },
                    );
                    continue 'grow;
                }
                Ok(_) => {
                    context.arena.pending.truncate(children_from);
                    break 'grow;
                }
                Err(failure) => {
                    context.arena.pending.truncate(children_from);
                    if failure.committed {
                        return Err(ParseFailure {
                            committed: false,
                            ..failure
                        });
                    }
                }
            }
        }
        break;
    }
    Ok(current_node)
}

/// One lexical environment per application. A memo key needs only its
/// parse-local ID, even when several parameters forward the same environment.
struct CallFrame<'a, 'g> {
    id: usize,
    position: usize,
    call: &'a RuleExpression<'g>,
    names: &'a [&'g str],
    args: &'a [RuleExpression<'g>],
    caller_lookup: RuleLookup<'a, 'g>,
    caller: Bindings<'a, 'g>,
}

type Bindings<'a, 'g> = Option<&'a CallFrame<'a, 'g>>;

/// Matches `expression` at `position`.
///
/// On success the match's children are left on top of
/// [`MatchArena::pending`]; on failure the pending stack is restored to
/// the length it had on entry, so callers never see a failed attempt's
/// children.
fn interpret_expression<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    lookup: RuleLookup<'_, 'g>,
    params: Bindings<'_, 'g>,
    expression: &RuleExpression<'g>,
    position: usize,
    raw: bool,
) -> Result<ExpressionMatch<'g>, ParseFailure<'g>> {
    let children_from = context.arena.pending.len();
    let result = match_expression(context, lookup, params, expression, position, raw);
    if let Err(failure) = &result {
        context.arena.pending.truncate(children_from);
        context.note_failure(failure);
    }
    result
}

// Keep recursive dispatch small: a single match containing every interpreter
// operation reserves a large debug-build stack frame even for leaf rules.
fn match_expression<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    lookup: RuleLookup<'_, 'g>,
    params: Bindings<'_, 'g>,
    expression: &RuleExpression<'g>,
    position: usize,
    raw: bool,
) -> Result<ExpressionMatch<'g>, ParseFailure<'g>> {
    match expression {
        RuleExpression::Rule(_) | RuleExpression::Super(_) => {
            interpret_reference(context, lookup, params, expression, position, raw)
        }
        RuleExpression::Literal(_)
        | RuleExpression::AsciiCaselessLiteral(_)
        | RuleExpression::CharacterClass(_)
        | RuleExpression::UntilLiteral(_) => {
            let terminal = Terminal::from_expression(expression).expect("terminal");
            match_terminal(context, terminal, None, position, raw)
        }
        RuleExpression::Sequence(items) => {
            interpret_sequence(context, lookup, params, items, position, raw)
        }
        RuleExpression::Choice(items) => {
            interpret_choice(context, lookup, params, items, &[], position, raw)
        }
        RuleExpression::Optional(_)
        | RuleExpression::OneOrMore(_)
        | RuleExpression::ZeroOrMore(_) => {
            interpret_repetition(context, lookup, params, expression, position, raw)
        }
        RuleExpression::Transform { .. }
        | RuleExpression::Alternative { .. }
        | RuleExpression::And(_)
        | RuleExpression::Not(_)
        | RuleExpression::Cut(_)
        | RuleExpression::Named { .. } => {
            interpret_modifier(context, lookup, params, expression, position, raw)
        }
        RuleExpression::Apply { .. } => {
            interpret_application(context, lookup, params, expression, position, raw)
        }
    }
}

fn interpret_reference<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    lookup: RuleLookup<'_, 'g>,
    params: Bindings<'_, 'g>,
    expression: &RuleExpression<'g>,
    position: usize,
    raw: bool,
) -> Result<ExpressionMatch<'g>, ParseFailure<'g>> {
    match expression {
        RuleExpression::Rule(name) => {
            // Substitution returns to the caller's lexical environment.
            if let Some(frame) = params
                && let Some(index) = frame.names.iter().position(|param| param == name)
            {
                return interpret_expression(
                    context,
                    frame.caller_lookup,
                    frame.caller,
                    &frame.args[index],
                    position,
                    raw,
                );
            }
            // Cut commits never cross rule boundaries; the rule's own choice
            // already cleared the flag on success, and we deliberately drop
            // it on failure too.
            let lookup = lookup.dispatch(context.root_lookup, name);
            let node = interpret_rule(context, lookup, name, position, RuleUse::Child).map_err(
                |mut failure| {
                    failure.committed = false;
                    context.note_rule_failure(name, position, failure.position(), raw);
                    failure
                },
            )?;
            context.arena.push_child(node);
            Ok(ExpressionMatch::at(context.node_end(node)))
        }
        RuleExpression::Super(name) => {
            // Walk one level up from the *active* grammar and let the
            // normal rule lookup take over. Because `interpret_rule`
            // routes to the rule's authoring ancestor, `super.foo`
            // here always reaches the foo that the active grammar's
            // immediate parent would match — including the case
            // where that foo is itself inherited from further up.
            let Some(parent_lookup) = lookup.parent() else {
                return Err(context.expected_at_source(
                    position,
                    ExpectedFragment::Rule(name),
                    raw,
                ));
            };
            let node = interpret_rule(context, parent_lookup, name, position, RuleUse::Child)
                .map_err(|mut failure| {
                    failure.committed = false;
                    failure
                })?;
            context.arena.push_child(node);
            Ok(ExpressionMatch::at(context.node_end(node)))
        }
        _ => unreachable!("expression dispatched to the matching interpreter"),
    }
}

fn match_terminal<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    terminal: Terminal<'g>,
    ascii: Option<u128>,
    position: usize,
    raw: bool,
) -> Result<ExpressionMatch<'g>, ParseFailure<'g>> {
    match terminal {
        Terminal::Literal(value) | Terminal::Caseless(value) => {
            let start = if raw {
                position
            } else {
                context.skip_trivia(position)
            };
            let rest = &context.source[start..];
            let end = start + value.len();
            let matched = if matches!(terminal, Terminal::Caseless(_)) {
                rest.get(..value.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(value))
            } else {
                rest.starts_with(value) && literal_boundary_ok(context.source, end, value)
            };
            if !matched {
                return Err(context.expected_at_source(
                    start,
                    ExpectedFragment::Literal(value),
                    raw,
                ));
            }
            context
                .arena
                .push_leaf(RuleNodeKind::Literal { value }, start, end);
            Ok(ExpressionMatch::at(end))
        }
        Terminal::Class(value) => {
            let start = position;
            let matched_ch = context.source[start..]
                .chars()
                .next()
                .filter(|ch| match ascii {
                    Some(mask) if ch.is_ascii() => mask & (1 << (*ch as u8)) != 0,
                    _ => character_class_contains(value, *ch),
                });
            let Some(ch) = matched_ch else {
                return Err(context.expected_at_source(
                    start,
                    ExpectedFragment::CharacterClass(value),
                    raw,
                ));
            };
            let end = start + ch.len_utf8();
            context
                .arena
                .push_leaf(RuleNodeKind::CharacterClass { value }, start, end);
            Ok(ExpressionMatch::at(end))
        }
        Terminal::Until(value) => {
            let start = position;
            let relative_end = context.source[start..]
                .match_indices(value)
                .find_map(|(index, _)| {
                    let end = start + index + value.len();
                    literal_boundary_ok(context.source, end, value).then_some(start + index)
                })
                .unwrap_or(context.source.len());
            context.arena.push_leaf(
                RuleNodeKind::OpaqueRegion { delimiter: value },
                start,
                relative_end,
            );
            Ok(ExpressionMatch::at(relative_end))
        }
    }
}

fn interpret_sequence<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    lookup: RuleLookup<'_, 'g>,
    params: Bindings<'_, 'g>,
    items: &[RuleExpression<'g>],
    position: usize,
    raw: bool,
) -> Result<ExpressionMatch<'g>, ParseFailure<'g>> {
    let mut end = position;
    let mut committed = false;
    for item in items {
        match interpret_expression(context, lookup, params, item, end, raw) {
            Ok(matched) => {
                committed |= matched.committed;
                end = matched.end;
            }
            Err(mut failure) => {
                failure.committed |= committed;
                return Err(failure);
            }
        }
    }
    Ok(ExpressionMatch {
        end,
        committed,
        action_layer: None,
        alternative_name: None,
    })
}

// Only a composed rule's outer choice crosses authoring scopes. A nested
// choice stays in its branch's scope and retains its own cut boundary.
fn interpret_body<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    lookup: RuleLookup<'_, 'g>,
    params: Bindings<'_, 'g>,
    rule: &SourceAuthoredRule<'g>,
    start: usize,
    raw: bool,
) -> Result<ExpressionMatch<'g>, ParseFailure<'g>> {
    let mut matched = if let RuleExpression::Choice(items) = &rule.expression {
        interpret_choice(
            context,
            lookup,
            params,
            items,
            lookup.origins(rule),
            start,
            raw,
        )
    } else {
        interpret_expression(context, lookup, params, &rule.expression, start, raw)
    }?;
    matched.action_layer = matched.action_layer.or_else(|| lookup.action_layer(rule));
    Ok(matched)
}

fn interpret_choice<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    lookup: RuleLookup<'_, 'g>,
    params: Bindings<'_, 'g>,
    items: &[RuleExpression<'g>],
    origins: &[Origin],
    position: usize,
    raw: bool,
) -> Result<ExpressionMatch<'g>, ParseFailure<'g>> {
    let mut failure = None;
    for (index, item) in items.iter().enumerate() {
        let owner = lookup.branch(origins, index);
        // Argument positions and the caller stay fixed. Each layer can
        // choose its own names for those positions.
        let scoped;
        let params = if let Some(frame) = params
            && !origins.is_empty()
            && let RuleExpression::Apply { rule, .. } = frame.call
        {
            let names = &owner.rule(rule).expect("branch declaration").params;
            // Unchecked compilation can retain an incompatible signature.
            if names.len() != frame.args.len() {
                continue;
            }
            scoped = CallFrame { names, ..*frame };
            Some(&scoped)
        } else {
            params
        };
        match interpret_expression(context, owner, params, item, position, raw) {
            Ok(matched) => {
                return Ok(ExpressionMatch {
                    committed: false,
                    action_layer: origins.get(index).and_then(|origin| origin.action_layer),
                    ..matched
                });
            }
            Err(error) if error.committed => {
                return Err(ParseFailure {
                    committed: false,
                    ..error
                });
            }
            Err(error) => merge_failure(&mut failure, error),
        }
    }
    Err(failure
        .unwrap_or_else(|| context.expected_at_source(position, ExpectedFragment::Choice, raw)))
}

fn interpret_repetition<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    lookup: RuleLookup<'_, 'g>,
    params: Bindings<'_, 'g>,
    expression: &RuleExpression<'g>,
    position: usize,
    raw: bool,
) -> Result<ExpressionMatch<'g>, ParseFailure<'g>> {
    match expression {
        RuleExpression::Optional(item) => {
            // Cut commits bounded by the innermost choice; an Optional
            // contains the commit, on both the matched and skipped paths.
            match interpret_expression(context, lookup, params, item, position, raw) {
                Ok(mut matched) => {
                    matched.committed = false;
                    Ok(matched)
                }
                Err(_) => Ok(ExpressionMatch::at(position)),
            }
        }
        RuleExpression::OneOrMore(item) => {
            // A repetition boundary contains any inner cut commit. Both the
            // required first match and later successful iterations have
            // their committed flag cleared before propagating outward.
            let first = interpret_expression(context, lookup, params, item, position, raw)
                .map_err(|mut failure| {
                    failure.committed = false;
                    failure
                })?;
            let end = repeat_expression(context, lookup, params, item, first.end, raw);
            Ok(ExpressionMatch::at(end))
        }
        RuleExpression::ZeroOrMore(item) => {
            // Repetition boundary contains the cut commit; iteration
            // failures are silently swallowed by the loop, so only success
            // propagation needs the explicit clear.
            let end = repeat_expression(context, lookup, params, item, position, raw);
            Ok(ExpressionMatch::at(end))
        }
        _ => unreachable!("expression dispatched to the matching interpreter"),
    }
}

fn interpret_modifier<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    lookup: RuleLookup<'_, 'g>,
    params: Bindings<'_, 'g>,
    expression: &RuleExpression<'g>,
    position: usize,
    raw: bool,
) -> Result<ExpressionMatch<'g>, ParseFailure<'g>> {
    let children_from = context.arena.pending.len();
    match expression {
        RuleExpression::Alternative { name, inner } => {
            let mut matched = interpret_expression(context, lookup, params, inner, position, raw)?;
            matched.alternative_name = Some(name);
            Ok(matched)
        }
        RuleExpression::Transform { input, .. } => {
            interpret_expression(context, lookup, params, input, position, raw)
        }
        RuleExpression::And(inner) => {
            // Lookahead is non-consuming inspection; an inner cut commit
            // must not extend out to the enclosing choice scope.
            context.lookahead_depth += 1;
            let inspected = interpret_expression(context, lookup, params, inner, position, raw);
            context.lookahead_depth -= 1;
            inspected.map_err(|mut failure| {
                failure.committed = false;
                failure
            })?;
            context.arena.pending.truncate(children_from);
            Ok(ExpressionMatch::at(position))
        }
        RuleExpression::Not(inner) => {
            context.lookahead_depth += 1;
            let inspected = interpret_expression(context, lookup, params, inner, position, raw);
            context.lookahead_depth -= 1;
            match inspected {
                Ok(_) => Err(context.expected_at_source(
                    position,
                    ExpectedFragment::NegativeLookahead,
                    raw,
                )),
                Err(_) => Ok(ExpressionMatch::at(position)),
            }
        }
        RuleExpression::Cut(inner) => {
            let mut matched = interpret_expression(context, lookup, params, inner, position, raw)?;
            matched.committed = true;
            Ok(matched)
        }
        RuleExpression::Named { name, inner } => {
            let matched = interpret_expression(context, lookup, params, inner, position, raw)?;
            context.arena.bind_children(children_from, name);
            Ok(matched)
        }
        _ => unreachable!("expression dispatched to the matching interpreter"),
    }
}

fn interpret_application<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    lookup: RuleLookup<'_, 'g>,
    params: Bindings<'_, 'g>,
    expression: &RuleExpression<'g>,
    position: usize,
    raw: bool,
) -> Result<ExpressionMatch<'g>, ParseFailure<'g>> {
    let RuleExpression::Apply { rule, args } = expression else {
        unreachable!("expression dispatched to the matching interpreter");
    };
    let Some(ResolvedRule {
        rule: target,
        owner: active,
        ..
    }) = lookup
        .dispatch(context.root_lookup, rule)
        .resolve_rule(rule)
    else {
        return Err(context.expected_at_source(position, ExpectedFragment::Rule(rule), raw));
    };
    let raw = matches!(target.trivia, TriviaMode::Raw) || context.in_trivia();
    if target.params.len() != args.len() {
        return Err(context.expected_at_source(position, ExpectedFragment::Rule(rule), raw));
    }
    // The same application site cannot expand itself again without progress,
    // even if each expansion wraps the arguments in a new expression.
    // Following lexical callers permits finite nesting such as id<id<digit>>.
    let mut ancestor = params;
    while let Some(frame) = ancestor {
        if frame.position != position {
            break;
        }
        if core::ptr::eq(frame.call, expression) {
            return Err(context.expected_at_source(position, ExpectedFragment::Rule(rule), raw));
        }
        ancestor = frame.caller;
    }
    let key = ApplyMemoKey {
        scope: active.memo_scope(),
        caller_scope: lookup.memo_scope(),
        name: rule,
        args: args.clone(),
        caller_frame: params.map(|frame| frame.id),
        in_trivia: context.in_trivia(),
    };
    if let Some(result) =
        context
            .memo
            .applications
            .get(position, &key, &mut context.metrics.memo_probes)
    {
        context.metrics.memo_hits = context.metrics.memo_hits.saturating_add(1);
        let applied = result.as_ref().map_err(Clone::clone)?;
        context.arena.push_stored_links(applied.children.clone());
        return Ok(applied.matched);
    }
    context.metrics.memo_misses = context.metrics.memo_misses.saturating_add(1);
    let frame = CallFrame {
        id: context.next_frame_id,
        position,
        call: expression,
        names: &target.params,
        args,
        caller_lookup: lookup,
        caller: params,
    };
    context.next_frame_id += 1;
    let children_from = context.arena.pending.len();
    let start = if raw {
        position
    } else {
        context.skip_trivia(position)
    };
    context.lookahead_depth += usize::from(raw);
    let outer_token = core::mem::replace(
        &mut context.arena.in_token,
        target.shape == RuleShape::Token,
    );
    let result = interpret_body(context, active, Some(&frame), target, start, raw);
    context.arena.in_token = outer_token;
    context.lookahead_depth -= usize::from(raw);
    // Plain applications splice their children unless metadata needs a node.
    let result = match result {
        Ok(matched)
            if target
                .excluded_text
                .contains(&&context.source[start..matched.end]) =>
        {
            context.arena.pending.truncate(children_from);
            Err(context.expected_at_source(start, ExpectedFragment::Rule(rule), raw))
        }
        Ok(matched) => {
            if matched.alternative_name.is_some()
                || matched.action_layer.is_some()
                || matches!(target.shape, RuleShape::Token | RuleShape::Collapse)
            {
                let node =
                    context
                        .arena
                        .finish(target, target.shape, start, children_from, matched);
                context.arena.push_child(node);
            }
            Ok(ExpressionMatch::at(matched.end))
        }
        Err(mut failure) => {
            failure.committed = false;
            context.note_rule_failure(rule, position, failure.position(), raw);
            Err(failure)
        }
    };
    let memoized = match &result {
        Ok(matched) => Ok(ApplyMatch {
            matched: *matched,
            children: context.arena.store_links(children_from),
        }),
        Err(failure) => Err(failure.clone()),
    };
    context.memo.applications.insert(position, key, memoized);
    result
}

/// Matches `item` repeatedly from `position` until it fails or stops
/// consuming input, leaving each consuming iteration's children pending.
/// Returns the end of the last consuming iteration.
fn repeat_expression<'g>(
    context: &mut ParseContext<'_, 'g, '_>,
    lookup: RuleLookup<'_, 'g>,
    params: Bindings<'_, 'g>,
    item: &RuleExpression<'g>,
    position: usize,
    raw: bool,
) -> usize {
    let mut end = position;
    // A token needs only the end of a character run. Resolve a raw helper
    // once per run, respecting local bindings and the active dialect.
    if context.arena.in_token
        && !context.collect_expected
        && params.is_none()
        && let Some(class) = repeated_class(item, lookup, context.root_lookup)
    {
        return scan_class(context.source, position, class);
    }
    loop {
        let children_from = context.arena.pending.len();
        match interpret_expression(context, lookup, params, item, end, raw) {
            Ok(matched) if matched.end != end => end = matched.end,
            Ok(_) => {
                // A non-consuming iteration ends the repetition and
                // contributes no children.
                context.arena.pending.truncate(children_from);
                return end;
            }
            Err(_) => return end,
        }
    }
}

fn scan_class(source: &str, mut position: usize, class: &str) -> usize {
    for ch in source[position..].chars() {
        if !character_class_contains(class, ch) {
            break;
        }
        position += ch.len_utf8();
    }
    position
}

fn repeated_class<'g>(
    item: &RuleExpression<'g>,
    lookup: RuleLookup<'_, 'g>,
    entry: RuleLookup<'_, 'g>,
) -> Option<&'g str> {
    match item {
        RuleExpression::Rule(name) => {
            raw_class(lookup.dispatch(entry, name).resolve_rule(name)?.rule)
        }
        RuleExpression::CharacterClass(class) => Some(class),
        _ => None,
    }
}

fn raw_class<'g>(rule: &SourceAuthoredRule<'g>) -> Option<&'g str> {
    if rule.trivia == TriviaMode::Raw
        && rule.params.is_empty()
        && rule.excluded_text.is_empty()
        && let RuleExpression::CharacterClass(class) = rule.expression
    {
        Some(class)
    } else {
        None
    }
}

impl<'g> Program<'g> {
    fn run_class<'a>(
        &self,
        pc: usize,
        owner: RuleLookup<'a, 'g>,
        entry: RuleLookup<'a, 'g>,
    ) -> Option<&'g str> {
        match self.op(pc) {
            Op::Match(index) => match self.terminal(index).0 {
                Terminal::Class(class) => Some(class),
                _ => None,
            },
            Op::Call(call) => {
                let (scope, index) = call.target(entry, owner)?;
                raw_class(scope.resolve_call(index)?.rule)
            }
            _ => None,
        }
    }
}

impl<'g> ParseFailure<'g> {
    const fn position(&self) -> usize {
        self.span.start
    }

    fn rejected(position: usize) -> Self {
        Self {
            span: Span::new(position, position),
            expected: Vec::new(),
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
            for expected in next.expected {
                if !current.expected.contains(&expected) {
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

fn skip_default_trivia(source: &str, mut position: usize) -> usize {
    while let Some((len, _)) = default_trivia_piece(&source[position..]) {
        position += len;
    }
    position
}

fn default_trivia_piece(source: &str) -> Option<(usize, &'static str)> {
    if source.starts_with("//") {
        let line = source.split_once('\n').map_or(source, |(line, _)| line);
        return Some((line.trim_end_matches('\r').len(), "comment"));
    }
    let len = source.len() - source.trim_start().len();
    (len > 0).then_some((len, "whitespace"))
}

fn literal_boundary_ok(source: &str, end: usize, literal: &str) -> bool {
    if !literal
        .bytes()
        .last()
        .is_some_and(|byte| byte.is_ascii_alphabetic())
    {
        return true;
    }
    source
        .as_bytes()
        .get(end)
        .is_none_or(|byte| !byte.is_ascii_alphanumeric() && !matches!(byte, b'_' | b'-' | b'?'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_grammar_source;

    #[test]
    fn only_capacity_survives_between_regions() {
        let g = CompiledGrammar::compile(parse_grammar_source(
            "rule trivia raw = [_]+
             rule root = pair<digit>+ `!`
             rule pair<x> = x x
             rule digit token = [0-9]",
        ));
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
            let report =
                inspect_region_with(&mut storage.start(source, offset, g.lookup()), "root");
            assert_eq!(report.is_success(), valid);
            // Includes work counters, diagnostic expectations and absolute spans.
            assert_eq!(report, inspect_region_compiled(&g, "root", source, offset));

            assert!(storage.arena.nodes.is_empty());
            assert!(storage.choices.is_empty());
            assert!(storage.memo.rules.entries.is_empty());
            assert!(storage.memo.applications.entries.is_empty());
            assert!(storage.memo.trivia.is_empty());
            assert!(storage.memo.failures.is_empty());
            let current = [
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
