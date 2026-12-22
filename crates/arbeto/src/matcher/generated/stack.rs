//! Continuations for generated rules whose call depth depends on input.
//! Only jumps, calls and retry targets need a resume point. Straight-line
//! code and calls to bounded leaves execute directly in the generated block.

use super::{Mark, Origin, Output, ReduceError, State, Step};
use alloc::vec::Vec;
use core::num::NonZeroUsize;

const DONE: usize = usize::MAX;

struct Call {
    entry: usize,
    resume: usize,
    start: Mark,
    emit: bool,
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
    // The compiler only forwards labels through the final, infallible
    // suffix of a rule. No child call can intervene before finish.
    origin: Option<Origin>,
    label: Option<&'static str>,
}

impl<'s, R: Output<'s>> State<'_, 's, R> {
    pub fn drive<const BRANCH: bool>(
        &mut self,
        stack: &mut Stack,
        entry: usize,
        emit: bool,
        step: impl Fn(&mut Self, &mut Stack, usize) -> Result<usize, ReduceError<R::Error>>,
    ) -> Step<R::Error> {
        // A failed parse may have exited with calls and retries pending.
        // The stacks only hold marks, offsets and static grammar metadata.
        stack.calls.clear();
        stack.retries.clear();
        stack.origin = None;
        stack.label = None;
        let mut pc = stack.call::<_, false, BRANCH>(self, entry, DONE, emit)?;
        while pc != DONE {
            pc = match step(self, stack, pc) {
                Ok(next) => next,
                Err(error @ ReduceError::NoMatch { .. }) => stack.retry(self).ok_or(error)?,
                Err(error) => return Err(error),
            };
        }
        Ok(())
    }
}

impl Stack {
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
        });
        Ok(entry)
    }

    #[inline]
    pub fn emit(&self) -> bool {
        self.calls.last().unwrap().emit
    }

    #[inline]
    pub fn origin(&mut self, origin: Origin) {
        self.origin = Some(origin);
    }

    #[inline]
    pub fn label(&mut self, label: &'static str) {
        self.label = Some(label);
    }

    #[inline]
    pub fn finish<'s, R: Output<'s>, const SPLICE: bool>(
        &mut self,
        s: &mut State<'_, 's, R>,
        name: &'static str,
        default: Origin,
    ) -> Result<usize, ReduceError<R::Error>> {
        let frame = self.calls.pop().unwrap();
        let origin = self.origin.take().unwrap_or(default);
        let label = self.label.take();
        if frame.emit && !(SPLICE && R::SYNTAX) {
            s.finish(frame.start, name, origin, label, false)?;
        }
        Ok(frame.resume)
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

    #[inline]
    pub fn accept(&mut self) {
        self.retries.pop().unwrap();
    }

    fn retry<'s, R: Output<'s>>(&mut self, s: &mut State<'_, 's, R>) -> Option<usize> {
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
