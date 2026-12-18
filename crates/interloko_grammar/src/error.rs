//! Parse failures, structural grammar-source diagnostics, and inheritance errors.
//!
//! This module owns [`ExpectedFragment`], [`ParseError`],
//! [`GrammarSourceDiagnosticCode`], [`GrammarSourceDiagnostic`], and
//! [`GrammarInheritanceError`].

use alloc::vec::Vec;
use core::fmt;

use crate::Span;

/// One expected fragment in an interpreted parse failure.
///
/// [`ParseError::expected`] stores these. The fragments borrow rule names and
/// literal tokens from the grammar; callers can render them with
/// [`fmt::Display`] when building diagnostics or reports.
///
/// Marked `#[non_exhaustive]` so future kernel commits can add fragments
/// (for example, negative lookahead) without forcing a breaking change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ExpectedFragment<'g> {
    /// A named grammar rule.
    Rule(&'g str),
    /// A literal token.
    Literal(&'g str),
    /// A character-class expression.
    CharacterClass(&'g str),
    /// End of the parsed region.
    EndOfRegion,
    /// An ordered-choice expression.
    Choice,
    /// A negative-lookahead expression matched, which means the expression
    /// could not consume here.
    NegativeLookahead,
}

impl fmt::Display for ExpectedFragment<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rule(name) => formatter.write_str(name),
            Self::Literal(value) => write!(formatter, "`{value}`"),
            Self::CharacterClass(value) => write!(formatter, "[{value}]"),
            Self::EndOfRegion => formatter.write_str("end of region"),
            Self::Choice => formatter.write_str("choice"),
            Self::NegativeLookahead => formatter.write_str("not <expression>"),
        }
    }
}

/// Interpreted parse failure returned by [`interpret_region`](crate::interpret_region) and
/// [`interpret_rule_error`](crate::interpret_rule_error).
///
/// The failure is structural: [`ParseError::span`] reports the unexpected
/// source fragment when one exists, or a zero-width expectation point at EOF
/// or between fragments. [`ParseError::expected`] lists the fragments that
/// could have matched there. Rendering, localization, labels, and recovery
/// policy belong to the caller.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParseError<'g> {
    /// Error span in the caller's coordinate system.
    ///
    /// [`interpret_region`](crate::interpret_region) and [`interpret_rule_error`](crate::interpret_rule_error) add their
    /// `source_offset` argument to the internal failure span before returning
    /// this span.
    pub span: Span,
    /// Expected fragments at the error span.
    ///
    /// These are parser fragments such as rule names, literal tokens, character
    /// classes, or `end of region`; callers decide how to render them.
    pub expected: Vec<ExpectedFragment<'g>>,
}

/// Stable code for a [`GrammarSourceDiagnostic`].
///
/// Callers can pattern-match on the code to localize messages, classify
/// failures, or filter expected diagnostics in tests. The associated
/// [`GrammarSourceDiagnosticCode::message`] returns a static default rendering.
///
/// Marked `#[non_exhaustive]` so future kernel commits can add codes without
/// forcing a breaking change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum GrammarSourceDiagnosticCode {
    /// A non-empty line did not begin with `rule `, `grammar`, `end`, or `//`.
    MissingRuleKeyword,
    /// A `rule` line had no `=` separating the name from the body.
    MissingEquals,
    /// A `rule` line had an empty name (for example `rule  = body`).
    EmptyName,
    /// A `rule` line had an empty body (for example `rule name =`).
    EmptyBody,
    /// A rule name appeared more than once in the same grammar source.
    DuplicateName,
    /// A definition with `=` would implicitly replace an inherited rule.
    ImplicitOverride,
    /// Two alternatives in the same rule have the same explicit label.
    DuplicateAlternative,
    /// A label has no name, is malformed, or is outside a rule-level branch.
    InvalidAlternative,
    /// Subtraction expects a list of alternative labels.
    InvalidSelector,
    /// A subtraction names a label absent from the inherited choice.
    UnknownAlternative,
    /// Subtraction would remove every alternative from a rule.
    EmptyChoice,
    /// A `rule` line carried an unrecognized modifier token between the
    /// name and the `=`. Recognized modifier tokens are `raw`, `local`, `@name`, and
    /// `@name=value`.
    UnknownRuleModifier,
    /// A formal parameter is missing, malformed or repeated.
    InvalidParameters,
    /// A rule body contains a malformed reference or a missing operand.
    InvalidExpression,
    /// An action descriptor or one of its nested arguments is malformed.
    InvalidAction,
    /// A call supplied a different number of arguments than the target declares.
    ParametricRuleArityMismatch,
    /// A reference or application names no rule in its authoring grammar.
    UnknownRule,
    /// An override, extension or explicit parent reference has no matching rule.
    UnknownSuperRule,
}

impl GrammarSourceDiagnosticCode {
    /// Returns the stable identifier used in dumps and reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissingRuleKeyword => "missing-rule-keyword",
            Self::MissingEquals => "missing-equals",
            Self::EmptyName => "empty-name",
            Self::EmptyBody => "empty-body",
            Self::DuplicateName => "duplicate-name",
            Self::ImplicitOverride => "implicit-override",
            Self::DuplicateAlternative => "duplicate-alternative",
            Self::InvalidAlternative => "invalid-alternative",
            Self::InvalidSelector => "invalid-selector",
            Self::UnknownAlternative => "unknown-alternative",
            Self::EmptyChoice => "empty-choice",
            Self::UnknownRuleModifier => "unknown-rule-modifier",
            Self::InvalidParameters => "invalid-parameters",
            Self::InvalidExpression => "invalid-expression",
            Self::InvalidAction => "invalid-action",
            Self::ParametricRuleArityMismatch => "parametric-rule-arity-mismatch",
            Self::UnknownRule => "unknown-rule",
            Self::UnknownSuperRule => "unknown-super-rule",
        }
    }

    /// Returns a static human-readable description for this code.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::MissingRuleKeyword => "line must begin with `rule`, `grammar`, `end`, or `//`",
            Self::MissingEquals => "rule is missing `=`, `:=`, `+=`, or `-=` between name and body",
            Self::EmptyName => "rule name must not be empty",
            Self::EmptyBody => "rule body must not be empty",
            Self::DuplicateName => "rule name was already declared in this grammar",
            Self::ImplicitOverride => {
                "inherited rule requires an explicit override (`:=`) or edit (`+=` or `-=`)"
            }
            Self::DuplicateAlternative => "alternative label was already declared in this rule",
            Self::InvalidSelector => "expected alternative names separated by `|` after `-=`",
            Self::UnknownAlternative => "no inherited alternative has this label",
            Self::EmptyChoice => "subtraction must leave at least one alternative",
            Self::InvalidAlternative => "expected a top-level alternative followed by #name",
            Self::UnknownRuleModifier => {
                "unrecognized rule modifier; expected `raw`, `local`, `@name`, `@name=value`, or nothing"
            }
            Self::InvalidParameters => "formal parameters must be distinct nonempty names",
            Self::InvalidExpression => "malformed rule expression or missing operand",
            Self::InvalidAction => "malformed grammar action or argument",
            Self::ParametricRuleArityMismatch => {
                "parametric rule invocation has wrong number of arguments"
            }
            Self::UnknownRule => "rule reference does not match any rule in this grammar",
            Self::UnknownSuperRule => "parent rule does not match any rule in an ancestor grammar",
        }
    }
}

impl fmt::Display for GrammarSourceDiagnosticCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Structural diagnostic produced by [`parse_grammar_source_with_diagnostics`](crate::parse_grammar_source_with_diagnostics).
///
/// Each diagnostic carries the span of the offending grammar-source line and a
/// stable [`GrammarSourceDiagnosticCode`]. Use the accessors rather than the
/// fields so the in-memory layout can evolve later.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GrammarSourceDiagnostic {
    span: Span,
    code: GrammarSourceDiagnosticCode,
}

impl GrammarSourceDiagnostic {
    pub(crate) const fn new(span: Span, code: GrammarSourceDiagnosticCode) -> Self {
        Self { span, code }
    }

    /// Returns the grammar-source span this diagnostic refers to.
    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }

    /// Returns the stable diagnostic code.
    #[must_use]
    pub const fn code(&self) -> GrammarSourceDiagnosticCode {
        self.code
    }

    /// Returns a static human-readable description.
    #[must_use]
    pub const fn message(&self) -> &'static str {
        self.code.message()
    }
}

impl fmt::Display for GrammarSourceDiagnostic {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} at {}..{}: {}",
            self.code.as_str(),
            self.span.start,
            self.span.end,
            self.code.message(),
        )
    }
}

/// Error produced while resolving a grammar inheritance stack.
///
/// Returned by [`CompiledGrammar::compose`](crate::CompiledGrammar::compose),
/// [`CompiledGrammar::push_layer`](crate::CompiledGrammar::push_layer),
/// [`CompiledGrammar::resolve_stack`](crate::CompiledGrammar::resolve_stack)
/// and [`CompiledGrammar::resolve_target`](crate::CompiledGrammar::resolve_target)
/// when a set of [`ParsedGrammarSource`](crate::ParsedGrammarSource) entries cannot
/// be linked into a valid inheritance hierarchy.
///
/// Marked `#[non_exhaustive]` so future kernel commits can add inheritance
/// error variants without forcing a breaking change.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum GrammarInheritanceError<'g> {
    /// A grammar entry in the stack did not declare a `grammar <name>` header.
    MissingGrammarName {
        /// Zero-based index of the unnamed grammar in the input slice.
        index: usize,
    },
    /// Two grammar entries in the stack declared the same grammar name.
    DuplicateGrammarName {
        /// Duplicated grammar name.
        name: &'g str,
    },
    /// A grammar's `extends <parent>` clause named a parent not present in the stack.
    MissingParent {
        /// Name of the child grammar.
        grammar: &'g str,
        /// Missing parent grammar name declared in `extends`.
        parent: &'g str,
    },
    /// The `extends` links form a cycle (including self-inheritance `A extends A`).
    InheritanceCycle {
        /// Ordered cycle of grammar names starting and ending at the repeated
        /// grammar, for example `["a", "b", "a"]`.
        chain: Vec<&'g str>,
    },
    /// A grammar failed source parsing or cross-grammar validation (for
    /// example parametric arity mismatches or `UnknownSuperRule`).
    ValidationFailed {
        /// Name of the grammar that produced the diagnostics.
        grammar: &'g str,
        /// Structural diagnostics reported for that grammar.
        diagnostics: Vec<GrammarSourceDiagnostic>,
    },
    /// The requested target grammar name was not found in the stack.
    UnknownGrammar {
        /// Requested target grammar name.
        name: &'g str,
    },
}

impl fmt::Display for GrammarInheritanceError<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingGrammarName { index } => {
                write!(
                    formatter,
                    "grammar at index {index} is missing a `grammar <name>` header"
                )
            }
            Self::DuplicateGrammarName { name } => {
                write!(
                    formatter,
                    "duplicate grammar name `{name}` in inheritance stack"
                )
            }
            Self::MissingParent { grammar, parent } => {
                write!(
                    formatter,
                    "grammar `{grammar}` extends unknown parent grammar `{parent}`"
                )
            }
            Self::InheritanceCycle { chain } => {
                formatter.write_str("grammar inheritance cycle: ")?;
                for (index, name) in chain.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(" -> ")?;
                    }
                    formatter.write_str(name)?;
                }
                Ok(())
            }
            Self::ValidationFailed {
                grammar,
                diagnostics,
            } => {
                write!(
                    formatter,
                    "grammar `{grammar}` failed validation with {} diagnostic(s)",
                    diagnostics.len()
                )
            }
            Self::UnknownGrammar { name } => {
                write!(formatter, "unknown grammar `{name}` in inheritance stack")
            }
        }
    }
}
