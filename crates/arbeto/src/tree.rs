//! Syntax metadata, parse metrics and capture selection.

use crate::GrammarActionTerm;
use core::fmt;

/// Structural role of a [`crate::SyntaxNode`].
///
/// [`SyntaxKind::role`] returns this value so callers can distinguish named
/// grammar-rule nodes from anonymous syntax leaves without parsing
/// [`SyntaxKind`] labels themselves. This is presentation and query metadata;
/// it does not affect matching.
///
/// Marked `#[non_exhaustive]` so future kernel commits can add roles without
/// forcing a breaking change on downstream pattern matches.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SyntaxRole {
    /// A node produced by a named grammar rule.
    NamedRule,
    /// A node produced by a literal token expression.
    Literal,
    /// A node produced by a character-class expression.
    CharacterClass,
    /// A node produced by an opaque `until(...)` expression.
    OpaqueRegion,
    /// Complete input of a lossless parse, including outer trivia.
    Region,
    /// Skipped source retained by a lossless parse.
    Trivia,
    /// Missing syntax, skipped source or an explicit recovery fallback.
    RecoveryError,
}

/// Stable kind metadata for a [`crate::SyntaxNode`].
///
/// The kind borrows names, literal tokens, and delimiter text from the grammar
/// rule that produced the node. [`crate::SyntaxNode::text`] separately borrows the
/// matched bytes from the parsed source.
///
/// Marked `#[non_exhaustive]` so future kernel commits can add node kinds
/// without forcing a breaking change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SyntaxKind<'g> {
    /// A node produced by a named grammar rule.
    Rule {
        /// Matched grammar rule name.
        name: &'g str,
    },
    /// A named leaf produced by a `token` rule.
    Token {
        /// Matched rule name.
        name: &'g str,
    },
    /// A node produced by a literal expression.
    Literal {
        /// Literal token from the grammar.
        value: &'g str,
    },
    /// A node produced by a character-class expression.
    CharacterClass {
        /// Character-class expression from the grammar.
        value: &'g str,
    },
    /// A node produced by an opaque `until(...)` expression.
    OpaqueRegion {
        /// Delimiter that ended the opaque region.
        delimiter: &'g str,
    },
    /// A lossless region wrapping the requested rule and its outer trivia.
    Region,
    /// One skipped match. The node's `alternative_name` holds the grammar
    /// label, or `whitespace` or `comment` for default trivia.
    Trivia {
        /// The grammar's trivia rule, or `None` for the default policy.
        rule: Option<&'g str>,
    },
    /// A required rule missing at this byte offset. The leaf has no text.
    /// Unlike a successful empty rule it never participates in action dispatch.
    Missing {
        /// Required repeated item or the target of an empty `@recover` fallback.
        rule: &'g str,
    },
    /// A skipped region, unparsed suffix or consuming grammar-selected fallback.
    /// [`crate::SyntaxNode::span`] and [`crate::SyntaxNode::text`]
    /// describe the exact source covered by this leaf.
    RecoveryError,
}

impl<'g> SyntaxKind<'g> {
    /// Returns the structural role for this node kind.
    #[must_use]
    pub const fn role(self) -> SyntaxRole {
        match self {
            Self::Rule { .. } | Self::Token { .. } => SyntaxRole::NamedRule,
            Self::Literal { .. } => SyntaxRole::Literal,
            Self::CharacterClass { .. } => SyntaxRole::CharacterClass,
            Self::OpaqueRegion { .. } => SyntaxRole::OpaqueRegion,
            Self::Region => SyntaxRole::Region,
            Self::Trivia { .. } => SyntaxRole::Trivia,
            Self::Missing { .. } | Self::RecoveryError => SyntaxRole::RecoveryError,
        }
    }

    /// Returns the named grammar rule, if this is a named-rule node.
    #[must_use]
    pub const fn name(self) -> Option<&'g str> {
        match self {
            Self::Rule { name, .. } | Self::Token { name, .. } => Some(name),
            _ => None,
        }
    }

    /// Returns the literal grammar token, if this is a literal node.
    #[must_use]
    pub const fn literal(self) -> Option<&'g str> {
        match self {
            Self::Literal { value } => Some(value),
            _ => None,
        }
    }

    /// Returns the character-class expression, if this is a character-class node.
    #[must_use]
    pub const fn character_class(self) -> Option<&'g str> {
        match self {
            Self::CharacterClass { value } => Some(value),
            _ => None,
        }
    }

    /// Returns the opaque delimiter, if this is an opaque-region node.
    #[must_use]
    pub const fn opaque_delimiter(self) -> Option<&'g str> {
        match self {
            Self::OpaqueRegion { delimiter } => Some(delimiter),
            _ => None,
        }
    }

    /// Returns the stable display label used in diagnostics and reports.
    #[must_use]
    pub fn label(self) -> SyntaxKindLabel<'g> {
        SyntaxKindLabel(self)
    }
}

/// Display wrapper returned by [`SyntaxKind::label`].
pub struct SyntaxKindLabel<'g>(SyntaxKind<'g>);

impl fmt::Display for SyntaxKindLabel<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            SyntaxKind::Rule { name, .. } | SyntaxKind::Token { name, .. } => {
                formatter.write_str(name)
            }
            SyntaxKind::Literal { value } => write!(formatter, "literal:{value}"),
            SyntaxKind::CharacterClass { value } => write!(formatter, "class:{value}"),
            SyntaxKind::OpaqueRegion { delimiter } => write!(formatter, "until:{delimiter}"),
            SyntaxKind::Region => formatter.write_str("region"),
            SyntaxKind::Trivia { .. } => formatter.write_str("trivia"),
            SyntaxKind::Missing { rule } => write!(formatter, "missing:{rule}"),
            SyntaxKind::RecoveryError => formatter.write_str("recovery-error"),
        }
    }
}

impl SyntaxRole {
    /// Returns the stable role token used in dumps and reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NamedRule => "named-rule",
            Self::Literal => "literal",
            Self::CharacterClass => "character-class",
            Self::OpaqueRegion => "opaque-region",
            Self::Region => "region",
            Self::Trivia { .. } => "trivia",
            Self::RecoveryError => "recovery-error",
        }
    }
}

impl fmt::Display for SyntaxRole {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Parser work counters for one interpreted parse.
///
/// Region parsers defer expected fragments until the root fails. Work
/// counters include that diagnostic replay. `memo_entries` counts entries
/// retained by the final pass. Successful parses and trailing input errors
/// require only one pass.
///
/// Reports return this value so callers can inspect whether packrat
/// memoization is doing useful work without changing parse semantics.
/// The counters are per parse only; the kernel does not keep a
/// persistent cache across calls. Memo hits, misses, and entries cover
/// both named-rule dispatch and parametric-rule application.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ParseMetrics {
    /// Number of concrete named-rule dispatches requested, including
    /// token scans and rules that bypass the memo table. A rule used
    /// by one alternative can run directly until backtracking retries it.
    /// These calls count as neither hits nor misses.
    pub rule_attempts: usize,
    /// Number of dispatches or parametric applications satisfied from
    /// the per-parse memo table.
    pub memo_hits: usize,
    /// Number of dispatches or parametric applications that missed the
    /// memo table. A document can satisfy a miss from a previous
    /// revision's subtree index before evaluating the rule body.
    pub memo_misses: usize,
    /// Number of entries stored in all memo tables at the end of the parse.
    /// The parser can discard earlier entries once backtracking cannot
    /// reach them. Hits and misses still count the entire parse.
    pub memo_entries: usize,
    /// Number of memo entries compared while resolving lookups.
    ///
    /// The memo tables are indexed by input position, so a lookup only
    /// compares entries recorded at that position. This counter therefore
    /// stays proportional to `memo_hits + memo_misses` (bounded by the
    /// number of distinct rules tried at one position) rather than growing
    /// with the size of the input.
    pub memo_probes: usize,
    /// Number of match nodes recorded while parsing, including nodes
    /// from alternatives that were later abandoned.
    ///
    /// Memo hits share the node recorded by the original match instead
    /// of copying its subtree, so this counter measures matching work
    /// and memory, not the size of the returned tree.
    pub nodes_recorded: usize,
}

pub(crate) enum Selector<'g> {
    Rule(&'g str),
    Binding(&'g str),
}

impl<'g> Selector<'g> {
    pub(crate) fn from_term(term: &GrammarActionTerm<'g>) -> Option<(Self, usize)> {
        use GrammarActionTerm as Term;
        match term {
            Term::Capture { rule } => Some((Self::Rule(rule), 1)),
            Term::CaptureAll { rule } => Some((Self::Rule(rule), usize::MAX)),
            Term::CaptureByName { name } => Some((Self::Binding(name), 1)),
            Term::CaptureAllByName { name } => Some((Self::Binding(name), usize::MAX)),
            _ => None,
        }
    }

    pub(crate) fn matches(&self, rule: Option<&str>, binding: Option<&str>) -> bool {
        match self {
            Self::Rule(name) => rule == Some(name),
            Self::Binding(name) => binding == Some(name),
        }
    }
}
