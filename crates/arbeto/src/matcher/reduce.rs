//! Reduce rules into caller-owned output and rewind it on backtracking.
//! One recent result per declaration can save repeated work. A match
//! with output must run again to reproduce the caller's values.

use alloc::vec::Vec;
use core::{convert::Infallible, fmt, ops::ControlFlow};

use super::{
    ExpressionMatch, Hit, MatchArena, MemoKey, Output, ParseContext, ParseFailure, RuleFrame,
    RuleResult, RuleUse, interpret_rule,
};
use crate::{AlternativeId, Span, TriviaMode, grammar::ResolvedRule};

/// A completed rule or application, before its caller commits to this path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Reduction<'g, 's> {
    /// Name of the called rule.
    pub rule: &'g str,
    /// File byte range of the match, excluding skipped leading trivia.
    pub span: Span,
    /// Exact source slice covered by the match.
    pub text: &'s str,
    /// Authored branch, including its original declaration in a composed grammar.
    pub origin: AlternativeId,
    /// Winning label, if any.
    pub alternative_name: Option<&'g str>,
}

/// Transactional output for [`Parser::reduce`](crate::Parser::reduce).
///
/// Calls arrive in postorder. Inline and collapsed rules still reduce.
/// Tokens are opaque. Anonymous terminals, bindings and trivia have no
/// callbacks. A callback can run on a speculative path, even in lookahead.
/// Only publish irreversible effects after the whole call succeeds.
///
/// Callbacks must be deterministic for a given match and output state.
/// The matcher may skip repeat visits that left the output unchanged.
/// For an append-only buffer, use its length as the mark and truncate on
/// rollback. When reducing children into a parent, preserve enough state
/// to restore every earlier mark. A panic in the reducer is outside the
/// rollback contract.
///
/// ```
/// use arbeto::{Grammar, Reducer, Reduction};
/// use core::convert::Infallible;
///
/// // Store each node after its descendants. Its entire subtree then
/// // occupies a contiguous slice ending at the node itself.
/// #[derive(Default)]
/// struct Index<'g>(Vec<(&'g str, usize)>);
///
/// impl<'g, 's> Reducer<'g, 's> for Index<'g> {
///     type Error = Infallible;
///
///     fn mark(&self) -> usize { self.0.len() }
///     fn rollback(&mut self, mark: usize) { self.0.truncate(mark); }
///
///     fn finish(&mut self, m: Reduction<'g, 's>, from: usize) -> Result<(), Infallible> {
///         let size = self.0.len() - from + 1;
///         self.0.push((m.rule, size));
///         Ok(())
///     }
/// }
///
/// let grammar = Grammar::compile(r"
///     rule sum = sum `+` number | number
///     rule number token = [0-9]+
/// ").unwrap();
/// let mut parser = grammar.parser();
/// let mut index = Index::default();
/// parser.reduce("sum", "3 + 42", 0, &mut index).unwrap();
/// assert!(parser.reduce("sum", "7 +", 10, &mut index).is_err());
/// assert_eq!(index.0, [("number", 1), ("sum", 2), ("number", 1), ("sum", 4)]);
/// ```
pub trait Reducer<'g, 's> {
    /// A caller-defined reason to stop parsing, such as an output limit.
    type Error;

    /// May a generated parser replay only the callbacks that appended output?
    ///
    /// Opt in only for an infallible, append-only reducer with a length as
    /// its mark. Each callback must append zero or one value, determined
    /// solely by the match and its children. It must never depend on earlier
    /// siblings, skip output based on a budget or cancel a speculative path.
    /// The default preserves every callback. [`CollectInto`] and `()` opt in.
    fn supports_replay(&self) -> bool {
        false
    }

    /// Identify the current output state. Every change must produce a new
    /// mark, distinct from all marks that are still live. Marks can be
    /// reused after rollback.
    fn mark(&self) -> usize;

    /// Restore this earlier state. Restoring the current mark is valid.
    fn rollback(&mut self, mark: usize);

    /// Reduce a successful match. `from` is the mark before its children.
    /// An error cancels the whole region even inside a speculative choice.
    fn finish(&mut self, matched: Reduction<'g, 's>, from: usize) -> Result<(), Self::Error>;
}

impl<'g, 's> Reducer<'g, 's> for () {
    type Error = Infallible;
    fn supports_replay(&self) -> bool {
        true
    }
    fn mark(&self) -> usize {
        0
    }
    fn rollback(&mut self, _: usize) {}
    fn finish(&mut self, _: Reduction<'g, 's>, _: usize) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// A [`Reducer`] that appends selected values in postorder.
/// If a choice fails, only the values added by that choice are removed.
/// See [`Parser::reduce`](crate::Parser::reduce) for the matching contract.
pub struct CollectInto<'a, T, F> {
    values: &'a mut Vec<T>,
    select: F,
}

impl<'a, T, F> CollectInto<'a, T, F> {
    /// Append to `values` using a deterministic mapping. Returning `None`
    /// skips just this rule. Previously collected values are preserved.
    #[must_use]
    pub fn new<'g, 's>(values: &'a mut Vec<T>, select: F) -> Self
    where
        F: Fn(Reduction<'g, 's>) -> Option<T>,
    {
        Self { values, select }
    }
}

impl<'g, 's, T, F: Fn(Reduction<'g, 's>) -> Option<T>> Reducer<'g, 's> for CollectInto<'_, T, F> {
    type Error = Infallible;
    fn supports_replay(&self) -> bool {
        true
    }
    fn mark(&self) -> usize {
        self.values.len()
    }
    fn rollback(&mut self, mark: usize) {
        self.values.truncate(mark);
    }
    fn finish(&mut self, m: Reduction<'g, 's>, _: usize) -> Result<(), Infallible> {
        if let Some(value) = (self.select)(m) {
            self.values.push(value);
        }
        Ok(())
    }
}

/// Failure of [`Parser::reduce`](crate::Parser::reduce) or a generated parser.
///
/// Check [`is_mismatch`](Self::is_mismatch) before requesting a diagnostic
/// from the interpreter. Every offset is absolute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReduceError<E> {
    /// The rule failed or left trailing input. The byte position is a
    /// recognition hint and can include an abandoned alternative.
    NoMatch {
        /// Byte position reached.
        offset: usize,
    },
    /// The operation's cancellation callback requested a stop.
    Cancelled {
        /// Absolute position of the cancellation check.
        offset: usize,
    },
    /// Recognition exhausted its work allowance.
    WorkLimit {
        /// Byte position at the start of the denied operation.
        offset: usize,
    },
    /// A marked group exceeded the caller's nesting limit.
    NestingLimit {
        /// Absolute byte offset of the offending opening delimiter.
        offset: usize,
    },
    /// An unsupported cycle revisited a rule without consuming input.
    /// Direct left-recursive choices use seed growth and are supported.
    Cycle {
        /// Byte position of the repeated call.
        offset: usize,
    },
    /// The absolute end of the input cannot be represented.
    OffsetOverflow,
    /// The consumer requested cancellation.
    Output {
        /// Match that caused cancellation.
        span: Span,
        /// Original consumer error.
        error: E,
    },
}

impl<E> ReduceError<E> {
    /// Whether recognition finished with [`NoMatch`](Self::NoMatch).
    ///
    /// Only this case is a candidate for [`Parser::explain`](crate::Parser::explain).
    /// To charge diagnostic replay to the same operation, use
    /// [`Parser::explain_with_budget`](crate::Parser::explain_with_budget).
    #[must_use]
    pub const fn is_mismatch(&self) -> bool {
        matches!(self, Self::NoMatch { .. })
    }

    /// Absolute byte position of the failure, or the start of a cancelled
    /// reduction. Returns `None` for [`OffsetOverflow`](Self::OffsetOverflow).
    ///
    /// For [`NoMatch`](Self::NoMatch) this is a hint. An abandoned alternative
    /// may have reached a different position than the syntax error.
    #[must_use]
    pub const fn offset(&self) -> Option<usize> {
        match self {
            Self::NoMatch { offset }
            | Self::Cancelled { offset }
            | Self::WorkLimit { offset }
            | Self::NestingLimit { offset }
            | Self::Cycle { offset } => Some(*offset),
            Self::Output { span, .. } => Some(span.start),
            Self::OffsetOverflow => None,
        }
    }
}

impl<E: fmt::Display> fmt::Display for ReduceError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoMatch { offset } => write!(f, "no complete match at byte {offset}"),
            Self::Cancelled { offset } => write!(f, "parsing cancelled at byte {offset}"),
            Self::WorkLimit { offset } => write!(f, "work limit reached at byte {offset}"),
            Self::NestingLimit { offset } => write!(f, "nesting limit reached at byte {offset}"),
            Self::Cycle { offset } => write!(f, "recursive cycle at byte {offset}"),
            Self::OffsetOverflow => f.write_str("source offset overflow"),
            Self::Output { span, error } => {
                write!(f, "reduction at byte {} failed: {error}", span.start)
            }
        }
    }
}

impl<E: core::error::Error + 'static> core::error::Error for ReduceError<E> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        if let Self::Output { error, .. } = self {
            Some(error)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy)]
struct Recent {
    revision: usize,
    position: usize,
    in_trivia: bool,
    opaque: bool,
    end: Option<usize>,
}

pub(super) struct Buffers {
    active: Vec<(usize, MemoKey)>,
    recent: Vec<Option<Recent>>,
}

impl Buffers {
    #[cfg(test)]
    pub(super) fn capacities(&self) -> (usize, usize) {
        (self.active.capacity(), self.recent.capacity())
    }

    pub(super) const fn new() -> Self {
        Self {
            active: Vec::new(),
            recent: Vec::new(),
        }
    }
}

pub(super) struct Direct<'a, 's, R, E> {
    buffers: &'a mut Buffers,
    source: &'s str,
    offset: usize,
    reducer: &'a mut R,
    pub(super) budget: Option<&'a super::WorkBudget<'a>>,
    remaining: usize,
    revision: usize,
    farthest: usize,
    error: Option<ReduceError<E>>,
}

impl<'a, 's, R, E> Direct<'a, 's, R, E> {
    // A reducer can use earlier output when deciding what to emit or
    // whether to cancel. Reusing a mark after rollback does not imply
    // that the preceding values are identical on the next branch.
    fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        if self.revision == 0 {
            self.buffers.recent.clear();
        }
    }

    pub(super) fn new(
        buffers: &'a mut Buffers,
        source: &'s str,
        offset: usize,
        remaining: usize,
        reducer: &'a mut R,
    ) -> Result<Self, ReduceError<E>> {
        offset
            .checked_add(source.len())
            .ok_or(ReduceError::OffsetOverflow)?;
        buffers.active.clear();
        buffers.recent.clear();
        Ok(Self {
            buffers,
            source,
            offset,
            reducer,
            budget: None,
            remaining,
            revision: 0,
            farthest: 0,
            error: None,
        })
    }
}

pub(super) fn run<'g, 's, R: Reducer<'g, 's>>(
    ctx: &mut ParseContext<'_, '_, 'g, 's, Direct<'_, 's, R, R::Error>>,
    root: &'g str,
) -> Result<usize, ReduceError<R::Error>> {
    let start = ctx.mark();
    let budget = ctx.output.remaining;
    let grammar = ctx.root_lookup;
    ctx.collect_expected = false;
    let matched =
        interpret_rule(ctx, grammar, root, 0, RuleUse::Root).map(|hit| hit.end(ctx.arena));
    let at = match matched {
        Ok(end) if !ctx.stopped() => {
            let raw = grammar
                .rule(root)
                .is_some_and(|r| r.trivia == TriviaMode::Raw);
            let trailing = if raw { end } else { ctx.skip_trivia(end) };
            if trailing == ctx.source.len() && !ctx.stopped() {
                return Ok(budget - ctx.output.remaining);
            }
            trailing
        }
        Err(error) => ctx.output.farthest.max(error.position()),
        Ok(end) => end,
    };
    ctx.rewind(start);
    if let Some(work) = ctx.budget {
        work.check()?;
    }
    Err(ctx.output.error.take().unwrap_or(ReduceError::NoMatch {
        offset: ctx.source_offset + at,
    }))
}

impl<'g, 's, R: Reducer<'g, 's>> Output<'g, 's> for Direct<'_, 's, R, R::Error> {
    const TREE: bool = false;

    fn mark(&self, _: &MatchArena<'g>) -> usize {
        self.reducer.mark()
    }
    fn rewind(&mut self, _: &mut MatchArena<'g>, mark: usize) {
        if self.reducer.mark() != mark {
            self.changed();
            self.reducer.rollback(mark);
        }
    }
    fn stopped(&self) -> bool {
        self.error.is_some()
    }
    fn scan_limit(&self) -> usize {
        self.remaining
    }
    fn charge(&mut self, position: usize, amount: usize) -> bool {
        if self.stopped() {
            return false;
        }
        if let Some(left) = self.remaining.checked_sub(amount) {
            self.remaining = left;
            true
        } else {
            self.error = Some(ReduceError::WorkLimit {
                offset: self.offset + position,
            });
            false
        }
    }
    fn reject(&mut self, position: usize) {
        self.farthest = self.farthest.max(position);
    }

    fn enter<'p>(
        ctx: &mut ParseContext<'_, 'p, 'g, 's, Self>,
        target: ResolvedRule<'p, 'g>,
        prediction: Option<usize>,
        position: usize,
        usage: RuleUse,
    ) -> Result<ControlFlow<Hit, RuleFrame<'p, 'g>>, ParseFailure<'g>> {
        if ctx.stopped() || !target.rule.params.is_empty() {
            return Err(ParseFailure::rejected(position));
        }
        let key = MemoKey {
            id: target.id,
            in_trivia: ctx.in_trivia(),
        };
        let buffers = &mut ctx.output.buffers;
        if let Some(Some(prev)) = buffers.recent.get(key.id.0)
            && prev.position == position
            && prev.revision == ctx.output.revision
            && prev.in_trivia == key.in_trivia
            && prev.opaque == ctx.arena.in_token
        {
            return prev
                .end
                .map(|end| ControlFlow::Break(Hit::End(end)))
                .ok_or_else(|| ParseFailure::rejected(position));
        }
        let active = &mut buffers.active;
        // Positions on the active path are nondecreasing. Only the final
        // run can contain a call at this position.
        if active
            .iter()
            .rev()
            .take_while(|(pos, _)| *pos == position)
            .any(|(_, k)| *k == key)
        {
            // Results under an indirect cycle depend on the active path.
            // Do not silently accept a different derivation after eviction.
            ctx.output.error = Some(ReduceError::Cycle {
                offset: ctx.source_offset + position,
            });
            return Err(ParseFailure::rejected(position));
        }
        let slot = active.len();
        active.push((position, key));
        let frame = RuleFrame::begin(ctx, target, prediction, position, usage, slot);
        Ok(ControlFlow::Continue(frame))
    }
    fn complete<'p>(
        ctx: &mut ParseContext<'_, 'p, 'g, 's, Self>,
        rule: &RuleFrame<'p, 'g>,
        result: RuleResult<'g>,
    ) -> RuleResult<'g> {
        ctx.arena.in_token = rule.outer_token;
        ctx.lookahead_depth -= usize::from(rule.target.rule.trivia == TriviaMode::Raw);
        // A retry must produce the same values. An end offset suffices
        // only if the rule left the caller's state unchanged.
        let reusable = ctx.mark() == rule.from;
        let buffers = &mut ctx.output.buffers;
        debug_assert_eq!(buffers.active.len(), rule.slot + 1);
        let (position, key) = buffers.active.pop().unwrap();
        if reusable {
            if key.id.0 >= buffers.recent.len() {
                buffers.recent.resize(key.id.0 + 1, None);
            }
            buffers.recent[key.id.0] = Some(Recent {
                revision: ctx.output.revision,
                position,
                in_trivia: key.in_trivia,
                opaque: rule.outer_token,
                end: result.as_ref().ok().map(|hit| hit.end(ctx.arena)),
            });
        }
        result
    }

    fn reduce_rule(
        &mut self,
        target: &ResolvedRule<'_, 'g>,
        from: usize,
        start: usize,
        matched: &ExpressionMatch<'g>,
    ) {
        let span = Span::new(self.offset + start, self.offset + matched.end);
        let reduction = Reduction {
            rule: target.rule.name,
            span,
            text: &self.source[start..matched.end],
            origin: target.branch(matched.branch).0,
            alternative_name: matched.alternative_name,
        };
        if self
            .budget
            .is_some_and(|budget| !budget.charge(span.start, 1))
        {
            return;
        }
        let before = self.reducer.mark();
        if let Err(error) = self.reducer.finish(reduction, from) {
            self.error = Some(ReduceError::Output { span, error });
        } else if self.reducer.mark() != before {
            self.changed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Grammar;

    #[derive(Default)]
    struct Log<'g, 's> {
        items: Vec<(Reduction<'g, 's>, usize)>,
        reject: Option<&'g str>,
    }

    impl<'g, 's> Reducer<'g, 's> for Log<'g, 's> {
        type Error = &'g str;
        fn mark(&self) -> usize {
            self.items.len()
        }
        fn rollback(&mut self, mark: usize) {
            assert!(mark <= self.items.len());
            self.items.truncate(mark);
        }
        fn finish(&mut self, m: Reduction<'g, 's>, from: usize) -> Result<(), Self::Error> {
            self.items.push((m, from));
            if self.reject == Some(m.rule) {
                Err(m.rule)
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn only_syntax_mismatches_can_request_diagnostic_replay() {
        let mismatch = ReduceError::<()>::NoMatch { offset: 13 };
        assert!(mismatch.is_mismatch());
        assert_eq!(mismatch.offset(), Some(13));
        for stop in [
            ReduceError::WorkLimit { offset: 42 },
            ReduceError::NestingLimit { offset: 42 },
            ReduceError::Cycle { offset: 42 },
            ReduceError::Output {
                span: Span::new(42, 57),
                error: (),
            },
        ] {
            assert!(!stop.is_mismatch());
            assert_eq!(stop.offset(), Some(42));
        }
        let overflow = ReduceError::<()>::OffsetOverflow;
        assert!(!overflow.is_mismatch());
        assert_eq!(overflow.offset(), None);
    }

    #[test]
    fn an_optional_token_part_cannot_swallow_budget_exhaustion() {
        let grammar = Grammar::compile(
            "
            rule root = word
            rule word raw token = [a] `long-suffix`?
        ",
        )
        .unwrap();
        let mut parser = grammar.parser();
        let text = "along-suffix";
        let work = parser.reduce("root", text, 0, &mut ()).unwrap();
        for budget in 0..work {
            parser.set_reduction_limit(Some(budget));
            let mut log = Log {
                reject: Some("word"),
                ..Log::default()
            };
            assert!(
                matches!(
                    parser.reduce("root", text, 0, &mut log),
                    Err(ReduceError::WorkLimit { .. })
                ),
                "budget {budget}"
            );
            assert!(log.items.is_empty());
        }
    }

    #[test]
    fn only_the_winning_path_survives() {
        let g = Grammar::compile(
            "rule root = pair `!` | &pair pair `?` #chosen
             rule pair inline = list<word>
             rule list<x> = x (`,` x)*
             rule word token = letter+
             rule letter raw = [a-z]",
        )
        .unwrap();
        let mut log = Log::default();
        let mut p = g.parser();
        p.reduce("root", " ab,cd?", 10, &mut log).unwrap();
        assert_eq!(
            log.items
                .iter()
                .map(|(m, from)| (m.rule, m.text, *from))
                .collect::<Vec<_>>(),
            [
                ("word", "ab", 0),
                ("word", "cd", 1),
                ("list", "ab,cd", 0),
                ("pair", "ab,cd", 0),
                ("root", "ab,cd?", 0)
            ]
        );
        assert_eq!(log.items[1].0.span, Span::new(14, 16));
        let root = log.items.last().unwrap().0;
        assert_eq!(root.alternative_name, Some("chosen"));
        assert_eq!(root.origin.index, 1);
        let saved = log.items.clone();
        for invalid in ["ab,cd", "ab,cd?x", "ab,?"] {
            assert!(matches!(
                p.reduce("root", invalid, 10, &mut log),
                Err(ReduceError::NoMatch { .. })
            ));
            assert_eq!(log.items, saved);
        }
        p.reduce("word", "xy", 0, &mut log).unwrap();
        assert_eq!(log.items.last().unwrap().1, saved.len());
    }

    #[test]
    fn a_new_branch_can_reuse_a_mark_with_different_values() {
        let g = Grammar::compile(
            "rule root = first child `!` | second child
             rule first = [a]
             rule second = [a]
             rule child = `b`",
        )
        .unwrap();
        struct Context(Vec<&'static str>);
        impl<'s> Reducer<'static, 's> for Context {
            type Error = Infallible;
            fn mark(&self) -> usize {
                self.0.len()
            }
            fn rollback(&mut self, mark: usize) {
                self.0.truncate(mark);
            }
            fn finish(&mut self, m: Reduction<'static, 's>, _: usize) -> Result<(), Infallible> {
                if m.rule != "child" || self.0.last() == Some(&"second") {
                    self.0.push(m.rule);
                }
                Ok(())
            }
        }
        let mut output = Context(Vec::new());
        g.parser().reduce("root", "ab", 0, &mut output).unwrap();
        assert_eq!(output.0, ["second", "child", "root"]);
    }

    #[test]
    fn token_internals_cannot_hide_a_later_visible_match() {
        let g = Grammar::compile(
            "rule root = opaque `!` | word
             rule opaque token = word
             rule word = [a-z]+",
        )
        .unwrap();
        let mut words = Vec::new();
        let mut output = CollectInto::new(&mut words, |m| (m.rule == "word").then_some(m.text));
        let mut p = g.parser();
        p.reduce("root", "ab", 0, &mut output).unwrap();
        p.reduce("root", "cd", 0, &mut output).unwrap();
        assert!(p.reduce("root", "ef?", 0, &mut output).is_err());
        assert_eq!(words, ["ab", "cd"]);
    }

    #[test]
    fn indirect_cycles_cancel_the_region() {
        let g = Grammar::compile(
            "rule root = prefix x
             rule prefix = [a]
             rule x = y [x] | [z]
             rule y = x [y] | [z]",
        )
        .unwrap();
        let mut log = Log::default();
        assert_eq!(
            g.parser().reduce("root", "azx", 30, &mut log),
            Err(ReduceError::Cycle { offset: 31 })
        );
        assert!(log.items.is_empty());
    }

    #[test]
    fn every_budget_stop_rolls_back_even_inside_trivia() {
        let g = Grammar::compile(
            "rule trivia raw = [\\s]+ | `/*` until(`*/`) `*/`
             rule root = (item `;`)+
             rule item = !`#` word
             rule word token = [a-z]+",
        )
        .unwrap();
        let mut p = g.parser();
        let mut log = Log::default();
        p.reduce("root", "z;", 10, &mut log).unwrap();
        let saved = log.items.clone();
        let input = "a; /* π */ bb;   ";
        let work = p.reduce("root", input, 30, &mut log).unwrap();
        log.items.clone_from(&saved);
        for budget in 0..work {
            p.set_reduction_limit(Some(budget));
            let error = p.reduce("root", input, 30, &mut log).unwrap_err();
            let ReduceError::WorkLimit { offset } = error else {
                panic!("{budget}: {error:?}")
            };
            assert!(input.is_char_boundary(offset - 30));
            assert_eq!(log.items, saved);
        }
        p.set_reduction_limit(Some(work));
        assert_eq!(p.reduce("root", input, 30, &mut log), Ok(work));
        assert_eq!(log.items.len(), saved.len() + 5);
        assert!(p.parse("root", input, 30).is_ok());
    }

    #[test]
    fn consumer_cancellation_is_not_a_failed_choice() {
        let g = Grammar::compile(
            "rule root = !bad `x` | `x`
             rule bad = `x`",
        )
        .unwrap();
        let mut log = Log {
            reject: Some("bad"),
            ..Log::default()
        };
        let mut p = g.parser();
        assert_eq!(
            p.reduce("root", "x", 7, &mut log),
            Err(ReduceError::Output {
                span: Span::new(7, 8),
                error: "bad"
            })
        );
        assert!(log.items.is_empty());
        log.reject = None;
        p.reduce("root", "x", 7, &mut log).unwrap();
        assert_eq!(log.items.len(), 1);
        assert_eq!(log.items[0].0.rule, "root");
    }

    #[test]
    fn bulk_scans_and_repeated_choices_spend_work() {
        let g = Grammar::compile(
            "rule name token = [a-z]+
             rule chunk raw = until(`!`)
             rule nested raw = `(` nested `]` | `(` nested `)` | `!`",
        )
        .unwrap();
        let mut p = g.parser();
        p.set_reduction_limit(Some(4096));
        for (rule, s) in [
            ("name", "x".repeat(5000)),
            ("chunk", "π".repeat(5000)),
            ("name", alloc::format!("//{}\nx", "λ".repeat(5000))),
        ] {
            let error = p.reduce(rule, &s, 700, &mut ()).unwrap_err();
            assert!(
                matches!(error, ReduceError::WorkLimit{offset} if s.is_char_boundary(offset-700))
            );
        }
        // Each level tries the same nested rule twice. Recognition can
        // reuse its result, but a discarded subtree has to emit again.
        let input = alloc::format!("{}!{}", "(".repeat(60), ")".repeat(60));
        p.reduce("nested", &input, 0, &mut ()).unwrap();
        let mut log = Log::default();
        assert!(matches!(
            p.reduce("nested", &input, 0, &mut log),
            Err(ReduceError::WorkLimit { .. })
        ));
        assert!(log.items.is_empty());
        p.set_reduction_limit(None);
        assert!(matches!(
            p.reduce("nested", &input, 0, &mut log),
            Err(ReduceError::WorkLimit { .. })
        ));
        assert!(log.items.is_empty());
        assert!(p.reduce("nested", "(!)", 0, &mut ()).is_ok());
        assert_eq!(
            p.reduce("name", "x", usize::MAX, &mut ()),
            Err(ReduceError::OffsetOverflow)
        );
    }

    #[test]
    fn growing_a_rule_reduces_each_prefix_and_rolls_back_failed_tails() {
        let g = Grammar::compile(
            "rule expr = expr `+` atom `!` #long | expr `+` atom #sum | atom #base
             rule atom = [0-9]",
        )
        .unwrap();
        let mut p = g.parser();
        let mut log = Log::default();
        p.reduce("expr", "1+2+3", 5, &mut log).unwrap();
        assert_eq!(
            log.items
                .iter()
                .map(|(m, from)| (m.text, m.alternative_name, *from))
                .collect::<Vec<_>>(),
            [
                ("1", None, 0),
                ("1", Some("base"), 0),
                ("2", None, 2),
                ("1+2", Some("sum"), 0),
                ("3", None, 4),
                ("1+2+3", Some("sum"), 0)
            ]
        );
        let saved = log.items.clone();
        assert!(p.reduce("expr", "1+", 0, &mut log).is_err());
        assert_eq!(log.items, saved);
    }
}
