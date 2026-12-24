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
    // Index of the winning seed. Only earlier alternatives may grow it.
    seed: u32,
}

struct Retry {
    depth: usize,
    mark: Mark,
    // Every retry jumps forward, so block zero cannot be a target.
    target: Option<NonZeroUsize>,
}

#[derive(Default)]
pub struct Stack {
    calls: Vec<Call>,
    retries: Vec<Retry>,
    // No child call can intervene between selecting a label and finish.
    label: Option<&'static str>,
}

impl<'s, R: Output<'s>> State<'_, 's, R> {
    pub fn drive<const BRANCH: bool>(
        &mut self,
        stack: &mut Stack,
        entry: usize,
        emit: bool,
        resume: impl Fn(&mut Self, &mut Stack, usize) -> Step<R::Error>,
    ) -> Step<R::Error> {
        // A failed parse may have exited with calls and retries pending.
        // The stacks only hold marks, offsets and static grammar metadata.
        stack.calls.clear();
        stack.retries.clear();
        stack.label = None;
        let mut pc = stack.call::<_, false, BRANCH>(self, entry, Stack::DONE, emit)?;
        loop {
            match resume(self, stack, pc) {
                Err(error @ ReduceError::NoMatch { .. }) => pc = stack.retry(self).ok_or(error)?,
                result => return result,
            }
        }
    }
}

impl Stack {
    pub const DONE: usize = usize::MAX;

    pub fn call<'s, R: Output<'s>, const CHECK: bool, const BRANCH: bool>(
        &mut self,
        s: &mut State<'_, 's, R>,
        entry: usize,
        resume: usize,
        emit: bool,
    ) -> Result<usize, ReduceError<R::Error>> {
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
    pub fn label(&mut self, label: &'static str) {
        self.label = Some(label);
    }

    #[inline]
    pub fn finish<'s, R: Output<'s>, const SPLICE: bool, const TRIVIA: bool>(
        &mut self,
        s: &mut State<'_, 's, R>,
        name: &'static str,
        origin: Origin,
        replay: Option<usize>,
    ) -> Result<usize, ReduceError<R::Error>> {
        let frame = self.calls.last().unwrap();
        let label = self.label.take();
        if TRIVIA && frame.resume == Self::DONE {
            s.finish(frame.start, name, origin, label, true)?;
        } else if frame.emit && !(SPLICE && R::SYNTAX) {
            s.finish(frame.start, name, origin, label, false)?;
        }
        Ok(self.leave(s, replay))
    }

    pub fn seed<'s, R: Output<'s>>(
        &mut self,
        s: &mut State<'_, 's, R>,
        name: &'static str,
        origin: Origin,
        index: u32,
    ) -> Step<R::Error> {
        let frame = self.calls.last_mut().unwrap();
        frame.seed = index;
        let label = self.label.take();
        if frame.emit {
            s.finish(frame.start, name, origin, label, false)?;
        }
        Ok(())
    }

    pub fn before_seed(&self, index: u32) -> bool {
        index < self.calls.last().unwrap().seed
    }

    pub fn extend<'s, R: Output<'s>>(
        &mut self,
        s: &mut State<'_, 's, R>,
        name: &'static str,
        origin: Origin,
        binding: Option<&'static str>,
    ) -> Result<bool, ReduceError<R::Error>> {
        let before = self.retries.pop().unwrap().mark;
        let label = self.label.take();
        if before.pos == s.pos {
            s.rewind(before);
            return Ok(false);
        }
        let frame = self.calls.last().unwrap();
        if frame.emit {
            if origin.2 != crate::RuleShape::Token
                && let Some(tree) = s.out.tree()
            {
                tree.wrap(frame.start.output, binding);
            }
            s.finish(frame.start, name, origin, label, false)?;
        }
        Ok(true)
    }

    pub fn leave<'s, R: Output<'s>>(
        &mut self,
        s: &mut State<'_, 's, R>,
        replay: Option<usize>,
    ) -> usize {
        let frame = self.calls.pop().unwrap();
        // Save before the caller can attach a binding or roll back.
        if frame.emit
            && let Some(slot) = replay
        {
            if let Some(tree) = s.out.tree() {
                tree.remember(slot, frame.start.output, frame.start.pos, s.pos);
            } else if let Some(outputs) = &mut s.reductions {
                outputs.remember(slot, frame.start, s.pos);
            }
        }
        frame.resume
    }

    #[inline]
    pub fn save(&mut self, mark: Mark, target: Option<usize>) {
        self.retries.push(Retry {
            depth: self.calls.len(),
            mark,
            target: target.map(|pc| NonZeroUsize::new(pc).unwrap()),
        });
    }

    #[inline]
    pub fn bind<'s, R: Output<'s>>(&mut self, s: &mut State<'_, 's, R>, name: &'static str) {
        s.bind(self.retries.pop().unwrap().mark, name);
    }

    // Keep the mark for successful binding, acceptance or growth. On
    // failure the driver now unwinds past this choice to its caller.
    #[inline]
    pub fn cut(&mut self, captures: usize) {
        let index = self.retries.len() - 1 - captures;
        debug_assert_eq!(self.retries[index].depth, self.calls.len());
        self.retries[index].target = None;
    }

    #[inline]
    pub fn accept(&mut self) {
        self.retries.pop().unwrap();
    }

    fn retry<'s, R: Output<'s>>(&mut self, s: &mut State<'_, 's, R>) -> Option<usize> {
        // A text exclusion can reject a branch after it selected a label.
        self.label = None;
        while let Some(retry) = self.retries.pop() {
            if let Some(target) = retry.target {
                self.calls.truncate(retry.depth);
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
        s.rewind(self.retries.pop().unwrap().mark);
        if positive { Ok(()) } else { Err(s.miss()) }
    }

    pub fn repeat<'s, R: Output<'s>>(
        &mut self,
        s: &mut State<'_, 's, R>,
        operand: usize,
        after: usize,
    ) -> Result<usize, ReduceError<R::Error>> {
        let retry = self.retries.last_mut().unwrap();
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
