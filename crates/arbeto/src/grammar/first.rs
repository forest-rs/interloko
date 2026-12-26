//! Reject impossible calls before building memo entries. This analysis
//! only narrows the set when a successful match requires a particular
//! leading character. Unknown cases run the rule normally.

use alloc::vec;

use super::{Grammar, RuleExpression, TriviaMode};

/// Conservative set of possible leading ASCII characters. A full set
/// also covers nullable expressions. Non-ASCII input uses normal matching.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct First(pub(crate) u128);

impl First {
    pub const ANY: Self = Self(u128::MAX);

    #[inline]
    pub fn allows(self, input: &[u8]) -> bool {
        self == Self::ANY
            || input
                .first()
                .is_some_and(|&b| !b.is_ascii() || self.0 & (1 << b) != 0)
    }
}

// Keep nullable prefixes distinct from unknown ones during analysis.
// In `modifier? keyword`, either word can determine the first byte.
#[derive(Clone, Copy)]
struct Prefix {
    bytes: u128,
    nullable: bool,
}

impl Prefix {
    const EMPTY: Self = Self {
        bytes: 0,
        nullable: true,
    };
    const UNKNOWN: Self = Self {
        bytes: u128::MAX,
        nullable: true,
    };

    fn required(bytes: u128) -> Self {
        Self {
            bytes,
            nullable: false,
        }
    }

    fn prediction(self) -> First {
        if self.nullable {
            First::ANY
        } else {
            First(self.bytes)
        }
    }

    fn of(expr: &RuleExpression<'_>, call: &mut impl FnMut(&str) -> Self) -> Self {
        use RuleExpression::*;
        match expr {
            Literal(text) | AsciiCaselessLiteral(text) | Nest { open: text, .. } => {
                let Some(&b) = text.as_bytes().first() else {
                    return Self::EMPTY;
                };
                if !b.is_ascii() {
                    return Self::required(0);
                }
                // Over-accept case variants. The actual literal still checks case.
                Self::required(1 << b.to_ascii_lowercase() | 1 << b.to_ascii_uppercase())
            }
            CharacterClass(class) => Self::required(crate::class::ascii_mask(class)),
            Rule(name) => call(name),
            Sequence(items) => {
                let mut prefix = Self::EMPTY;
                for item in items {
                    let next = Self::of(item, call);
                    prefix.bytes |= next.bytes;
                    prefix.nullable = next.nullable;
                    if !next.nullable || prefix.bytes == u128::MAX {
                        break;
                    }
                }
                prefix
            }
            Choice(items) => {
                let mut prefix = Self::required(0);
                for item in items {
                    let next = Self::of(item, call);
                    prefix.bytes |= next.bytes;
                    prefix.nullable |= next.nullable;
                }
                prefix
            }
            Optional(inner) | ZeroOrMore(inner) => Self {
                nullable: true,
                ..Self::of(inner, call)
            },
            // A successful negative test never consumes input. A positive
            // test can require a particular first byte even without consuming it.
            Not(_) => Self::EMPTY,
            Alternative { inner, .. } => Self::of(inner, call),
            Transform { input, .. }
            | Named { inner: input, .. }
            | OneOrMore(input)
            | Cut(input)
            | And(input) => Self::of(input, call),
            _ => Self::UNKNOWN,
        }
    }
}

impl Grammar<'_> {
    pub(super) fn compute_first_sets(&mut self) {
        // Recompute against the effective slots. An override can change the
        // first byte of every inherited rule that calls it.
        let mut first = vec![None; self.slots.len()];
        for index in 0..self.slots.len() {
            self.slots[index].first = self.first(index, &mut first, 0).prediction();
        }
    }

    fn first(&self, index: usize, cache: &mut [Option<Prefix>], depth: usize) -> Prefix {
        if let Some(first) = cache[index] {
            return first;
        }
        // Cycles and very long reference chains can always use the matcher.
        // Bound compilation stack use independently of the grammar size.
        if depth == 32 {
            return Prefix::UNKNOWN;
        }
        cache[index] = Some(Prefix::UNKNOWN);
        let (rule, owner) = self.resolve_slot(self.slots[index]);
        let first = Prefix::of(&rule.expression, &mut |name| {
            // Local or edited calls may have a different binding.
            if !rule.params.is_empty()
                || !owner.origins(rule.name).is_empty()
                || owner.rule(name).is_none_or(|target| target.local)
            {
                return Prefix::UNKNOWN;
            }
            // A raw caller can predict through a raw callee. A skipping
            // callee could see a different byte after leading trivia.
            let Some(id) = self.rule_id(name) else {
                return Prefix::UNKNOWN;
            };
            if rule.trivia == TriviaMode::Raw && self.slots[id.0].trivia != TriviaMode::Raw {
                return Prefix::UNKNOWN;
            }
            self.first(id.0, cache, depth + 1)
        });
        cache[index] = Some(first);
        first
    }
}
