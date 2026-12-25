//! Conservative bounds on successful consumption, independent of parsing.

mod bounds;
#[cfg(test)]
mod tests;

use alloc::{collections::BTreeMap, vec, vec::Vec};
use bounds::{Bounds, Width};
use core::ops::Range;

use super::{AlternativeId, DeclarationId, Grammar, RuleExpression, RuleId, analysis::Reference};

/// Lower bounds on input consumed by successful matches in one composition.
///
/// Lookahead and optional expressions contribute zero. Choices include all
/// branches, even unreachable ones. A zero bound leaves open whether an
/// empty match is possible.
#[derive(Debug)]
pub struct Consumption<'a, 'g> {
    rules: Vec<Option<usize>>,
    repetitions: Vec<Repetition<'a, 'g>>,
    widened: bool,
}

/// One syntactic repetition across all analyzed calls of its containing rule.
#[derive(Debug)]
#[non_exhaustive]
pub struct Repetition<'a, 'g> {
    /// Original top-level alternative containing this repetition.
    pub branch: AlternativeId,
    /// The entire `*` or `+` expression, including its operand.
    pub expression: &'a RuleExpression<'g>,
    /// Minimum guaranteed advance in bytes of one successful iteration.
    /// `None` means no finite derivation of the operand was found.
    pub minimum_bytes: Option<usize>,
}

impl<'a, 'g> Consumption<'a, 'g> {
    /// Lower bound in bytes for the effective body of this declaration,
    /// across its callers. Returns `None` for bodies outside the analysis
    /// and for cycles with no finite derivation.
    #[must_use]
    pub fn minimum_bytes(&self, id: DeclarationId) -> Option<usize> {
        self.rules.get(id.0).copied().flatten()
    }

    /// Repetition sites in authored declaration and branch order.
    #[must_use]
    pub fn repetitions(&self) -> &[Repetition<'a, 'g>] {
        &self.repetitions
    }

    /// Whether the analysis used a conservative zero for an unresolved
    /// reference, invalid application or excess argument specializations.
    #[must_use]
    pub fn widened(&self) -> bool {
        self.widened
    }
}

impl<'g> Grammar<'g> {
    /// Computes conservative input bounds on demand. Starts with every
    /// effective non-parametric rule. Follows explicit calls in all branches,
    /// including predicates and argument expressions. Trivia can add bytes.
    ///
    /// Each application binds its arguments together. To bound expansion of
    /// recursive applications, excess specializations share a fallback with
    /// zero-width arguments. See [`Consumption::widened`].
    ///
    /// ```
    /// use arbeto::{Grammar, parse_grammar_source};
    ///
    /// let grammar = Grammar::compose(parse_grammar_source("
    ///     grammar lists
    ///     rule first = list<[a]?, [b]>
    ///     rule second = list<[a], [b]?>
    ///     rule list<item, sep> = item (sep item)*
    ///     end
    /// "), []).unwrap();
    ///
    /// let bounds = grammar.consumption();
    /// let list = grammar.effective_rule("list").unwrap();
    /// // The first list can be empty. In each call at least one of the
    /// // separator and item must consume a byte on every iteration.
    /// assert_eq!(bounds.minimum_bytes(list.declaration_id), Some(0));
    /// assert_eq!(bounds.repetitions()[0].minimum_bytes, Some(1));
    /// ```
    #[must_use]
    pub fn consumption(&self) -> Consumption<'_, 'g> {
        let mut builder = Builder {
            entry: self,
            bounds: Bounds::new(self.slots.len()),
            roots: vec![None; self.first_id + self.direct.len()],
            applications: BTreeMap::new(),
            pending: Vec::with_capacity(self.slots.len()),
            arguments: Vec::new(),
            repetitions: BTreeMap::new(),
            widened: false,
        };
        for (index, &slot) in self.slots.iter().enumerate() {
            if self.resolve_slot(slot).0.params.is_empty() {
                builder.call(self, RuleId(index), 0..0);
            }
        }
        builder.finish()
    }
}

struct Body<'a, 'g> {
    grammar: &'a Grammar<'g>,
    rule: RuleId,
    args: Range<usize>,
    output: Width,
}

struct Scope<'a, 'g> {
    author: &'a Grammar<'g>,
    params: &'a [&'g str],
    arguments: Range<usize>,
    branch: AlternativeId,
    repetition: usize,
}

struct Builder<'a, 'g> {
    entry: &'a Grammar<'g>,
    bounds: Bounds,
    roots: Vec<Option<Width>>,
    arguments: Vec<Width>,
    applications: BTreeMap<DeclarationId, Vec<(Range<usize>, Width)>>,
    pending: Vec<Body<'a, 'g>>,
    repetitions: BTreeMap<(AlternativeId, usize), (&'a RuleExpression<'g>, Width)>,
    widened: bool,
}

impl<'a, 'g> Builder<'a, 'g> {
    fn unknown(&mut self) -> Width {
        self.widened = true;
        Bounds::ZERO
    }

    fn call(&mut self, grammar: &'a Grammar<'g>, rule: RuleId, args: Range<usize>) -> Width {
        let id = grammar.slot_declaration(rule);
        if grammar.resolve_slot(grammar.slots[rule.0]).0.params.len() != args.len() {
            return self.unknown();
        }
        let root = &mut self.roots[id.0];
        let output = if args.is_empty() {
            if let Some(width) = *root {
                return width;
            }
            *root.insert(self.bounds.variable())
        } else {
            // Compare references to width variables, never their current
            // values. Forwarding and permutations can reuse an instance
            // before any argument's bound has been computed.
            const LIMIT: usize = 32;
            let cases = self.applications.entry(id).or_default();
            if let Some((_, width)) = cases
                .iter()
                .find(|(key, _)| self.arguments[key.clone()] == self.arguments[args.clone()])
            {
                return *width;
            }
            if cases.len() >= LIMIT {
                self.widened = true;
                if let Some((_, fallback)) = cases.get(LIMIT) {
                    return *fallback;
                }
                self.arguments[args.clone()].fill(Bounds::ZERO);
            }
            let width = self.bounds.variable();
            cases.push((args.clone(), width));
            let aggregate = *root.get_or_insert_with(|| self.bounds.variable());
            self.bounds.alternative(aggregate, width);
            width
        };
        self.pending.push(Body {
            grammar,
            rule,
            args,
            output,
        });
        output
    }

    fn expression(&mut self, scope: &mut Scope<'a, 'g>, expr: &'a RuleExpression<'g>) -> Width {
        use RuleExpression::*;
        match expr {
            Literal(text) | AsciiCaselessLiteral(text) => match text.len() {
                0 => Bounds::ZERO,
                1 => Bounds::ONE,
                n => self.bounds.literal(n),
            },
            CharacterClass(_) => Bounds::ONE,
            UntilLiteral(_) => Bounds::ZERO,
            Nest { open, body, close } => {
                let inner = self.expression(scope, body);
                let delimiters = self.bounds.literal(open.len().saturating_add(close.len()));
                self.bounds.sum(inner, delimiters)
            }
            Rule(_) | Super(_) | Apply { .. } => {
                let target = self.entry.reference(scope.author, scope.params, expr);
                let args = match expr {
                    Apply { args, .. } => {
                        // Reserve the tuple first. Nested applications append their
                        // own arguments while these expressions are evaluated.
                        let start = self.arguments.len();
                        let range = start..start + args.len();
                        self.arguments.resize(range.end, Bounds::ZERO);
                        for (i, arg) in args.iter().enumerate() {
                            let width = self.expression(scope, arg);
                            self.arguments[start + i] = width;
                        }
                        range
                    }
                    _ => 0..0,
                };
                match target {
                    Some(Reference::Parameter(i)) => self.arguments[scope.arguments.clone()]
                        .get(i)
                        .copied()
                        .unwrap_or_else(|| self.unknown()),
                    Some(Reference::Call {
                        target: Some((grammar, id)),
                        ..
                    }) => self.call(grammar, id, args),
                    _ => self.unknown(),
                }
            }
            Sequence(items) => items.iter().fold(Bounds::ZERO, |sum, item| {
                let width = self.expression(scope, item);
                self.bounds.sum(sum, width)
            }),
            Choice(items) => {
                let output = self.bounds.variable();
                for item in items {
                    let width = self.expression(scope, item);
                    self.bounds.alternative(output, width);
                }
                output
            }
            Optional(inner) | And(inner) | Not(inner) => {
                self.expression(scope, inner);
                Bounds::ZERO
            }
            OneOrMore(inner) | ZeroOrMore(inner) => {
                let site = (scope.branch, scope.repetition);
                scope.repetition += 1;
                let width = self.expression(scope, inner);
                let (_, aggregate) = self
                    .repetitions
                    .entry(site)
                    .or_insert_with(|| (expr, self.bounds.variable()));
                self.bounds.alternative(*aggregate, width);
                if matches!(expr, OneOrMore(_)) {
                    width
                } else {
                    Bounds::ZERO
                }
            }
            Alternative { inner, .. } => self.expression(scope, inner),
            Named { inner, .. } | Transform { input: inner, .. } | Cut(inner) => {
                self.expression(scope, inner)
            }
        }
    }

    fn finish(mut self) -> Consumption<'a, 'g> {
        while let Some(body) = self.pending.pop() {
            for (branch, expr, author) in body.grammar.branches(body.rule) {
                let params = &author
                    .declaration(branch.declaration)
                    .expect("branch declaration")
                    .params;
                let mut scope = Scope {
                    author,
                    params,
                    arguments: body.args.clone(),
                    branch,
                    repetition: 0,
                };
                let width = self.expression(&mut scope, expr);
                self.bounds.alternative(body.output, width);
            }
        }
        self.bounds.solve();
        Consumption {
            rules: self
                .roots
                .into_iter()
                .map(|root| root.and_then(|w| self.bounds.get(w)))
                .collect(),
            repetitions: self
                .repetitions
                .into_iter()
                .map(|((branch, _), (expression, width))| Repetition {
                    branch,
                    expression,
                    minimum_bytes: self.bounds.get(width),
                })
                .collect(),
            widened: self.widened,
        }
    }
}
