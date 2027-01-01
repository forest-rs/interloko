//! A sequence of small pages. Nodes count records, errors and bytes,
//! so an edit can move every later record by changing one path to the root.
//! The AVL height bound also bounds recursion independently of grammar depth.

use super::{Record, RegionView, Span};
use crate::pages::{Body, Measured, Tree};
use alloc::vec::Vec;
use core::ops::Range;

// A page built from a snapshot can grow locally before it must split.
const TARGET: usize = 32;
const PAGE: usize = 40;

pub(super) struct Row<'g> {
    // Includes the preceding host-owned gap. Independent of the page base.
    pub width: usize,
    pub region: Record<'g>,
}

#[derive(Clone, Copy)]
pub(super) enum Query {
    Errors,
    Window(Span),
}

pub(super) type Pages<'g> = Tree<Row<'g>>;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Totals {
    width: usize,
    errors: usize,
}

impl Measured for Row<'_> {
    type Sum = Totals;
    const CAPACITY: usize = PAGE;

    fn measure(rows: &[Self]) -> Totals {
        rows.iter().fold(Totals::default(), |sum, row| Totals {
            width: sum.width + row.width,
            errors: sum.errors + usize::from(row.region.has_errors()),
        })
    }

    fn combine(left: Totals, right: Totals) -> Totals {
        Totals {
            width: left.width + right.width,
            errors: left.errors + right.errors,
        }
    }
}

impl<'g> Pages<'g> {
    pub(super) fn error_count(&self) -> usize {
        self.sum.errors
    }

    // Fill pages directly, without a second, document-sized staging vector.
    pub(super) fn build<E>(
        count: usize,
        next: &mut impl FnMut() -> Result<Row<'g>, E>,
    ) -> Result<Self, E> {
        if count <= TARGET {
            let mut rows = Vec::with_capacity(count);
            for _ in 0..count {
                rows.push(next()?);
            }
            return Ok(Self::leaf(rows));
        }
        let left = count.div_ceil(TARGET) / 2 * TARGET;
        Ok(Self::pair(
            Self::build(left, next)?,
            Self::build(count - left, next)?,
        ))
    }

    pub(super) fn splice(
        &mut self,
        range: Range<usize>,
        mut added: Self,
        following: Option<usize>,
    ) {
        // Keep a small edit local if the entire seam fits on one page.
        if self.count != 0
            && let Body::Leaf(incoming) = &mut added.body
            && self.edit_leaf(range.clone(), |rows, range, sum| {
                let count = rows.len() - range.len() + incoming.len();
                if count == 0 || count > PAGE {
                    return false;
                }
                if let Some(width) = following {
                    let Some(next) = rows.get_mut(range.end) else {
                        return false;
                    };
                    next.width = width;
                }
                Self::reserve_leaf(rows, count);
                rows.splice(range, incoming.drain(..));
                *sum = Row::measure(rows);
                true
            })
        {
            return;
        }
        let (left, rest) = core::mem::take(self).split(range.start);
        let (_, mut right) = rest.split(range.len());
        if let Some(width) = following {
            right.edit_one(0, |row| row.width = width);
        }
        *self = Self::join(Self::join(left, added), right);
    }

    // The typing path changes one row without splitting a page or
    // summing unrelated widths. Only its ancestors need the delta.
    pub(super) fn edit_one<R>(&mut self, index: usize, f: impl FnOnce(&mut Row<'g>) -> R) -> R {
        match &mut self.body {
            Body::Leaf(rows) => {
                let row = &mut rows[index];
                let old = row.width;
                let had_errors = row.region.has_errors();
                let result = f(row);
                self.sum.width = self.sum.width - old + row.width;
                self.sum.errors = self.sum.errors - usize::from(had_errors)
                    + usize::from(row.region.has_errors());
                result
            }
            Body::Branch(children) => {
                let [left, right] = children.as_mut();
                let result = if index < left.count {
                    left.edit_one(index, f)
                } else {
                    right.edit_one(index - left.count, f)
                };
                self.sum = Row::combine(left.sum, right.sum);
                result
            }
        }
    }

    // Visit only pages intersecting the range. Recompute sums on the way out.
    pub(super) fn edit(&mut self, range: Range<usize>, f: &mut impl FnMut(&mut Row<'g>)) {
        if range.is_empty() {
            return;
        }
        match &mut self.body {
            Body::Leaf(rows) => {
                for row in &mut rows[range] {
                    f(row);
                }
                self.sum = Row::measure(rows);
            }
            Body::Branch(children) => {
                let [left, right] = children.as_mut();
                let mid = left.count;
                if range.start < mid {
                    left.edit(range.start..range.end.min(mid), f);
                }
                if range.end > mid {
                    right.edit(range.start.saturating_sub(mid)..range.end - mid, f);
                }
                self.sum = Row::combine(left.sum, right.sum);
            }
        }
    }

    pub(super) fn compact(&mut self) {
        match &mut self.body {
            Body::Leaf(rows) => {
                rows.shrink_to_fit();
                for row in rows {
                    row.region.tree.compact();
                    if let Some(details) = &mut row.region.details {
                        details.index.compact();
                    }
                }
            }
            Body::Branch(children) => {
                for child in children.iter_mut() {
                    child.compact();
                }
            }
        }
    }

    pub(super) fn get(&self, mut index: usize) -> Option<(&Record<'g>, usize)> {
        if index >= self.count {
            return None;
        }
        let mut at = 0;
        let mut node = self;
        loop {
            match &node.body {
                Body::Leaf(rows) => {
                    at += rows[..=index].iter().map(|r| r.width).sum::<usize>();
                    return Some((&rows[index].region, at));
                }
                Body::Branch(children) => {
                    let [left, right] = children.as_ref();
                    if index < left.count {
                        node = left;
                    } else {
                        at += left.sum.width;
                        index -= left.count;
                        node = right;
                    }
                }
            }
        }
    }

    // At a shared boundary consider the left side for insertions and
    // the right side for deletions. The caller checks actual containment.
    pub(super) fn candidate(&self, removed: Span) -> usize {
        let before = |end| end < removed.start || (end == removed.start && !removed.is_empty());
        let mut node = self;
        let mut index = 0;
        let mut at = 0;
        loop {
            match &node.body {
                Body::Leaf(rows) => {
                    for row in rows {
                        at += row.width;
                        if !before(at) {
                            break;
                        }
                        index += 1;
                    }
                    return index;
                }
                Body::Branch(children) => {
                    let [left, right] = children.as_ref();
                    if before(at + left.sum.width) {
                        at += left.sum.width;
                        index += left.count;
                        node = right;
                    } else {
                        node = left;
                    }
                }
            }
        }
    }

    // One pending sibling per level plus the current node. The minimum
    // leaf count doubles every two AVL levels, so this also fits usize::MAX
    // records. The byte count includes skipped pages in traversal order.
    fn selected_pages(&self, query: Query) -> impl Iterator<Item = (usize, &[Row<'g>])> {
        let mut stack = [self; 2 * usize::BITS as usize];
        let mut depth = 1_usize;
        let mut bytes = 0;
        core::iter::from_fn(move || {
            loop {
                depth = depth.checked_sub(1)?;
                let node = stack[depth];
                let visit = match query {
                    Query::Errors => node.sum.errors != 0,
                    Query::Window(span) => span
                        .intersect(Span::new(bytes, bytes + node.sum.width))
                        .is_some(),
                };
                if !visit {
                    bytes += node.sum.width;
                    continue;
                }
                match &node.body {
                    Body::Leaf(rows) => {
                        let start = bytes;
                        bytes += node.sum.width;
                        return Some((start, rows.as_slice()));
                    }
                    Body::Branch(children) => {
                        stack[depth] = &children[1];
                        stack[depth + 1] = &children[0];
                        depth += 2;
                    }
                }
            }
        })
    }

    pub(super) fn selected(&self, query: Query) -> impl Iterator<Item = RegionView<'_, 'g>> {
        self.selected_pages(query).flat_map(move |(mut end, rows)| {
            rows.iter().filter_map(move |row| {
                end += row.width;
                let view = row.region.view(end);
                let matches = match query {
                    Query::Errors => view.has_errors(),
                    Query::Window(span) => span.intersect(Span::new(view.offset, end)).is_some(),
                };
                matches.then_some(view)
            })
        })
    }

    // Full snapshot comparisons also walk backwards. They need neither
    // offsets nor filtering, just a cursor over every row.
    pub(super) fn iter<const REVERSE: bool>(&self) -> impl ExactSizeIterator<Item = &Row<'g>> {
        // The minimum leaf count doubles every two AVL levels.
        // One deferred sibling per level fits even for usize::MAX rows.
        let mut stack = [self; 2 * usize::BITS as usize];
        let mut depth = 0;
        let mut node = self;
        let mut page = [].iter();
        (0..self.count).map(move |_| {
            loop {
                if let Some(row) = if REVERSE {
                    page.next_back()
                } else {
                    page.next()
                } {
                    return row;
                }
                while let Body::Branch(children) = &node.body {
                    stack[depth] = &children[usize::from(!REVERSE)];
                    depth += 1;
                    node = &children[usize::from(REVERSE)];
                }
                let Body::Leaf(rows) = &node.body else {
                    unreachable!()
                };
                page = rows.iter();
                if depth > 0 {
                    depth -= 1;
                    node = stack[depth];
                }
            }
        })
    }
}
