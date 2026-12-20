#![no_std]
#![doc = include_str!("../README.md")]

extern crate alloc;

mod class;
mod error;
mod expr;
mod grammar;
mod matcher;
mod source;
#[cfg(test)]
mod tests;
mod tree;

pub use error::{
    ExpectedFragment, GrammarInheritanceError, GrammarSourceDiagnostic,
    GrammarSourceDiagnosticCode, ParseError,
};
pub use expr::{
    GrammarAction, GrammarActionArg, GrammarActionTerm, RuleExpression, TransformOutput,
};
pub use grammar::{
    AlternativeChange, AlternativeChangeKind, AlternativeExplanation, AlternativeId,
    CompiledGrammar, Consumption, DeclarationId, EffectiveRule, EffectiveRuleResolution,
    GrammarAnalysis, NamedAlternative, OverriddenRule, Repetition, RuleAnnotation, RuleCall,
    RuleDefinitionKind, RuleId, RuleShape, SourceAuthoredRule, TRIVIA_RULE_NAME, TriviaMode,
    TriviaPolicy,
};
pub use matcher::{
    Parser, SyntaxCursor, SyntaxElement, SyntaxEvent, SyntaxTree, inspect_region,
    inspect_region_compiled, inspect_region_lossless, interpret_region, interpret_region_compiled,
    interpret_region_lossless, interpret_region_recovering, interpret_rule_error,
    interpret_rule_error_compiled, visit_region_lossless,
};
pub use source::{
    GrammarSourceHeader, ParsedGrammarSource, parse_grammar_action,
    parse_grammar_action_with_bindings, parse_grammar_source, parse_grammar_source_full,
    parse_grammar_source_with_diagnostics, parse_rule_expression,
};
pub use tree::{
    OwnedRuleNode, OwnedRuleNodeKind, OwnedRuleNodeWalk, Parse, ParseMetrics, ParseReport,
    RecoveryReport, RuleCount, RuleNode, RuleNodeKind, RuleNodeKindLabel, RuleNodeRole,
    RuleNodeWalk, named_rule_counts, rule_counts,
};

/// A byte span in parsed source.
///
/// [`interpret_region`] uses spans to report where a [`Parse`] or
/// [`ParseError`] lands in the caller's source. `source_offset` is folded into
/// every produced span so embedded regions can preserve coordinates in a larger
/// file.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Span {
    /// Inclusive start byte offset.
    pub start: usize,
    /// Exclusive end byte offset.
    pub end: usize,
}

impl Span {
    /// Creates a byte span.
    #[must_use]
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    /// Returns true when this span has no byte width.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.start == self.end
    }

    /// Returns true when `offset` is inside this span.
    ///
    /// Empty spans contain only their exact start position. Non-empty spans use
    /// the usual half-open byte range: `start <= offset < end`.
    #[must_use]
    pub const fn contains_offset(self, offset: usize) -> bool {
        if self.is_empty() {
            self.start == offset
        } else {
            self.start <= offset && offset < self.end
        }
    }

    /// Returns true when `span` is fully contained by this span.
    #[must_use]
    pub const fn contains_span(self, span: Span) -> bool {
        self.start <= span.start && span.end <= self.end
    }

    /// Returns the smallest span that contains both `self` and `other`.
    ///
    /// The result starts at the minimum of the two starts and ends at the
    /// maximum of the two ends. Useful when assembling a span over a sequence
    /// of child nodes.
    #[must_use]
    pub const fn cover(self, other: Span) -> Span {
        let start = if self.start < other.start {
            self.start
        } else {
            other.start
        };
        let end = if self.end > other.end {
            self.end
        } else {
            other.end
        };
        Span::new(start, end)
    }

    /// Returns the overlapping portion of `self` and `other`, or `None` when
    /// the spans do not overlap.
    ///
    /// Half-open semantics match [`Span::contains_offset`]: touching endpoints
    /// alone do not overlap and yield `None`.
    #[must_use]
    pub const fn intersect(self, other: Span) -> Option<Span> {
        let start = if self.start > other.start {
            self.start
        } else {
            other.start
        };
        let end = if self.end < other.end {
            self.end
        } else {
            other.end
        };
        if start < end {
            Some(Span::new(start, end))
        } else {
            None
        }
    }
}

/// Returns the 1-based line and byte column of `offset` inside `source`.
///
/// Lines are split by `'\n'` (CRLF is treated as a trailing carriage return
/// on the previous line). Columns count bytes from the start of the line; for
/// ASCII grammars this matches character columns. When `offset` is past the
/// end of `source`, the location is clamped to one past the final byte of the
/// last line so callers can render end-of-file diagnostics.
#[must_use]
pub fn line_column_at_byte_offset(source: &str, offset: usize) -> (usize, usize) {
    let clamped = offset.min(source.len());
    let mut line = 1_usize;
    let mut line_start = 0_usize;
    for (index, byte) in source.as_bytes().iter().enumerate().take(clamped) {
        if *byte == b'\n' {
            line += 1;
            line_start = index + 1;
        }
    }
    let column = clamped - line_start + 1;
    (line, column)
}
