//! Support for generated code, shared by every generated rule.
//! Kept out of the public guide because the emitter owns this interface.
use super::{matches_literal, reduction_budget, scan_window, skip_default_trivia};
use crate::class::ClassRef;
use crate::{AlternativeId, DeclarationId, ReduceError, Reducer, Reduction, RuleShape, Span};

pub(super) mod replay;
pub use replay::Reductions;
mod stack;
pub use crate::selectors::{Pattern, Step as SelectorStep, Test, branch, selectors};
pub use stack::Stack;

pub use super::syntax::generated::Tree;
pub use crate::document::generated::{RegionParser, document};
pub use alloc::boxed::Box;

/// Per-call limits for generated parsers.
///
/// By default, work is bounded by input size and nesting is unlimited.
/// Pass these limits to `parse_with_limits`, `reduce_with_limits` or
/// `reduce_prefix_with_limits`. The interpreter recognizes the same groups
/// as ordinary sequences.
///
/// ```rust
/// use arbeto::ParseLimits;
/// let limits = ParseLimits::default().with_work(50_000).with_nesting(64);
/// ```
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ParseLimits {
    work: Option<usize>,
    nesting: Option<usize>,
}

impl ParseLimits {
    /// Set the work allowance independently of nesting.
    #[must_use]
    pub const fn with_work(mut self, work: usize) -> Self {
        self.work = Some(work);
        self
    }

    /// Limit simultaneously open `nest` groups, including speculative matches
    /// and lookahead. Zero allows only flat input. An excess opener cancels
    /// the call with [`ReduceError::NestingLimit`] before entering its body.
    #[must_use]
    pub const fn with_nesting(mut self, depth: usize) -> Self {
        self.nesting = Some(depth);
        self
    }
}

pub type Origin = (usize, usize, RuleShape);

// The generated grammar is shared by the two destinations. Ordinary
// reducers never record syntax, even speculatively.
pub trait Output<'s> {
    // Reducers must receive even the rules omitted from the syntax tree.
    const SYNTAX: bool;
    const CAPTURES: bool = false;
    #[inline]
    fn work(&self) -> Option<&super::WorkBudget<'_>> {
        None
    }
    type Error;
    fn mark(&self) -> usize;
    fn rollback(&mut self, from: usize);
    fn tree(&mut self) -> Option<&mut Tree>;
    #[inline]
    fn capture(
        &mut self,
        _name: usize,
        _text: &'s str,
        _span: Span,
        _marks: core::ops::Range<usize>,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
    fn complete(
        &mut self,
        item: Reduction<'static, 's>,
        from: usize,
        shape: RuleShape,
        label: Option<usize>,
    ) -> Result<(), Self::Error>;
}

impl<'s, R: Reducer<'static, 's>> Output<'s> for R {
    const SYNTAX: bool = false;
    type Error = R::Error;
    #[inline]
    fn mark(&self) -> usize {
        Reducer::mark(self)
    }
    #[inline]
    fn rollback(&mut self, from: usize) {
        Reducer::rollback(self, from);
    }
    #[inline]
    fn tree(&mut self) -> Option<&mut Tree> {
        None
    }
    #[inline]
    fn complete(
        &mut self,
        item: Reduction<'static, 's>,
        from: usize,
        _: RuleShape,
        _: Option<usize>,
    ) -> Result<(), Self::Error> {
        self.finish(item, from)
    }
}

impl<'s> Output<'s> for Tree {
    const SYNTAX: bool = true;
    type Error = core::convert::Infallible;
    #[inline]
    fn mark(&self) -> usize {
        self.len()
    }
    #[inline]
    fn rollback(&mut self, from: usize) {
        self.rollback(from);
    }
    #[inline]
    fn tree(&mut self) -> Option<&mut Tree> {
        Some(self)
    }
    #[inline]
    fn complete(
        &mut self,
        item: Reduction<'static, 's>,
        from: usize,
        shape: RuleShape,
        label: Option<usize>,
    ) -> Result<(), Self::Error> {
        self.close(from, item, shape, label);
        Ok(())
    }
}

// Specialize the operation at the entry point. The ordinary reducer and
// tree paths keep their original state layout and per-step charge.
pub struct Metered<'a, R>(pub &'a mut R, pub &'a super::WorkBudget<'a>);

impl<'s, R: Output<'s>> Output<'s> for Metered<'_, R> {
    const SYNTAX: bool = R::SYNTAX;
    const CAPTURES: bool = R::CAPTURES;
    type Error = R::Error;

    #[inline]
    fn work(&self) -> Option<&super::WorkBudget<'_>> {
        Some(self.1)
    }
    #[inline]
    fn mark(&self) -> usize {
        self.0.mark()
    }
    #[inline]
    fn rollback(&mut self, from: usize) {
        self.0.rollback(from)
    }
    #[inline]
    fn tree(&mut self) -> Option<&mut Tree> {
        self.0.tree()
    }
    #[inline]
    fn capture(
        &mut self,
        name: usize,
        text: &'s str,
        span: Span,
        marks: core::ops::Range<usize>,
    ) -> Result<(), Self::Error> {
        self.0.capture(name, text, span, marks)
    }
    #[inline]
    fn complete(
        &mut self,
        item: Reduction<'static, 's>,
        from: usize,
        shape: RuleShape,
        label: Option<usize>,
    ) -> Result<(), Self::Error> {
        self.0.complete(item, from, shape, label)
    }
}

pub type Step<E> = Result<(), ReduceError<E>>;

pub struct State<'a, 's, R> {
    source: &'s str,
    offset: usize,
    out: &'a mut R,
    reductions: Option<&'a mut Reductions>,
    trivia: Option<&'a mut Stack>,
    nesting: Option<usize>,
    remaining: usize,
    farthest: usize,
    pos: usize,
}

#[derive(Clone, Copy)]
pub struct Mark {
    pos: usize,
    output: usize,
}

impl<'s, R: Output<'s>> State<'_, 's, R> {
    #[inline]
    pub fn run<const PREFIX: bool>(
        cursor: &mut &'s str,
        offset: usize,
        out: &mut R,
        scratch: (Option<&mut Reductions>, Option<&mut Stack>),
        limits: ParseLimits,
        skip: impl Fn(&mut State<'_, 's, R>) -> Step<R::Error>,
        root: impl FnOnce(&mut State<'_, 's, R>) -> Step<R::Error>,
    ) -> Result<usize, ReduceError<R::Error>> {
        let source = *cursor;
        offset
            .checked_add(source.len())
            .ok_or(ReduceError::OffsetOverflow)?;
        if let Some(w) = out.work() {
            w.begin(offset, source.len())?;
        }
        let initial = out.mark();
        let (mut reductions, trivia) = scratch;
        // A saved match may have succeeded at a shallower depth. Rerun it
        // to check its openers, without recording a journal we cannot use.
        if limits.nesting.is_some() {
            reductions = None;
        }
        if let Some(storage) = &mut reductions {
            storage.reset(initial);
        }
        let budget = limits
            .work
            .unwrap_or_else(|| reduction_budget(source.len()));
        let mut s = State {
            source,
            offset,
            out,
            reductions,
            trivia,
            nesting: limits.nesting,
            remaining: budget,
            farthest: 0,
            pos: 0,
        };
        let result = (|| {
            skip(&mut s)?;
            let start = s.pos;
            if let Some(tree) = s.out.tree() {
                tree.root = tree.len();
            }
            root(&mut s)?;
            if PREFIX {
                // Only commit a record that made progress beyond leading
                // trivia. Leave separators for the next consumer.
                if s.pos == start {
                    return Err(s.miss());
                }
                *cursor = &source[s.pos..];
            } else {
                skip(&mut s)?;
                if s.pos != source.len() {
                    return Err(s.miss());
                }
            }
            Ok(budget - s.remaining)
        })();
        if result.is_err() && s.out.mark() != initial {
            s.out.rollback(initial);
        }
        result
    }

    // The literal has already matched. Its UTF-8 width locates the
    // opener independently of any preceding trivia.
    #[inline]
    fn enter(&mut self, width: usize) -> Step<R::Error> {
        if let Some(left) = &mut self.nesting {
            *left = left.checked_sub(1).ok_or(ReduceError::NestingLimit {
                offset: self.offset + self.pos - width,
            })?;
        }
        Ok(())
    }

    #[inline]
    fn leave(&mut self) {
        if let Some(left) = &mut self.nesting {
            *left += 1;
        }
    }

    #[inline]
    pub fn nested(
        &mut self,
        width: usize,
        body: impl FnOnce(&mut Self) -> Step<R::Error>,
    ) -> Step<R::Error> {
        self.enter(width)?;
        let result = body(self);
        self.leave();
        result
    }

    #[inline]
    fn miss(&mut self) -> ReduceError<R::Error> {
        self.farthest = self.farthest.max(self.pos);
        ReduceError::NoMatch {
            offset: self.offset + self.farthest,
        }
    }

    #[inline]
    pub fn charge(&mut self, amount: usize) -> Step<R::Error> {
        if let Some(w) = self.out.work()
            && !w.charge(self.offset + self.pos, amount)
        {
            return w.check();
        }
        self.remaining = self
            .remaining
            .checked_sub(amount)
            .ok_or(ReduceError::WorkLimit {
                offset: self.offset + self.pos,
            })?;
        Ok(())
    }

    #[inline]
    fn scan_limit(&self) -> usize {
        self.out
            .work()
            .map_or(self.remaining, |w| self.remaining.min(w.remaining()))
    }

    #[inline]
    pub fn allows(&self, mask: u128) -> bool {
        crate::grammar::First(mask).allows(&self.source.as_bytes()[self.pos..])
    }

    #[inline]
    pub fn skip(&mut self, space: usize, comment: usize) -> Step<R::Error> {
        let window = scan_window(self.source, self.pos, self.scan_limit(), 2);
        let next = skip_default_trivia(window, self.pos);
        self.charge(next - self.pos)?;
        if let Some(tree) = self.out.tree() {
            let mut rest = &self.source[self.pos..next];
            while let Some((width, label)) = super::default_trivia_piece(rest) {
                tree.trivia_piece(width, if label == "comment" { comment } else { space });
                rest = &rest[width..];
            }
        }
        self.pos = next;
        Ok(())
    }

    // Trivia consumes input and work but never contributes a reduction
    // or a failed expectation. A nullable piece terminates the run.
    #[inline]
    pub fn skip_rule(
        &mut self,
        first: u128,
        mut piece: impl FnMut(&mut Self) -> Step<R::Error>,
    ) -> Step<R::Error> {
        let farthest = self.farthest;
        while self.pos < self.source.len() && self.allows(first) {
            let start = self.pos;
            if !self.attempt(&mut piece)? || self.pos == start {
                break;
            }
        }
        self.farthest = farthest;
        Ok(())
    }

    // Trivia never skips recursively. Its own calls and retries must
    // survive independently of any suspended grammar calls.
    pub fn skip_recursive(
        &mut self,
        first: u128,
        piece: impl Fn(&mut Self, bool, &mut Stack) -> Step<R::Error>,
    ) -> Step<R::Error> {
        let stack = self.trivia.take().unwrap();
        let result = self.skip_rule(first, |s| piece(s, false, stack));
        self.trivia = Some(stack);
        result
    }

    #[inline]
    pub fn until(&mut self, delimiter: &'static str, emit: bool, id: usize) -> Step<R::Error> {
        let window = scan_window(self.source, self.pos, self.scan_limit(), delimiter.len());
        let next = window[self.pos..]
            .find(delimiter)
            .map_or(self.source.len(), |i| self.pos + i);
        self.charge(next - self.pos)?;
        if emit && let Some(tree) = self.out.tree() {
            tree.opaque(id, next - self.pos);
        }
        self.pos = next;
        Ok(())
    }

    #[inline]
    pub fn literal(
        &mut self,
        value: &'static str,
        caseless: bool,
        emit: bool,
        id: usize,
    ) -> Step<R::Error> {
        self.charge(1 + value.len())?;
        if !matches_literal(self.source, self.pos, value, caseless) {
            return Err(self.miss());
        }
        if emit && let Some(tree) = self.out.tree() {
            tree.literal(id, value.len());
        }
        self.pos += value.len();
        Ok(())
    }

    #[inline]
    pub fn class<const ASCII: u128, const NEGATED: bool>(
        &mut self,
        unicode: &[(char, char)],
        run: bool,
        required: bool,
        value: usize,
        emit: bool,
    ) -> Step<R::Error> {
        self.charge(1)?;
        let class = ClassRef {
            ascii: ASCII,
            unicode,
            negated: NEGATED,
        };
        let len = if run {
            let window = scan_window(self.source, self.pos, self.scan_limit(), 1);
            let rest = &window[self.pos..];
            if unicode.is_empty() {
                // Every byte of a non-ASCII scalar gets the same answer, so
                // even a negated class can never split a UTF-8 character.
                let table = &const {
                    let mut table = [NEGATED; 256];
                    let mut i = 0;
                    while i < 128 {
                        table[i] = ASCII & (1 << i) != 0;
                        i += 1;
                    }
                    table
                };
                class.byte_prefix(rest.as_bytes(), |byte| table[byte as usize])
            } else {
                class.prefix_len(rest)
            }
        } else {
            self.source[self.pos..]
                .chars()
                .next()
                .filter(|&ch| class.contains(ch))
                .map_or(0, char::len_utf8)
        };
        self.charge(len)?;
        if len == 0 && required {
            return Err(self.miss());
        }
        if emit && let Some(tree) = self.out.tree() {
            for ch in self.source[self.pos..self.pos + len].chars() {
                tree.class(value, ch.len_utf8());
            }
        }
        self.pos += len;
        Ok(())
    }

    #[inline]
    pub fn open(&mut self, emit: bool) -> Mark {
        let mark = self.mark();
        if let Some(tree) = self.out.tree() {
            tree.open(emit);
        }
        mark
    }

    #[inline]
    pub fn bind(&mut self, from: Mark, name: usize, emit: bool) -> Step<R::Error> {
        if let Some(tree) = self.out.tree() {
            tree.bind(from.output, name);
        } else if R::CAPTURES && emit {
            self.capture(from, self.mark(), name)?;
        }
        Ok(())
    }

    #[inline]
    fn capture(&mut self, from: Mark, to: Mark, name: usize) -> Step<R::Error> {
        let span = Span::new(self.offset + from.pos, self.offset + to.pos);
        if let Some(w) = self.out.work()
            && !w.charge(span.start, 1)
        {
            return w.check();
        }
        self.out
            .capture(
                name,
                &self.source[from.pos..to.pos],
                span,
                from.output..to.output,
            )
            .map_err(|error| ReduceError::Output { span, error })
    }

    #[inline]
    pub fn mark(&self) -> Mark {
        Mark {
            pos: self.pos,
            output: self.out.mark(),
        }
    }

    #[inline]
    fn rewind(&mut self, mark: Mark) {
        self.pos = mark.pos;
        if self.out.mark() != mark.output {
            self.out.rollback(mark.output);
            if let Some(history) = &mut self.reductions {
                history.rewind(mark.output);
            }
        }
    }

    /// Only an ordinary mismatch may retry. The root handles cancellation.
    #[inline]
    pub fn attempt(
        &mut self,
        body: impl FnOnce(&mut Self) -> Step<R::Error>,
    ) -> Result<bool, ReduceError<R::Error>> {
        self.alternative(|s, _| body(s))
    }

    // Each choice arm owns its cut. A committed mismatch propagates to
    // the enclosing attempt, which still owns its own rollback boundary.
    #[inline]
    pub fn alternative(
        &mut self,
        body: impl FnOnce(&mut Self, &mut bool) -> Step<R::Error>,
    ) -> Result<bool, ReduceError<R::Error>> {
        self.charge(1)?;
        let mark = self.mark();
        let mut cut = false;
        match body(self, &mut cut) {
            Ok(()) => Ok(true),
            Err(ReduceError::NoMatch { .. }) if !cut => {
                self.rewind(mark);
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    #[inline]
    pub fn test(
        &mut self,
        positive: bool,
        body: impl FnOnce(&mut Self) -> Step<R::Error>,
    ) -> Step<R::Error> {
        let mark = self.mark();
        let matched = self.attempt(body)?;
        if matched {
            self.rewind(mark);
        }
        if matched == positive {
            Ok(())
        } else {
            Err(self.miss())
        }
    }

    #[inline]
    pub fn repeat(
        &mut self,
        mut required: bool,
        mut body: impl FnMut(&mut Self) -> Step<R::Error>,
    ) -> Step<R::Error> {
        loop {
            let before = self.mark();
            if !self.attempt(&mut body)? {
                return if required { Err(self.miss()) } else { Ok(()) };
            }
            if self.pos == before.pos {
                if !required {
                    self.rewind(before);
                }
                return Ok(());
            }
            required = false;
        }
    }

    // Compare the entire match before publishing a callback, including
    // when this rule is hidden inside an enclosing token.
    pub fn exclude(&mut self, mark: Mark, excluded: &[&str]) -> Step<R::Error> {
        if excluded.contains(&&self.source[mark.pos..self.pos]) {
            return Err(self.miss());
        }
        Ok(())
    }

    #[inline]
    pub fn finish(
        &mut self,
        mark: Mark,
        rule: &'static str,
        origin: Origin,
        label: Option<&'static (usize, &'static str)>,
        trivia: bool,
    ) -> Step<R::Error> {
        let span = Span::new(self.offset + mark.pos, self.offset + self.pos);
        let matched = Reduction {
            rule,
            span,
            text: &self.source[mark.pos..self.pos],
            origin: AlternativeId {
                declaration: DeclarationId(origin.0),
                index: origin.1,
            },
            alternative_name: label.map(|v| v.1),
        };
        if trivia {
            if self.pos > mark.pos
                && let Some(tree) = self.out.tree()
            {
                tree.trivia(matched, label.map(|v| v.0));
            }
            return Ok(());
        }
        if let Some(w) = self.out.work()
            && !w.charge(span.start, 1)
        {
            return w.check();
        }
        let before = if self.reductions.is_some() {
            self.out.mark()
        } else {
            0
        };
        self.out
            .complete(matched, mark.output, origin.2, label.map(|v| v.0))
            .map_err(|error| ReduceError::Output { span, error })?;
        self.record(before, mark, rule, origin, label);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_runs_match_the_interpreted_class_at_every_utf8_boundary() {
        fn check<const MASK: u128, const NEGATED: bool>(text: &str) {
            let class = ClassRef {
                ascii: MASK,
                unicode: &[],
                negated: NEGATED,
            };
            for (start, _) in text.char_indices() {
                let rest = &text[start..];
                let expected = class.prefix_len(rest);
                let mut cursor = rest;
                let result = State::run::<true>(
                    &mut cursor,
                    start,
                    &mut (),
                    (None, None),
                    Default::default(),
                    |_| Ok(()),
                    |s| s.class::<MASK, NEGATED>(&[], true, true, 0, false),
                );
                assert_eq!(result.is_ok(), expected > 0);
                assert_eq!(cursor, &rest[expected..]);
            }
        }

        const MASK: u128 = (1 << b' ') | (1 << b'z') | (1 << 127);
        let mut text: alloc::string::String = (0..=127u8).map(char::from).collect();
        text.push_str("ß🦀z  zλ");
        check::<MASK, false>(&text);
        check::<{ !MASK }, true>(&text);
        let mut strings = "é🦀abc".repeat(12);
        strings.push_str("\t\nlong string with a \" and an escape \\");
        const STRING: u128 = !((1 << b'"') | (1 << b'\\') | 0xffff_ffff);
        check::<STRING, true>(&strings);
    }
}
