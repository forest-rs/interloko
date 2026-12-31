//! Each layer owns its instructions, including the bodies of actual arguments
//! and left-recursive alternatives. Calls retain their lexical author while
//! ordinary rule dispatch goes through the entry grammar.

use alloc::{boxed::Box, collections::BTreeMap, vec::Vec};
use core::{num::NonZeroU32, ops::Range};

use super::{Grammar, Origin, RuleExpression, RuleId, RuleShape, TriviaMode};
use crate::class::Class;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Program<'g> {
    pub(crate) symbols: super::symbols::Shared<super::symbols::Symbols<'g>>,
    definitions: Vec<Definition<'g>>,
    // Call-free bodies linked against this entry grammar, including
    // inherited tokens whose helper definitions may have changed.
    scans: Vec<Option<Scan>>,
    parts: Vec<ScanPart>,
    applications: Vec<Application>,
    parameters: Vec<(usize, Scope)>,
    code: Vec<Op<'g>>,
    // Like declaration IDs, terminal IDs are disjoint across layers.
    first_terminal: usize,
    terminals: Vec<(Terminal<'g>, Option<Class>)>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Scan {
    parts: Range<usize>,
    pub raw: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ScanPart {
    pub terminal: usize,
    pub mode: ScanMode,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ScanMode {
    One,
    Optional,
    Run { required: bool },
}

/// Contiguous instruction range in the owning program.
pub(crate) type Body = Range<usize>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Definition<'g> {
    pub body: Body,
    /// Ordinary calls grow left-recursive groups. An explicit application
    /// (including `name<>`) evaluates the body with substitution semantics.
    pub growth: Option<Box<Group<'g>>>,
}

/// A nested choice can finish growing before it seeds its enclosing group.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Group<'g> {
    pub label: Option<&'g str>,
    pub arms: Vec<Arm<'g>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Arm<'g> {
    Seed(Body),
    Nested(Group<'g>),
    Tail {
        binding: Option<&'g str>,
        label: Option<&'g str>,
        body: Body,
    },
}

/// Each site is distinct for recursion detection. Structurally identical
/// argument lists share a key within the program for packrat reuse.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Application {
    pub call: Call,
    pub args: Vec<Body>,
    pub key: usize,
    pub layer: NonZeroU32,
    pub end: usize,
}

#[derive(Clone, Copy)]
enum ChoiceSite<'a> {
    Rule(&'a str, &'a [Origin]),
    Nested(bool),
    Repeated,
}

struct Pool<'a, 'g> {
    layer: NonZeroU32,
    token: bool,
    terminals: BTreeMap<Terminal<'g>, usize>,
    arguments: Vec<&'a [RuleExpression<'g>]>,
    params: &'a [&'g str],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Op<'g> {
    /// Select the lexical scope of an edited alternative.
    Branch(u32),
    /// Publish the label of a successful branch to the enclosing rule.
    Label(&'g str),
    /// Bind children emitted since the matching checkpoint.
    Bind(&'g str),
    Match(usize),
    /// The preceding literal matched. Its width identifies the opener after trivia.
    Enter(usize),
    Leave,
    Call(Call),
    Apply(usize),
    Parameter(usize),
    /// An unresolved reference in unchecked input fails only its own path.
    Missing(&'g str),
    /// No rule call is made when the enclosing operand cannot be resolved.
    MissingOperand(&'g str),
    /// Start accumulating expectations for an ordered choice.
    Choice,
    /// Save input and pending children for an operand.
    Try(Guard),
    /// Fuse the checkpoint with the following call. Predict in the
    /// runtime scope so inherited choices see the current overrides.
    TryCall {
        call: Call,
        retry: usize,
    },
    /// Try a single terminal or rule call followed by Repeat.
    Run(Guard),
    /// Accept a successful optional operand.
    Accept,
    Cut(CutTarget),
    /// Discard a successful alternative's checkpoint and jump past its siblings.
    Commit {
        end: usize,
        branch: Option<usize>,
    },
    /// Advance the checkpoint and retry the operand if it made progress.
    Repeat(usize),
    /// Restore a successful predicate's checkpoint. A negative test fails here.
    Test(bool),
    /// A failed keyword boundary should diagnose the whole keyword.
    KeywordBoundary(&'g str),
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

/// Dense across the grammar stack, including terminals from inherited bodies.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TerminalId(pub(crate) usize);

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Terminal<'g> {
    Literal(&'g str),
    Caseless(&'g str),
    Class(&'g str),
    Until(&'g str),
}

/// Only captures can leave a checkpoint between a cut and its choice.
/// Loops, predicates, optionals and nested choices delimit a new scope.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CutTarget {
    Choice(usize),
    /// Return the commit to the substitution site or left-recursion driver.
    /// Generated growth keeps the arm checkpoint below any open captures.
    Return(usize),
    Ignore,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Scope {
    pub forward_label: bool,
    pub cut: CutTarget,
}

impl Scope {
    const RULE: Self = Self {
        forward_label: true,
        cut: CutTarget::Ignore,
    };

    const OPERAND: Self = Self {
        forward_label: true,
        cut: CutTarget::Return(0),
    };

    fn without_label(self) -> Self {
        Self {
            forward_label: false,
            ..self
        }
    }
}

impl<'g> Program<'g> {
    pub(crate) fn compile(grammar: &'_ Grammar<'g>) -> Self {
        let mut program = Self {
            first_terminal: grammar.parent().map_or(0, |parent| {
                parent.program.first_terminal + parent.program.terminals.len()
            }),
            ..Self::default()
        };
        let mut pool = Pool {
            layer: grammar.layer_id(),
            token: false,
            terminals: BTreeMap::new(),
            arguments: Vec::new(),
            params: &[],
        };
        for direct in grammar.direct_rules() {
            let rule = grammar.effective_body(direct);
            pool.token = rule.shape == RuleShape::Token;
            pool.params = &rule.params;
            let origins = grammar.origins(rule.name);
            let mut expr = &rule.expression;
            // A rule-wide transform does not introduce a branch of its own.
            while let RuleExpression::Transform { input, .. } = expr {
                expr = input;
            }
            let start = program.code.len();
            if let RuleExpression::Choice(items) = expr {
                program.lower_choice(
                    grammar,
                    items,
                    &mut pool,
                    ChoiceSite::Rule(rule.name, origins),
                );
            } else {
                program.lower(grammar, expr, &mut pool, Scope::RULE);
            }
            let body = start..program.code.len();
            let growth = (rule.params.is_empty() && recursive_choice(expr, rule.name))
                .then(|| Box::new(program.group(grammar, expr, &mut pool, rule.name, origins)));
            let definition = Definition { body, growth };
            program.definitions.push(definition);
        }
        pool.params = &[];
        let mut parts = Vec::new();
        for slot in &grammar.slots {
            let (rule, owner) = grammar.resolve_slot(*slot);
            parts.clear();
            // A plain alias can enter a raw helper after skipping trivia
            // once. Never flatten a mix of raw and skipping components.
            let raw = rule.trivia.raw_body()
                || matches!(
                    rule.expression,
                    RuleExpression::Rule(_) | RuleExpression::Super(_)
                );
            let mut remaining = MAX_SCAN_PARTS;
            let scan = if rule.shape == RuleShape::Token
                && rule.params.is_empty()
                && rule.excluded_text.is_empty()
                && scan_parts(
                    grammar,
                    raw.then_some(owner),
                    &rule.expression,
                    &mut parts,
                    &mut remaining,
                ) {
                let start = program.parts.len();
                for &(terminal, mode) in &parts {
                    let terminal = program.intern(&mut pool, terminal);
                    program.parts.push(ScanPart { terminal, mode });
                }
                Some(Scan {
                    parts: start..program.parts.len(),
                    raw,
                })
            } else {
                None
            };
            program.scans.push(scan);
        }
        program.symbols =
            super::symbols::Symbols::new(grammar, &program.code, &program.terminals).into();
        program
    }

    pub(crate) fn scan(&self, id: RuleId) -> Option<&Scan> {
        self.scans[id.0].as_ref()
    }

    pub(super) fn definition(&self, index: usize) -> &Definition<'g> {
        &self.definitions[index]
    }

    pub(crate) fn parts(&self, scan: &Scan) -> &[ScanPart] {
        &self.parts[scan.parts.clone()]
    }

    pub(crate) fn application(&self, index: usize) -> &Application {
        &self.applications[index]
    }

    pub(crate) fn parameter(&self, index: usize) -> (usize, Scope) {
        self.parameters[index]
    }

    fn group<'a>(
        &mut self,
        grammar: &'a Grammar<'g>,
        expr: &'a RuleExpression<'g>,
        pool: &mut Pool<'a, 'g>,
        name: &str,
        origins: &[Origin],
    ) -> Group<'g> {
        let (RuleExpression::Choice(items), label) = match_input(expr) else {
            unreachable!("left recursion requires a choice")
        };
        let mut arms = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            let author = grammar.branch(origins, index);
            let start = self.code.len();
            arms.push(
                if let Some((binding, tail)) = lr_alternative_tail(item, name) {
                    for child in tail {
                        self.lower(author, child, pool, Scope::OPERAND.without_label());
                    }
                    Arm::Tail {
                        binding,
                        label: match_input(item).1,
                        body: start..self.code.len(),
                    }
                } else if recursive_choice(item, name) {
                    Arm::Nested(self.group(author, item, pool, name, &[]))
                } else {
                    self.lower(author, item, pool, Scope::OPERAND);
                    Arm::Seed(start..self.code.len())
                },
            );
        }
        Group { label, arms }
    }

    pub(crate) fn op(&self, index: usize) -> Op<'g> {
        self.code[index]
    }

    pub(crate) fn terminal_id(&self, index: usize) -> TerminalId {
        TerminalId(self.first_terminal + index)
    }

    pub(crate) fn terminal(&self, index: usize) -> (Terminal<'g>, Option<&Class>) {
        let (terminal, class) = &self.terminals[index];
        (*terminal, class.as_ref())
    }

    fn lower_choice<'a>(
        &mut self,
        grammar: &'a Grammar<'g>,
        items: &'a [RuleExpression<'g>],
        pool: &mut Pool<'a, 'g>,
        site: ChoiceSite<'_>,
    ) {
        if items.is_empty() {
            self.code.push(Op::Fail);
            return;
        }
        self.code.push(Op::Choice);
        let mut exits = Vec::with_capacity(items.len());
        let mut earlier = matches!(site, ChoiceSite::Repeated).then_some(0u128);
        let forward_label = match site {
            ChoiceSite::Rule(..) => true,
            ChoiceSite::Nested(forward) => forward,
            ChoiceSite::Repeated => false,
        };
        for (index, item) in items.iter().enumerate() {
            let retry = index + 1 < items.len();
            let start = self.code.len();
            self.code.push(Op::Try(Guard::Last));
            // Only the outer choice of an edited rule has origins. Every
            // retry selects its own author relative to the same rule owner.
            let params = pool.params;
            let author = if let ChoiceSite::Rule(name, origins) = site
                && let Some(&origin) = origins.get(index)
            {
                self.code.push(Op::Branch(origin.depth));
                let author = grammar.author(origin.depth);
                pool.params = &author.rule(name).expect("branch declaration").params;
                author
            } else {
                grammar
            };
            let scope = Scope {
                forward_label,
                cut: CutTarget::Choice(0),
            };
            if params.len() == pool.params.len() {
                self.lower(author, item, pool, scope);
            } else {
                // Unchecked composition may leave an incompatible arm.
                self.code.push(Op::Fail);
            }
            if let Some(mask) = earlier {
                earlier = self.batch_class_arm(start + 1, mask);
            }
            pool.params = params;
            exits.push(self.code.len());
            self.code.push(Op::Fail);
            if retry {
                let retry = self.code.len();
                self.code[start] = match self.code[start + 1] {
                    Op::Call(call) => Op::TryCall { call, retry },
                    _ => Op::Try(Guard::Retry(retry)),
                };
            }
        }
        let end = self.code.len();
        for (index, exit) in exits.into_iter().enumerate() {
            self.code[exit] = Op::Commit {
                end,
                branch: matches!(site, ChoiceSite::Rule(..)).then_some(index),
            };
        }
    }

    // In a token like ([\\] [^\n] | [^"\\])*, a bare class can take
    // a whole run if every character it consumes must miss earlier arms.
    // Prove this only for arms starting with an ASCII-only class. Calls,
    // nullable prefixes and literals (which may skip trivia) stop the proof.
    fn batch_class_arm(&mut self, start: usize, earlier: u128) -> Option<u128> {
        let Op::Match(index) = *self.code.get(start)? else {
            return None;
        };
        let class = self.terminal(index).1?.view();
        let next = (!class.negated && class.unicode.is_empty()).then_some(earlier | class.ascii);
        if self.code.len() == start + 1 && class.ascii & earlier == 0 {
            // The existing + scanner preserves the authored expression and
            // uses the same byte limits in the interpreter and generated code.
            self.code[start] = Op::Run(Guard::Required);
            self.code.push(Op::Match(index));
            self.code.push(Op::Repeat(start + 1));
        }
        next
    }

    fn lower<'a>(
        &mut self,
        grammar: &'a Grammar<'g>,
        expr: &'a RuleExpression<'g>,
        pool: &mut Pool<'a, 'g>,
        scope: Scope,
    ) {
        use RuleExpression::*;
        match expr {
            Super(name) if grammar.parent().is_none() => self.code.push(Op::MissingOperand(name)),
            Rule(name) | Super(name) => {
                if matches!(expr, Rule(_))
                    && let Some(index) = pool.params.iter().position(|p| p == name)
                {
                    self.code.push(Op::Parameter(self.parameters.len()));
                    self.parameters.push((index, scope));
                } else {
                    self.code
                        .push(Call::bind(grammar, expr).map_or(Op::Missing(name), Op::Call));
                }
            }
            Apply { rule, args } => {
                let Some(target) = Call::bind(grammar, expr) else {
                    self.code.push(Op::MissingOperand(rule));
                    return;
                };
                let key = pool
                    .arguments
                    .iter()
                    .position(|known| *known == args)
                    .unwrap_or_else(|| {
                        pool.arguments.push(args);
                        pool.arguments.len() - 1
                    });
                // Skip the argument bodies at the call site. A parameter
                // instruction evaluates one in its caller's environment.
                let site = self.code.len();
                self.code.push(Op::Fail);
                let mut bodies = Vec::with_capacity(args.len());
                for arg in args {
                    let start = self.code.len();
                    self.lower(grammar, arg, pool, Scope::OPERAND);
                    bodies.push(start..self.code.len());
                }
                self.code[site] = Op::Apply(self.applications.len());
                self.applications.push(Application {
                    call: target,
                    layer: pool.layer,
                    args: bodies,
                    key,
                    end: self.code.len(),
                });
            }
            Sequence(items) => {
                for item in items {
                    self.lower(grammar, item, pool, scope.without_label());
                }
                // Keep the ordinary lookahead call (including dialect overrides)
                // but report the expectation at the beginning of the literal.
                if let [Literal(text), Not(next)] = items.as_slice()
                    && matches!(next.as_ref(), Rule("word-char"))
                    && let Some(test @ Op::Test(false)) = self.code.last_mut()
                {
                    *test = Op::KeywordBoundary(text);
                }
            }
            Choice(items) => self.lower_choice(
                grammar,
                items,
                pool,
                ChoiceSite::Nested(scope.forward_label),
            ),
            Optional(inner) | ZeroOrMore(inner) | OneOrMore(inner) | And(inner) | Not(inner) => {
                let start = self.code.len();
                self.code.push(Op::Try(Guard::Required));
                if pool.token
                    && let Choice(items) = inner.as_ref()
                    && matches!(expr, ZeroOrMore(_) | OneOrMore(_))
                {
                    self.lower_choice(grammar, items, pool, ChoiceSite::Repeated);
                } else {
                    self.lower(
                        grammar,
                        inner,
                        pool,
                        Scope {
                            forward_label: scope.forward_label && matches!(expr, Optional(_)),
                            cut: CutTarget::Ignore,
                        },
                    );
                }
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
                self.lower(grammar, inner, pool, scope.without_label());
                if scope.forward_label {
                    self.code.push(Op::Label(name));
                }
            }
            Named { name, inner } => {
                self.code.push(Op::Try(Guard::Required));
                let nested = Scope {
                    cut: match scope.cut {
                        CutTarget::Choice(offset) => CutTarget::Choice(offset + 1),
                        CutTarget::Return(offset) => CutTarget::Return(offset + 1),
                        CutTarget::Ignore => CutTarget::Ignore,
                    },
                    ..scope
                };
                self.lower(grammar, inner, pool, nested);
                self.code.push(Op::Bind(name));
            }
            Cut(inner) => {
                self.lower(grammar, inner, pool, scope);
                if scope.cut != CutTarget::Ignore {
                    self.code.push(Op::Cut(scope.cut));
                }
            }
            Transform { input, .. } => self.lower(grammar, input, pool, scope),
            Literal(text) => self.emit_terminal(pool, Terminal::Literal(text)),
            AsciiCaselessLiteral(text) => self.emit_terminal(pool, Terminal::Caseless(text)),
            CharacterClass(text) => self.emit_terminal(pool, Terminal::Class(text)),
            UntilLiteral(text) => self.emit_terminal(pool, Terminal::Until(text)),
            Nest { open, body, close } => {
                self.emit_terminal(pool, Terminal::Literal(open));
                self.code.push(Op::Enter(open.len()));
                self.lower(grammar, body, pool, scope.without_label());
                self.emit_terminal(pool, Terminal::Literal(close));
                self.code.push(Op::Leave);
            }
        }
    }

    fn emit_terminal(&mut self, pool: &mut Pool<'_, 'g>, terminal: Terminal<'g>) {
        let index = self.intern(pool, terminal);
        self.code.push(Op::Match(index));
    }

    fn intern(&mut self, pool: &mut Pool<'_, 'g>, terminal: Terminal<'g>) -> usize {
        *pool.terminals.entry(terminal).or_insert_with(|| {
            let compiled = match terminal {
                Terminal::Class(class) => Some(Class::new(class)),
                _ => None,
            };
            self.terminals.push((terminal, compiled));
            self.terminals.len() - 1
        })
    }
}

// Limit both compilation stack depth and code duplication, including cycles.
const MAX_SCAN_PARTS: usize = 32;

// Only fuse straight-line token components. Other expressions keep
// their ordinary call, cut and label boundaries.
fn scan_parts<'a, 'g>(
    entry: &'a Grammar<'g>,
    owner: Option<&'a Grammar<'g>>,
    expr: &'a RuleExpression<'g>,
    parts: &mut Vec<(Terminal<'g>, ScanMode)>,
    remaining: &mut usize,
) -> bool {
    use RuleExpression::*;
    if *remaining == 0 {
        return false;
    }
    *remaining -= 1;
    match expr {
        Sequence(items) => {
            return items
                .iter()
                .all(|e| scan_parts(entry, owner, e, parts, remaining));
        }
        Rule(_) | Super(_) => {
            let Some(owner) = owner else {
                return false;
            };
            let Some((scope, id)) = Call::bind(owner, expr).and_then(|c| c.target(entry, owner))
            else {
                return false;
            };
            let target = scope.resolve_call(id).expect("bound helper");
            return target.rule.trivia == TriviaMode::Raw
                && target.rule.params.is_empty()
                && target.rule.excluded_text.is_empty()
                && scan_parts(
                    entry,
                    Some(target.owner),
                    &target.rule.expression,
                    parts,
                    remaining,
                );
        }
        _ => {}
    }
    let (operand, mode) = match expr {
        Optional(inner) => (&**inner, ScanMode::Optional),
        ZeroOrMore(inner) | OneOrMore(inner) if matches!(**inner, CharacterClass(_)) => (
            &**inner,
            ScanMode::Run {
                required: matches!(expr, OneOrMore(_)),
            },
        ),
        _ => (expr, ScanMode::One),
    };
    let terminal = match operand {
        Literal(text) => Terminal::Literal(text),
        AsciiCaselessLiteral(text) => Terminal::Caseless(text),
        CharacterClass(text) => Terminal::Class(text),
        _ => return false,
    };
    parts.push((terminal, mode));
    true
}

impl<'g> Grammar<'g> {
    pub(crate) fn terminal_kind(&self, TerminalId(id): TerminalId) -> crate::SyntaxKind<'g> {
        let symbols = self.symbols();
        let (kind, name) = symbols.terminals[id];
        symbols.kinds[kind.slot(name, symbols.names.len())]
    }
}

impl Call {
    pub(crate) fn bind(author: &'_ Grammar<'_>, expr: &RuleExpression<'_>) -> Option<Self> {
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
        entry: &'a Grammar<'g>,
        author: &'a Grammar<'g>,
    ) -> Option<(&'a Grammar<'g>, RuleId)> {
        Some(match self {
            Self::Entry(id) => (entry, id),
            Self::Local(id) => (author, id),
            Self::Super(id) => (author.parent()?, id),
        })
    }
}

/// Labels and transforms do not change the shape used to recognize
/// repeated roots or direct left recursion.
pub(crate) fn match_input<'r, 'g>(
    mut expression: &'r RuleExpression<'g>,
) -> (&'r RuleExpression<'g>, Option<&'g str>) {
    let mut label = None;
    loop {
        match expression {
            RuleExpression::Transform { input, .. } => expression = input,
            RuleExpression::Alternative { name, inner } => {
                label = Some(*name);
                expression = inner;
            }
            _ => return (expression, label),
        }
    }
}

fn recursive_choice(expression: &RuleExpression<'_>, name: &str) -> bool {
    matches!(match_input(expression).0, RuleExpression::Choice(items)
        if items.iter().any(|alt| lr_alternative_tail(alt, name).is_some()
            || recursive_choice(alt, name)))
}

type LrTail<'r, 'g> = (Option<&'g str>, &'r [RuleExpression<'g>]);

/// Detects whether `alt` is a left-recursive alternative for
/// `rule_name`. Returns `(binding, tail)` where `binding` carries the
/// `name:expr` label applied to the leading self-reference (if any) and
/// `tail` is the rest of the sequence after that self-reference.
///
/// Shapes recognized as LR:
/// - bare `Rule(self)` → `(None, [])`
/// - `Named { name, inner: Rule(self) }` → `(Some(name), [])`
/// - `Sequence([Rule(self), tail...])` → `(None, [tail...])`
/// - `Sequence([Named { name, inner: Rule(self) }, tail...])`
///   → `(Some(name), [tail...])`
///
/// Other shapes — including a `Named` wrapper around an entire
/// sequence whose first item is the self-reference — fall through so
/// the caller treats them as non-LR. Those forms are rare and the
/// binding semantics are ambiguous; users who hit them should rewrite
/// to one of the supported shapes.
fn lr_alternative_tail<'r, 'g>(
    alt: &'r RuleExpression<'g>,
    rule_name: &str,
) -> Option<LrTail<'r, 'g>> {
    let (alt, _) = match_input(alt);
    if let Some(binding) = peel_self_reference(alt, rule_name) {
        return Some((binding, &[]));
    }
    let items = match alt {
        RuleExpression::Sequence(items) => items.as_slice(),
        _ => return None,
    };
    let first = items.first()?;
    let binding = peel_self_reference(first, rule_name)?;
    Some((binding, &items[1..]))
}

/// Returns `Some(binding_name)` when `expr` is `Rule(rule_name)` or a
/// `Named { inner: Rule(rule_name) }` wrapper around it. `binding_name`
/// is `None` for the bare reference and `Some(name)` for the
/// `name:expr` wrapper.
fn peel_self_reference<'g>(expr: &RuleExpression<'g>, rule_name: &str) -> Option<Option<&'g str>> {
    match expr {
        RuleExpression::Rule(name) if *name == rule_name => Some(None),
        RuleExpression::Named { name, inner } => match inner.as_ref() {
            RuleExpression::Rule(inner_name) if *inner_name == rule_name => Some(Some(*name)),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Grammar;
    use crate::parse_grammar_source as source;

    fn check_reuse(g: &Grammar<'_>, name: &str, inputs: &[&str]) {
        let mut parser = g.parser();
        for &input in inputs {
            let actual = parser.inspect(name, input, 17);
            let expected = g.parser().inspect(name, input, 17);
            assert_eq!(actual, expected, "{name} on {input:?}");
        }
    }

    #[test]
    fn argument_cuts_propagate_at_substitution_and_stop_at_the_application() {
        let g = Grammar::unchecked(
            crate::parse_grammar_source(
                "rule committed = test<^[a]>
             rule failed = test<(^[a] [b])>
             rule outer = test<^[a]> | [a] #fallback
             rule test<x> = x [!] | [a]",
            )
            .rules,
        );
        for name in ["committed", "failed"] {
            assert!(g.parser().parse(name, "a", 0).is_err());
        }
        let parsed_tree = g.parser().parse("outer", "a", 0).unwrap();
        let root = parsed_tree.matched().unwrap();
        assert_eq!(root.element().alternative_name, Some("fallback"));
        assert!(g.parser().parse("failed", "ab!", 0).is_ok());
    }

    #[test]
    fn a_forwarded_argument_keeps_the_callers_lexical_scope() {
        let g = Grammar::compose(
            source(
                "grammar base
                    rule helper local = [a]
                    rule root = outer<helper>
                    rule outer<x> = inner<x>
                    rule inner<y> = y #plain
                    end",
            ),
            [source(
                "grammar extra extends base
                     rule helper local := [b]
                     rule inner<item> += item helper #extra
                     end",
            )],
        )
        .unwrap();
        // The inherited argument resolves in base. The helper beside it
        // resolves in the layer that contributed the winning alternative.
        let parsed_tree = g.parser().parse("root", "ab", 0).unwrap();
        let root = parsed_tree.matched().unwrap();
        assert_eq!(
            root.children().next().unwrap().element().alternative_name,
            Some("extra")
        );
        assert!(g.parser().parse("root", "bb", 0).is_err());
    }

    #[test]
    fn explicit_empty_arguments_keep_application_semantics_on_recursive_rules() {
        let g = Grammar::unchecked(
            crate::parse_grammar_source(
                "rule root = expr<>
             rule expr = expr [+] digit | digit
             rule digit = [0-9]",
            )
            .rules,
        );
        // Plain application splices its children. A normal call retains expr.
        let parsed_tree = g.parser().parse("root", "1", 0).unwrap();
        let root = parsed_tree.matched().unwrap();
        assert!(root.children().next().unwrap().is_rule("digit"));
        assert!(g.parser().parse("expr", "1+2", 0).is_ok());
    }

    #[test]
    fn choice_predictions_follow_overrides_and_preserve_diagnostics_and_reads() {
        let grammar = Grammar::compose(
            source(
                "grammar base
                rule root raw = first `!` | second | other
                rule first = [a]
                rule second raw = [b]
                rule other = [c]
                end",
            ),
            [source(
                "grammar dialect extends base
                rule first := [d]
                rule trivia raw = [_]+
                end",
            )],
        )
        .unwrap();
        let mut ordinary = grammar.clone();
        let mut guards = 0;
        for op in &mut ordinary.parent.as_mut().unwrap().program.code {
            if let Op::TryCall { retry, .. } = *op {
                *op = Op::Try(Guard::Retry(retry));
                guards += 1;
            }
        }
        assert_eq!(guards, 2);
        for src in ["_d!", "b", "_b", "_c", "_a!", "d?", "λ", ""] {
            let check = |g: &Grammar<'static>| {
                let mut p = g.parser();
                let mut reads = Vec::new();
                let tree = p.inspect_with_reads("root", src, 17, |r| reads.push(r));
                let report = p.explain("root", src, 17);
                let mut values = Vec::new();
                let reduced = p
                    .reduce(
                        "root",
                        src,
                        17,
                        &mut crate::CollectInto::new(&mut values, Some),
                    )
                    .map(|_| ());
                (tree, reads, report, reduced, values)
            };
            assert_eq!(check(&grammar), check(&ordinary), "{src:?}");
        }
    }

    #[test]
    fn winning_sequence_discards_the_failed_prefix_and_shares_terminals() {
        let g = Grammar::compose(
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
        let instructions = &p.code[p.definition(0).body.clone()];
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
        check_reuse(&g, "root", &["Abλ?", "aBx!", " Abλ  ?", "abλ.", "ab", ""]);
        check_reuse(&g, "opaque", &["( π )", "()", "(x", "(a)b"]);
        check_reuse(&g, "mixed", &["?", "Ab12", "Abλ"]);
    }

    #[test]
    fn labels_only_reach_the_rule_through_transparent_wrappers() {
        use crate::{RuleExpression as E, SourceAuthoredRule};
        use alloc::vec;

        let branch = || E::alternative("inner", E::character_class("a"));
        let grammar = Grammar::unchecked(vec![
            SourceAuthoredRule::new("optional", E::optional(E::named("part", branch()))),
            SourceAuthoredRule::new("outer", E::alternative("outer", branch())),
            SourceAuthoredRule::new("loop", E::one_or_more(branch())),
            SourceAuthoredRule::new("sequence", E::sequence(vec![branch(), E::literal("!")])),
            SourceAuthoredRule::new("probe", E::choice(vec![E::not(branch()), E::literal("a")])),
        ]);
        for (name, input, label) in [
            ("optional", "a", Some("inner")),
            ("optional", "", None),
            ("outer", "a", Some("outer")),
            ("loop", "aa", None),
            ("sequence", "a!", None),
            ("probe", "a", None),
        ] {
            check_reuse(&grammar, name, &[input]);
            let parsed_tree = grammar.parser().parse(name, input, 0).unwrap();
            let node = parsed_tree.matched().unwrap();
            assert_eq!(node.element().alternative_name, label);
        }
    }

    #[test]
    fn edited_alternatives_keep_their_author_across_retries_and_inheritance() {
        let grammar = Grammar::compose(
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
        check_reuse(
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
            let parsed_tree = grammar.parser().parse("atom", text, 0).unwrap();
            let node = parsed_tree.matched().unwrap();
            assert_eq!(node.element().alternative_name, Some(label));
            assert_eq!(node.action(&grammar).unwrap().name, action);
        }
    }

    #[test]
    fn captures_belong_to_the_winning_path_even_after_a_memo_hit() {
        let grammar = Grammar::compose(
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
        check_reuse(&grammar, "root", &["abx", "ab!", "ab", "a", ""]);
        let report = grammar.parser().inspect("root", "abx", 0);
        assert!(report.metrics.memo_hits > 0);
        let parsed_tree = report.into_result().unwrap();
        let node = parsed_tree.matched().unwrap();
        assert_eq!(node.element().alternative_name, Some("second"));
        assert_eq!(node.action(&grammar).unwrap().name, "emit");
        assert_eq!(node.children().count(), 3);
        assert_eq!(
            node.children().next().unwrap().element().binding_name,
            Some("kept")
        );
        assert_eq!(
            node.children().nth(1).unwrap().element().binding_name,
            Some("kept")
        );
        assert_eq!(node.children().nth(2).unwrap().element().binding_name, None);
    }

    #[test]
    fn nested_choices_predicates_and_retries_restore_their_own_children() {
        let g = Grammar::compose(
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
        let good = "abacda!";
        let tree = g.parser().inspect("root", good, 17);
        let root = tree.root();
        // Predicates inspect complete rules, but contribute no children.
        assert_eq!(root.walk().filter(|node| node.is_rule("letter")).count(), 3);
        check_reuse(
            &g,
            "root",
            &[good, "!", "a!", "ab!", "acd!", "ac!", "abc", ""],
        );
    }

    #[test]
    fn empty_iterations_keep_only_the_required_first_match() {
        let g = Grammar::compose(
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
        for (name, count) in [("optional", 0), ("required", 1)] {
            let tree = g.parser().inspect(name, "x", 17);
            let root = tree.root();
            assert_eq!(
                root.walk().filter(|node| node.is_rule("blank")).count(),
                count
            );
            check_reuse(&g, name, &["x", "aax", "aa", ""]);
        }
    }

    #[test]
    fn replay_merges_only_eligible_failures_and_hides_lookahead() {
        let g = Grammar::compose(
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
        for name in ["root", "cut", "probe"] {
            check_reuse(&g, name, &["", "a", "ab", "abc", "ab!", "ad", "ax", "x"]);
            for input in ["ab", "abc", "a"] {
                let error = g.diagnose(name, input, 0, 17);
                let shifted = g.diagnose(name, input, 0, 0);
                assert_eq!(error.expected, shifted.expected);
                assert_eq!(error.span.start, shifted.span.start + 17);
                assert_eq!(error.span.end, shifted.span.end + 17);
            }
        }
        let error = |name, input| g.parser().parse(name, input, 17).unwrap_err();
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
        let g = Grammar::compose(
            source(
                "grammar commit
                 rule root = part:(item:(^[a] [b])) [!] #first | [ac] #fallback
                 end",
            ),
            [],
        )
        .unwrap();
        check_reuse(&g, "root", &["ab!", "ab", "a", "c", ""]);
        let parse = |text| g.parser().parse("root", text, 0);
        assert_eq!(
            parse("c")
                .unwrap()
                .matched()
                .unwrap()
                .element()
                .alternative_name,
            Some("fallback")
        );
        let error = parse("a").unwrap_err();
        assert!(
            error
                .expected
                .contains(&crate::ExpectedFragment::CharacterClass("b"))
        );
        assert_eq!(
            parse("ab!")
                .unwrap()
                .matched()
                .unwrap()
                .element()
                .alternative_name,
            Some("first")
        );
    }

    #[test]
    fn an_extension_can_commit_before_an_inherited_fallback() {
        let g = Grammar::compose(
            source("grammar base\nrule item = [ab] #plain"),
            [source(
                "grammar tagged extends base
                 rule item += ^[a] [!] #tagged
                 end",
            )],
        )
        .unwrap();
        check_reuse(&g, "item", &["a!", "a", "b", ""]);
        assert!(g.parser().parse("item", "a", 0).is_err());
        let inherited = g.parser().parse("item", "b", 0).unwrap();
        assert_eq!(
            inherited.matched().unwrap().element().alternative_name,
            Some("plain")
        );
    }

    #[test]
    fn cuts_cannot_escape_their_choice_operand_or_rule() {
        let g = Grammar::compose(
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
        for name in [
            "first", "last", "success", "optional", "many", "required", "positive", "negative",
            "call",
        ] {
            check_reuse(&g, name, &["a", "ab", "aab", "c", ""]);
            let parsed_tree = g.parser().parse(name, "a", 0).unwrap();
            let node = parsed_tree.matched().unwrap();
            assert_eq!(node.element().alternative_name, Some("outer"), "{name}");
        }
    }

    #[test]
    fn lexical_token_scans_skip_trivia_only_at_entry() {
        let g = Grammar::compile(
            "rule root raw = `(` price `)`
             rule price lexical token = [0-9]+ `.` [0-9]+",
        )
        .unwrap();
        assert!(g.scan(g.rule_id("price").unwrap()).is_some());
        let mut parser = g.parser();
        let parsed = parser.parse("root", "( 12.50)", 0).unwrap();
        assert_eq!(parsed.root().find_rule("price").unwrap().text(), "12.50");
        assert!(parser.parse("root", "(12 .50)", 0).is_err());
        assert!(parser.parse("root", "(12.50 )", 0).is_err());
        assert!(parser.parse("price", " 12.50 ", 0).is_ok());
        let exact = g.with_trivia_policy(crate::TriviaPolicy::None);
        assert!(exact.parser().parse("price", " 12.50 ", 0).is_err());
    }

    #[test]
    fn linked_token_parts_match_the_general_interpreter() {
        let fast = Grammar::compile(
            "rule root = value:item `;`
             rule item raw token = i`x`? [0-9]+ [λ-ω]* `!`?",
        )
        .unwrap();
        assert!(fast.scan(fast.rule_id("item").unwrap()).is_some());
        let mut general = fast.clone();
        general.program.scans.fill(None);
        for text in [
            "X42λπ!;",
            "1;",
            "x2;",
            "3λ; // ok",
            "X;",
            "x1λ?",
            "x1λ",
            "2💥;",
        ] {
            let a = fast.parser().inspect("root", text, 17);
            let b = general.parser().inspect("root", text, 17);
            assert_eq!(a.root(), b.root(), "{text}");
            assert_eq!(a.errors, b.errors, "{text}");
            let collect = |g: &Grammar<'_>| {
                let mut spans = Vec::new();
                let result = g.parser().reduce(
                    "root",
                    text,
                    17,
                    &mut crate::CollectInto::new(&mut spans, |m| Some(m.span)),
                );
                (result.map(|_| ()), spans)
            };
            assert_eq!(collect(&fast), collect(&general), "{text}");
        }
    }

    #[test]
    fn repeated_token_choices_batch_only_unambiguous_class_arms() {
        let g = Grammar::compile(
            r#"
                rule quoted raw token = ["] ([\\] [^\n] | [^"\\])* ["]
                rule overlap raw token = ([x] [!] | [ax])+
                rule unicode raw token = ([λ] [!] | [aλ])+
                rule indirect raw token = (prefix [!] | [ax])*
                rule prefix raw = [x]
                rule visible raw = ([a] | [b])+
                rule suffix raw token = ([a] [b] | [c])+ [!]
            "#,
        )
        .unwrap();
        let p = &g.program;
        let runs = |index| {
            p.code[p.definition(index).body.clone()]
                .iter()
                .filter(|op| matches!(op, Op::Run(_)))
                .count()
        };
        assert_eq!(runs(0), 1);
        for index in 1..=5 {
            assert_eq!(runs(index), 0);
        }
        assert_eq!(runs(6), 1);
        for (name, input) in [
            ("quoted", r#""aλ🦀\"b""#),
            ("overlap", "ax!"),
            ("unicode", "aλ!"),
            ("indirect", "ax!"),
            ("suffix", "abcccab!"),
        ] {
            let tree = g.parser().parse(name, input, 20).unwrap();
            assert_eq!(tree.matched().unwrap().text(), input);
        }
        let tree = g.parser().parse("visible", "aaabb", 0).unwrap();
        assert_eq!(tree.root().leaves().count(), 5);
    }

    #[test]
    fn token_runs_resolve_the_active_helper_before_scanning() {
        let mut g = Grammar::compose(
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
        let input = "a".repeat(2048);
        let report = g.parser().inspect("word", &input, 0);
        assert!(report.errors.is_empty());
        assert!(report.metrics.memo_entries < 4);
        check_reuse(&g, "word", &["", "a", "abc", "a!"]);
        check_reuse(&g, "tail", &["_", "_abc", "_1"]);
        g.push_layer(source(
            "grammar other extends words\nrule letter raw := [λ] [!]",
        ))
        .unwrap();
        check_reuse(&g, "word", &["a", "λ", "λ!λ!", ""]);
        check_reuse(&g, "tail", &["_", "_a", "_λ!"]);
        assert!(g.parser().parse("word", "λ!λ!", 0).is_ok());
    }

    #[test]
    fn missing_rules_and_missing_operands_use_different_trivia_scopes() {
        let g = Grammar::unchecked(
            crate::parse_grammar_source(
                "rule call raw = [a] missing
             rule parent raw = [a] super.missing
             rule application raw = [a] missing<[b]>",
            )
            .rules,
        );
        // A call starts a new rule scope. A missing parent or application
        // fails in the raw caller, before any rule was entered.
        for (rule, start) in [("call", 9), ("parent", 8), ("application", 8)] {
            let err = g.parser().parse(rule, "a b", 7).unwrap_err();
            assert_eq!(err.span, crate::Span::new(start, 10), "{rule}");
        }
    }

    #[test]
    fn unchecked_missing_calls_fail_only_the_path_that_uses_them() {
        // Unchecked compilation permits an unresolved call after a terminal.
        let g = Grammar::unchecked(
            crate::parse_grammar_source(
                "grammar fallback
                 rule broken = [a] missing | [a] [c]
                 rule root = [c] | [a]
                 end",
            )
            .rules,
        );
        let p = &g.program;
        assert_eq!(p.terminals.len(), 2);
        assert!(g.parser().parse("broken", "ac", 0).is_ok());
        let error = g.parser().parse("broken", "a", 0).unwrap_err();
        assert!(
            error
                .expected
                .contains(&crate::ExpectedFragment::Rule("missing"))
        );
        check_reuse(&g, "broken", &["a", "ac", "c"]);
    }

    #[test]
    fn inherited_code_keeps_lexical_calls_and_dynamic_overrides_distinct() {
        let g = Grammar::compose(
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
        assert!(g.parser().inspect("item", text, 17).errors.is_empty());
        check_reuse(&g, "item", &[text, "11x1", "00m0", "11_m", ""]);
    }
}
