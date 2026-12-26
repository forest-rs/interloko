//! Retain a bounded suffix of output-producing reductions. Marks are
//! indices in an append-only destination, so backtracking truncates the
//! journal just as it truncates the destination. No input is borrowed.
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

#[derive(Default)]
struct Slot {
    start: usize,
    end: usize,
    records: Vec<Record>,
}

/// Reusable scratch for generated reductions with shared prefixes.
#[derive(Default)]
pub struct Reductions {
    first: usize,
    recent: Vec<Record>,
    slots: Vec<Slot>,
}

impl Reductions {
    pub(super) fn reset(&mut self, initial: usize) {
        self.first = initial;
        self.recent.clear();
        for slot in &mut self.slots {
            slot.start = usize::MAX;
            slot.records.clear();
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

    pub(super) fn remember(&mut self, slot: usize, start: Mark, end: usize) {
        let Some(from) = start.output.checked_sub(self.first) else {
            return;
        };
        let Some(records) = self.recent.get(from..) else {
            return;
        };
        if slot >= self.slots.len() {
            self.slots.resize_with(slot + 1, || Slot {
                start: usize::MAX,
                ..Slot::default()
            });
        }
        let hit = &mut self.slots[slot];
        hit.start = start.pos;
        hit.end = end;
        hit.records.clear();
        hit.records.extend_from_slice(records);
    }
}

impl<'s, R: Output<'s>> State<'_, 's, R> {
    pub(super) fn replay_output(&mut self, slot: usize) -> Result<bool, ReduceError<R::Error>> {
        let Some(hit) = self
            .reductions
            .as_deref()
            .and_then(|r| r.slots.get(slot))
            .filter(|h| h.start == self.pos)
        else {
            return Ok(false);
        };
        let (end, count) = (hit.end, hit.records.len());
        self.charge(1 + count)?;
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
        self.pos = end;
        Ok(true)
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
