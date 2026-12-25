//! Decide which rule calls can postpone memoization until a retry.
//! Sharing is a cost heuristic. Excluding same-position cycles is mandatory
//! because the memo entry also guards an active call.

use super::{Grammar, RuleExpression, RuleId, program::Call};
use alloc::vec;

#[derive(Default, Clone)]
struct Candidate {
    caller: Option<usize>,
    shared: bool,
    visited: bool,
    consumes: Option<bool>,
}

impl Grammar<'_> {
    pub(super) fn select_memo(&mut self) {
        let mut candidates = vec![Candidate::default(); self.slots.len()];
        // Two sites in one alternative are common for operator chains.
        // Prefer eager caching across alternatives and when lookahead
        // or a nested choice can bring a later site back to the same byte.
        let mut branch = 0;
        for &slot in &self.slots {
            for expr in self.resolve_slot(slot).0.expression.alternatives() {
                branch += 1;
                let mut retry = false;
                expr.visit(&mut |expr| {
                    use RuleExpression::*;
                    retry |= matches!(expr, And(_) | Not(_) | Choice(_));
                    if let Rule(name) | Super(name) = expr
                        && let Some(id) = self.rule_id(name)
                    {
                        let candidate = &mut candidates[id.0];
                        candidate.shared |= candidate
                            .caller
                            .replace(branch)
                            .is_some_and(|previous| retry || previous != branch);
                    }
                });
            }
        }
        for i in 0..self.slots.len() {
            self.slots[i].defer_memo = !candidates[i].shared
                && candidates[i].caller.is_some()
                && self
                    .prefix::<false>(RuleId(i), &mut candidates, 0)
                    .is_some();
        }
    }

    pub(crate) fn deferred_slot(&self, id: RuleId) -> Option<usize> {
        self.slots[id.0].defer_memo.then_some(id.0)
    }

    // Reuse the same prefix proof for generated calls, independently
    // of whether caching the result would be profitable.
    #[cfg(feature = "codegen")]
    pub(crate) fn cycle_free_prefixes(&self) -> impl Iterator<Item = super::DeclarationId> + '_ {
        let mut candidates = vec![Candidate::default(); self.slots.len()];
        (0..self.slots.len()).filter_map(move |index| {
            let id = RuleId(index);
            self.prefix::<true>(id, &mut candidates, 0)?;
            Some(self.resolve_call(id)?.id)
        })
    }

    // Some(true) guarantees progress, Some(false) allows empty success.
    // None means the prefix might re-enter a rule before consuming input.
    fn prefix<const GENERATED: bool>(
        &self,
        id: RuleId,
        candidates: &mut [Candidate],
        depth: usize,
    ) -> Option<bool> {
        if candidates[id.0].visited {
            return candidates[id.0].consumes;
        }
        if depth == 32 || !self.resolve_slot(self.slots[id.0]).0.params.is_empty() {
            return None;
        }
        // Mark the in-progress call unknown, including on early return.
        candidates[id.0].visited = true;
        let mut consumes = true;
        // The generated driver never calls the leading self reference.
        // It runs a tail only after a seed succeeds. This is a recursion
        // barrier only when every possible seed consumes input.
        let growth = if GENERATED {
            self.resolve_call(id)?.program().1.growth.as_deref()
        } else {
            None
        };
        let mut seed = false;
        for (i, (_, expr, author)) in self.branches(id).enumerate() {
            if let Some(group) = growth {
                use super::program::Arm;
                if group.label.is_some() {
                    return None;
                }
                match &group.arms[i] {
                    Arm::Tail { .. } => continue,
                    Arm::Nested(_) => return None,
                    Arm::Seed(_) => seed = true,
                }
            }
            consumes &= prefix(expr, &mut |reference| {
                let Call::Entry(next) = Call::bind(author, reference)? else {
                    return None;
                };
                self.prefix::<GENERATED>(next, candidates, depth + 1)
            })?;
        }
        if growth.is_some() && (!seed || !consumes) {
            return None;
        }
        candidates[id.0].consumes = Some(consumes);
        Some(consumes)
    }
}

fn prefix<'g>(
    expr: &RuleExpression<'g>,
    call: &mut impl FnMut(&RuleExpression<'g>) -> Option<bool>,
) -> Option<bool> {
    use RuleExpression::*;
    match expr {
        Rule(_) => call(expr),
        Literal(s) | AsciiCaselessLiteral(s) | Nest { open: s, .. } => Some(!s.is_empty()),
        CharacterClass(_) => Some(true),
        UntilLiteral(_) => Some(false),
        Sequence(parts) => {
            for part in parts {
                if prefix(part, call)? {
                    return Some(true);
                }
            }
            Some(false)
        }
        Choice(parts) => {
            let mut all = true;
            for part in parts {
                all &= prefix(part, call)?;
            }
            Some(all)
        }
        Optional(p) | ZeroOrMore(p) | And(p) | Not(p) => prefix(p, call).map(|_| false),
        Alternative { inner, .. } => prefix(inner, call),
        OneOrMore(p) | Cut(p) | Named { inner: p, .. } | Transform { input: p, .. } => {
            prefix(p, call)
        }
        Apply { .. } | Super(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use crate::{Grammar, parse_grammar_source};

    fn deferred(grammar: &Grammar<'_>, name: &str) -> bool {
        grammar
            .deferred_slot(grammar.rule_id(name).unwrap())
            .is_some()
    }

    #[test]
    fn distinguish_consuming_recursion_from_same_position_cycles() {
        let g = Grammar::compile(
            "rule list = `(` list? `)`
             rule left = right | [a]
             rule right = &[a] [b]? left
             rule probe = !probe [a]
             rule grow = grow [a] | [b]",
        )
        .unwrap();
        assert!(deferred(&g, "list"));
        for name in ["left", "right", "probe", "grow"] {
            assert!(!deferred(&g, name), "{name}");
        }
        let parsed = g.parser().parse("list", "((()))", 0).unwrap();
        assert_eq!(parsed.metrics.memo_entries, 1);
    }

    #[test]
    #[cfg(feature = "codegen")]
    fn only_consuming_seeds_prove_progress_before_a_tail() {
        let grammar = Grammar::compile(
            "rule sum = sum `+` digit | digit
             rule digit = [0-9]
             rule nullable = nullable nullable `!` | digit?
             rule mutual = mutual `!` | other
             rule other = mutual",
        )
        .unwrap();
        for (name, safe) in [("sum", true), ("nullable", false), ("mutual", false)] {
            let id = grammar.resolve_rule(name).unwrap().id;
            assert_eq!(
                grammar.cycle_free_prefixes().any(|r| r == id),
                safe,
                "{name}"
            );
        }
    }

    #[test]
    fn overrides_can_remove_a_recursion_barrier() {
        let base = parse_grammar_source(
            "grammar base
             rule outer = delimiter inner | [x]
             rule inner = outer
             rule delimiter = [a]",
        );
        let g = Grammar::compose(base.clone(), []).unwrap();
        assert!(deferred(&g, "inner"));
        let extension = parse_grammar_source(
            "grammar extended extends base
             rule delimiter := [a]?",
        );
        let layered = Grammar::compose(base, [extension]).unwrap();
        assert!(!deferred(&layered, "inner"));
        assert!(!deferred(&layered, "outer"));
        #[cfg(feature = "codegen")]
        for name in ["outer", "inner"] {
            let id = g.resolve_rule(name).unwrap().id;
            assert!(g.cycle_free_prefixes().any(|rule| rule == id));
            assert!(!layered.cycle_free_prefixes().any(|rule| rule == id));
        }
        assert!(layered.parser().parse("outer", "x", 0).is_ok());
    }

    #[test]
    fn repeated_probes_switch_to_memoization_for_this_parse_only() {
        let g = Grammar::compile(
            "rule root raw = (&([a]* word) [a])+ [b]
             rule word raw = [b]",
        )
        .unwrap();
        let mut parser = g.parser();
        for _ in 0..2 {
            let parsed = parser.parse("root", "aaab", 7).unwrap();
            // Each iteration probes word at byte 3, including the last
            // failed iteration. The second call populates the table.
            // Both subsequent calls reuse that match.
            assert_eq!(parsed.metrics.memo_hits, 2);
            assert_eq!(parsed.metrics.memo_misses, 2);
            assert_eq!(parsed.metrics.rule_attempts, 5);
            let mut reads = 0;
            let observed = parser.inspect_with_reads("root", "aaab", 7, |_| reads += 1);
            assert_eq!(observed, parsed);
            assert_eq!(reads, 3);
        }
    }

    #[test]
    fn retries_match_full_memoization_on_success_and_failure() {
        let g = Grammar::compile(
            "rule root = (!bad !bad !bad item)+ end
             rule bad = [a] [!]
             rule item = key:word `;`
             rule word = [a-z]+
             rule end = ![\\s\\S]",
        )
        .unwrap();
        let mut full = g.clone();
        for slot in &mut full.slots {
            slot.defer_memo = false;
        }
        for input in ["a; a;", "a!;", "ab; ac", "a; bad!"] {
            let expected = full.parser().inspect("root", input, 13);
            let mut actual = g.parser().inspect("root", input, 13);
            actual.metrics = expected.metrics;
            assert_eq!(actual, expected);
        }
    }
}
