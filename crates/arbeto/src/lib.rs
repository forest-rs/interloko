#![no_std]
#![doc = include_str!("../doc/getting-started.md")]
//!
//! ## Guides
//!
//! - [Grammar syntax, captures, parameters and actions](ParsedGrammarSource)
//! - [Composition, overrides and alternative history](Grammar)
//! - [Choose a tree, visit events or reduce into values](Parser)
//! - [Walking trees and retaining syntax](SyntaxNode)
//! - [Diagnostics and recovery](Parse) and [editor coordinates](LineIndex)
//! - [Editing a document](Document) and [appending chunks](AppendSession)
//!
//! ## Language tools and features
//!
//! - [Query a tree for related nodes](Selectors::matches), such as functions and their parameters.
//! - [Highlight source or a retained tree](highlight) with [Selectors]. No feature required.
#![cfg_attr(
    feature = "format",
    doc = "- [Format a parse at a given width](crate::format) and map cursors with [FormatEdits](crate::format::FormatEdits). Enable `format`."
)]
#![cfg_attr(
    not(feature = "format"),
    doc = "- Enable `format` for checked formatting and cursor mapping."
)]
#![cfg_attr(
    feature = "codegen",
    doc = "- [Generate Rust for a fixed grammar](crate::codegen). Enable `codegen` in build dependencies and `generated` in target dependencies."
)]
#![cfg_attr(
    not(feature = "codegen"),
    doc = "- Enable `codegen` in build dependencies and `generated` in target dependencies to generate Rust for a fixed grammar."
)]

extern crate alloc;

mod class;
#[cfg(feature = "codegen")]
pub mod codegen;
#[cfg(feature = "generated")]
#[doc(hidden)]
pub use matcher::generated as __generated;
#[cfg(feature = "generated")]
pub use matcher::generated::ParseLimits;
mod document;
mod error;
mod expr;
#[cfg(feature = "format")]
pub mod format;
mod grammar;
pub mod highlight;
mod line_index;
mod matcher;
mod pages;
mod selectors;
mod source;
#[cfg(test)]
mod tests;
mod tree;

pub use document::{
    AppendChange, AppendSession, Document, DocumentChange, DocumentError, Region, RegionBatch,
    RegionView,
};
pub use error::{
    ExpectedFragment, GrammarError, GrammarSourceDiagnostic, GrammarSourceDiagnosticCode,
    ParseError, ParseErrorRef, RootError,
};
pub use expr::{
    GrammarAction, GrammarActionArg, GrammarActionTerm, RuleExpression, TransformOutput,
};
pub use grammar::{
    AlternativeChange, AlternativeChangeKind, AlternativeExplanation, AlternativeId, Consumption,
    DeclarationId, EffectiveRule, EffectiveRuleResolution, Grammar, GrammarAnalysis,
    NamedAlternative, OverriddenRule, Repetition, RuleAnnotation, RuleCall, RuleDefinitionKind,
    RuleId, RuleShape, SourceAuthoredRule, TRIVIA_RULE_NAME, TriviaMode, TriviaPolicy,
};
pub use line_index::{LineIndex, Position, PositionEncoding};
pub use matcher::{
    CollectInto, Parse, ParseExplanation, Parser, RecoveryReport, ReduceError, Reducer, Reduction,
    RuleContext, RuleRead, SyntaxElement, SyntaxEvent, SyntaxNode, SyntaxTree,
};
pub use selectors::{SelectorError, SelectorErrorKind, SelectorMatch, Selectors};
pub use source::{
    GrammarSourceHeader, ParsedGrammarSource, parse_grammar_action,
    parse_grammar_action_with_bindings, parse_grammar_source, parse_rule_expression,
    try_parse_rule_expression,
};
pub use tree::{ParseMetrics, SyntaxKind, SyntaxKindLabel, SyntaxRole};

/// A byte span in parsed source.
///
/// [`Parser::parse`] uses spans to report where a [`Parse`] or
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
/// For repeated lookups and zero-based editor coordinates, use [`LineIndex`].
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
