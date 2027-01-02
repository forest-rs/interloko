//! Continuations for generated rules whose call depth depends on input.
//! Only jumps, calls and retry targets need a resume point. Straight-line
//! code and calls to bounded leaves execute directly in the generated block.

use super::{Mark, Origin, Output, ReduceError, State, Step};
use alloc::vec::Vec;
use core::num::NonZeroUsize;

struct Call {
    entry: usize,
    resume: usize,
    start: Mark,
    emit: bool,
    replay: Option<u8>,
    // Index of the winning seed. Only earlier alternatives may grow it.
    seed: u32,
}

impl Call {
    fn remember<'s, R: Output<'s>>(&self, s: &mut State<'_, 's, R>, end: Option<usize>) {
        if let Some(slot) = self.replay {
            if let Some(tree) = s.out.tree() {
                tree.remember(slot.into(), self.start.output, self.start.pos, end);
            } else if let Some(outputs) = &mut s.reductions {
                outputs.remember(slot.into(), self.start, end);
            }
        }
    }
}

struct Retry {
    depth: NonZeroUsize,
    mark: Mark,
    // Every retry jumps forward, so block zero cannot be a target.
    target: Option<NonZeroUsize>,
}

// When the grammar has no shared operands, a retry can truncate the
// call stack in constant time without examining discarded frames.
#[derive(Default)]
pub struct Stack<const REPLAY: bool = false> {
    calls: Vec<Call>,
    // None unwinds a nesting scope. Every real checkpoint has an active
    // call, so the marker fits without widening the stack entries.
    retries: Vec<Option<Retry>>,
    // No child call can intervene between selecting a label and finish.
    label: Option<&'static (usize, &'static str)>,
}

impl<'s, R: Output<'s>> State<'_, 's, R> {
    pub fn drive<const BRANCH: bool, const REPLAY: bool>(
        &mut self,
        stack: &mut Stack<REPLAY>,
        entry: usize,
        emit: bool,
        resume: impl Fn(&mut Self, &mut Stack<REPLAY>, usize) -> Step<R::Error>,
    ) -> Step<R::Error> {
        // A failed parse may have exited with calls and retries pending.
        // The stacks only hold marks, offsets and static grammar metadata.
        stack.calls.clear();
        stack.retries.clear();
        stack.label = None;
        let mut pc =
            stack.call::<_, false, BRANCH>(self, entry, Stack::<REPLAY>::DONE, emit, None)?;
        loop {
            match resume(self, stack, pc) {
                Err(error @ ReduceError::NoMatch { .. }) => pc = stack.retry(self).ok_or(error)?,
                result => return result,
            }
        }
    }
}

impl<const REPLAY: bool> Stack<REPLAY> {
    pub const DONE: usize = usize::MAX;

    pub fn call<'s, R: Output<'s>, const CHECK: bool, const BRANCH: bool>(
        &mut self,
        s: &mut State<'_, 's, R>,
        entry: usize,
        resume: usize,
        emit: bool,
        replay: Option<u8>,
    ) -> Result<usize, ReduceError<R::Error>> {
        let replay = replay.filter(|_| REPLAY && emit && s.nesting.is_none());
        if let Some(slot) = replay
            && s.replay(slot.into())?
        {
            return Ok(resume);
        }
        s.charge(1)?;
        // Active starts are monotone. Only a suffix can have entered at
        // this position. An unproductive cycle must not grow the stack.
        if CHECK {
            for caller in self.calls.iter().rev() {
                if caller.start.pos != s.pos {
                    break;
                }
                if caller.entry == entry {
                    return Err(ReduceError::Cycle {
                        offset: s.offset + s.pos,
                    });
                }
            }
        }
        self.calls.push(Call {
            entry,
            resume,
            start: s.open(emit && BRANCH),
            emit,
            seed: 0,
            replay,
        });
        Ok(entry)
    }

    pub fn start(&self) -> Mark {
        self.calls.last().unwrap().start
    }

    #[inline]
    pub fn emit(&self) -> bool {
        self.calls.last().unwrap().emit
    }

    #[inline]
    pub fn label(&mut self, label: &'static (usize, &'static str)) {
        self.label = Some(label);
    }

    #[inline]
    pub fn finish<'s, R: Output<'s>, const SPLICE: bool, const TRIVIA: bool, const REDUCE: bool>(
        &mut self,
        s: &mut State<'_, 's, R>,
        name: &'static str,
        origin: Origin,
    ) -> Result<usize, ReduceError<R::Error>> {
        let frame = self.calls.last().unwrap();
        let label = self.label.take();
        let keep = if R::SYNTAX { !SPLICE } else { REDUCE };
        if TRIVIA && frame.resume == Self::DONE {
            s.finish(frame.start, name, origin, label, true)?;
        } else if frame.emit && keep {
            s.finish(frame.start, name, origin, label, false)?;
        }
        Ok(self.leave(s))
    }

    pub fn seed<'s, R: Output<'s>, const REDUCE: bool>(
        &mut self,
        s: &mut State<'_, 's, R>,
        name: &'static str,
        origin: Origin,
        index: u32,
    ) -> Step<R::Error> {
        let frame = self.calls.last_mut().unwrap();
        frame.seed = index;
        let label = self.label.take();
        if frame.emit && (R::SYNTAX || REDUCE) {
            s.finish(frame.start, name, origin, label, false)?;
        }
        Ok(())
    }

    pub fn before_seed(&self, index: u32) -> bool {
        index < self.calls.last().unwrap().seed
    }

    pub fn extend<'s, R: Output<'s>, const REDUCE: bool>(
        &mut self,
        s: &mut State<'_, 's, R>,
        name: &'static str,
        origin: Origin,
        binding: Option<usize>,
    ) -> Result<bool, ReduceError<R::Error>> {
        let before = self.pop_retry().mark;
        let label = self.label.take();
        if before.pos == s.pos {
            s.rewind(before);
            return Ok(false);
        }
        let frame = self.calls.last().unwrap();
        if frame.emit && (R::SYNTAX || REDUCE) {
            if origin.2 != crate::RuleShape::Token
                && let Some(tree) = s.out.tree()
            {
                tree.wrap(frame.start.output, binding);
            } else if R::CAPTURES
                && origin.2 != crate::RuleShape::Token
                && let Some(name) = binding
            {
                // The left operand ends *before* the successful tail.
                s.capture(frame.start, before, name)?;
            }
            s.finish(frame.start, name, origin, label, false)?;
        }
        Ok(true)
    }

    pub fn leave<'s, R: Output<'s>>(&mut self, s: &mut State<'_, 's, R>) -> usize {
        let frame = self.calls.pop().unwrap();
        // Save before the caller can attach a binding or roll back.
        if REPLAY {
            frame.remember(s, Some(s.pos));
        }
        frame.resume
    }

    #[inline]
    pub fn enter<'s, R: Output<'s>>(
        &mut self,
        s: &mut State<'_, 's, R>,
        width: usize,
    ) -> Step<R::Error> {
        if s.nesting.is_some() {
            s.enter(width)?;
            self.retries.push(None);
        }
        Ok(())
    }

    #[inline]
    pub fn close<'s, R: Output<'s>>(&mut self, s: &mut State<'_, 's, R>) {
        if s.nesting.is_some() {
            let scope = self.retries.pop().unwrap();
            debug_assert!(scope.is_none());
            s.leave();
        }
    }

    #[inline]
    pub fn save(&mut self, mark: Mark, target: Option<usize>) {
        self.retries.push(Some(Retry {
            depth: NonZeroUsize::new(self.calls.len()).unwrap(),
            mark,
            target: target.map(|pc| NonZeroUsize::new(pc).unwrap()),
        }));
    }

    #[inline]
    fn pop_retry(&mut self) -> Retry {
        self.retries.pop().flatten().expect("active checkpoint")
    }

    #[inline]
    pub fn bind<'s, R: Output<'s>>(
        &mut self,
        s: &mut State<'_, 's, R>,
        name: usize,
        selected: bool,
    ) -> Step<R::Error> {
        s.bind(self.pop_retry().mark, name, selected && self.emit())
    }

    // Keep the mark for successful binding, acceptance or growth. On
    // failure the driver now unwinds past this choice to its caller.
    #[inline]
    pub fn cut(&mut self, captures: usize) {
        // Nesting scopes are transparent to the grammar's cut distance.
        let choice = self
            .retries
            .iter_mut()
            .rev()
            .flatten()
            .nth(captures)
            .unwrap();
        debug_assert_eq!(choice.depth.get(), self.calls.len());
        choice.target = None;
    }

    #[inline]
    pub fn accept(&mut self) {
        self.pop_retry();
    }

    fn retry<'s, R: Output<'s>>(&mut self, s: &mut State<'_, 's, R>) -> Option<usize> {
        // A text exclusion can reject a branch after it selected a label.
        self.label = None;
        while let Some(retry) = self.retries.pop() {
            let Some(retry) = retry else {
                s.leave();
                continue;
            };
            if let Some(target) = retry.target {
                // Only calls unwound past their last alternative have
                // failed. The caller at the retry depth is still active.
                if REPLAY {
                    for frame in self.calls[retry.depth.get()..].iter().rev() {
                        frame.remember(s, None);
                    }
                }
                self.calls.truncate(retry.depth.get());
                s.rewind(retry.mark);
                return Some(target.get());
            }
        }
        None
    }

    pub fn test<'s, R: Output<'s>>(
        &mut self,
        s: &mut State<'_, 's, R>,
        positive: bool,
    ) -> Step<R::Error> {
        s.rewind(self.pop_retry().mark);
        if positive { Ok(()) } else { Err(s.miss()) }
    }

    pub fn repeat<'s, R: Output<'s>>(
        &mut self,
        s: &mut State<'_, 's, R>,
        operand: usize,
        after: usize,
    ) -> Result<usize, ReduceError<R::Error>> {
        let retry = self.retries.last_mut().and_then(Option::as_mut).unwrap();
        if retry.mark.pos == s.pos {
            // Only the first, required iteration of a plus may be empty.
            if retry.target.is_some() {
                s.rewind(retry.mark);
            }
            self.accept();
            return Ok(after);
        }
        s.charge(1)?;
        retry.mark = s.mark();
        retry.target = NonZeroUsize::new(after);
        Ok(operand)
    }
}
