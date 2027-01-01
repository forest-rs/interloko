//! Parse failures, structural grammar-source diagnostics, and inheritance errors.
//!
//! This module owns [`ExpectedFragment`], [`ParseError`],
//! [`GrammarSourceDiagnosticCode`], [`GrammarSourceDiagnostic`], and
//! [`GrammarError`].

use alloc::{string::String, vec::Vec};
use core::fmt;

use crate::Span;

/// A selected entry rule cannot be called directly. See [`Grammar::root_rule`](crate::Grammar::root_rule).
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RootError {
    /// No rule with this name exists in the composed grammar.
    Unknown(String),
    /// Invoke this rule through a wrapper that supplies its arguments.
    RequiresArguments {
        /// Name supplied by the caller.
        rule: String,
        /// Number of required arguments.
        arity: usize,
    },
}

impl fmt::Display for RootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown(name) => write!(f, "unknown root rule {name:?}"),
            Self::RequiresArguments { rule, arity } => {
                let suffix = if *arity == 1 { "" } else { "s" };
                write!(f, "root rule {rule:?} requires {arity} argument{suffix}")
            }
        }
    }
}

impl core::error::Error for RootError {}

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
    /// A user-facing expectation key supplied by a rule's `@expect` annotation.
    /// Localize this key in the host. Structural fragments remain available.
    Label(&'g str),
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
            Self::Rule(name) | Self::Label(name) => formatter.write_str(name),
            Self::Literal(value) => write!(formatter, "`{value}`"),
            Self::CharacterClass(value) => write!(formatter, "[{value}]"),
            Self::EndOfRegion => formatter.write_str("end of region"),
            Self::Choice => formatter.write_str("choice"),
            Self::NegativeLookahead => formatter.write_str("not <expression>"),
        }
    }
}

/// Interpreted parse failure returned by [`Parser::parse`](crate::Parser::parse) and
/// [`crate::Grammar::diagnose`].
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
    /// [`Parser::parse`](crate::Parser::parse) and [`crate::Grammar::diagnose`] add their
    /// `source_offset` argument to the internal failure span before returning
    /// this span.
    pub span: Span,
    /// Expected fragments at the error span.
    ///
    /// These are parser fragments such as rule names, literal tokens, character
    /// classes, or `end of region`; callers decide how to render them.
    pub expected: Vec<ExpectedFragment<'g>>,
    pub(crate) primary: usize,
}

impl<'g> ParseError<'g> {
    /// Construct a diagnostic that displays all its expectations.
    #[must_use]
    pub fn new(span: Span, expected: Vec<ExpectedFragment<'g>>) -> Self {
        Self {
            span,
            primary: expected.len(),
            expected,
        }
    }

    /// The expectations used for display, with labeled details folded away.
    #[must_use]
    pub fn primary(&self) -> &[ExpectedFragment<'g>] {
        &self.expected[..self.primary.min(self.expected.len())]
    }
}

/// A borrowed diagnostic with a span in the current source coordinates.
/// Use [`ParseError::from`] to retain a copy independently of the document.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ParseErrorRef<'a, 'g> {
    /// Absolute byte span, possibly empty at an insertion point.
    pub span: Span,
    /// Fragments that could have matched here.
    pub expected: &'a [ExpectedFragment<'g>],
    pub(crate) primary: usize,
}

impl<'a, 'g> ParseErrorRef<'a, 'g> {
    /// Construct a borrowed diagnostic that displays all its expectations.
    #[must_use]
    pub fn new(span: Span, expected: &'a [ExpectedFragment<'g>]) -> Self {
        Self {
            span,
            primary: expected.len(),
            expected,
        }
    }

    /// The expectations used for display, with labeled details folded away.
    #[must_use]
    pub fn primary(self) -> &'a [ExpectedFragment<'g>] {
        &self.expected[..self.primary.min(self.expected.len())]
    }
}

impl PartialEq<&ParseError<'_>> for ParseErrorRef<'_, '_> {
    fn eq(&self, other: &&ParseError<'_>) -> bool {
        self.span == other.span && self.expected == other.expected && self.primary == other.primary
    }
}

impl<'g> From<ParseErrorRef<'_, 'g>> for ParseError<'g> {
    fn from(error: ParseErrorRef<'_, 'g>) -> Self {
        Self {
            span: error.span,
            expected: error.expected.to_vec(),
            primary: error.primary,
        }
    }
}

impl fmt::Display for ParseError<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        ParseErrorRef {
            span: self.span,
            expected: &self.expected,
            primary: self.primary,
        }
        .fmt(f)
    }
}

impl core::error::Error for ParseErrorRef<'_, '_> {}

impl fmt::Display for ParseErrorRef<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "parse error at {}..{}", self.span.start, self.span.end)?;
        let mut fragments = self.primary().iter();
        if let Some(first) = fragments.next() {
            write!(f, ": expected {first}")?;
            for fragment in fragments {
                write!(f, " or {fragment}")?;
            }
        }
        Ok(())
    }
}

impl core::error::Error for ParseError<'_> {}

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
    /// A non-empty line did not begin with `rule `, `grammar`, `@`, `end`, or `//`.
    MissingRuleKeyword,
    /// A block of annotations has no following rule.
    MissingAnnotatedRule,
    /// A grammar header is malformed, repeated or follows a rule.
    InvalidHeader,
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
    /// A rule modifier was invalid or more than one tree shape was given.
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
            Self::MissingAnnotatedRule => "missing-annotated-rule",
            Self::InvalidHeader => "invalid-header",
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
            Self::InvalidHeader => {
                "expected one leading `grammar NAME` or `grammar NAME extends PARENT`"
            }
            Self::MissingRuleKeyword => {
                "line must begin with `rule`, `grammar`, `@`, `end`, or `//`"
            }
            Self::MissingAnnotatedRule => "expected a rule after these annotations",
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
                "invalid rule modifiers. Choose at most one trivia mode (`lexical` or `raw`) and one shape (`inline`, `collapse` or `token`). You can also add `local` and annotations"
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

/// Structural diagnostic produced by [`parse_grammar_source`](crate::parse_grammar_source).
///
/// Each diagnostic carries the span of the offending declaration or line and a
/// stable [`GrammarSourceDiagnosticCode`]. Use the accessors rather than the
/// fields so the in-memory layout can evolve later.
///
/// Diagnostics borrow the referenced name from grammar source. Use
/// `GrammarSourceDiagnostic<'g>` when storing a diagnostic alongside its source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GrammarSourceDiagnostic<'g> {
    span: Span,
    code: GrammarSourceDiagnosticCode,
    reference: Option<&'g str>,
}

impl<'g> GrammarSourceDiagnostic<'g> {
    pub(crate) const fn new(span: Span, code: GrammarSourceDiagnosticCode) -> Self {
        Self {
            span,
            code,
            reference: None,
        }
    }

    pub(crate) const fn with_reference(mut self, name: &'g str) -> Self {
        self.reference = Some(name);
        self
    }

    /// Returns the called rule name when resolution or call arity failed.
    /// A `super` reference reports the name without the `super.` prefix.
    #[must_use]
    pub const fn reference(&self) -> Option<&'g str> {
        self.reference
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

impl fmt::Display for GrammarSourceDiagnostic<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} at {}..{}: {}",
            self.code.as_str(),
            self.span.start,
            self.span.end,
            self.code.message(),
        )?;
        if let Some(name) = self.reference {
            write!(formatter, " (`{name}`)")?;
        }
        Ok(())
    }
}

/// Failure to compile a [`crate::Grammar`] or compose its layers.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum GrammarError<'g> {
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
        /// Declared name, or `None` for a headerless grammar.
        grammar: Option<&'g str>,
        /// Structural diagnostics reported for that grammar.
        diagnostics: Vec<GrammarSourceDiagnostic<'g>>,
    },
    /// The requested target grammar name was not found in the stack.
    UnknownGrammar {
        /// Requested target grammar name.
        name: &'g str,
    },
}

impl fmt::Display for GrammarError<'_> {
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
                formatter.write_str("grammar")?;
                if let Some(name) = grammar {
                    write!(formatter, " `{name}`")?;
                }
                formatter.write_str(" failed validation")?;
                if let Some((first, rest)) = diagnostics.split_first() {
                    write!(formatter, ": {first}")?;
                    if !rest.is_empty() {
                        write!(formatter, " (and {} more)", rest.len())?;
                    }
                }
                Ok(())
            }
            Self::UnknownGrammar { name } => {
                write!(formatter, "unknown grammar `{name}` in inheritance stack")
            }
        }
    }
}

impl core::error::Error for GrammarError<'_> {}
impl core::error::Error for GrammarSourceDiagnostic<'_> {}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{string::ToString, vec};

    #[test]
    fn labels_preserve_sibling_expectations() {
        let grammar = crate::Grammar::compile(
            "
            rule stmt = expr | `return` expr
            rule expr @expect=expression = word | [0-9]+
            rule word @expect=identifier = [a-z]+
        ",
        )
        .unwrap();
        let strict = grammar.parser().parse("stmt", "?", 7).err().unwrap();
        let diagnostic = grammar.diagnose("stmt", "?", 0, 7);
        assert_eq!(
            strict.to_string(),
            "parse error at 7..8: expected expression or `return`",
        );
        assert_eq!(diagnostic.to_string(), strict.to_string());
        assert_eq!(
            strict.primary(),
            &[
                ExpectedFragment::Label("expression"),
                ExpectedFragment::Literal("return")
            ]
        );
        assert!(
            strict
                .expected
                .contains(&ExpectedFragment::CharacterClass("a-z"))
        );
        let report = grammar.parser().explain("stmt", "?", 7).unwrap();
        assert_eq!(report.error, strict);
        assert!(
            report
                .context
                .iter()
                .map(|frame| frame.rule)
                .eq(["stmt", "expr", "word"]),
            "{report:?}"
        );

        let mut doc = crate::Document::new(grammar.parser(), "stmt");
        doc.update(0, "prefix ?", &[Span::new(7, 8)]).unwrap();
        let borrowed = doc.region(0).unwrap().errors().next().unwrap();
        assert_eq!(borrowed.primary(), strict.primary());
        assert_eq!(ParseError::from(borrowed), strict);
    }

    #[test]
    fn a_detail_can_also_be_an_independent_alternative() {
        let grammar = crate::Grammar::compile(
            "
            rule left = expr | `0`
            rule right = `0` | expr
            rule expr @expect=number = `0` | `1` [0-9]+
        ",
        )
        .unwrap();
        for (rule, display) in [
            ("left", "expected number or `0`"),
            ("right", "expected `0` or number"),
        ] {
            assert!(
                grammar
                    .diagnose(rule, "?", 0, 0)
                    .to_string()
                    .ends_with(display)
            );
        }
        let err = grammar.parser().parse("expr", "1?", 0).err().unwrap();
        assert_eq!(err.primary(), &[ExpectedFragment::CharacterClass("0-9")]);
    }

    #[test]
    fn errors_show_locations_and_expectations() {
        let error = ParseError::new(
            Span::new(8, 9),
            vec![
                ExpectedFragment::Rule("word"),
                ExpectedFragment::Literal(";"),
            ],
        );
        assert_eq!(
            error.to_string(),
            "parse error at 8..9: expected word or `;`"
        );
        let error = crate::Grammar::compile("rule word = missing")
            .err()
            .unwrap();
        assert!(error.to_string().contains("unknown-rule at"));
    }
}
