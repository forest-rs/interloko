//! Immutable code for a single layer. A declaration either has a complete
//! body here or runs in the expression interpreter. Inherited code keeps
//! its original program and dispatches ordinary calls through the entry.

use alloc::{collections::BTreeMap, vec::Vec};
use core::ops::Range;

use super::{CompiledGrammar, RuleExpression, RuleId, RuleLookup, SourceAuthoredRule, TriviaMode};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Program<'g> {
    bodies: Vec<Option<Body>>,
    arms: Vec<Range<usize>>,
    code: Vec<Op>,
    terminals: Vec<(Terminal<'g>, Option<u128>)>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Body {
    /// Ordered alternatives. Each range in the arm table is one sequence.
    Choice(Range<usize>),
    /// Existing specialization for head (op rhs)* and head (op rhs)?.
    Infix {
        head: Call,
        op: Call,
        rhs: Call,
        repeat: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Op {
    Match(usize),
    Call(Call),
}

/// The authored scope determines how to find the slot. Only the entry
/// binding may see overrides introduced by a later layer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Call {
    Entry(RuleId),
    Local(RuleId),
    Super(RuleId),
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Terminal<'g> {
    Literal(&'g str),
    Caseless(&'g str),
    Class(&'g str),
    Until(&'g str),
}

impl<'g> Terminal<'g> {
    pub(crate) fn from_expression(expr: &RuleExpression<'g>) -> Option<Self> {
        use RuleExpression::*;
        Some(match expr {
            Literal(text) => Self::Literal(text),
            AsciiCaselessLiteral(text) => Self::Caseless(text),
            CharacterClass(class) => Self::Class(class),
            UntilLiteral(text) => Self::Until(text),
            _ => return None,
        })
    }
}

impl<'g> Program<'g> {
    pub(super) fn compile(grammar: &CompiledGrammar<'g>) -> Self {
        let mut program = Self::default();
        let mut pool = BTreeMap::new();
        for rule in grammar.direct.iter() {
            let body = program.lower(grammar, rule, &mut pool);
            program.bodies.push(body);
        }
        program
    }

    pub(super) fn body(&self, index: usize) -> Option<&Body> {
        self.bodies[index].as_ref()
    }

    pub(crate) fn alternatives(&self, range: Range<usize>) -> impl Iterator<Item = &[Op]> {
        self.arms[range].iter().map(|arm| &self.code[arm.clone()])
    }

    pub(crate) fn terminal(&self, index: usize) -> (Terminal<'g>, Option<u128>) {
        self.terminals[index]
    }

    fn lower(
        &mut self,
        grammar: &CompiledGrammar<'g>,
        rule: &SourceAuthoredRule<'g>,
        pool: &mut BTreeMap<Terminal<'g>, usize>,
    ) -> Option<Body> {
        if !rule.params.is_empty() || grammar.edits.contains_key(rule.name) {
            return None;
        }
        if rule.trivia != TriviaMode::Raw
            && let Some(body) = infix(grammar, &rule.expression)
        {
            return Some(body);
        }
        let branches = match &rule.expression {
            RuleExpression::Choice(items) => items.as_slice(),
            expr => core::slice::from_ref(expr),
        };
        // Check the complete shape before interning terminals. Nested
        // choices, cuts and captures must retain their original scope.
        let sequences = branches.iter().map(|branch| match branch {
            RuleExpression::Sequence(items) => items.as_slice(),
            expr => core::slice::from_ref(expr),
        });
        if !sequences.clone().flatten().all(|item| {
            matches!(item, RuleExpression::Rule(_) | RuleExpression::Super(_))
                || Terminal::from_expression(item).is_some()
        }) {
            return None;
        }
        let start = self.arms.len();
        let before = self.code.len();
        for sequence in sequences {
            let arm = self.code.len();
            for item in sequence {
                let op = if let Some(terminal) = Terminal::from_expression(item) {
                    let index = pool.entry(terminal).or_insert_with(|| {
                        let ascii = match terminal {
                            Terminal::Class(class) => Some(crate::class::ascii_mask(class)),
                            _ => None,
                        };
                        self.terminals.push((terminal, ascii));
                        self.terminals.len() - 1
                    });
                    Op::Match(*index)
                } else if let Some(call) = Call::bind(grammar, item) {
                    Op::Call(call)
                } else {
                    // Unresolved names are possible in unchecked grammars.
                    self.arms.truncate(start);
                    self.code.truncate(before);
                    return None;
                };
                self.code.push(op);
            }
            self.arms.push(arm..self.code.len());
        }
        Some(Body::Choice(start..self.arms.len()))
    }
}

impl Call {
    pub(super) fn bind(author: &CompiledGrammar<'_>, expr: &RuleExpression<'_>) -> Option<Self> {
        use RuleExpression::{Apply, Rule, Super};
        match expr {
            Rule(name) | Apply { rule: name, .. } => {
                let id = author.rule_id(name)?;
                let (target, _) = author.resolve_slot(author.slots[id.0]);
                Some(if target.local {
                    Self::Local(id)
                } else {
                    Self::Entry(id)
                })
            }
            Super(name) => Some(Self::Super(author.parent()?.rule_id(name)?)),
            _ => None,
        }
    }

    pub(crate) fn target<'a, 'g>(
        self,
        entry: RuleLookup<'a, 'g>,
        author: RuleLookup<'a, 'g>,
    ) -> Option<(RuleLookup<'a, 'g>, RuleId)> {
        Some(match self {
            Self::Entry(id) => (entry, id),
            Self::Local(id) => (author, id),
            Self::Super(id) => (author.parent()?, id),
        })
    }
}

fn infix(grammar: &CompiledGrammar<'_>, expr: &RuleExpression<'_>) -> Option<Body> {
    use RuleExpression::*;
    let Sequence(items) = expr else { return None };
    let [head, rest] = items.as_slice() else {
        return None;
    };
    let (tail, repeat) = match rest {
        ZeroOrMore(inner) => (inner, true),
        Optional(inner) => (inner, false),
        _ => return None,
    };
    let Sequence(pair) = tail.as_ref() else {
        return None;
    };
    let [op, rhs] = pair.as_slice() else {
        return None;
    };
    let link = |expr: &RuleExpression<'_>| match expr {
        Rule(_) | Super(_) => Call::bind(grammar, expr),
        _ => None,
    };
    Some(Body::Infix {
        head: link(head)?,
        op: link(op)?,
        rhs: link(rhs)?,
        repeat,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{inspect_region_lossless, parse_grammar_source_full as source};

    fn compare(g: &CompiledGrammar<'_>, name: &str, inputs: &[&str]) {
        let mut reference = g.clone();
        let mut layer = Some(&mut reference);
        while let Some(grammar) = layer {
            grammar.program.bodies.fill(None);
            layer = grammar.parent.as_deref_mut();
        }
        for &input in inputs {
            let actual = inspect_region_lossless(g, name, input, 17);
            let expected = inspect_region_lossless(&reference, name, input, 17);
            assert_eq!(actual.root, expected.root, "{name} on {input:?}");
            assert_eq!(actual.error, expected.error, "{name} on {input:?}");
        }
    }

    #[test]
    fn winning_sequence_discards_the_failed_prefix_and_shares_terminals() {
        let g = CompiledGrammar::compose(
            source(
                "grammar sample
             rule root = prefix [λx] `!` | prefix [λx] `?`
             rule prefix = i`ab`
             rule opaque raw = `(` until(`)`) `)`
             rule mixed = `?` | prefix [0-9]+
             end",
            ),
            [],
        )
        .unwrap();
        let p = &g.program;
        let Body::Choice(arms) = p.body(0).unwrap() else {
            panic!()
        };
        let mut alternatives = p.alternatives(arms.clone());
        let first = alternatives.next().unwrap();
        let second = alternatives.next().unwrap();
        assert_eq!(&first[..2], &second[..2]);
        assert_ne!(first[2], second[2]);
        assert!(p.body(2).is_some());
        assert!(p.body(3).is_none());
        compare(&g, "root", &["Abλ?", "aBx!", " Abλ  ?", "abλ.", "ab", ""]);
        compare(&g, "opaque", &["( π )", "()", "(x", "(a)b"]);
        compare(&g, "mixed", &["?", "Ab12", "Abλ"]);
    }

    #[test]
    fn inherited_code_keeps_lexical_calls_and_dynamic_overrides_distinct() {
        let g = CompiledGrammar::compose(
            source(
                "grammar base
             rule item = digit digit
             rule digit = [0]
             end",
            ),
            [
                source(
                    "grammar middle extends base
             rule helper local = [m]
             rule item := super.item helper digit
             end",
                ),
                source(
                    "grammar leaf extends middle
             rule helper := [x]
             rule digit := [1]
             rule trivia raw = [_]+
             end",
                ),
            ],
        )
        .unwrap();
        let p = &g.parent().unwrap().program;
        assert!(matches!(
            p.code.as_slice(),
            [
                Op::Match(_),
                Op::Call(Call::Super(_)),
                Op::Call(Call::Local(_)),
                Op::Call(Call::Entry(_))
            ]
        ));
        let text = "11_m_1";
        assert!(inspect_region_lossless(&g, "item", text, 17).is_success());
        compare(&g, "item", &[text, "11x1", "00m0", "11_m", ""]);
    }
}
