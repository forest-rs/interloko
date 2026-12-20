//! Minimum byte counts for finite derivations. Choices take the minimum,
//! sequences add, and no rule is assumed to have a finite derivation until
//! a seed reaches it. A recursive cycle alone therefore cannot prove zero.

use alloc::{collections::BinaryHeap, vec::Vec};
use core::cmp::Reverse;
use core::num::NonZeroUsize;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Width(usize);

#[derive(Default)]
struct Value {
    bytes: Option<usize>,
    first_use: Option<NonZeroUsize>,
}

struct Use {
    other: Width,
    output: Width,
    next: Option<NonZeroUsize>,
}

/// A dependency `input + other -> output`. Multiple definitions of the
/// same output are alternatives. Adding zero forwards a reference.
pub(super) struct Bounds {
    values: Vec<Value>,
    uses: Vec<Use>,
    pending: BinaryHeap<Reverse<(usize, Width)>>,
}

impl Bounds {
    pub fn new(rules: usize) -> Self {
        let mut bounds = Self {
            values: Vec::with_capacity(rules + 2),
            uses: Vec::with_capacity(rules),
            pending: BinaryHeap::with_capacity(rules),
        };
        bounds.literal(0);
        bounds.literal(1);
        bounds
    }

    pub const ZERO: Width = Width(0);
    pub const ONE: Width = Width(1);

    pub fn variable(&mut self) -> Width {
        let id = Width(self.values.len());
        self.values.push(Value::default());
        id
    }

    pub fn literal(&mut self, bytes: usize) -> Width {
        let id = self.variable();
        self.update(id, bytes);
        id
    }

    fn watch(&mut self, input: Width, other: Width, output: Width) {
        // One-based links keep absent edges to one word.
        let index = NonZeroUsize::new(self.uses.len() + 1).unwrap();
        let next = self.values[input.0].first_use.replace(index);
        self.uses.push(Use {
            other,
            output,
            next,
        });
    }

    pub fn alternative(&mut self, output: Width, input: Width) {
        self.watch(input, Self::ZERO, output);
    }

    pub fn sum(&mut self, a: Width, b: Width) -> Width {
        if a == Self::ZERO {
            return b;
        }
        if b == Self::ZERO {
            return a;
        }
        let output = self.variable();
        self.watch(a, b, output);
        self.watch(b, a, output);
        output
    }

    fn update(&mut self, id: Width, bytes: usize) {
        let current = &mut self.values[id.0].bytes;
        if current.is_none_or(|old| bytes < old) {
            *current = Some(bytes);
            self.pending.push(Reverse((bytes, id)));
        }
    }

    pub fn solve(&mut self) {
        // Contributions are nonnegative. Settle the smallest bound first
        // so a cheaper alternative never forces us to revisit a long chain.
        while let Some(Reverse((bytes, id))) = self.pending.pop() {
            if self.values[id.0].bytes != Some(bytes) {
                continue;
            }
            let mut cursor = self.values[id.0].first_use;
            while let Some(index) = cursor {
                let edge = &self.uses[index.get() - 1];
                cursor = edge.next;
                if let Some(other) = self.values[edge.other.0].bytes {
                    self.update(edge.output, bytes.saturating_add(other));
                }
            }
        }
    }

    pub fn get(&self, id: Width) -> Option<usize> {
        self.values[id.0].bytes
    }
}
