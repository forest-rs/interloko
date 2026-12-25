//! File coordinates for independently parsed regions. Each weight is the
//! record length plus its preceding gap. Gaps need no separate storage.

use crate::Span;
use alloc::vec::Vec;

#[derive(Default)]
pub(super) struct Positions {
    // Fenwick tree over all but the last end. Holding the total separately
    // makes overflow checks constant time and a one-region document inline.
    sums: Vec<usize>,
    end: usize,
}

impl Positions {
    pub fn rebuild(&mut self, spans: &[Span]) {
        self.sums.clear();
        self.end = spans.last().map_or(0, |span| span.end);
        // The input already contains prefix sums, so construct each block
        // directly from its two endpoints.
        self.sums.extend((1..spans.len()).map(|i| {
            let before = i & (i - 1);
            spans[i - 1].end - spans[..before].last().map_or(0, |span| span.end)
        }));
    }

    pub fn compact(&mut self) {
        self.sums.shrink_to_fit();
    }

    pub fn end(&self, index: usize) -> usize {
        if index == self.sums.len() {
            return self.end;
        }
        let mut i = index + 1;
        let mut end = 0;
        while i != 0 {
            end += self.sums[i - 1];
            i &= i - 1;
        }
        end
    }

    // To advance one record, subtract the earlier siblings in its block.
    // Each sibling is subtracted at most once in a full walk.
    pub fn next_end(&self, index: usize, previous: usize) -> usize {
        let Some(&block) = self.sums.get(index) else {
            return self.end;
        };
        let before = (index + 1) & index;
        let mut width = block;
        let mut j = index;
        while j > before {
            width -= self.sums[j - 1];
            j &= j - 1;
        }
        previous + width
    }

    // Find the first end >= the start of an insertion, or > the start
    // of a nonempty edit. Fall back to the final region if no indexed end
    // qualifies. The caller checks the candidate's actual text.
    pub fn candidate(&self, removed: Span) -> usize {
        let mut count = 0;
        let mut end = 0;
        let mut step = (self.sums.len() + 1).next_power_of_two() / 2;
        while step > 0 {
            let next = count + step;
            if next <= self.sums.len() {
                let at = end + self.sums[next - 1];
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
    pub fn resize(&mut self, index: usize, old: usize, new: usize) -> Option<()> {
        self.end = (self.end - old).checked_add(new)?;
        let mut i = index;
        while i < self.sums.len() {
            self.sums[i] = self.sums[i] - old + new;
            i |= i + 1;
        }
        Some(())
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
        let before = positions.sums.clone();
        positions.resize(0, 2, 3).unwrap();
        for (i, &old) in before.iter().enumerate() {
            assert_eq!(
                positions.sums[i] - old,
                usize::from((i + 1).is_power_of_two())
            );
        }
        assert_eq!(positions.end(49_999), 150_000);
        positions.resize(0, 3, 2).unwrap();
        assert_eq!(positions.sums, before);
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
                assert_eq!(positions.sums.capacity(), 0);
            }
            for index in (0..count).rev() {
                positions.resize(index, 0, index % 5).unwrap();
                for end in &mut ends[index..] {
                    *end += index % 5;
                }
                let mut previous = 0;
                for (i, &end) in ends.iter().enumerate() {
                    assert_eq!(positions.end(i), end);
                    assert_eq!(positions.next_end(i, previous), end);
                    previous = end;
                }
                for start in 0..=previous {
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
