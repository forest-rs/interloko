//! Immutable code for a single layer. A declaration either has a complete
//! body here or runs in the expression interpreter. Inherited code keeps
//! its original program and dispatches ordinary calls through the entry.

use alloc::{collections::BTreeMap, vec::Vec};
use core::ops::Range;

use super::{Origin, RuleExpression, RuleId, RuleLookup};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Program<'g> {
    bodies: Vec<Option<Body>>,
    code: Vec<Op<'g>>,
    terminals: Vec<(Terminal<'g>, Option<u128>)>,
}

/// Contiguous instruction range in the owning program.
pub(crate) type Body = Range<usize>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Op<'g> {
    /// Select the lexical scope and action of an edited alternative.
    Branch(Origin),
    /// Publish the label of a successful branch to the enclosing rule.
    Label(&'g str),
    /// Bind children emitted since the matching checkpoint.
    Bind(&'g str),
    Match(usize),
    Call(Call),
    /// An unresolved reference in unchecked input fails only its own path.
    Missing(&'g str),
    /// No rule call is made when the enclosing operand cannot be resolved.
    MissingOperand(&'g str),
    /// Start accumulating expectations for an ordered choice.
    Choice,
    /// Save input and pending children for an operand.
    Try(Guard),
    /// Try a single terminal or rule call followed by Repeat.
    Run(Guard),
    /// Accept a successful optional operand.
    Accept,
    /// Disable the retry target this many checkpoints below the top.
    Cut(usize),
    /// Discard a successful alternative's checkpoint and jump past its siblings.
    Commit(usize),
    /// Advance the checkpoint and retry the operand if it made progress.
    Repeat(usize),
    /// Restore a successful predicate's checkpoint. A negative test fails here.
    Test(bool),
    Fail,
}

/// Failure continuation of a checkpoint. Choice arms share one set of
/// expectations. A cut discards that set, even in the final arm.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Guard {
    Retry(usize),
    Last,
    Committed,
    Optional(usize),
    Required,
    Positive,
    Negative(usize),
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

/// Only captures can leave a checkpoint between a cut and its choice.
/// Loops, predicates, optionals and nested choices delimit a new scope.
#[derive(Clone, Copy)]
struct Scope {
    forward_label: bool,
    cut: Option<usize>,
}

impl Scope {
    const RULE: Self = Self {
        forward_label: true,
        cut: None,
    };

    fn without_label(self) -> Self {
        Self {
            forward_label: false,
            ..self
        }
    }
}

impl<'g> Program<'g> {
    pub(crate) fn compile(grammar: RuleLookup<'_, 'g>) -> Self {
        let mut program = Self::default();
        let mut pool = BTreeMap::new();
        for direct in grammar.rules.iter() {
            let rule = grammar.grammar.map_or(direct, |g| g.effective_body(direct));
            let start = program.code.len();
            let terminals = program.terminals.len();
            let body = if rule.params.is_empty()
                && !crate::matcher::has_direct_left_recursion(rule)
                && match &rule.expression {
                    RuleExpression::Choice(items) => {
                        program.lower_choice(grammar, items, &mut pool, true, grammar.origins(rule))
                    }
                    expr => program.lower(grammar, expr, &mut pool, Scope::RULE),
                }
                .is_some()
            {
                Some(start..program.code.len())
            } else {
                // Partial code and its private terminals are unreachable.
                program.code.truncate(start);
                for (terminal, _) in program.terminals.drain(terminals..) {
                    pool.remove(&terminal);
                }
                None
            };
            program.bodies.push(body);
        }
        program
    }

    pub(super) fn body(&self, index: usize) -> Option<&Body> {
        self.bodies[index].as_ref()
    }

    pub(crate) fn op(&self, index: usize) -> Op<'g> {
        self.code[index]
    }

    pub(crate) fn terminal(&self, index: usize) -> (Terminal<'g>, Option<u128>) {
        self.terminals[index]
    }

    fn lower_choice(
        &mut self,
        grammar: RuleLookup<'_, 'g>,
        items: &[RuleExpression<'g>],
        pool: &mut BTreeMap<Terminal<'g>, usize>,
        forward_label: bool,
        origins: &[Origin],
    ) -> Option<()> {
        if items.is_empty() {
            self.code.push(Op::Fail);
            return Some(());
        }
        self.code.push(Op::Choice);
        let mut exits = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            let retry = index + 1 < items.len();
            let start = self.code.len();
            self.code.push(Op::Try(Guard::Last));
            // Only the outer choice of an edited rule has origins. Every
            // retry selects its own author relative to the same rule owner.
            let author = if let Some(&origin) = origins.get(index) {
                self.code.push(Op::Branch(origin));
                grammar.author(origin)
            } else {
                grammar
            };
            let scope = Scope {
                forward_label,
                cut: Some(0),
            };
            self.lower(author, item, pool, scope)?;
            exits.push(self.code.len());
            self.code.push(Op::Commit(0));
            if retry {
                self.code[start] = Op::Try(Guard::Retry(self.code.len()));
            }
        }
        let end = self.code.len();
        for exit in exits {
            self.code[exit] = Op::Commit(end);
        }
        Some(())
    }

    fn lower(
        &mut self,
        grammar: RuleLookup<'_, 'g>,
        expr: &RuleExpression<'g>,
        pool: &mut BTreeMap<Terminal<'g>, usize>,
        scope: Scope,
    ) -> Option<()> {
        use RuleExpression::*;
        match expr {
            Super(name) if grammar.parent().is_none() => self.code.push(Op::MissingOperand(name)),
            Rule(name) | Super(name) => self
                .code
                .push(Call::bind(grammar, expr).map_or(Op::Missing(name), Op::Call)),
            Sequence(items) => {
                for item in items {
                    self.lower(grammar, item, pool, scope.without_label())?;
                }
            }
            Choice(items) => self.lower_choice(grammar, items, pool, scope.forward_label, &[])?,
            Optional(inner) | ZeroOrMore(inner) | OneOrMore(inner) | And(inner) | Not(inner) => {
                let start = self.code.len();
                self.code.push(Op::Try(Guard::Required));
                self.lower(
                    grammar,
                    inner,
                    pool,
                    Scope {
                        forward_label: scope.forward_label && matches!(expr, Optional(_)),
                        cut: None,
                    },
                )?;
                let end = self.code.len() + 1;
                self.code.push(match expr {
                    Optional(_) => Op::Accept,
                    Not(_) => Op::Test(false),
                    And(_) => Op::Test(true),
                    _ => Op::Repeat(start + 1),
                });
                let guard = match expr {
                    And(_) => Guard::Positive,
                    Not(_) => Guard::Negative(end),
                    OneOrMore(_) => Guard::Required,
                    _ => Guard::Optional(end),
                };
                self.code[start] = match &self.code[start + 1..end] {
                    [Op::Match(_) | Op::Call(_), Op::Repeat(_)] => Op::Run(guard),
                    _ => Op::Try(guard),
                };
            }
            // Only a label that reaches the rule result is observable.
            // Sequences, predicates and loops discard inner labels. Once
            // emitted, a label has no remaining fallible siblings.
            Alternative { name, inner } => {
                self.lower(grammar, inner, pool, scope.without_label())?;
                if scope.forward_label {
                    self.code.push(Op::Label(name));
                }
            }
            Named { name, inner } => {
                self.code.push(Op::Try(Guard::Required));
                let nested = Scope {
                    cut: scope.cut.map(|offset| offset + 1),
                    ..scope
                };
                self.lower(grammar, inner, pool, nested)?;
                self.code.push(Op::Bind(name));
            }
            Cut(inner) => {
                self.lower(grammar, inner, pool, scope)?;
                if let Some(offset) = scope.cut {
                    self.code.push(Op::Cut(offset));
                }
            }
            Transform { input, .. } => self.lower(grammar, input, pool, scope)?,
            _ => {
                let terminal = Terminal::from_expression(expr)?;
                let index = pool.entry(terminal).or_insert_with(|| {
                    let ascii = match terminal {
                        Terminal::Class(class) => Some(crate::class::ascii_mask(class)),
                        _ => None,
                    };
                    self.terminals.push((terminal, ascii));
                    self.terminals.len() - 1
                });
                self.code.push(Op::Match(*index));
            }
        }
        Some(())
    }
}

impl Call {
    pub(super) fn bind(author: RuleLookup<'_, '_>, expr: &RuleExpression<'_>) -> Option<Self> {
        use RuleExpression::{Apply, Rule, Super};
        match expr {
            Rule(name) | Apply { rule: name, .. } => {
                let id = author.rule_id(name)?;
                let target = author.resolve_call(id)?.rule;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CompiledGrammar;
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
             rule mixed = `?` | value:prefix [0-9]+
             end",
            ),
            [],
        )
        .unwrap();
        let p = &g.program;
        let instructions = &p.code[p.body(0).unwrap().clone()];
        let classes: Vec<_> = instructions
            .iter()
            .filter_map(|op| match op {
                Op::Match(index) if matches!(p.terminal(*index).0, Terminal::Class(_)) => {
                    Some(*index)
                }
                _ => None,
            })
            .collect();
        assert_eq!(classes.len(), 2);
        assert_eq!(classes[0], classes[1]);
        assert!(p.body(2).is_some());
        assert!(p.body(3).is_some());
        compare(&g, "root", &["Abλ?", "aBx!", " Abλ  ?", "abλ.", "ab", ""]);
        compare(&g, "opaque", &["( π )", "()", "(x", "(a)b"]);
        compare(&g, "mixed", &["?", "Ab12", "Abλ"]);
    }

    #[test]
    fn labels_only_reach_the_rule_through_transparent_wrappers() {
        use crate::{RuleExpression as E, SourceAuthoredRule, interpret_region_compiled};
        use alloc::vec;

        let branch = || E::alternative("inner", E::character_class("a"));
        let grammar = CompiledGrammar::compile(vec![
            SourceAuthoredRule::new("optional", E::optional(E::named("part", branch()))),
            SourceAuthoredRule::new("outer", E::alternative("outer", branch())),
            SourceAuthoredRule::new("loop", E::one_or_more(branch())),
            SourceAuthoredRule::new("sequence", E::sequence(vec![branch(), E::literal("!")])),
            SourceAuthoredRule::new("probe", E::choice(vec![E::not(branch()), E::literal("a")])),
        ]);
        assert!(grammar.program.bodies.iter().all(Option::is_some));
        for (name, input, label) in [
            ("optional", "a", Some("inner")),
            ("optional", "", None),
            ("outer", "a", Some("outer")),
            ("loop", "aa", None),
            ("sequence", "a!", None),
            ("probe", "a", None),
        ] {
            compare(&grammar, name, &[input]);
            let node = interpret_region_compiled(&grammar, name, input, 0)
                .unwrap()
                .root;
            assert_eq!(node.alternative_name, label);
        }
    }

    #[test]
    fn edited_alternatives_keep_their_author_across_retries_and_inheritance() {
        let grammar = CompiledGrammar::compose(
            source(
                "grammar base
                 rule helper local = [a]
                 rule term = [t]
                 rule atom = helper #original | [b] #gone => base()
                 end",
            ),
            [
                source(
                    "grammar middle extends base
                     rule helper local := [m]
                     rule atom += super.helper ([!] | [?]) #marked | helper #middle | term #dynamic => emit()
                     end",
                ),
                source("grammar trim extends middle\nrule atom -= gone"),
                source("grammar leaf extends trim\nrule helper := [x]\nrule term := [z]"),
            ],
        ).unwrap();
        let trim = grammar.parent().unwrap();
        assert!(trim.program.body(0).is_some());
        compare(
            &grammar,
            "atom",
            &["a!", "a?", "a", "m", "z", "x", "t", "b", ""],
        );
        for (text, label, action) in [
            ("a?", "marked", "emit"),
            ("m", "middle", "emit"),
            ("z", "dynamic", "emit"),
            ("a", "original", "base"),
        ] {
            let node = crate::interpret_region_compiled(&grammar, "atom", text, 0)
                .unwrap()
                .root;
            assert_eq!(node.alternative_name, Some(label));
            assert_eq!(node.action(&grammar).unwrap().name, action);
        }
    }

    #[test]
    fn captures_belong_to_the_winning_path_even_after_a_memo_hit() {
        let grammar = CompiledGrammar::compose(
            source(
                "grammar pairs
                 rule root = lost:pair [!] #first | kept:pair [x] #second => emit()
                 rule pair inline = inner:part part
                 rule part token = [ab]
                 end",
            ),
            [],
        )
        .unwrap();
        assert!(grammar.program.bodies.iter().all(Option::is_some));
        compare(&grammar, "root", &["abx", "ab!", "ab", "a", ""]);
        let report = crate::inspect_region_compiled(&grammar, "root", "abx", 0);
        assert!(report.metrics.memo_hits > 0);
        let node = report.into_result().unwrap().root;
        assert_eq!(node.alternative_name, Some("second"));
        assert_eq!(node.action(&grammar).unwrap().name, "emit");
        assert_eq!(node.children.len(), 3);
        assert_eq!(node.children[0].binding_name, Some("kept"));
        assert_eq!(node.children[1].binding_name, Some("kept"));
        assert_eq!(node.children[2].binding_name, None);
    }

    #[test]
    fn nested_choices_predicates_and_retries_restore_their_own_children() {
        let g = CompiledGrammar::compose(
            source(
                "grammar nested
                 rule root = (&pair pair)* (!pair letter)? [!]
                 rule pair = letter ([b] | [c] [d])
                 rule letter = [a]
                 end",
            ),
            [],
        )
        .unwrap();
        assert!(g.program.bodies.iter().all(Option::is_some));
        let good = "abacda!";
        let root = inspect_region_lossless(&g, "root", good, 17).root.unwrap();
        // Predicates inspect complete rules, but contribute no children.
        assert_eq!(root.walk().filter(|node| node.is_rule("letter")).count(), 3);
        compare(
            &g,
            "root",
            &[good, "!", "a!", "ab!", "acd!", "ac!", "abc", ""],
        );
    }

    #[test]
    fn empty_iterations_keep_only_the_required_first_match() {
        let g = CompiledGrammar::compose(
            source(
                "grammar empty
                 rule optional = blank* [x]
                 rule required = blank+ [x]
                 rule blank = [a]?
                 end",
            ),
            [],
        )
        .unwrap();
        assert!(g.program.bodies.iter().all(Option::is_some));
        for (name, count) in [("optional", 0), ("required", 1)] {
            let root = inspect_region_lossless(&g, name, "x", 17).root.unwrap();
            assert_eq!(
                root.walk().filter(|node| node.is_rule("blank")).count(),
                count
            );
            compare(&g, name, &["x", "aax", "aa", ""]);
        }
    }

    #[test]
    fn replay_merges_only_eligible_failures_and_hides_lookahead() {
        let g = CompiledGrammar::compose(
            source(
                "grammar errors
             rule root = [a] [b] [c] | [a] [d] | [a] [e]
             rule cut = [a] [b] [c] | ^[a] [e]
             rule probe = !([a] [b] [c]) item | &([a] [b] [d]) [f]
             rule item = [x]
             end",
            ),
            [],
        )
        .unwrap();
        assert!(g.program.bodies.iter().all(Option::is_some));
        for name in ["root", "cut", "probe"] {
            compare(&g, name, &["", "a", "ab", "abc", "ab!", "ad", "ax", "x"]);
            for input in ["ab", "abc", "a"] {
                assert_eq!(
                    crate::interpret_rule_error_compiled(&g, name, input, 0, 17),
                    crate::interpret_rule_error(&g.direct, name, input, 0, 17),
                    "{name} on {input:?}",
                );
            }
        }
        let error =
            |name, input| crate::interpret_region_compiled(&g, name, input, 17).unwrap_err();
        use crate::ExpectedFragment::CharacterClass;
        assert_eq!(error("cut", "ab").expected, [CharacterClass("e")]);
        assert_eq!(
            error("root", "a").expected,
            [
                CharacterClass("b"),
                CharacterClass("d"),
                CharacterClass("e")
            ]
        );
    }

    #[test]
    fn cuts_commit_after_success_through_nested_captures() {
        let g = CompiledGrammar::compose(
            source(
                "grammar commit
                 rule root = part:(item:(^[a] [b])) [!] #first | [ac] #fallback
                 end",
            ),
            [],
        )
        .unwrap();
        assert!(g.program.body(0).is_some());
        compare(&g, "root", &["ab!", "ab", "a", "c", ""]);
        let parse = |text| crate::interpret_region_compiled(&g, "root", text, 0);
        assert_eq!(parse("c").unwrap().root.alternative_name, Some("fallback"));
        let error = parse("a").unwrap_err();
        assert!(
            error
                .expected
                .contains(&crate::ExpectedFragment::CharacterClass("b"))
        );
        assert_eq!(parse("ab!").unwrap().root.alternative_name, Some("first"));
    }

    #[test]
    fn an_extension_can_commit_before_an_inherited_fallback() {
        let g = CompiledGrammar::compose(
            source("grammar base\nrule item = [ab] #plain"),
            [source(
                "grammar tagged extends base
                 rule item += ^[a] [!] #tagged
                 end",
            )],
        )
        .unwrap();
        assert!(g.program.body(0).is_some());
        compare(&g, "item", &["a!", "a", "b", ""]);
        assert!(crate::interpret_region_compiled(&g, "item", "a", 0).is_err());
        let inherited = crate::interpret_region_compiled(&g, "item", "b", 0).unwrap();
        assert_eq!(inherited.root.alternative_name, Some("plain"));
    }

    #[test]
    fn cuts_cannot_escape_their_choice_operand_or_rule() {
        let g = CompiledGrammar::compose(
            source(
                "grammar bounded
                 rule first = (^[a] [b] | [a]) #inner | [a] #outer
                 rule last = ([c] | ^[a] [b]) | [a] #outer
                 rule success = (^[a] | [c]) [b] | [a] #outer
                 rule optional = (^[a])? [b] | [a] #outer
                 rule many = (^[a])* [b] | [a] #outer
                 rule required = (^[a] [b])+ | [a] #outer
                 rule positive = &(^[a] [b]) [c] | [a] #outer
                 rule negative = !(^[a]) [c] | [a] #outer
                 rule call = child | [a] #outer
                 rule child = ^[a] [b]
                 end",
            ),
            [],
        )
        .unwrap();
        assert!(g.program.bodies.iter().all(Option::is_some));
        for name in [
            "first", "last", "success", "optional", "many", "required", "positive", "negative",
            "call",
        ] {
            compare(&g, name, &["a", "ab", "aab", "c", ""]);
            let node = crate::interpret_region_compiled(&g, name, "a", 0)
                .unwrap()
                .root;
            assert_eq!(node.alternative_name, Some("outer"), "{name}");
        }
    }

    #[test]
    fn token_runs_resolve_the_active_helper_before_scanning() {
        let mut g = CompiledGrammar::compose(
            source(
                "grammar words
                    rule word raw token = letter+
                    rule tail raw token = [_] letter*
                    rule letter raw = [a-z]
                    end",
            ),
            [],
        )
        .unwrap();
        assert!(g.program.bodies.iter().all(Option::is_some));
        let input = "a".repeat(2048);
        let report = crate::inspect_region_compiled(&g, "word", &input, 0);
        assert!(report.is_success());
        assert!(report.metrics.memo_entries < 4);
        compare(&g, "word", &["", "a", "abc", "a!"]);
        compare(&g, "tail", &["_", "_abc", "_1"]);
        g.push_layer(source(
            "grammar other extends words\nrule letter raw := [λ] [!]",
        ))
        .unwrap();
        compare(&g, "word", &["a", "λ", "λ!λ!", ""]);
        compare(&g, "tail", &["_", "_a", "_λ!"]);
        assert!(crate::interpret_region_compiled(&g, "word", "λ!λ!", 0).is_ok());
    }

    #[test]
    fn missing_rules_and_missing_operands_use_different_trivia_scopes() {
        let g = CompiledGrammar::compile(crate::parse_grammar_source(
            "rule call raw = [a] missing
             rule parent raw = [a] super.missing
             rule application raw = [a] missing<[b]>",
        ));
        // A call starts a new rule scope. A missing parent or application
        // fails in the raw caller, before any rule was entered.
        for (rule, start) in [("call", 9), ("parent", 8), ("application", 8)] {
            let err = crate::interpret_region_compiled(&g, rule, "a b", 7).unwrap_err();
            assert_eq!(err.span, crate::Span::new(start, 10), "{rule}");
        }
    }

    #[test]
    fn unchecked_missing_calls_fail_only_the_path_that_uses_them() {
        // Unchecked compilation permits an unresolved call after a terminal.
        let g = CompiledGrammar::compile(crate::parse_grammar_source(
            "grammar fallback
                 rule broken = [a] missing | [a] [c]
                 rule root = [c] | [a]
                 end",
        ));
        let p = &g.program;
        assert!(p.body(0).is_some());
        assert!(p.body(1).is_some());
        assert_eq!(p.terminals.len(), 2);
        assert!(crate::interpret_region_compiled(&g, "broken", "ac", 0).is_ok());
        let error = crate::interpret_region_compiled(&g, "broken", "a", 0).unwrap_err();
        assert!(
            error
                .expected
                .contains(&crate::ExpectedFragment::Rule("missing"))
        );
        compare(&g, "broken", &["a", "ac", "c"]);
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
