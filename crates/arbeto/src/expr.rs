//! Grammar expression and inert action descriptor ASTs.
//!
//! This module owns [`RuleExpression`], [`TransformOutput`], and the inert
//! [`GrammarAction`] / [`GrammarActionArg`] / [`GrammarActionTerm`] types
//! along with their constructors and [`core::fmt::Display`] formatters.

use alloc::boxed::Box;
#[cfg(not(target_has_atomic = "ptr"))]
use alloc::boxed::Box as BranchBody;
#[cfg(target_has_atomic = "ptr")]
use alloc::sync::Arc as BranchBody;
use alloc::vec::Vec;
use core::fmt;

/// Structured grammar expression used by grammar rules.
///
/// [`parse_rule_expression`](crate::parse_rule_expression) and [`parse_grammar_source`](crate::parse_grammar_source) produce this type.
/// [`Parser::parse`](crate::Parser::parse) consumes it through [`SourceAuthoredRule`](crate::SourceAuthoredRule) values when
/// matching source text.
///
/// Marked `#[non_exhaustive]` so future kernel commits can add variants
/// (lookahead, cut, and similar) without forcing a breaking change.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RuleExpression<'g> {
    /// A named grammar rule reference.
    Rule(&'g str),
    /// A literal token or delimiter.
    Literal(&'g str),
    /// A fixed string matched with ASCII case folding, written `` i`text` ``.
    /// Non-ASCII characters match exactly. No word boundary is implied.
    AsciiCaselessLiteral(&'g str),
    /// A character class over a single character.
    CharacterClass(&'g str),
    /// Consume source until the next literal delimiter, without consuming it.
    UntilLiteral(&'g str),
    /// A delimited group counted by a caller's nesting limit.
    /// Both delimiters are nonempty, case-sensitive literals.
    Nest {
        /// Literal that enters the group on a successful match.
        open: &'g str,
        /// Expression inside the delimiters.
        body: Box<RuleExpression<'g>>,
        /// Literal that completes the group.
        close: &'g str,
    },
    /// A sequence of expressions.
    Sequence(Vec<RuleExpression<'g>>),
    /// An ordered choice between alternatives.
    Choice(Vec<RuleExpression<'g>>),
    /// An optional expression.
    Optional(Box<RuleExpression<'g>>),
    /// One or more repetitions.
    OneOrMore(Box<RuleExpression<'g>>),
    /// Zero or more repetitions.
    ZeroOrMore(Box<RuleExpression<'g>>),
    /// A structural input expression plus an inert output description.
    ///
    /// Matching uses only `input`; callers can inspect `output` after parsing a
    /// grammar to decide how a matched rule should be interpreted.
    Transform {
        /// Matched input expression.
        input: Box<RuleExpression<'g>>,
        /// Inert output description.
        output: TransformOutput<'g>,
    },
    /// Positive lookahead: match without consuming any input.
    ///
    /// Succeeds when the inner expression matches at the current position but
    /// leaves the matcher position unchanged.
    And(Box<RuleExpression<'g>>),
    /// Negative lookahead: fail when the inner expression would match.
    ///
    /// Succeeds without consuming when the inner expression fails to match at
    /// the current position. Reports
    /// [`ExpectedFragment::NegativeLookahead`](crate::ExpectedFragment::NegativeLookahead) on failure.
    Not(Box<RuleExpression<'g>>),
    /// Committed-choice cut: once the inner expression matches inside an
    /// alternative of an enclosing [`RuleExpression::Choice`], the choice no
    /// longer falls through to sibling alternatives. A subsequent failure in
    /// the same alternative becomes the choice's failure verbatim.
    ///
    /// The commit is bounded by the innermost enclosing [`RuleExpression::Choice`].
    /// It does not bubble past an [`RuleExpression::Optional`], a repetition,
    /// or an outer choice; nor does it cross rule boundaries.
    Cut(Box<RuleExpression<'g>>),
    /// A labeled top-level branch, written `expression #label`. The label
    /// identifies the selected alternative on the enclosing rule node.
    Alternative {
        /// Unique name within the rule.
        name: &'g str,
        /// Expression to match. Cloned choices share this body on targets
        /// with atomic pointers. Use [`RuleExpression::alternative`] to
        /// construct a branch portably.
        inner: BranchBody<RuleExpression<'g>>,
    },
    /// Named subexpression binding.
    ///
    /// Surface syntax: `name:expr` inside a rule body (glued colon,
    /// outside backticks). The matcher tags children produced by
    /// `inner` with the binding `name` so an action can resolve a
    /// specific child by binding rather than by rule name. Useful when
    /// a rule has multiple children of the same rule type and the
    /// action wants to refer to a specific one.
    Named {
        /// Binding name attached to the matched children.
        name: &'g str,
        /// Inner expression whose match contributes the bound children.
        inner: Box<RuleExpression<'g>>,
    },
    /// Parametric rule invocation.
    ///
    /// Surface syntax: `rule-name<arg, arg, ...>` with the angle bracket
    /// glued to the rule name (no intervening whitespace). At match
    /// time the kernel looks up `rule` (which must have declared the
    /// matching number of [`SourceAuthoredRule::params`](crate::SourceAuthoredRule::params)) and
    /// substitutes each parameter reference in the body with the
    /// corresponding argument expression.
    Apply {
        /// Name of the parametric rule to invoke.
        rule: &'g str,
        /// Arguments substituted into the rule's formal parameters.
        args: Vec<RuleExpression<'g>>,
    },
    /// Parent-grammar rule reference.
    ///
    /// `super.rule-name` selects the immediate parent of the grammar
    /// that authored this expression. The selected rule runs in its own
    /// lexical scope. Calls within the body follow the composed grammar
    /// unless the referenced rule is declared `local`.
    ///
    /// Currently only bare rule names are accepted after `super.`.
    /// Parametric parent references (`super.rule-name<args>`) are
    /// not supported; the parser falls back to treating the whole
    /// term as a plain rule reference if angle-bracket arguments
    /// follow.
    ///
    /// Matching against a grammar with no parent fails as a normal
    /// `expected rule` parse failure at that position.
    Super(&'g str),
}

/// Inert output attached to a transformed rule expression.
///
/// [`parse_rule_expression`](crate::parse_rule_expression) produces this for `=> ...` transforms. The
/// grammar kernel stores and displays the value, but it never executes actions
/// or assigns language-specific meaning to symbols.
///
/// Marked `#[non_exhaustive]` so future transform output forms can be added
/// without forcing a breaking change.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TransformOutput<'g> {
    /// Deterministic action descriptor.
    Action(GrammarAction<'g>),
    /// Literal string data.
    Literal(&'g str),
    /// Symbolic output token.
    Symbol(&'g str),
}

/// A deterministic structural action attached to a grammar rule.
///
/// [`parse_grammar_action`](crate::parse_grammar_action) and [`parse_grammar_source`](crate::parse_grammar_source) produce this from
/// transform output such as `=> emit-form(name: name)`. The value is inert:
/// callers inspect it alongside a matched [`SyntaxNode`](crate::SyntaxNode) and decide what it
/// means.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrammarAction<'g> {
    /// Action name, such as `emit-class`.
    pub name: &'g str,
    /// Named action arguments.
    pub args: Vec<GrammarActionArg<'g>>,
}

/// One named grammar action argument.
///
/// [`GrammarAction::args`] stores these. Each argument names a capture,
/// capture-all, literal, or boolean term that a caller-owned action evaluator
/// can interpret against a [`SyntaxNode`](crate::SyntaxNode).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrammarActionArg<'g> {
    /// Argument name.
    pub name: &'g str,
    /// Argument value expression.
    pub value: GrammarActionTerm<'g>,
}

/// A small grammar action value expression.
///
/// [`parse_grammar_action`](crate::parse_grammar_action) produces these for action arguments. The grammar
/// host can use [`SyntaxNode::captures`](crate::SyntaxNode::captures) to select
/// matched children before interpreting an action.
///
/// Marked `#[non_exhaustive]` so future action term forms can be added
/// without forcing a breaking change.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum GrammarActionTerm<'g> {
    /// Capture the first child rule with this name.
    Capture {
        /// Captured rule name.
        rule: &'g str,
    },
    /// Capture all child rules with this name.
    CaptureAll {
        /// Captured rule name.
        rule: &'g str,
    },
    /// Capture the first child whose `binding_name` matches.
    ///
    /// Surface syntax: a bare identifier in an action argument value
    /// resolves to this term when the enclosing rule defines a
    /// matching `name:expr` binding. Bindings are scoped to the rule
    /// they appear in; cross-rule binding lookups are not supported.
    CaptureByName {
        /// Captured binding name.
        name: &'g str,
    },
    /// All direct children carrying a binding. Written `name*` when
    /// `name:expr` occurs in the rule that declares this action.
    CaptureAllByName {
        /// Captured binding name.
        name: &'g str,
    },
    /// Literal string/symbol data.
    Literal(&'g str),
    /// Literal boolean data.
    Bool(bool),
    /// Literal integer data.
    Integer(i64),
    /// Ordered list of action terms.
    ///
    /// Surface syntax: `[term, term, term]`. Used for projections that
    /// assemble a sequence the evaluator can hand straight to a
    /// downstream consumer.
    List(Vec<GrammarActionTerm<'g>>),
    /// Named record of action terms.
    ///
    /// Surface syntax: `{ key: term, key: term }`. Used for grouped
    /// structural projections that aren't full action calls.
    Record(Vec<GrammarActionArg<'g>>),
    /// Nested action invocation.
    ///
    /// Surface syntax: `name(arg: term, ...)`. The kernel stores the
    /// call as inert data; nested calls let the descriptor capture a
    /// tree of structural projections without exiting the term
    /// vocabulary.
    Call(Box<GrammarAction<'g>>),
}

impl<'g> GrammarAction<'g> {
    /// Creates a grammar action.
    #[must_use]
    pub fn new(name: &'g str, args: Vec<GrammarActionArg<'g>>) -> Self {
        Self { name, args }
    }

    /// Looks up an argument by its declared name, independent of field order.
    #[must_use]
    pub fn argument(&self, name: &str) -> Option<&GrammarActionTerm<'g>> {
        self.args
            .iter()
            .find(|arg| arg.name == name)
            .map(|arg| &arg.value)
    }
}

impl<'g> GrammarActionArg<'g> {
    /// Creates a named grammar action argument.
    #[must_use]
    pub fn new(name: &'g str, value: GrammarActionTerm<'g>) -> Self {
        Self { name, value }
    }
}

impl<'g> RuleExpression<'g> {
    /// Labels a top-level branch without binding any of its children.
    #[must_use]
    pub fn alternative(name: &'g str, inner: Self) -> Self {
        Self::Alternative {
            name,
            inner: BranchBody::new(inner),
        }
    }

    /// Returns the explicitly authored label on this branch.
    #[must_use]
    pub fn alternative_name(&self) -> Option<&'g str> {
        self.labeled_branch().map(|(name, _)| name)
    }

    pub(crate) fn labeled_branch(&self) -> Option<(&'g str, &Self)> {
        match self {
            Self::Alternative { name, inner } => Some((name, inner)),
            Self::Transform { input, .. } => input.labeled_branch(),
            _ => None,
        }
    }

    /// Top-level branches in matching order, before any rule-wide action.
    /// An expression without a choice contributes one branch.
    #[must_use]
    pub fn alternatives(&self) -> &[Self] {
        match self {
            Self::Transform { input, .. } => input.alternatives(),
            Self::Choice(items) => items,
            _ => core::slice::from_ref(self),
        }
    }

    /// Creates a rule reference.
    #[must_use]
    pub const fn rule(name: &'g str) -> Self {
        Self::Rule(name)
    }

    /// Match the exact spelling, even at the beginning of a longer word.
    #[must_use]
    pub const fn literal(value: &'g str) -> Self {
        Self::Literal(value)
    }

    /// Match a literal followed by a negative lookahead for the grammar's
    /// `word-char` rule, written `` k`text` ``. Define that rule as `raw`
    /// to test the character immediately following the keyword.
    #[must_use]
    pub fn keyword(value: &'g str) -> Self {
        Self::sequence(alloc::vec![
            Self::literal(value),
            Self::not(Self::rule("word-char"))
        ])
    }

    /// Matches a fixed string ignoring ASCII case. Add a lookahead for
    /// the host language's word boundary when matching keywords.
    #[must_use]
    pub const fn ascii_caseless_literal(value: &'g str) -> Self {
        Self::AsciiCaselessLiteral(value)
    }

    /// Creates a character class expression.
    #[must_use]
    pub const fn character_class(value: &'g str) -> Self {
        Self::CharacterClass(value)
    }

    /// Creates an opaque-region expression that consumes until `value`.
    #[must_use]
    pub const fn until_literal(value: &'g str) -> Self {
        Self::UntilLiteral(value)
    }

    /// Mark a group for nesting limits. Empty delimiters are invalid.
    #[must_use]
    pub fn nest(open: &'g str, body: Self, close: &'g str) -> Option<Self> {
        if open.is_empty() || close.is_empty() {
            return None;
        }
        Some(Self::Nest {
            open,
            body: Box::new(body),
            close,
        })
    }

    /// Creates a sequence, collapsing a single item to that item.
    #[must_use]
    pub fn sequence(items: Vec<Self>) -> Self {
        collapse_expression(Self::Sequence(items))
    }

    /// Creates an ordered choice, collapsing a single item to that item.
    #[must_use]
    pub fn choice(items: Vec<Self>) -> Self {
        collapse_expression(Self::Choice(items))
    }

    /// Creates an optional expression.
    #[must_use]
    pub fn optional(item: Self) -> Self {
        Self::Optional(Box::new(item))
    }

    /// Creates a one-or-more repetition expression.
    #[must_use]
    pub fn one_or_more(item: Self) -> Self {
        Self::OneOrMore(Box::new(item))
    }

    /// Creates a zero-or-more repetition expression.
    #[must_use]
    pub fn zero_or_more(item: Self) -> Self {
        Self::ZeroOrMore(Box::new(item))
    }

    /// Creates a transform expression.
    #[must_use]
    pub fn transform(input: Self, output: TransformOutput<'g>) -> Self {
        Self::Transform {
            input: Box::new(input),
            output,
        }
    }

    /// Creates a positive lookahead expression.
    #[must_use]
    #[allow(
        clippy::should_implement_trait,
        reason = "constructor mirrors variant name"
    )]
    pub fn and(item: Self) -> Self {
        Self::And(Box::new(item))
    }

    /// Creates a negative lookahead expression.
    #[must_use]
    #[allow(
        clippy::should_implement_trait,
        reason = "constructor mirrors variant name"
    )]
    pub fn not(item: Self) -> Self {
        Self::Not(Box::new(item))
    }

    /// Creates a committed-choice cut expression.
    #[must_use]
    pub fn cut(item: Self) -> Self {
        Self::Cut(Box::new(item))
    }

    /// Creates a named subexpression binding.
    #[must_use]
    pub fn named(name: &'g str, item: Self) -> Self {
        Self::Named {
            name,
            inner: Box::new(item),
        }
    }

    /// Creates a parametric rule invocation.
    #[must_use]
    pub fn apply(rule: &'g str, args: Vec<Self>) -> Self {
        Self::Apply { rule, args }
    }

    /// Creates a parent-grammar rule reference.
    #[must_use]
    pub const fn super_rule(name: &'g str) -> Self {
        Self::Super(name)
    }
}

impl fmt::Display for RuleExpression<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        use Precedence::{Choice, Postfix, Prefix, Sequence, Transform};
        match self {
            Self::Rule(name) => formatter.write_str(name),
            Self::Literal(value) => write!(formatter, "`{value}`"),
            Self::AsciiCaselessLiteral(value) => write!(formatter, "i`{value}`"),
            Self::CharacterClass(value) => write!(formatter, "[{value}]"),
            Self::UntilLiteral(value) => write!(formatter, "until(`{value}`)"),
            Self::Nest { open, body, close } => {
                write!(formatter, "nest(`{open}`, {body}, `{close}`)")
            }
            Self::Sequence(items) | Self::Choice(items) => {
                let (separator, parent) = if matches!(self, Self::Choice(_)) {
                    (" | ", Choice)
                } else {
                    (" ", Sequence)
                };
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(separator)?;
                    }
                    write!(formatter, "{}", Grouped(item, parent))?;
                }
                Ok(())
            }
            Self::Optional(item) => write!(formatter, "{}?", Grouped(item, Postfix)),
            Self::OneOrMore(item) => write!(formatter, "{}+", Grouped(item, Postfix)),
            Self::ZeroOrMore(item) => write!(formatter, "{}*", Grouped(item, Postfix)),
            Self::Transform { input, output } => {
                write!(formatter, "{} => {output}", Grouped(input, Transform))
            }
            Self::And(item) => write!(formatter, "&{}", Grouped(item, Prefix)),
            Self::Not(item) => write!(formatter, "!{}", Grouped(item, Prefix)),
            Self::Cut(item) => write!(formatter, "^{}", Grouped(item, Prefix)),
            Self::Alternative { name, inner } => {
                write!(
                    formatter,
                    "{} #{name}",
                    Grouped(inner, Precedence::Alternative)
                )
            }
            Self::Named { name, inner } => write!(formatter, "{name}:{}", Grouped(inner, Prefix)),
            Self::Apply { rule, args } => {
                formatter.write_str(rule)?;
                formatter.write_str("<")?;
                for (index, arg) in args.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{arg}")?;
                }
                formatter.write_str(">")
            }
            Self::Super(name) => write!(formatter, "super.{name}"),
        }
    }
}

impl fmt::Display for TransformOutput<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Action(action) => write!(formatter, "{action}"),
            Self::Literal(value) => write!(formatter, "`{value}`"),
            Self::Symbol(value) => formatter.write_str(value),
        }
    }
}

impl fmt::Display for GrammarAction<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}(", self.name)?;
        for (index, arg) in self.args.iter().enumerate() {
            if index > 0 {
                formatter.write_str(", ")?;
            }
            write!(formatter, "{}: {}", arg.name, arg.value)?;
        }
        formatter.write_str(")")
    }
}

impl fmt::Display for GrammarActionTerm<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Capture { rule } => formatter.write_str(rule),
            Self::CaptureAll { rule } => write!(formatter, "{rule}*"),
            Self::CaptureByName { name } => formatter.write_str(name),
            Self::CaptureAllByName { name } => write!(formatter, "{name}*"),
            Self::Literal(value) => write!(formatter, "{value:?}"),
            Self::Bool(value) => write!(formatter, "{value}"),
            Self::Integer(value) => write!(formatter, "{value}"),
            Self::List(items) => {
                formatter.write_str("[")?;
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{item}")?;
                }
                formatter.write_str("]")
            }
            Self::Record(args) => {
                formatter.write_str("{")?;
                for (index, arg) in args.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{}: {}", arg.name, arg.value)?;
                }
                formatter.write_str("}")
            }
            Self::Call(action) => write!(formatter, "{action}"),
        }
    }
}

fn collapse_expression<'g>(expression: RuleExpression<'g>) -> RuleExpression<'g> {
    match expression {
        RuleExpression::Sequence(mut items) | RuleExpression::Choice(mut items)
            if items.len() == 1 =>
        {
            items.remove(0)
        }
        expression => expression,
    }
}

/// From weakest to strongest, following the grammar source parser.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Precedence {
    Transform,
    Choice,
    Alternative,
    Sequence,
    Prefix,
    Postfix,
    Atom,
}

struct Grouped<'a, 'g>(&'a RuleExpression<'g>, Precedence);

impl fmt::Display for Grouped<'_, '_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        use RuleExpression as Expr;
        let precedence = match self.0 {
            Expr::Transform { .. } => Precedence::Transform,
            Expr::Choice(_) => Precedence::Choice,
            Expr::Alternative { .. } => Precedence::Alternative,
            Expr::Sequence(_) => Precedence::Sequence,
            Expr::And(_) | Expr::Not(_) | Expr::Cut(_) | Expr::Named { .. } => Precedence::Prefix,
            Expr::Optional(_) | Expr::OneOrMore(_) | Expr::ZeroOrMore(_) => Precedence::Postfix,
            _ => Precedence::Atom,
        };
        // Nested choices must retain their own cut scopes. Preserve sequence
        // and transform boundaries for callers inspecting the expression tree.
        if precedence < self.1 || (precedence == self.1 && precedence <= Precedence::Sequence) {
            write!(formatter, "({})", self.0)
        } else {
            self.0.fmt(formatter)
        }
    }
}

impl<'g> RuleExpression<'g> {
    /// Visits every expression, including arguments in the caller's scope.
    pub(crate) fn visit<'a>(&'a self, visit: &mut impl FnMut(&'a Self)) {
        visit(self);
        match self {
            Self::Apply { args: items, .. } | Self::Sequence(items) | Self::Choice(items) => {
                for item in items {
                    item.visit(visit);
                }
            }
            Self::Nest { body: item, .. }
            | Self::Optional(item)
            | Self::OneOrMore(item)
            | Self::ZeroOrMore(item)
            | Self::And(item)
            | Self::Not(item)
            | Self::Cut(item)
            | Self::Transform { input: item, .. }
            | Self::Named { inner: item, .. } => item.visit(visit),
            Self::Alternative { inner, .. } => inner.visit(visit),
            Self::Rule(_)
            | Self::Super(_)
            | Self::Literal(_)
            | Self::AsciiCaselessLiteral(_)
            | Self::CharacterClass(_)
            | Self::UntilLiteral(_) => {}
        }
    }
}
