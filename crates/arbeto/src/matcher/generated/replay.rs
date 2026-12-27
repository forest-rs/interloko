//! Cache selected outcomes for syntax and reduction retries. For reductions,
//! retain a bounded suffix of output-producing callbacks. Backtracking
//! truncates that journal just as it truncates the destination.
use super::{Mark, Origin, Output, ReduceError, State};
use alloc::vec::Vec;

#[derive(Clone, Copy)]
struct Record {
    rule: &'static str,
    label: Option<&'static (usize, &'static str)>,
    origin: Origin,
    start: usize,
    end: usize,
    children: usize,
}

// A slot belongs to one cycle-free rule and one input. Failure has
// no end position. A successful rule can also have no output.
pub(in crate::matcher) struct Slot<T> {
    start: usize,
    end: Option<usize>,
    pub(in crate::matcher) records: Vec<T>,
}

pub(in crate::matcher) enum Hit {
    Failed,
    Matched { end: usize, count: usize },
}

impl<T: Copy> Slot<T> {
    pub(in crate::matcher) fn reset(&mut self) {
        self.start = usize::MAX;
        self.records.clear();
    }

    pub(in crate::matcher) fn probe(&self, pos: usize) -> Option<Hit> {
        (self.start == pos).then_some(match self.end {
            Some(end) => Hit::Matched {
                end,
                count: self.records.len(),
            },
            None => Hit::Failed,
        })
    }

    pub(in crate::matcher) fn store(
        slots: &mut Vec<Self>,
        slot: usize,
        start: usize,
        end: Option<usize>,
        records: &[T],
    ) -> bool {
        if slot >= slots.len() {
            slots.resize_with(slot + 1, || Self {
                start: usize::MAX,
                end: None,
                records: Vec::new(),
            });
        }
        let saved = &mut slots[slot];
        let fresh = saved.start == usize::MAX;
        saved.start = start;
        saved.end = end;
        saved.records.clear();
        saved.records.extend_from_slice(records);
        fresh
    }
}

/// Reusable scratch for generated reductions with shared prefixes.
#[derive(Default)]
pub struct Reductions {
    first: usize,
    recent: Vec<Record>,
    slots: Vec<Slot<Record>>,
}

impl Reductions {
    pub(super) fn reset(&mut self, initial: usize) {
        self.first = initial;
        self.recent.clear();
        for slot in &mut self.slots {
            slot.reset();
        }
    }

    pub(super) fn rewind(&mut self, mark: usize) {
        self.recent.truncate(mark.saturating_sub(self.first));
        self.first = self.first.min(mark);
    }

    fn append(&mut self, before: usize, record: Record) {
        // Forget older matches in one step instead of moving a sliding
        // window. A match crossing this boundary simply runs again.
        if self.recent.len() == 512 {
            self.first = before;
            self.recent.clear();
        }
        self.recent.push(record);
    }

    pub(super) fn remember(&mut self, slot: usize, start: Mark, end: Option<usize>) {
        if end.is_none() {
            Slot::store(&mut self.slots, slot, start.pos, None, &[]);
            return;
        }
        let Some(from) = start.output.checked_sub(self.first) else {
            return;
        };
        let Some(records) = self.recent.get(from..) else {
            return;
        };
        Slot::store(&mut self.slots, slot, start.pos, end, records);
    }
}

impl<'s, R: Output<'s>> State<'_, 's, R> {
    #[inline]
    pub(super) fn replay(&mut self, slot: usize) -> Result<bool, ReduceError<R::Error>> {
        let hit = if let Some(tree) = self.out.tree() {
            tree.replay(slot, self.pos)
        } else {
            self.reductions
                .as_ref()
                .and_then(|r| r.slots.get(slot))
                .and_then(|slot| slot.probe(self.pos))
        };
        let (end, count) = match hit {
            None => return Ok(false),
            Some(Hit::Failed) => {
                // The original failure already updated the farthest offset.
                self.charge(1)?;
                return Err(self.miss());
            }
            Some(Hit::Matched { end, count }) => (end, count),
        };
        if R::SYNTAX {
            self.charge(count.max(1))?;
        } else {
            self.charge(1 + count)?;
            self.replay_output(slot, count)?;
        }
        self.pos = end;
        Ok(true)
    }

    fn replay_output(&mut self, slot: usize, count: usize) -> Result<(), ReduceError<R::Error>> {
        // Rebase child marks onto the new caller. Replaying through finish
        // also records these values for an enclosing shared prefix.
        for i in 0..count {
            let r = self.reductions.as_ref().unwrap().slots[slot].records[i];
            let mark = Mark {
                pos: r.start,
                output: self.out.mark() - r.children,
            };
            self.pos = r.end;
            self.finish(mark, r.rule, r.origin, r.label, false)?;
        }
        Ok(())
    }

    pub(super) fn record(
        &mut self,
        before: usize,
        mark: Mark,
        rule: &'static str,
        origin: Origin,
        label: Option<&'static (usize, &'static str)>,
    ) {
        if let Some(reductions) = &mut self.reductions
            && self.out.mark() != before
        {
            reductions.append(
                before,
                Record {
                    rule,
                    label,
                    origin,
                    start: mark.pos,
                    end: self.pos,
                    children: before - mark.output,
                },
            );
        }
    }
}
