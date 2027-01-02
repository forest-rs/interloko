//! Retain a region in preorder. Child widths partition the parent's text,
//! and subtree lengths let a cursor skip descendants in constant time.

mod batch;
mod symbol;
use symbol::{Code, Detail, Table};
#[cfg(feature = "generated")]
pub(super) mod generated;
use batch::BATCH_SIZE;
pub(super) use batch::{Batch, BatchRoot};
pub(crate) mod reuse;

use alloc::string::String;
use alloc::vec::Vec;

use super::{ParseContext, RecoveryReport, SyntaxElement, SyntaxEvent, events, match_region};
use crate::tree::Selector;
use crate::{Grammar, GrammarAction, ParseError, ParseMetrics, Span, SyntaxKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    code: Code,
    width: usize,
    // During construction this is the previous open branch's index.
    // Finish replaces it with the number of entries including this one.
    subtree_len: usize,
}

/// A lossless region stored in one flat buffer, including any unparsed bytes.
///
/// Create with [`Parser::inspect`](crate::Parser::inspect). The tree
/// borrows grammar names and source text and can outlive the parser. A failed
/// parse still has a region root and a [`SyntaxKind::RecoveryError`] leaf.
#[derive(Debug)]
#[doc = ""]
#[doc = include_str!("../../doc/diagnostics.md")]
pub struct Parse<'g, 's> {
    entries: Vec<Entry>,
    table: Table<'g>,
    source: &'s str,
    offset: usize,
    /// Recovered failures in source order followed by any unparsed suffix
    /// or root mismatch. Spans use the original source coordinates.
    pub errors: Vec<ParseError<'g>>,
    /// Work performed while matching and restoring trivia, excluding diagnostic queries.
    pub metrics: ParseMetrics,
    /// Extra parser invocations, exhaustion and editing-layer validation.
    pub recovery: RecoveryReport<'g>,
}

/// A syntax index and its source, retained independently of the input buffer.
///
/// [`Parse::into_tree`] transfers the index and copies the source
/// once. Grammar names still borrow the grammar source. Diagnostics and
/// parser counters belong to the parse and are not part of the snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxTree<'g> {
    syntax: LocalSyntax<'g>,
    offset: usize,
}

impl<'g> SyntaxTree<'g> {
    /// Visit the entire region, including trivia and any unparsed bytes.
    #[must_use]
    pub fn root(&self) -> SyntaxNode<'_, 'g, '_> {
        self.syntax.root_at(self.offset)
    }
}

// Documents supply the base from their position index. Only standalone
// trees need to keep a fixed file offset alongside the syntax.
#[derive(Clone, Debug)]
pub(crate) struct LocalSyntax<'g> {
    entries: Vec<Entry>,
    table: Table<'g>,
    source: String,
}

impl Eq for LocalSyntax<'_> {}

impl PartialEq for LocalSyntax<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.root_at(0) == other.root_at(0)
    }
}

impl<'g> LocalSyntax<'g> {
    // Each region keeps its own buffers. Never transfer excess capacity
    // from a large record to the next one the parser happens to see.
    pub(crate) fn overwrite(&mut self, parse: &Parse<'g, '_>) {
        self.source.clear();
        self.source.reserve_exact(parse.source.len());
        self.source.push_str(parse.source);
        self.entries.clear();
        self.entries.reserve_exact(parse.entries.len());
        self.entries.extend_from_slice(&parse.entries);
        self.table = parse.table.clone();
    }

    pub(crate) fn compact(&mut self) {
        self.entries.shrink_to_fit();
        self.source.shrink_to_fit();
    }

    // The caller has already checked the end of this region.
    pub(crate) fn root_at(&self, offset: usize) -> SyntaxNode<'_, 'g, '_> {
        SyntaxNode {
            entries: &self.entries,
            table: self.table.view(),
            text: &self.source,
            offset,
        }
    }
}

impl Eq for Parse<'_, '_> {}

impl PartialEq for Parse<'_, '_> {
    fn eq(&self, other: &Self) -> bool {
        self.root() == other.root()
            && self.metrics == other.metrics
            && self.errors == other.errors
            && self.recovery == other.recovery
    }
}

impl<'g, 's> Parse<'g, 's> {
    /// Keep the syntax after the input buffer goes away. This consumes
    /// the tree and discards its diagnostics and work counters.
    #[must_use]
    pub fn into_tree(self) -> SyntaxTree<'g> {
        SyntaxTree {
            offset: self.offset,
            syntax: self.into_parts().0,
        }
    }

    pub(crate) fn into_parts(
        self,
    ) -> (
        LocalSyntax<'g>,
        Vec<ParseError<'g>>,
        ParseMetrics,
        RecoveryReport<'g>,
    ) {
        let tree = LocalSyntax {
            entries: self.entries,
            table: self.table,
            source: String::from(self.source),
        };
        (tree, self.errors, self.metrics, self.recovery)
    }

    /// Require an error-free tree, returning the first diagnostic on failure.
    /// Keep the tree instead to inspect all errors and any partial syntax.
    pub fn into_result(self) -> Result<Self, ParseError<'g>> {
        if self.errors.is_empty() {
            Ok(self)
        } else {
            Err(self.errors.into_iter().next().unwrap())
        }
    }

    /// The named grammar root inside the region, if it matched.
    /// A trailing-input error can leave a matched prefix. Outer trivia
    /// and any unmatched suffix belong to [`Self::root`].
    #[must_use]
    pub fn matched(&self) -> Option<SyntaxNode<'_, 'g, 's>> {
        self.root().named_children().next()
    }

    /// Visits the region at the source offset supplied to the parser.
    #[must_use]
    pub fn root(&self) -> SyntaxNode<'_, 'g, 's> {
        SyntaxNode {
            entries: &self.entries,
            table: self.table.view(),
            text: self.source,
            offset: self.offset,
        }
    }

    /// Views this region at a different byte offset without rewriting the tree.
    /// Returns `None` if its end would overflow. Only cursor spans move.
    /// [`Self::errors`] retain their original coordinates.
    #[must_use]
    pub fn root_at(&self, offset: usize) -> Option<SyntaxNode<'_, 'g, 's>> {
        offset.checked_add(self.source.len())?;
        Some(SyntaxNode {
            offset,
            ..self.root()
        })
    }
}

/// A borrowed subtree of a [`Parse`] or [`SyntaxTree`].
///
/// Copying a cursor copies no nodes. Equality compares the byte offset,
/// spelling and complete subtree, including trivia and declaration IDs.
/// IDs are relative to the grammar stack. Comparing subtrees can take
/// linear time and does not compare parser metrics or diagnostics.
#[derive(Clone, Copy)]
#[doc = ""]
#[doc = include_str!("../../doc/trees.md")]
pub struct SyntaxNode<'a, 'g, 's> {
    // The suffix starts at this node. Only subtree() may expose descendants:
    // a walking cursor can have subsequent siblings after its last entry.
    entries: &'a [Entry],
    table: symbol::View<'a, 'g>,
    text: &'s str,
    offset: usize,
}

impl core::fmt::Debug for SyntaxNode<'_, '_, '_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SyntaxNode")
            .field("element", &self.element())
            .field("subtree_len", &self.subtree_len())
            .finish()
    }
}

impl PartialEq for SyntaxNode<'_, '_, '_> {
    fn eq(&self, other: &Self) -> bool {
        self.offset == other.offset
            && self.text == other.text
            && self.subtree_len() == other.subtree_len()
            && self.subtree().iter().zip(other.subtree()).all(|(a, b)| {
                a.width == b.width
                    && a.subtree_len == b.subtree_len
                    && matches!(a.code, Code::Repair(_)) == matches!(b.code, Code::Repair(_))
                    && self.table.decode(a.code) == other.table.decode(b.code)
            })
    }
}

impl Eq for SyntaxNode<'_, '_, '_> {}

impl<'a, 'g, 's> SyntaxNode<'a, 'g, 's> {
    /// Whether this node is itself a recovery leaf. Inspect
    /// [`Self::element`] to distinguish an inserted [`SyntaxKind::Missing`]
    /// from rejected input ([`SyntaxKind::RecoveryError`]).
    /// A containing rule and its intact children return false.
    #[must_use]
    pub fn is_recovered(self) -> bool {
        self.table.is_recovered(self.entries[0].code)
    }

    /// Whether this subtree includes a recovery leaf, including this node.
    /// Scans the flat subtree without allocating and stops at the first
    /// marker. An error elsewhere in the region has no effect.
    #[must_use]
    pub fn contains_recovery(self) -> bool {
        self.subtree()
            .iter()
            .any(|entry| self.table.is_recovered(entry.code))
    }

    /// Whether a temporary grammar layer supplied this node during
    /// [`Parser::parse_repetition_with`](crate::Parser::parse_repetition_with).
    /// This includes intact children inside a repaired run. For whole-region
    /// fallback in a generated document see [`RecoveryReport::editing_root`].
    #[must_use]
    pub fn from_editing_layer(self) -> bool {
        matches!(self.entries[0].code, Code::Repair(_))
    }

    /// Number of indexed elements in this subtree, including this node,
    /// anonymous leaves, trivia and errors. Reading the stored count is O(1).
    #[must_use]
    #[inline]
    pub fn subtree_len(self) -> usize {
        self.entries[0].subtree_len
    }

    #[inline]
    fn subtree(self) -> &'a [Entry] {
        &self.entries[..self.subtree_len()]
    }

    // Track nesting during preorder queries, including zero-width nodes
    // that share the same byte span. Both cursors borrow the same index.
    pub(crate) fn encloses(self, other: Self) -> bool {
        self.subtree()
            .as_ptr_range()
            .contains(&other.entries.as_ptr())
    }

    /// Returns the kind, spelling, absolute span, binding and alternative label.
    #[must_use]
    #[inline]
    pub fn element(self) -> SyntaxElement<'g, 's> {
        let entry = self.table.decode(self.entries[0].code);
        SyntaxElement {
            kind: entry.kind,
            origin: entry.origin,
            text: self.text,
            span: self.span(),
            alternative_name: entry.alternative_name,
            binding_name: entry.binding_name,
        }
    }

    /// The rule or token name. Anonymous terminals, trivia and errors have none.
    #[must_use]
    #[inline]
    pub fn name(self) -> Option<&'g str> {
        self.table.rule(self.entries[0].code)
    }

    /// Whether this subtree is a rule or token with the given name.
    #[must_use]
    pub fn is_rule(self, name: &str) -> bool {
        self.name() == Some(name)
    }

    /// Borrow the action from the declaration that contributed this rule
    /// or token. Pass the same grammar stack used to create the tree.
    /// Recovery leaves and trivia never dispatch actions.
    #[must_use]
    pub fn action<'b>(self, grammar: &'b Grammar<'g>) -> Option<&'b GrammarAction<'g>> {
        self.name()?;
        grammar
            .declaration(self.table.decode(self.entries[0].code).origin?.declaration)?
            .action
            .as_ref()
    }

    /// Select the direct children captured by a named action argument.
    /// The grammar distinguishes rule names from bindings and single
    /// captures from repetitions. An absent optional capture iterates zero
    /// times. A missing or non-capture argument returns `None`.
    pub fn captures(
        self,
        action: &GrammarAction<'g>,
        argument: &str,
    ) -> Option<impl Iterator<Item = Self>> {
        let (selector, limit) = Selector::from_term(action.argument(argument)?)?;
        Some(
            self.children()
                .filter(move |child| {
                    selector.matches(child.name(), child.table.binding(child.entries[0].code))
                })
                .take(limit),
        )
    }

    /// Exact spelling including all interior trivia.
    #[must_use]
    #[inline]
    pub fn text(self) -> &'s str {
        self.text
    }

    /// Half-open byte range at this cursor's current base offset.
    #[must_use]
    #[inline]
    pub fn span(self) -> Span {
        Span::new(self.offset, self.offset + self.text.len())
    }

    /// Read an absolute span within this subtree at UTF-8 boundaries.
    #[must_use]
    pub fn text_at(self, span: Span) -> Option<&'s str> {
        self.text
            .get(span.start.checked_sub(self.offset)?..span.end.checked_sub(self.offset)?)
    }

    /// Visit this subtree in preorder without allocating a traversal stack.
    /// Only leaves advance the source position. The next entry after a
    /// nonempty branch is its first child, starting at the same byte.
    #[inline]
    pub fn walk(self) -> impl Iterator<Item = Self> {
        // Splitting the remaining text checks only the new UTF-8 boundary.
        // Defer bounding the entry slice until a cursor visits its descendants.
        let mut remaining = self.text;
        let end = self.offset + remaining.len();
        let entries = self.subtree();
        entries.iter().enumerate().map(move |(i, entry)| {
            let offset = end - remaining.len();
            let (text, rest) = remaining.split_at(entry.width);
            if entry.subtree_len == 1 {
                remaining = rest;
            }
            Self {
                table: self.table,
                entries: &entries[i..],
                text,
                offset,
            }
        })
    }

    /// Visit nonempty nodes overlapping an absolute byte window, in preorder.
    /// Nodes keep their full text and span, including ancestors that enclose
    /// the window. Empty or reversed windows yield nothing.
    ///
    /// This skips each disjoint subtree in constant time without allocating.
    /// Locating the window still visits preceding siblings. For framed files,
    /// narrow the search first with [`Document::regions_in`](crate::Document::regions_in).
    pub fn walk_in(self, window: Span) -> impl Iterator<Item = Self> {
        self.walk_window(window, false)
    }

    // A caret touches both adjacent siblings and any zero-width matches
    // between them. Keep those boundary paths only for caret queries.
    fn walk_window(self, window: Span, caret: bool) -> impl Iterator<Item = Self> {
        let mut entries = self.subtree();
        let mut start = self.offset;
        core::iter::from_fn(move || {
            loop {
                let entry = entries.first()?;
                let end = start + entry.width;
                if start > window.end
                    || (!caret && (start == window.end || window.start >= window.end))
                {
                    return None;
                }
                if end < window.start || (!caret && (end == window.start || start == end)) {
                    entries = &entries[entry.subtree_len..];
                    start = end;
                    continue;
                }
                let node = Self {
                    table: self.table,
                    entries,
                    text: &self.text[start - self.offset..end - self.offset],
                    offset: start,
                };
                entries = &entries[1..];
                if entry.subtree_len == 1 {
                    start = end;
                }
                return Some(node);
            }
        })
    }

    /// Walk from this cursor to the innermost child containing a byte,
    /// skipping unrelated subtrees. End offsets are exclusive. Empty
    /// matches contain no bytes and never mask the next sibling.
    pub fn path_to_offset(self, offset: usize) -> impl Iterator<Item = Self> {
        core::iter::successors(
            (!self.text.is_empty() && self.span().contains_offset(offset)).then_some(self),
            move |cursor| {
                cursor
                    .children()
                    .find(|child| !child.text.is_empty() && child.span().contains_offset(offset))
            },
        )
    }

    /// The innermost named rule or token containing this byte.
    /// On punctuation and trivia this returns the enclosing rule, if any.
    #[must_use]
    pub fn rule_at_offset(self, offset: usize) -> Option<Self> {
        self.path_to_offset(offset)
            .filter(|node| node.name().is_some())
            .last()
    }

    /// The narrowest subtree covering a selection, including trivia.
    /// For a nonempty selection only the path through its first byte
    /// needs inspection. An empty selection may touch both siblings or
    /// zero-width matches, so inspect all candidates in source order.
    #[must_use]
    pub fn smallest_covering_span(self, span: Span) -> Option<Self> {
        if span.start > span.end || !self.span().contains_span(span) {
            return None;
        }
        if span.is_empty() {
            return self
                .walk_window(span, true)
                .min_by_key(|node| (node.text.len(), node.subtree_len()));
        }
        self.path_to_offset(span.start)
            .take_while(|node| node.span().end >= span.end)
            .last()
    }

    /// Visit childless elements in source order, including zero-width ones.
    pub fn leaves(self) -> impl Iterator<Item = Self> {
        self.walk().filter(|node| node.subtree_len() == 1)
    }

    /// First direct child matching a rule or token. Unlike [`Self::find_rule`],
    /// this skips the node itself and never searches grandchildren.
    #[must_use]
    pub fn child_by_rule(self, name: &str) -> Option<Self> {
        self.children().find(|child| child.is_rule(name))
    }

    /// Direct children with this capture binding, in source order.
    /// A repeated binding can yield any number of nodes, including none.
    pub fn children_by_binding<'n>(
        self,
        name: &'n str,
    ) -> impl Iterator<Item = Self> + use<'a, 'g, 's, 'n> {
        self.children()
            .filter(move |child| child.table.binding(child.entries[0].code) == Some(name))
    }

    /// First direct child with this capture binding, including anonymous leaves.
    #[must_use]
    pub fn child_by_binding(self, name: &str) -> Option<Self> {
        self.children_by_binding(name).next()
    }

    /// First named rule or token in this subtree, including the cursor itself.
    #[must_use]
    pub fn find_rule(self, name: &str) -> Option<Self> {
        self.walk().find(|node| node.is_rule(name))
    }

    /// Immediate rules and named tokens, excluding punctuation and trivia
    /// unless explicitly matched by a named rule.
    pub fn named_children(self) -> impl Iterator<Item = Self> {
        self.children().filter(|child| child.name().is_some())
    }

    /// Iterates immediate children in source order, including trivia and
    /// zero-width matches. Skipping a subtree visits none of its descendants.
    #[inline]
    pub fn children(self) -> impl Iterator<Item = Self> {
        let mut entries = &self.subtree()[1..];
        let mut text = self.text;
        let mut offset = self.offset;
        core::iter::from_fn(move || {
            let first = entries.first()?;
            let (child, rest) = entries.split_at(first.subtree_len);
            let (spelling, remaining) = text.split_at(first.width);
            let cursor = Self {
                table: self.table,
                entries: child,
                text: spelling,
                offset,
            };
            entries = rest;
            text = remaining;
            offset += first.width;
            Some(cursor)
        })
    }
}

pub(super) fn parse<'g, 's>(
    context: &mut ParseContext<'_, '_, 'g, 's>,
    rule: &'g str,
    editing: Option<usize>,
) -> Parse<'g, 's> {
    try_parse(context, rule, editing).expect("unbudgeted parse")
}

pub(super) fn try_parse<'g, 's>(
    context: &mut ParseContext<'_, '_, 'g, 's>,
    rule: &'g str,
    editing: Option<usize>,
) -> Result<Parse<'g, 's>, crate::ReduceError<core::convert::Infallible>> {
    let mut recovery = RecoveryReport::new(editing.unwrap_or(usize::MAX));
    if context.budget.is_none() {
        context.output.batch = Batch::prepare(context, rule, editing);
    }
    if context.output.batch.is_some() {
        context.output.flush_at = BATCH_SIZE;
    }
    context.enable_retirement();
    let (root, error) = match_region(context, rule);
    if let Some(work) = context.budget {
        work.check()?;
    }
    if let Some(batch) = context.output.batch.take()
        && batch.started()
    {
        return Ok(batch.finish(context, root.expect("repetition committed"), error));
    }
    let (builder, errors) = render(context, root, error, editing.map(|_| &mut recovery));
    if let Some(work) = context.budget {
        work.check()?;
    }
    Ok(builder.finish(context, errors, recovery))
}

// A temporary layer uses the same counters and allowance as the primary
// parse, even if the repair is subsequently discarded.
fn render<'g, 's>(
    context: &mut ParseContext<'_, '_, 'g, 's>,
    root: Option<super::NodeId>,
    error: Option<super::RegionFailure<'g>>,
    editing: Option<&mut RecoveryReport<'g>>,
) -> (Builder<'g>, Vec<ParseError<'g>>) {
    let mut builder = Builder::new(context, root);
    let mut errors = Vec::new();
    let recover = editing.map(|report| Recovery {
        report,
        errors: &mut errors,
    });
    if let Some(edit) = context.edit.take() {
        events::emit_region(
            context,
            root,
            error.as_ref(),
            recover,
            &mut edit.sink(&mut builder),
        );
    } else {
        events::emit_region(context, root, error.as_ref(), recover, &mut builder);
    }
    errors.extend(error.map(|failure| failure.error));
    (builder, errors)
}

pub(super) struct Recovery<'a, 'g> {
    report: &'a mut RecoveryReport<'g>,
    errors: &'a mut Vec<ParseError<'g>>,
}

impl<'g> Recovery<'_, 'g> {
    pub(super) fn token(
        &mut self,
        grammar: &Grammar<'g>,
        budget: Option<&super::WorkBudget<'_>>,
        element: SyntaxElement<'g, '_>,
    ) -> Option<SyntaxKind<'g>> {
        let rule = grammar
            .declaration(element.origin?.declaration)?
            .annotation_value("recover")?;
        self.errors.push(if self.report.replay() {
            super::interpret_rule_error_with(
                grammar,
                grammar,
                rule,
                element.text,
                0,
                element.span.start,
                budget,
            )
        } else {
            ParseError::new(
                element.span,
                alloc::vec![crate::ExpectedFragment::Rule(rule)],
            )
        });
        Some(if element.text.is_empty() {
            SyntaxKind::Missing { rule }
        } else {
            SyntaxKind::RecoveryError
        })
    }
}

pub(super) fn repetition<'g, 's>(
    limit: usize,
    context: &mut ParseContext<'_, '_, 'g, 's>,
    rule: &'g str,
    layer: Option<impl FnOnce() -> crate::ParsedGrammarSource<'g>>,
) -> Parse<'g, 's> {
    let base = context.root_lookup;
    let mut recovery = RecoveryReport::new(limit);
    let Some(matched) = super::match_repetition(context, rule, &mut recovery) else {
        return parse(context, rule, None);
    };
    let root = Some(matched.root);
    let mut builder = Builder::new(context, root);
    let overlay = matched.retry_item.and_then(|item| {
        let layer = layer?;
        if !recovery.available() {
            return None;
        }
        let source = layer();
        let mut editing = base.clone();
        if let Err(error) = editing.push_layer(source) {
            recovery.layer_error = Some(error);
            return None;
        }
        Some((editing, item))
    });
    let Some((editing, item)) = overlay else {
        events::emit_region(context, root, None, None, &mut builder);
        return builder.finish(context, matched.errors, recovery);
    };
    let mut storage = super::ParseStorage::new();
    let mut failures = matched.errors.into_iter();
    let mut errors = Vec::new();
    let mut work = ParseMetrics::default();
    events::emit_region(context, root, None, None, &mut |event: SyntaxEvent<
        'g,
        's,
    >| {
        if let SyntaxEvent::Token(skipped) = event
            && skipped.kind == SyntaxKind::RecoveryError
        {
            let original = failures.next().expect("one diagnostic per skipped run");
            if recovery.retry() {
                let mut attempt = storage.start(skipped.text, skipped.span.start, &editing);
                if let Some((node, end)) = super::match_prefix(&mut attempt, item)
                    && end == skipped.text.len()
                {
                    let (repair, diagnostics) =
                        render(&mut attempt, Some(node), None, Some(&mut recovery));
                    if !diagnostics.is_empty() {
                        work.include_work(attempt.finish_metrics());
                        builder.append_repair(base, repair);
                        errors.extend(diagnostics);
                        return;
                    }
                }
                work.include_work(attempt.finish_metrics());
            }
            errors.push(original);
        }
        builder.push(event);
    });
    debug_assert!(failures.next().is_none());
    context.metrics.include_work(work);
    builder.finish(context, errors, recovery)
}

impl ParseMetrics {
    // Memo storage belongs to the parser that performed the work.
    fn include_work(&mut self, other: Self) {
        self.rule_attempts += other.rule_attempts;
        self.memo_hits += other.memo_hits;
        self.memo_misses += other.memo_misses;
        self.memo_probes += other.memo_probes;
        self.nodes_recorded += other.nodes_recorded;
    }
}

struct Builder<'g> {
    entries: Vec<Entry>,
    table: Table<'g>,
    open: usize,
}

impl<'g, 's> events::Sink<'g, 's> for Builder<'g> {
    fn event(&mut self, event: SyntaxEvent<'g, 's>) {
        self.push(event);
    }

    #[inline]
    fn matched(
        &mut self,
        decision: super::Decision<'g>,
        width: usize,
        binding: Option<&'g str>,
    ) -> bool {
        let Some(code) = self.table.matched(decision, binding) else {
            return false;
        };
        self.record(code, width, matches!(decision, super::Decision::Rule(..)));
        true
    }
}

impl<'g> Builder<'g> {
    fn new(context: &mut ParseContext<'_, '_, 'g, '_>, root: Option<super::NodeId>) -> Self {
        // A short record can have both a named node and a leaf per byte.
        // Allow for that density, but cap the extra reservation at 1 KiB.
        // Recorded matches include speculative nodes, so only the winning
        // prefix counts toward the byte limit. The region adds one entry.
        let capacity = root.map_or(2, |id| {
            let bytes = context.node_end(id);
            let limit = bytes + bytes.min(1024 / size_of::<Entry>());
            1 + context.arena.nodes.len().min(limit)
        });
        let mut entries = context
            .edit
            .as_mut()
            .map_or_else(Vec::new, |edit| edit.take_entries());
        entries.reserve_exact(capacity);
        Self {
            entries,
            table: Table::new(context.root_lookup.symbols()),
            open: usize::MAX,
        }
    }

    fn push(&mut self, event: SyntaxEvent<'g, '_>) {
        match event {
            SyntaxEvent::Start(element) | SyntaxEvent::Token(element) => {
                let code = self.table.encode(Detail {
                    kind: element.kind,
                    origin: element.origin,
                    alternative_name: element.alternative_name,
                    binding_name: element.binding_name,
                });
                self.record(
                    code,
                    element.text.len(),
                    matches!(event, SyntaxEvent::Start(_)),
                );
            }
            SyntaxEvent::Finish => {
                let len = self.entries.len() - self.open;
                self.open = core::mem::replace(&mut self.entries[self.open].subtree_len, len);
            }
        }
    }

    #[inline]
    fn record(&mut self, code: Code, width: usize, branch: bool) {
        let subtree_len = if branch {
            core::mem::replace(&mut self.open, self.entries.len())
        } else {
            1
        };
        // The hint is usually close. Grow geometrically without
        // doubling the retained buffer for a few extra trivia leaves.
        if self.entries.len() == self.entries.capacity() {
            self.entries.reserve_exact(1 + self.entries.len() / 4);
        }
        self.entries.push(Entry {
            code,
            width,
            subtree_len,
        });
    }

    fn append_repair(&mut self, base: &Grammar<'g>, repair: Self) {
        // Drop only the region wrapper. Its outer trivia belongs to the
        // enclosing repetition and keeps sibling offsets exact.
        self.entries
            .extend(repair.entries.into_iter().skip(1).map(|mut entry| {
                let mut detail = repair.table.decode(entry.code);
                detail.origin = detail
                    .origin
                    .filter(|id| base.declaration(id.declaration).is_some());
                entry.code = self.table.repair(detail);
                entry
            }));
    }

    fn finish<'s>(
        self,
        context: &ParseContext<'_, '_, 'g, 's>,
        errors: Vec<ParseError<'g>>,
        recovery: RecoveryReport<'g>,
    ) -> Parse<'g, 's> {
        debug_assert_eq!(self.open, usize::MAX);
        Parse {
            entries: self.entries,
            table: self.table,
            source: context.source,
            offset: context.source_offset,
            errors,
            metrics: context.finish_metrics(),
            recovery,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Grammar;

    #[test]
    fn dense_records_fit_without_reserving_for_a_speculative_suffix() {
        let grammar = Grammar::compile(
            "rule root raw = item+ `!` | [x]
             rule item raw = [x]",
        )
        .unwrap();
        let mut parser = grammar.parser();
        let dense = parser.parse("root", "xxxxxxxxxxxx!", 0).unwrap();
        assert_eq!(dense.entries.len(), 27);
        assert_eq!(dense.entries.capacity(), dense.entries.len());

        let input = "x".repeat(4096);
        let short = parser.inspect("root", &input, 0);
        assert_eq!(short.matched().unwrap().text(), "x");
        assert!(short.entries.capacity() < 10);
    }

    #[test]
    fn indexed_matches_and_events_agree_on_inherited_terminals() {
        use crate::parse_grammar_source;
        let grammar = Grammar::compose(
            parse_grammar_source(
                "grammar base
                 rule item raw = [λ] body:until(`!`) `!` #delimited
                 end",
            ),
            [parse_grammar_source(
                "grammar derived extends base
                 rule root = `(` value:item `)`
                 end",
            )],
        )
        .unwrap();
        let mut parser = grammar.parser();
        let input = " (λπ! ) ";
        let tree = parser.parse("root", input, 19).unwrap();
        let mut events = Vec::new();
        parser
            .visit("root", input, 19, |event| {
                if let SyntaxEvent::Start(e) | SyntaxEvent::Token(e) = event {
                    events.push(e);
                }
            })
            .unwrap();
        assert!(tree.root().walk().map(SyntaxNode::element).eq(events));
        let item = tree.root().find_rule("item").unwrap();
        assert_eq!(item.element().binding_name, Some("value"));
        assert_eq!(item.element().alternative_name, Some("delimited"));
        let body = item.child_by_binding("body").unwrap().element();
        assert_eq!(body.text, "π");
        assert_eq!(body.kind, SyntaxKind::OpaqueRegion { delimiter: "!" });
    }

    #[test]
    fn walking_a_subtree_stops_before_its_siblings() {
        let grammar = Grammar::compile(
            "rule root = part part
             rule part = [λπ] empty
             rule empty = [!]?",
        )
        .unwrap();
        let mut parser = grammar.parser();
        let first = parser.parse("root", "λπ", 30).unwrap();
        let second = parser.parse("root", "λλ", 30).unwrap();
        let cursor = first.root().walk().find(|n| n.is_rule("part")).unwrap();
        assert_eq!(cursor, second.root().find_rule("part").unwrap());
        assert_eq!(cursor, first.matched().unwrap().children().next().unwrap());
        assert_eq!(cursor.span(), Span::new(30, 32));
        assert_eq!(cursor.walk().count(), cursor.subtree_len());
        assert_eq!(cursor.children().count(), 2);
        assert_eq!(cursor.leaves().map(|n| n.text()).collect::<String>(), "λ");
        assert_eq!(cursor.walk().last().unwrap().span(), Span::new(32, 32));
    }

    #[test]
    fn windows_and_carets_match_exhaustive_search_at_every_byte() {
        let grammar = Grammar::compile(
            "rule root = part*
rule part = [λ] maybe
rule maybe = [!]?",
        )
        .unwrap();
        let tree = grammar.parser().parse("root", "λλ!λ", 30).unwrap();
        for root in [tree.root(), tree.root().find_rule("part").unwrap()] {
            for start in 29..=38 {
                for end in 29..=38 {
                    let span = Span::new(start, end);
                    let expected = root.walk().filter(|n| {
                        let s = n.span();
                        s.start.max(start) < s.end.min(end)
                    });
                    assert!(root.walk_in(span).eq(expected));
                }
                let caret = Span::new(start, start);
                let expected = root
                    .walk()
                    .filter(|n| n.span().contains_span(caret))
                    .min_by_key(|n| (n.text().len(), n.subtree_len()));
                assert_eq!(root.smallest_covering_span(caret), expected);
            }
        }
    }

    #[test]
    fn snapshot_equality_uses_spelling_and_origin_across_grammars() {
        fn snapshot(grammar: &str) -> SyntaxTree<'_> {
            let grammar = Grammar::compile(grammar).unwrap();
            let input = String::from("abc");
            grammar
                .parser()
                .parse("root", &input, 27)
                .unwrap()
                .into_tree()
        }

        let original = snapshot(
            "rule root = item:word #ok
             rule word token = [a-z]+",
        );
        let root = original.root().find_rule("root").unwrap();
        assert_eq!(root.element().alternative_name, Some("ok"));
        let word = root.find_rule("word").unwrap().element();
        assert_eq!(word.binding_name, Some("item"));
        assert_eq!(word.origin.unwrap().declaration.index(), 1);
        assert_eq!(word.span, Span::new(27, 30));

        // An extra declaration shifts spelling IDs but leaves these origins intact.
        assert_eq!(
            original,
            snapshot(
                "rule root = item:word #ok
                 rule word token = [a-z]+
                 rule unused = `!`"
            )
        );
        // Equal local IDs can refer to different labels in independent grammars.
        assert_ne!(
            original,
            snapshot(
                "rule root = item:word #other
                 rule word token = [a-z]+"
            )
        );
        assert_ne!(
            original,
            snapshot(
                "rule word token = [a-z]+
                 rule root = item:word #ok"
            )
        );
    }

    #[test]
    fn snapshot_keeps_the_index_after_the_input_is_dropped() {
        let g = Grammar::compile("rule root = [λ]").unwrap();
        let snapshot = {
            let input = String::from(" λ ?");
            let tree = g.parser().inspect("root", &input, 12);
            let entries = tree.entries.as_ptr();
            let snapshot = tree.into_tree();
            assert_eq!(snapshot.syntax.entries.as_ptr(), entries);
            snapshot
        };
        let root = snapshot.root();
        assert_eq!(root.text(), " λ ?");
        assert_eq!(root.find_rule("root").unwrap().span(), Span::new(13, 15));
        assert_eq!(root.path_to_offset(16).last().unwrap().text(), "?");
    }

    #[test]
    fn relocation_preserves_trivia_empty_siblings_and_damaged_regions() {
        let g = Grammar::compile(
            "rule trivia raw = [ ]+ #space | [#] [a-z]+ #comment
             rule pair = left:word empty right:word #both => emit()
             rule word raw token = [λa]+
             rule empty = [!]?",
        )
        .unwrap();
        let mut parser = g.parser();
        for text in [" λ #note a ", " λ a ?", " λ", "", " #only "] {
            let tree = parser.inspect("pair", text, 13);
            assert_eq!(tree.errors.is_empty(), text == " λ #note a ", "{text:?}");
            let moved = parser.inspect("pair", text, 71);
            parser.release_storage();
            let cursor = tree.root_at(71).unwrap();
            assert_eq!(tree.metrics, moved.metrics);
            assert!(
                cursor
                    .walk()
                    .map(|n| n.element())
                    .eq(moved.root().walk().map(|n| n.element()))
            );
            assert_eq!(
                cursor
                    .leaves()
                    .map(|n| n.text())
                    .collect::<alloc::string::String>(),
                text
            );
            assert!(cursor.path_to_offset(71 + text.len()).next().is_none());
            for leaf in cursor.leaves().filter(|c| !c.text().is_empty()) {
                assert_eq!(
                    cursor
                        .path_to_offset(leaf.span().start)
                        .last()
                        .unwrap()
                        .element(),
                    leaf.element()
                );
            }
            for n in cursor.walk() {
                assert_eq!(cursor.text_at(n.span()), Some(n.text()));
            }
            assert_eq!(cursor.text_at(Span::new(70, 71)), None);
            if text.starts_with(" λ") {
                assert_eq!(cursor.text_at(Span::new(72, 73)), None);
            }
            assert_eq!(tree.root().element().span.start, 13);
            assert_eq!(tree.root_at(usize::MAX).is_some(), text.is_empty());
        }
    }
}

#[cfg(test)]
mod origins {
    use crate::{Grammar, Span, SyntaxKind, parse_grammar_source};
    use alloc::string::String;
    use alloc::vec::Vec;

    #[test]
    fn edited_tokens_retain_unlabeled_origins_after_backtracking_and_relocation() {
        let g = Grammar::compose(
            parse_grammar_source(
                "grammar base
                rule root = field:item
                rule item token = `x` #remove | `y` | `z`
                end",
            ),
            [
                parse_grammar_source(
                    "grammar middle extends base
                rule item += `yy` | `a`
                end",
                ),
                parse_grammar_source(
                    "grammar leaf extends middle
                rule item -= remove
                end",
                ),
            ],
        )
        .unwrap();
        let ids = g
            .alternative_ids(g.rule_id("item").unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            ids.iter().map(|id| id.index).collect::<Vec<_>>(),
            [0, 1, 1, 2]
        );
        assert_ne!(ids[1].declaration, ids[2].declaration);
        for (text, expected) in ["yy", "a", "y", "z"].into_iter().zip(ids) {
            let source = alloc::format!(" {text} ?");
            let tree = g.parser().inspect("root", &source, 12);
            assert!(!tree.errors.is_empty());
            let mut children = tree.root_at(90).unwrap().children();
            assert_eq!(children.next().unwrap().element().origin, None);
            let token = children
                .next()
                .unwrap()
                .children()
                .next()
                .unwrap()
                .element();
            assert_eq!(token.origin, Some(expected));
            assert_eq!(token.binding_name, Some("field"));
            assert_eq!(token.span.start, 91);
            let error = children.last().unwrap().element();
            assert_eq!(error.kind, SyntaxKind::RecoveryError);
            assert_eq!(error.origin, None);
        }
    }

    #[test]
    fn repetition_preserves_trivia_unicode_and_required_eof_errors() {
        let g = Grammar::compile(
            "rule file = item+
             rule item = [0-9]",
        )
        .unwrap();
        let mut parser = g.parser();
        for (text, failures) in [("  1 λ 2 ? ", 2), ("  ", 1), ("", 1), (" 1 2 ", 0)] {
            let tree = parser.parse_repetition("file", text, 11);
            assert_eq!(tree.errors.len(), failures);
            assert_eq!(
                tree.root().find_rule("file").unwrap().span(),
                crate::Span::new(11, 11 + text.len())
            );
            assert_eq!(
                tree.root()
                    .leaves()
                    .map(|n| n.text())
                    .collect::<alloc::string::String>(),
                text
            );
        }
        assert_eq!(
            parser.parse_repetition("item", "1 ?", 5),
            parser.inspect("item", "1 ?", 5)
        );
    }

    #[test]
    fn empty_fallback_preserves_binding_and_never_masks_the_next_token() {
        let g = Grammar::compile(
            "rule pair = `(` [x] close:(right | missing) `;`
             rule right = `)`
             rule missing @recover=right = &`;`",
        )
        .unwrap();
        let mut parser = g.parser();
        let input = "(x;";
        let tree = parser.parse_recovering("pair", input, 13);
        assert_eq!(tree.errors.len(), 1);
        assert_eq!(tree.errors[0].span, crate::Span::new(15, 15));
        for offset in [13, 77] {
            let region = tree.root_at(offset).unwrap();
            let hole = region
                .find_rule("pair")
                .unwrap()
                .child_by_binding("close")
                .unwrap();
            assert_eq!(hole.element().kind, SyntaxKind::Missing { rule: "right" });
            assert!(hole.is_recovered());
            assert!(hole.contains_recovery());
            assert!(!region.is_recovered());
            assert!(region.contains_recovery());
            assert!(hole.element().origin.is_some());
            assert_eq!(hole.span(), crate::Span::new(offset + 2, offset + 2));
            assert!(hole.action(&g).is_none());
            assert_eq!(
                region.path_to_offset(offset + 2).last().unwrap().text(),
                ";"
            );
            assert_eq!(
                region
                    .leaves()
                    .map(|n| n.text())
                    .collect::<alloc::string::String>(),
                input
            );
        }
        assert!(
            parser
                .parse_recovering("pair", "(x);", 13)
                .errors
                .is_empty()
        );
    }

    #[test]
    fn recovery_retains_the_winning_declaration_across_edits_and_applications() {
        for shape in ["inline", "collapse"] {
            let source = alloc::format!(
                "grammar base
                 rule root = good | fallback | damaged<`!`>
                 rule good = [0-9]
                 rule fallback {shape} @recover=good = `?`
                 rule damaged<t> @recover=good = t"
            );
            let mut grammar = Grammar::compile(&source).unwrap();
            grammar
                .push_layer(parse_grammar_source(
                    "grammar editing extends base
                 rule fallback += `x`",
                ))
                .unwrap();
            let mut parser = grammar.parser();
            for input in ["?", "!"] {
                let parsed = parser.parse_recovering("root", input, 17);
                assert_eq!(parsed.errors, [grammar.diagnose("good", input, 0, 17)]);
                let leaf = parsed.root().leaves().next().unwrap().element();
                assert_eq!(leaf.kind, SyntaxKind::RecoveryError);
                let owner = grammar
                    .declaration(leaf.origin.unwrap().declaration)
                    .unwrap();
                assert_eq!(owner.annotation_value("recover"), Some("good"));
            }
            let added = parser.parse_recovering("root", "x", 0);
            assert!(added.errors.is_empty());
            assert!(added.root().find_rule("fallback").is_none());
        }
    }

    #[test]
    fn a_complete_repair_can_be_the_item_itself() {
        let grammar = Grammar::compile(
            "grammar base
             rule file = item+
             rule item = digit `;`
             rule digit = [0-9]",
        )
        .unwrap();
        for (source, expected) in [("?; 2;", "?;"), ("?;! 2;", "?;! ")] {
            let tree = grammar
                .parser()
                .parse_repetition_with("file", source, 100, || {
                    parse_grammar_source(
                        "grammar editing extends base
                     rule item @recover=digit := `?;`",
                    )
                });
            assert_eq!(tree.errors.len(), 1);
            let skipped = tree
                .root()
                .leaves()
                .find(|n| n.element().kind == SyntaxKind::RecoveryError)
                .unwrap();
            assert_eq!(skipped.text(), expected);
            assert_eq!(skipped.span(), Span::new(100, 100 + expected.len()));
            assert_eq!(skipped.element().origin, None);
            assert_eq!(
                tree.root().leaves().map(|n| n.text()).collect::<String>(),
                source
            );
        }
    }

    #[test]
    fn editing_layer_only_replaces_complete_repairs_in_skipped_runs() {
        let g = Grammar::compile(
            "grammar base
             rule file = item*
             rule item = `(` digit `)` => make()
             rule digit = [0-9]",
        )
        .unwrap();
        let mut parser = g.parser();
        let valid = parser.parse_repetition_with("file", "(1)", 0, || panic!("valid input"));
        assert!(valid.errors.is_empty());

        let input = "(?)  (1) (?) ! (2) (x) (3) (?)";
        let tree = parser.parse_repetition_with("file", input, 7, || {
            parse_grammar_source(
                "grammar editing extends base
             rule digit := [0-9] | damaged | `x`
             rule damaged @recover=digit = `?`
             end",
            )
        });
        assert_eq!(tree.errors.len(), 4);
        let root = tree.root();
        assert_eq!(
            root.leaves()
                .map(|n| n.text())
                .collect::<alloc::string::String>(),
            input
        );
        let damaged = root
            .walk()
            .filter(|n| n.element().kind == SyntaxKind::RecoveryError)
            .map(|n| n.text())
            .collect::<Vec<_>>();
        assert_eq!(damaged, ["?", "(?) ! ", "(x) ", "?"]);
        let items = root
            .walk()
            .filter(|n| n.is_rule("item"))
            .collect::<Vec<_>>();
        assert_eq!(items.len(), 5);
        assert!(items[0].contains_recovery());
        assert!(items[0].walk().all(|node| node.from_editing_layer()));
        assert!(items[0].leaves().next().is_some_and(|n| !n.is_recovered()));
        assert!(!items[1].from_editing_layer());
        assert!(!items[1].contains_recovery());
        assert!(items.iter().all(|n| n.action(&g).is_some()));
        assert_eq!(items[0].find_rule("digit").unwrap().element().origin, None);
        assert!(
            items[1]
                .find_rule("digit")
                .unwrap()
                .element()
                .origin
                .is_some()
        );
        for n in root.walk() {
            assert_eq!(root.text_at(n.span()), Some(n.text()));
        }
    }

    #[test]
    fn recovery_uses_the_winning_declaration_and_keeps_original_diagnostics() {
        let g = Grammar::compose(
            parse_grammar_source(
                "grammar base
                rule item = [0-9]
                rule fallback @recover=item = `x`
                end",
            ),
            [parse_grammar_source(
                "grammar editing extends base
                rule fallback += `y`
                rule list = (item | fallback)*
                end",
            )],
        )
        .unwrap();
        let mut parser = g.parser();
        let source = "x y 3 x ?";
        let plain = parser.inspect("list", source, 10);
        let tree = parser.parse_recovering("list", source, 10);
        assert_eq!(plain.errors.len(), 1);
        assert_eq!(tree.errors.last(), plain.errors.first());
        assert_eq!(
            tree.errors.iter().map(|e| e.span.start).collect::<Vec<_>>(),
            [10, 16, 18]
        );
        let root = tree.root_at(100).unwrap();
        let list = root.children().next().unwrap();
        let nodes = list
            .children()
            .filter(|c| !matches!(c.element().kind, SyntaxKind::Trivia { .. }))
            .map(|c| c.element())
            .collect::<Vec<_>>();
        assert_eq!(nodes[0].kind, SyntaxKind::RecoveryError);
        assert_eq!(nodes[0].origin, nodes[3].origin);
        assert_eq!(nodes[0].span.start, 100);
        assert_eq!(nodes[1].kind.name(), Some("fallback"));
        assert_ne!(nodes[0].origin, nodes[1].origin);
        assert_eq!(nodes[2].kind.name(), Some("item"));
        assert_eq!(root.children().last().unwrap().element().origin, None);
        assert!(parser.parse_recovering("list", "3", 0).errors.is_empty());
    }

    #[test]
    fn cursor_actions_follow_the_author_and_captures_follow_edges() {
        let g = Grammar::compose(
            parse_grammar_source(
                "grammar base
                rule name token = [a-z]
                rule pair = left:name right:name => old(first: left, second: right)
                end",
            ),
            [parse_grammar_source(
                "grammar child extends base
                rule pair += other:name `!` => new(value: other)
                end",
            )],
        )
        .unwrap();
        let mut p = g.parser();
        for (text, expected, argument, value) in [
            ("a b", "old", "first", "a"),
            ("a b", "old", "second", "b"),
            ("x!", "new", "value", "x"),
        ] {
            let tree = p.parse("pair", text, 0).unwrap();
            let node = tree.root().find_rule("pair").unwrap();
            let action = node.action(&g).unwrap();
            assert_eq!(action.name, expected);
            assert!(
                node.captures(action, argument)
                    .unwrap()
                    .map(|c| c.text())
                    .eq([value])
            );
            assert!(node.captures(action, "missing").is_none());
        }
    }

    #[test]
    fn each_left_recursive_growth_step_retains_its_own_branch() {
        let g = Grammar::compile(
            "rule expr = expr `+` digit | expr `-` digit | digit
             rule digit token = [0-9]",
        )
        .unwrap();
        let tree = g.parser().inspect("expr", "1+2-3", 0);
        assert!(tree.errors.is_empty());
        let mut node = tree.root();
        for index in [1, 0, 2] {
            node = node.children().next().unwrap();
            assert_eq!(node.element().origin.unwrap().index, index);
        }
    }
}
