//! Parse failures and structural grammar-source diagnostics.
//!
//! This module owns [`ExpectedFragment`], [`ParseError`],
//! [`GrammarSourceDiagnosticCode`], and [`GrammarSourceDiagnostic`].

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
    /// A `rule` line carried an unrecognized modifier token between the
    /// name and the `=`. Recognized modifier tokens are `raw`, `@name`, and
    /// `@name=value`.
    UnknownRuleModifier,
    /// A parametric rule invocation (`rule-name<arg, ...>`) supplies a
    /// different number of arguments than the target rule's declared
    /// formal parameters.
    ///
    /// Only fires when the target rule is defined in the same grammar
    /// source; references to externally-supplied (e.g. parent-grammar)
    /// rules are not validated here.
    ParametricRuleArityMismatch,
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
            Self::UnknownRuleModifier => "unknown-rule-modifier",
            Self::ParametricRuleArityMismatch => "parametric-rule-arity-mismatch",
        }
    }

    /// Returns a static human-readable description for this code.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::MissingRuleKeyword => "line must begin with `rule`, `grammar`, `end`, or `//`",
            Self::MissingEquals => "rule is missing `=` between name and body",
            Self::EmptyName => "rule name must not be empty",
            Self::EmptyBody => "rule body must not be empty",
            Self::DuplicateName => "rule name was already declared in this grammar",
            Self::UnknownRuleModifier => {
                "unrecognized rule modifier; expected `raw`, `@name`, `@name=value`, or nothing"
            }
            Self::ParametricRuleArityMismatch => {
                "parametric rule invocation has wrong number of arguments"
            }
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
