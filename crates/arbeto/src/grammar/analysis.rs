//! Inspect explicit calls in one composition without retaining a graph in the matcher.

use alloc::{vec, vec::Vec};
use core::ops::Range;

use super::{AlternativeId, CompiledGrammar, DeclarationId, RuleExpression, RuleId};

/// A syntactic call site in an effective rule body.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct RuleCall<'g> {
    /// Original branch containing the call, even after edits.
    pub branch: AlternativeId,
    /// Referenced rule name without `super.` or arguments.
    pub name: &'g str,
    /// Declaration selected by the matcher, or `None` for an unresolved name.
    /// Resolution alone does not guarantee correct argument count.
    pub target: Option<DeclarationId>,
}

/// A snapshot of one compiled stack. Recompute after changing layers.
///
/// The graph includes all effective rules and any shadowed bodies they
/// reference through `local` or `super`. It describes potential calls,
/// including alternatives and arguments that may never be evaluated.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrammarAnalysis<'g> {
    rules: Vec<Option<Range<usize>>>,
    calls: Vec<RuleCall<'g>>,
}

impl<'g> GrammarAnalysis<'g> {
    /// Explicit calls in expression order, including repeated sites and
    /// calls inside predicates and arguments. Excludes formal parameter
    /// references, implicit trivia skipping and semantic actions.
    ///
    /// Returns an empty slice for a body with no calls and `None` for
    /// unreachable shadowed declarations or out-of-range IDs.
    #[must_use]
    pub fn calls(&self, id: DeclarationId) -> Option<&[RuleCall<'g>]> {
        let range = self.rules.get(id.0)?.as_ref()?;
        Some(&self.calls[range.clone()])
    }

    /// Groups mutually reachable declarations, including single rules
    /// that call themselves. Each group is a strongly connected component.
    /// Member order is unspecified. A cycle can consume input safely and
    /// does not imply left recursion or an error.
    #[must_use]
    pub fn cycles(&self) -> Vec<Vec<DeclarationId>> {
        // Iterative Tarjan traversal. Frames replace recursion on the Rust
        // stack. Active nodes have been visited but not yet assigned to a
        // component. A low link is the earliest reachable active index.
        #[derive(Clone, Copy, Default)]
        struct Visit {
            index: usize,
            low: usize,
            active: bool,
            self_call: bool,
        }
        let mut visits = vec![Visit::default(); self.rules.len()];
        let mut frames = Vec::new();
        let mut active = Vec::new();
        let mut cycles = Vec::new();
        let mut index = 0;
        for (start, range) in self.rules.iter().enumerate() {
            let Some(range) = range else { continue };
            if visits[start].index != 0 {
                continue;
            }
            frames.push((start, range.clone()));
            while let Some((node, remaining)) = frames.last_mut() {
                let node = *node;
                if visits[node].index == 0 {
                    index += 1;
                    visits[node] = Visit {
                        index,
                        low: index,
                        active: true,
                        self_call: false,
                    };
                    active.push(DeclarationId(node));
                }
                if let Some(DeclarationId(next)) = remaining.find_map(|i| self.calls[i].target) {
                    if next == node {
                        visits[node].self_call = true;
                    } else if visits[next].index == 0 {
                        frames.push((next, self.rules[next].clone().expect("resolved body")));
                    } else if visits[next].active {
                        visits[node].low = visits[node].low.min(visits[next].index);
                    }
                    continue;
                }

                frames.pop();
                let visit = visits[node];
                if let Some(&(parent, _)) = frames.last() {
                    visits[parent].low = visits[parent].low.min(visit.low);
                }
                if visit.low == visit.index {
                    // The suffix starting here forms one component. Skip
                    // singleton components unless they call themselves.
                    let id = DeclarationId(node);
                    let begin = active.iter().rposition(|&d| d == id).expect("active root");
                    for d in &active[begin..] {
                        visits[d.0].active = false;
                    }
                    if begin + 1 < active.len() || visit.self_call {
                        cycles.push(active[begin..].to_vec());
                    }
                    active.truncate(begin);
                }
            }
        }
        cycles
    }
}

/// One resolution path for all static analyses. Parameters are positional
/// because an edit may rename the formals of an inherited branch.
pub(super) enum Reference<'a, 'g> {
    Parameter(usize),
    Call {
        name: &'g str,
        target: Option<(&'a CompiledGrammar<'g>, RuleId)>,
    },
}

impl<'g> CompiledGrammar<'g> {
    pub(super) fn reference<'a>(
        &'a self,
        author: &'a Self,
        params: &[&str],
        expr: &RuleExpression<'g>,
    ) -> Option<Reference<'a, 'g>> {
        use RuleExpression::{Apply, Rule, Super};
        if let Rule(name) = expr
            && let Some(index) = params.iter().position(|p| p == name)
        {
            return Some(Reference::Parameter(index));
        }
        let name = match expr {
            Rule(name) | Apply { rule: name, .. } | Super(name) => *name,
            _ => return None,
        };
        let target = super::program::Call::bind(author.lookup(), expr).and_then(|call| {
            let (scope, slot) = call.target(self.lookup(), author.lookup())?;
            Some((scope.grammar?, slot))
        });
        Some(Reference::Call { name, target })
    }

    /// Resolves explicit calls on demand using each branch's lexical scope
    /// and this grammar as the dispatch entry. No analysis is cached.
    ///
    /// ```
    /// use arbeto::{CompiledGrammar, parse_grammar_source_full};
    ///
    /// let base = parse_grammar_source_full("
    ///     grammar base
    ///     rule number = digit+
    ///     rule digit = [0-9]
    ///     end
    /// ");
    /// let hex = parse_grammar_source_full("
    ///     grammar hex extends base
    ///     rule digit := [0-9a-f]
    ///     end
    /// ");
    /// let grammar = CompiledGrammar::compose(base, [hex]).unwrap();
    /// let number = grammar.effective_rule("number").unwrap();
    /// let digit = grammar.effective_rule("digit").unwrap();
    /// let graph = grammar.analyze();
    /// let calls = graph.calls(number.declaration_id).unwrap();
    /// assert_eq!(calls[0].target, Some(digit.declaration_id));
    /// ```
    #[must_use]
    pub fn analyze(&self) -> GrammarAnalysis<'g> {
        let mut rules = vec![None; self.first_id + self.direct.len()];
        let mut calls = Vec::with_capacity(self.slots.len());
        let mut pending: Vec<_> = (0..self.slots.len()).map(|i| (self, RuleId(i))).collect();
        while let Some((grammar, id)) = pending.pop() {
            let declaration = grammar.slot_declaration(id);
            if rules[declaration.0].is_some() {
                continue;
            }
            let start = calls.len();
            for (branch, expression, author) in grammar.branches(id) {
                let params = &author
                    .declaration(branch.declaration)
                    .expect("branch author")
                    .params;
                expression.visit(&mut |expr| {
                    let Some(Reference::Call { name, target }) =
                        self.reference(author, params, expr)
                    else {
                        return;
                    };
                    let target = target.map(|(scope, id)| {
                        let target = scope.slot_declaration(id);
                        // All entry slots are already scheduled. Only ancestor
                        // scopes can introduce additional, shadowed bodies.
                        if scope.layer != self.layer && rules[target.0].is_none() {
                            pending.push((scope, id));
                        }
                        target
                    });
                    calls.push(RuleCall {
                        branch,
                        name,
                        target,
                    });
                });
            }
            rules[declaration.0] = Some(start..calls.len());
        }
        GrammarAnalysis { rules, calls }
    }

    pub(super) fn slot_declaration(&self, id: RuleId) -> DeclarationId {
        let slot = self.slots[id.0];
        let owner = self.ancestor(slot.depth).expect("rule owner");
        DeclarationId(owner.first_id + slot.index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{interpret_region_compiled, parse_grammar_source, parse_grammar_source_full};

    #[test]
    fn edited_branches_keep_lexical_calls_but_dispatch_other_calls_to_the_entry() {
        let mut g = CompiledGrammar::compose(
            parse_grammar_source_full(
                "grammar base
                 rule token local = digit
                 rule digit = [0]
                 rule digit-list<digit> = digit+
                 rule atom = digit-list<token> #list | digit #removed
                 end",
            ),
            [],
        )
        .unwrap();
        let token = g.effective_rule("token").unwrap().declaration_id;
        let digit = g.effective_rule("digit").unwrap().declaration_id;
        g.push_layer(parse_grammar_source_full(
            "grammar mid extends base
             rule token local := [m]
             rule atom += super.token [!] #marked | token #middle
             end",
        ))
        .unwrap();
        let middle = g.effective_rule("token").unwrap().declaration_id;
        g.push_layer(parse_grammar_source_full(
            "grammar leaf extends mid
             rule token := [x]
             rule digit := [1]
             rule atom -= removed
             end",
        ))
        .unwrap();

        let graph = g.analyze();
        let atom = g.effective_rule("atom").unwrap();
        let list = g.effective_rule("digit-list").unwrap().declaration_id;
        let calls = graph.calls(atom.declaration_id).unwrap();
        let branches: Vec<_> = g.alternative_ids(atom.id).collect();
        let expected = [(0, token), (1, middle), (2, list), (2, token)];
        assert_eq!(calls.len(), expected.len());
        for (call, (index, target)) in calls.iter().zip(expected) {
            assert_eq!(call.branch, branches[index]);
            assert_eq!(call.target, Some(target));
        }
        // The parameter shadows the rule called digit. The base token
        // still runs, but its ordinary digit call now reaches the leaf.
        assert!(graph.calls(list).unwrap().is_empty());
        assert!(graph.calls(digit).is_none());
        assert_eq!(
            graph.calls(token).unwrap()[0].target,
            Some(g.effective_rule("digit").unwrap().declaration_id)
        );
        for text in ["1!", "m", "111"] {
            assert!(interpret_region_compiled(&g, "atom", text, 0).is_ok());
        }
    }

    #[test]
    fn overrides_create_cycles_and_subtraction_breaks_them() {
        let mut g = CompiledGrammar::compose(
            parse_grammar_source_full(
                "grammar base
                 rule root = item | tail
                 rule item = [a] tail #nested | [b]
                 rule tail = [x]
                 rule list = [c] list? | root
                 end",
            ),
            [],
        )
        .unwrap();
        let list = g.effective_rule("list").unwrap().declaration_id;
        assert_eq!(g.analyze().cycles(), [vec![list]]);

        g.push_layer(parse_grammar_source_full(
            "grammar recursive extends base
             rule tail := item
             end",
        ))
        .unwrap();
        let item = g.effective_rule("item").unwrap().declaration_id;
        let tail = g.effective_rule("tail").unwrap().declaration_id;
        let mut cycles = g.analyze().cycles();
        assert_eq!(cycles.len(), 2);
        assert!(cycles.contains(&vec![list]));
        let pair = cycles.iter_mut().find(|group| group.len() == 2).unwrap();
        pair.sort_unstable();
        assert_eq!(pair, &[item, tail]);

        g.push_layer(parse_grammar_source_full(
            "grammar flat extends recursive
             rule item -= nested
             end",
        ))
        .unwrap();
        assert_eq!(g.analyze().cycles(), [vec![list]]);
    }

    #[test]
    fn cycle_through_super_includes_the_shadowed_body() {
        let g = CompiledGrammar::compose(
            parse_grammar_source_full(
                "grammar base
                 rule start = [x] other
                 rule other = [y]
                 end",
            ),
            [parse_grammar_source_full(
                "grammar child extends base
                 rule start := super.start
                 rule other := start
                 end",
            )],
        )
        .unwrap();
        let graph = g.analyze();
        let start = g.effective_rule("start").unwrap().declaration_id;
        let old = graph.calls(start).unwrap()[0].target.unwrap();
        let other = g.effective_rule("other").unwrap().declaration_id;
        let cycles = graph.cycles();
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].len(), 3);
        for id in [start, old, other] {
            assert!(cycles[0].contains(&id));
        }
    }

    #[test]
    fn unchecked_calls_remain_visible_even_when_unresolved() {
        let g =
            CompiledGrammar::compile(parse_grammar_source("rule root = missing | super.missing"));
        let graph = g.analyze();
        let root = g.effective_rule("root").unwrap().declaration_id;
        let calls = graph.calls(root).unwrap();
        assert_eq!(calls.len(), 2);
        assert!(
            calls
                .iter()
                .all(|call| call.name == "missing" && call.target.is_none())
        );
    }
}
