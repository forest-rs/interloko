//! A caller-owned allowance shared between recognition and its follow-up passes.

use super::ReduceError;
use core::cell::Cell;

#[derive(Clone, Copy)]
enum Stop {
    Limit(usize),
    Cancelled(usize),
}

/// A work allowance for one operation, including any retries and diagnostics.
///
/// Pass the same budget to successive calls. Work is never refunded by
/// backtracking or an unsuccessful call. Exceeding the shared allowance or
/// cancelling stops all later calls using it. Create a new budget for a new
/// operation. A budget belongs to a single worker.
///
/// Units count parser steps, scanned bytes and calls to the reducer. They
/// measure parser work, not elapsed time, memory use or work inside host
/// callbacks. Different parser backends can charge different amounts.
///
/// ```rust
/// use arbeto::{Grammar, WorkBudget};
/// let grammar = Grammar::compile("rule item = [a-z]+")?;
/// let mut parser = grammar.parser();
/// let work = WorkBudget::new(500);
/// if let Err(error) = parser.reduce_with_budget("item", "?", 10, &mut (), &work) {
///     if error.is_mismatch() {
///         let report = parser.explain_with_budget("item", "?", 10, &work)?;
///         assert_eq!(report.unwrap().error.span.start, 10);
///     }
/// }
/// assert!(work.remaining() < 500);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct WorkBudget<'a> {
    remaining: Cell<usize>,
    until_poll: Cell<usize>,
    interval: usize,
    cancel: Option<&'a dyn Fn() -> bool>,
    stop: Cell<Option<Stop>>,
}

impl<'a> WorkBudget<'a> {
    /// Start with this many work units, in addition to any per-call limits.
    #[must_use]
    pub const fn new(units: usize) -> Self {
        Self {
            remaining: Cell::new(units),
            until_poll: Cell::new(usize::MAX),
            interval: usize::MAX,
            cancel: None,
            stop: Cell::new(None),
        }
    }

    /// Poll before starting and after roughly `interval` work units.
    /// Return true to stop. Zero requests polling at every charge.
    /// Polling is cooperative. A single scan or callback can cross the interval.
    #[must_use]
    pub fn with_cancellation(mut self, interval: usize, cancel: &'a dyn Fn() -> bool) -> Self {
        self.cancel = Some(cancel);
        self.interval = interval.max(1);
        self.until_poll.set(0);
        self
    }

    /// Units left after completed charges. A denied charge consumes no units.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.remaining.get()
    }

    pub(crate) fn begin<E>(&self, offset: usize, len: usize) -> Result<(), ReduceError<E>> {
        offset.checked_add(len).ok_or(ReduceError::OffsetOverflow)?;
        self.charge(offset, 1);
        self.check()
    }

    pub(super) fn stopped(&self) -> bool {
        self.stop.get().is_some()
    }

    pub(super) fn check<E>(&self) -> Result<(), ReduceError<E>> {
        match self.stop.get() {
            None => Ok(()),
            Some(Stop::Limit(offset)) => Err(ReduceError::WorkLimit { offset }),
            Some(Stop::Cancelled(offset)) => Err(ReduceError::Cancelled { offset }),
        }
    }

    pub(super) fn charge(&self, offset: usize, amount: usize) -> bool {
        if self.stopped() {
            return false;
        }
        if let Some(cancel) = self.cancel {
            let mut left = self.until_poll.get();
            if left == 0 || amount > left {
                if cancel() {
                    self.stop.set(Some(Stop::Cancelled(offset)));
                    return false;
                }
                left = self.interval;
            }
            self.until_poll.set(left.saturating_sub(amount));
        }
        let Some(left) = self.remaining.get().checked_sub(amount) else {
            self.stop.set(Some(Stop::Limit(offset)));
            return false;
        };
        self.remaining.set(left);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CollectInto, Grammar, Reduction};
    use alloc::vec;

    #[test]
    fn every_stop_in_recognition_replay_and_recovery_leaves_scratch_reusable() {
        let grammar = Grammar::compile(
            r"
            rule file = item+
            rule item = `(` word (`)` | missing)
            rule word token = [a-zα-ω]+
            rule close = `)`
            rule missing @recover=close = &`(`
        ",
        )
        .unwrap();
        let mut parser = grammar.parser();
        for text in ["(α)(abc)", "(α(abc)", "(α)(?", " ? ", "(ab)  // ok"] {
            let expected = parser.parse_recovering("file", text, 27);
            let report = parser.explain("file", text, 27);
            let work = WorkBudget::new(10_000);
            let actual = parser
                .parse_recovering_with_budget("file", text, 27, &work)
                .unwrap();
            assert_eq!(actual, expected);
            let parse_units = 10_000 - work.remaining();
            assert_eq!(
                parser.explain_with_budget("file", text, 27, &work).unwrap(),
                report
            );
            let total = 10_000 - work.remaining();
            for limit in 0..total {
                let work = WorkBudget::new(limit);
                let parsed = parser.parse_recovering_with_budget("file", text, 27, &work);
                let stopped = if limit < parse_units {
                    parsed.unwrap_err()
                } else {
                    assert_eq!(parsed.unwrap(), expected);
                    parser
                        .explain_with_budget("file", text, 27, &work)
                        .unwrap_err()
                };
                let ReduceError::WorkLimit { offset } = stopped else {
                    panic!("{stopped:?}")
                };
                assert!(text.is_char_boundary(offset - 27));
                assert_eq!(
                    parser
                        .inspect_with_budget("file", "", 0, &work)
                        .unwrap_err(),
                    stopped
                );
            }
            assert_eq!(parser.parse_recovering("file", text, 27), expected);
        }
    }

    #[test]
    fn cancellation_after_a_callback_restores_the_original_output() {
        let grammar = Grammar::compile(
            "rule file = pair `!` | pair\nrule pair = name name\nrule name token = [a-z]+",
        )
        .unwrap();
        let mut parser = grammar.parser();
        let mut output = vec!["initial"];
        let count = Cell::new(0);
        let cancel = || count.get() > 0;
        let work = WorkBudget::new(1_000).with_cancellation(1, &cancel);
        let mut out = CollectInto::new(&mut output, |m: Reduction<'_, '_>| {
            count.set(count.get() + 1);
            Some(if m.text.is_empty() {
                "empty"
            } else {
                "matched"
            })
        });
        let stop = parser
            .reduce_with_budget("file", "one two", 11, &mut out, &work)
            .unwrap_err();
        assert!(matches!(stop, ReduceError::Cancelled { .. }));
        assert_eq!(output, ["initial"]);
        assert_eq!(count.get(), 1);
        parser.reduce("file", "one two", 11, &mut ()).unwrap();
    }
}
