//! A sequence of small pages. Internal nodes count both records and bytes,
//! so an edit can move every later record by changing one path to the root.
//! The AVL height bound also bounds recursion independently of grammar depth.

use super::{Record, Span};
use alloc::{boxed::Box, vec::Vec};
use core::ops::Range;

// A page built from a snapshot can grow locally before it must split.
const TARGET: usize = 32;
const PAGE: usize = 40;

pub(super) struct Row<'g> {
    // Includes the preceding host-owned gap. Independent of the page base.
    pub width: usize,
    pub region: Record<'g>,
}

enum Body<'g> {
    Leaf(Vec<Row<'g>>),
    Branch(Box<[Pages<'g>; 2]>),
}

pub(super) struct Pages<'g> {
    body: Body<'g>,
    count: usize,
    width: usize,
    height: usize,
}

impl Default for Pages<'_> {
    fn default() -> Self {
        Self::leaf(Vec::new())
    }
}

impl<'g> Pages<'g> {
    pub fn len(&self) -> usize {
        self.count
    }

    fn leaf(rows: Vec<Row<'g>>) -> Self {
        Self {
            count: rows.len(),
            width: rows.iter().map(|r| r.width).sum(),
            height: 0,
            body: Body::Leaf(rows),
        }
    }

    fn pair(left: Self, right: Self) -> Self {
        debug_assert!(left.height.abs_diff(right.height) <= 1);
        Self {
            count: left.count + right.count,
            width: left.width + right.width,
            height: 1 + left.height.max(right.height),
            body: Body::Branch(Box::new([left, right])),
        }
    }

    // Fill pages directly, without a second, document-sized staging vector.
    pub fn build<E>(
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

    fn children(self) -> [Self; 2] {
        let Body::Branch(children) = self.body else {
            unreachable!("positive height")
        };
        *children
    }

    // Join down the taller spine. On return one child may have grown
    // by one level. Rotate once, or twice for an inward-leaning child.
    fn join(left: Self, right: Self) -> Self {
        if left.count == 0 {
            return right;
        }
        if right.count == 0 {
            return left;
        }
        if left.height > right.height + 1 {
            let [a, b] = left.children();
            let tail = Self::join(b, right);
            if tail.height > a.height + 1 {
                let [b, c] = tail.children();
                if b.height > c.height {
                    let [x, y] = b.children();
                    return Self::pair(Self::pair(a, x), Self::pair(y, c));
                }
                return Self::pair(Self::pair(a, b), c);
            }
            return Self::pair(a, tail);
        }
        if right.height > left.height + 1 {
            let [b, c] = right.children();
            let head = Self::join(left, b);
            if head.height > c.height + 1 {
                let [a, b] = head.children();
                if b.height > a.height {
                    let [x, y] = b.children();
                    return Self::pair(Self::pair(a, x), Self::pair(y, c));
                }
                return Self::pair(a, Self::pair(b, c));
            }
            return Self::pair(head, c);
        }
        if left.height == 0 && right.height == 0 && left.count + right.count <= PAGE {
            let (Body::Leaf(mut a), Body::Leaf(b)) = (left.body, right.body) else {
                unreachable!()
            };
            a.extend(b);
            return Self::leaf(a);
        }
        Self::pair(left, right)
    }

    fn split(self, at: usize) -> (Self, Self) {
        if at == 0 {
            return (Self::default(), self);
        }
        if at == self.count {
            return (self, Self::default());
        }
        match self.body {
            Body::Leaf(mut rows) => {
                let right = rows.split_off(at);
                (Self::leaf(rows), Self::leaf(right))
            }
            Body::Branch(children) => {
                let [left, right] = *children;
                if at < left.count {
                    let (a, b) = left.split(at);
                    (a, Self::join(b, right))
                } else {
                    let (a, b) = right.split(at - left.count);
                    (Self::join(left, a), b)
                }
            }
        }
    }

    // Avoid allocating a new spine when the entire seam fits one page.
    // A deletion that empties a leaf must go through split/join instead.
    fn local(
        &mut self,
        range: Range<usize>,
        added: &mut Vec<Row<'g>>,
        following: Option<usize>,
    ) -> bool {
        match &mut self.body {
            Body::Leaf(rows) => {
                let count = rows.len() - range.len() + added.len();
                if count == 0 || count > PAGE {
                    return false;
                }
                if let Some(width) = following {
                    rows[range.end].width = width;
                }
                rows.splice(range, added.drain(..));
                self.count = count;
                self.width = rows.iter().map(|r| r.width).sum();
            }
            Body::Branch(children) => {
                let [left, right] = children.as_mut();
                let mid = left.count;
                let fits = if range.start >= mid {
                    right.local(range.start - mid..range.end - mid, added, following)
                } else if range.end < mid || (range.end == mid && following.is_none()) {
                    left.local(range, added, following)
                } else {
                    false
                };
                if !fits {
                    return false;
                }
                self.count = left.count + right.count;
                self.width = left.width + right.width;
            }
        }
        true
    }

    pub fn splice(&mut self, range: Range<usize>, mut added: Self, following: Option<usize>) {
        if self.count != 0
            && let Body::Leaf(rows) = &mut added.body
            && self.local(range.clone(), rows, following)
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
    pub fn edit_one<R>(&mut self, index: usize, f: impl FnOnce(&mut Row<'g>) -> R) -> R {
        match &mut self.body {
            Body::Leaf(rows) => {
                let row = &mut rows[index];
                let old = row.width;
                let result = f(row);
                self.width = self.width - old + row.width;
                result
            }
            Body::Branch(children) => {
                let [left, right] = children.as_mut();
                let result = if index < left.count {
                    left.edit_one(index, f)
                } else {
                    right.edit_one(index - left.count, f)
                };
                self.width = left.width + right.width;
                result
            }
        }
    }

    // Visit only pages intersecting the range. Recompute sums on the way out.
    pub fn edit(&mut self, range: Range<usize>, f: &mut impl FnMut(&mut Row<'g>)) {
        if range.is_empty() {
            return;
        }
        match &mut self.body {
            Body::Leaf(rows) => {
                for row in &mut rows[range] {
                    f(row);
                }
                self.width = rows.iter().map(|r| r.width).sum();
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
                self.width = left.width + right.width;
            }
        }
    }

    pub fn compact(&mut self) {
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

    pub fn get(&self, mut index: usize) -> Option<(&Record<'g>, usize)> {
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
                        at += left.width;
                        index -= left.count;
                        node = right;
                    }
                }
            }
        }
    }

    // At a shared boundary consider the left side for insertions and
    // the right side for deletions. The caller checks actual containment.
    pub fn candidate(&self, removed: Span) -> usize {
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
                    if before(at + left.width) {
                        at += left.width;
                        index += left.count;
                        node = right;
                    } else {
                        node = left;
                    }
                }
            }
        }
    }

    pub fn iter<const REVERSE: bool>(&self) -> impl ExactSizeIterator<Item = &Row<'g>> {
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
