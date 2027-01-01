//! Balanced pages for sequences whose entries have additive measures.
//! A split or join only rewrites the two boundary paths. AVL height
//! bounds recursion independently of input size and grammar depth.

use alloc::{boxed::Box, vec::Vec};
use core::ops::Range;

pub(crate) trait Measured: Sized {
    type Sum: Copy + core::fmt::Debug;
    const CAPACITY: usize;
    fn measure(rows: &[Self]) -> Self::Sum;
    fn combine(left: Self::Sum, right: Self::Sum) -> Self::Sum;
}

#[derive(Debug)]
pub(crate) enum Body<T: Measured> {
    Leaf(Vec<T>),
    Branch(Box<[Tree<T>; 2]>),
}

#[derive(Debug)]
pub(crate) struct Tree<T: Measured> {
    pub(crate) body: Body<T>,
    pub(crate) count: usize,
    pub(crate) sum: T::Sum,
    height: usize,
}

impl<T: Measured> Default for Tree<T> {
    fn default() -> Self {
        Self::leaf(Vec::new())
    }
}

impl<T: Measured> Tree<T> {
    pub(crate) fn len(&self) -> usize {
        self.count
    }

    // Let small pages grow geometrically. Once doubling would exceed
    // the page limit, reserve only the space this leaf can ever use.
    pub(crate) fn reserve_leaf(rows: &mut Vec<T>, new_len: usize) {
        debug_assert!(new_len <= T::CAPACITY);
        if new_len > rows.capacity() && rows.capacity() > T::CAPACITY / 2 {
            rows.reserve_exact(T::CAPACITY - rows.len());
        }
    }

    pub(crate) fn leaf(rows: Vec<T>) -> Self {
        Self {
            count: rows.len(),
            sum: T::measure(&rows),
            height: 0,
            body: Body::Leaf(rows),
        }
    }

    pub(crate) fn pair(left: Self, right: Self) -> Self {
        debug_assert!(left.height.abs_diff(right.height) <= 1);
        Self {
            count: left.count + right.count,
            sum: T::combine(left.sum, right.sum),
            height: 1 + left.height.max(right.height),
            body: Body::Branch(Box::new([left, right])),
        }
    }

    // Build from a stream whose length is unknown. Combine adjacent
    // equal-height trees as they arrive, keeping one per height.
    pub(crate) fn from_leaves(rows: impl Iterator<Item = Vec<T>>) -> Self {
        let mut leaves = rows.map(Self::leaf);
        let Some(mut tree) = leaves.next() else {
            return Self::default();
        };
        let mut stack = Vec::<Self>::new();
        for leaf in leaves {
            stack.push(tree);
            tree = leaf;
            while stack.last().is_some_and(|left| left.height == tree.height) {
                tree = Self::pair(stack.pop().unwrap(), tree);
            }
        }
        while let Some(left) = stack.pop() {
            tree = Self::join(left, tree);
        }
        tree
    }

    // Try an edit inside one page. A rejected edit must leave the rows
    // untouched. A successful edit must preserve a nonempty page.
    pub(crate) fn edit_leaf(
        &mut self,
        range: Range<usize>,
        edit: impl FnOnce(&mut Vec<T>, Range<usize>, &mut T::Sum) -> bool,
    ) -> bool {
        match &mut self.body {
            Body::Leaf(rows) => {
                if !edit(rows, range, &mut self.sum) {
                    return false;
                }
                debug_assert!(!rows.is_empty() && rows.len() <= T::CAPACITY);
                self.count = rows.len();
            }
            Body::Branch(children) => {
                let [left, right] = children.as_mut();
                let mid = left.count;
                let fits = if range.start >= mid {
                    right.edit_leaf(range.start - mid..range.end - mid, edit)
                } else if range.end <= mid {
                    left.edit_leaf(range, edit)
                } else {
                    false
                };
                if !fits {
                    return false;
                }
                self.count = left.count + right.count;
                self.sum = T::combine(left.sum, right.sum);
            }
        }
        true
    }

    fn children(self) -> [Self; 2] {
        let Body::Branch(children) = self.body else {
            unreachable!("positive height")
        };
        *children
    }

    // Join down the taller spine. On return one child may have grown
    // by one level. Rotate once, or twice for an inward-leaning child.
    pub(crate) fn join(left: Self, right: Self) -> Self {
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
        if left.height == 0 && right.height == 0 && left.count + right.count <= T::CAPACITY {
            let (Body::Leaf(mut a), Body::Leaf(b)) = (left.body, right.body) else {
                unreachable!()
            };
            Self::reserve_leaf(&mut a, left.count + right.count);
            a.extend(b);
            return Self::leaf(a);
        }
        Self::pair(left, right)
    }

    pub(crate) fn split(self, at: usize) -> (Self, Self) {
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
}
