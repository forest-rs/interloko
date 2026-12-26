//! File coordinates for independently parsed regions. Each weight is the
//! record length plus its preceding gap. Gaps need no separate storage.

use crate::Span;
use alloc::vec::Vec;

#[derive(Default)]
pub(super) struct Positions {
    // Fenwick tree over all but the last end. Holding the total separately
    // makes overflow checks constant time and a one-region document inline.
    entries: Vec<Entry>,
    end: usize,
}

// Sequential reads use widths directly. Random access uses the block sums.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Entry {
    width: usize,
    sum: usize,
}

impl Positions {
    pub fn rebuild(&mut self, spans: &[Span]) {
        self.entries.clear();
        self.end = spans.last().map_or(0, |span| span.end);
        // The input already contains prefix sums, so construct each block
        // directly from its two endpoints.
        let mut previous = 0;
        self.entries.extend((1..spans.len()).map(|i| {
            let before = i & (i - 1);
            let end = spans[i - 1].end;
            let width = end - previous;
            previous = end;
            Entry {
                width,
                sum: end - spans[..before].last().map_or(0, |span| span.end),
            }
        }));
    }

    pub fn compact(&mut self) {
        self.entries.shrink_to_fit();
    }

    pub fn end(&self, index: usize) -> usize {
        if index == self.entries.len() {
            return self.end;
        }
        let mut i = index + 1;
        let mut end = 0;
        while i != 0 {
            end += self.entries[i - 1].sum;
            i &= i - 1;
        }
        end
    }

    // Walk the stored widths, then yield the total. For an empty document
    // the zip with the region slice stops before reading that final zero.
    pub fn ends(&self) -> impl ExactSizeIterator<Item = usize> {
        let mut end = 0;
        let mut entries = self.entries.iter();
        (0..entries.len() + 1).map(move |_| {
            if let Some(entry) = entries.next() {
                end += entry.width;
                end
            } else {
                self.end
            }
        })
    }

    // Find the first end >= the start of an insertion, or > the start
    // of a nonempty edit. Fall back to the final region if no indexed end
    // qualifies. The caller checks the candidate's actual text.
    pub fn candidate(&self, removed: Span) -> usize {
        let mut count = 0;
        let mut end = 0;
        let mut step = (self.entries.len() + 1).next_power_of_two() / 2;
        while step > 0 {
            let next = count + step;
            if next <= self.entries.len() {
                let at = end + self.entries[next - 1].sum;
                if at < removed.start || (at == removed.start && !removed.is_empty()) {
                    count = next;
                    end = at;
                }
            }
            step >>= 1;
        }
        count
    }

    // Every affected block contains the old text and is bounded by the
    // final end. Check that end before touching any of the blocks.
    pub fn prepare_resize(
        &mut self,
        index: usize,
        old: usize,
        new: usize,
    ) -> Option<impl FnOnce() + '_> {
        let end = (self.end - old).checked_add(new)?;
        Some(move || {
            if old == new {
                return;
            }
            self.end = end;
            if let Some(entry) = self.entries.get_mut(index) {
                entry.width = entry.width - old + new;
            }
            let mut i = index;
            while i < self.entries.len() {
                self.entries[i].sum = self.entries[i].sum - old + new;
                i |= i + 1;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resizing_the_first_of_fifty_thousand_records_only_updates_its_ancestors() {
        let mut positions = Positions::default();
        let spans: Vec<_> = (0..50_000).map(|i| Span::new(i * 3, i * 3 + 2)).collect();
        positions.rebuild(&spans);
        let before = positions.entries.clone();
        let apply = positions.prepare_resize(0, 2, 3).unwrap();
        apply();
        for (i, &old) in before.iter().enumerate() {
            assert_eq!(positions.entries[i].width - old.width, usize::from(i == 0));
            assert_eq!(
                positions.entries[i].sum - old.sum,
                usize::from((i + 1).is_power_of_two())
            );
        }
        assert_eq!(positions.end(49_999), 150_000);
        let apply = positions.prepare_resize(0, 3, 2).unwrap();
        apply();
        assert_eq!(positions.entries, before);
        assert_eq!(positions.end(49_999), 149_999);
    }

    #[test]
    fn random_access_iteration_and_lookup_follow_the_same_prefix_sums() {
        let mut positions = Positions::default();
        for count in [1, 2, 3, 7, 8, 9, 63, 64, 65] {
            let mut ends: Vec<_> = (0..count).map(|i| i / 3 * 4).collect();
            positions.rebuild(
                &ends
                    .iter()
                    .map(|&end| Span::new(end, end))
                    .collect::<Vec<_>>(),
            );
            if count == 1 {
                assert_eq!(positions.entries.capacity(), 0);
            }
            for index in (0..count).rev() {
                let apply = positions.prepare_resize(index, 0, index % 5).unwrap();
                apply();
                for end in &mut ends[index..] {
                    *end += index % 5;
                }
                assert!(positions.ends().eq(ends.iter().copied()));
                for (i, &end) in ends.iter().enumerate() {
                    assert_eq!(positions.end(i), end);
                }
                for start in 0..=*ends.last().unwrap() {
                    for width in [0, 1] {
                        let target = ends.partition_point(|&end| end < start + width);
                        assert_eq!(
                            positions.candidate(Span::new(start, start + width)),
                            target.min(count - 1)
                        );
                    }
                }
            }
        }
    }
}
