//! Support for generated code, shared by every generated rule.
//! Kept out of the public guide because the emitter owns this interface.
use super::{matches_literal, reduction_budget, scan_window, skip_default_trivia};
use crate::class::ClassRef;
use crate::{AlternativeId, DeclarationId, ReduceError, Reducer, Reduction, Span};

mod stack;
pub use stack::Stack;

pub type Step<E> = Result<(), ReduceError<E>>;

pub struct State<'a, 's, R> {
    source: &'s str,
    offset: usize,
    out: &'a mut R,
    remaining: usize,
    farthest: usize,
    pos: usize,
}

#[derive(Clone, Copy)]
pub struct Mark {
    pos: usize,
    output: usize,
}

impl<'s, R: Reducer<'static, 's>> State<'_, 's, R> {
    #[inline]
    pub fn run<const PREFIX: bool>(
        cursor: &mut &'s str,
        offset: usize,
        out: &mut R,
        limit: Option<usize>,
        skip: impl Fn(&mut State<'_, 's, R>) -> Step<R::Error>,
        root: impl FnOnce(&mut State<'_, 's, R>) -> Step<R::Error>,
    ) -> Result<usize, ReduceError<R::Error>> {
        let source = *cursor;
        offset
            .checked_add(source.len())
            .ok_or(ReduceError::OffsetOverflow)?;
        let initial = out.mark();
        let budget = limit.unwrap_or_else(|| reduction_budget(source.len()));
        let mut s = State {
            source,
            offset,
            out,
            remaining: budget,
            farthest: 0,
            pos: 0,
        };
        let result = (|| {
            skip(&mut s)?;
            let start = s.pos;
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

    #[inline]
    fn miss(&mut self) -> ReduceError<R::Error> {
        self.farthest = self.farthest.max(self.pos);
        ReduceError::NoMatch {
            offset: self.offset + self.farthest,
        }
    }

    #[inline]
    pub fn charge(&mut self, amount: usize) -> Step<R::Error> {
        self.remaining = self
            .remaining
            .checked_sub(amount)
            .ok_or(ReduceError::WorkLimit {
                offset: self.offset + self.pos,
            })?;
        Ok(())
    }

    #[inline]
    pub fn allows(&self, mask: u128) -> bool {
        crate::grammar::First(mask).allows(&self.source.as_bytes()[self.pos..])
    }

    #[inline]
    pub fn skip(&mut self) -> Step<R::Error> {
        let window = scan_window(self.source, self.pos, self.remaining, 2);
        let next = skip_default_trivia(window, self.pos);
        self.charge(next - self.pos)?;
        self.pos = next;
        Ok(())
    }

    // Trivia consumes input and work but never contributes a reduction
    // or a failed expectation. A nullable piece terminates the run.
    #[inline]
    pub fn skip_rule(
        &mut self,
        first: u128,
        piece: impl Fn(&mut Self) -> Step<R::Error>,
    ) -> Step<R::Error> {
        let farthest = self.farthest;
        while self.pos < self.source.len() && self.allows(first) {
            let start = self.pos;
            if !self.attempt(&piece)? || self.pos == start {
                break;
            }
        }
        self.farthest = farthest;
        Ok(())
    }

    #[inline]
    pub fn until(&mut self, delimiter: &str) -> Step<R::Error> {
        let window = scan_window(
            self.source,
            self.pos,
            self.remaining,
            delimiter.len().saturating_add(1),
        );
        let next = super::find_delimiter(window, self.pos, delimiter).unwrap_or(self.source.len());
        self.charge(next - self.pos)?;
        self.pos = next;
        Ok(())
    }

    #[inline]
    pub fn literal(&mut self, value: &str, caseless: bool) -> Step<R::Error> {
        self.charge(1 + value.len())?;
        if !matches_literal(self.source, self.pos, value, caseless) {
            return Err(self.miss());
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
    ) -> Step<R::Error> {
        self.charge(1)?;
        let class = ClassRef {
            ascii: ASCII,
            unicode,
            negated: NEGATED,
        };
        let len = if run {
            let window = scan_window(self.source, self.pos, self.remaining, 1);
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
                rest.bytes()
                    .take_while(|&byte| table[byte as usize])
                    .count()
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
        self.pos += len;
        Ok(())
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
        }
    }

    /// Only an ordinary mismatch may retry. The root handles cancellation.
    #[inline]
    pub fn attempt(
        &mut self,
        body: impl FnOnce(&mut Self) -> Step<R::Error>,
    ) -> Result<bool, ReduceError<R::Error>> {
        self.charge(1)?;
        let mark = self.mark();
        match body(self) {
            Ok(()) => Ok(true),
            Err(ReduceError::NoMatch { .. }) => {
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

    #[inline]
    pub fn finish(
        &mut self,
        mark: Mark,
        rule: &'static str,
        origin: (usize, usize),
        label: Option<&'static str>,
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
            alternative_name: label,
        };
        self.out
            .finish(matched, mark.output)
            .map_err(|error| ReduceError::Output { span, error })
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
                    None,
                    |_| Ok(()),
                    |s| s.class::<MASK, NEGATED>(&[], true, true),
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
    }
}
