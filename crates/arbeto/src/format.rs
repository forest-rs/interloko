//! Checked whitespace formatting, enabled by the `format` feature.
//!
//! The host builds [`layout::Docs`] from syntax and decides which gaps can
//! change. [`render`] chooses a layout, reparses changed output with the same
//! rule and checks both structural equivalence and a stable second pass.
//! Use [`FormatEdits`] to combine independent regions or map editor cursors.
//!
//! ```
//! use arbeto::{Grammar, format::{self, layout::Docs}};
//!
//! let grammar = Grammar::compile(
//!     "rule pair = word `,` word
//!      rule word token = [a-z]+",
//! ).unwrap();
//! let mut parser = grammar.parser();
//! let input = parser.parse("pair", "a,b", 0).unwrap();
//! let output = format::render(&mut parser, "pair", &input, 80, |root| {
//!     let mut docs = Docs::default();
//!     let mut parts = Vec::new();
//!     for node in root.walk().filter(|n| n.is_rule("word")) {
//!         if !parts.is_empty() {
//!             parts.push(docs.text(", "));
//!         }
//!         parts.push(docs.text(node.text()));
//!     }
//!     let pair = docs.concat(parts);
//!     (docs, pair)
//! }).unwrap();
//! assert_eq!(output, "a, b");
//! ```

mod edits;
pub mod layout;

use crate::{Parse, Parser, Span, SyntaxElement, SyntaxKind, SyntaxNode};
use alloc::string::String;
pub use edits::{Affinity, FormatEdits};

/// Why a proposed formatting operation was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// Formatting requires an intact syntax region.
    InvalidRegion,
    /// Layout exceeded its work or nesting limit on either pass.
    LayoutLimit {
        /// Original source range that could not be checked.
        span: Span,
    },
    /// Formatting produced invalid syntax.
    InvalidOutput,
    /// The formatted region would exceed the absolute byte coordinate range.
    OffsetOverflow,
    /// Formatting changed the statement boundary.
    BoundaryChanged,
    /// Formatting changed the syntax.
    SyntaxChanged,
    /// Formatting did not stabilize.
    Unstable,
    /// Expected a named statement.
    Unnamed,
    /// Expected an intact, unbound statement.
    BoundOrDamaged,
    /// Format regions must match the original file in source order.
    SourceMismatch,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::InvalidRegion => "formatting requires an intact syntax region",
            Self::LayoutLimit { span } => {
                return write!(
                    f,
                    "layout limit reached at bytes {}..{}",
                    span.start, span.end
                );
            }
            Self::InvalidOutput => "formatting produced invalid syntax",
            Self::OffsetOverflow => "formatted source offset overflow",
            Self::BoundaryChanged => "formatting changed the statement boundary",
            Self::SyntaxChanged => "formatting changed the syntax",
            Self::Unstable => "formatting did not stabilize",
            Self::Unnamed => "expected a named statement",
            Self::BoundOrDamaged => "expected an intact, unbound statement",
            Self::SourceMismatch => "format regions must match the original file in source order",
        })
    }
}

impl core::error::Error for Error {}

/// Render a complete parse. Reject edits that change syntax or fail to stabilize.
/// [`Error::LayoutLimit`] identifies an unchecked region. A best-effort
/// formatter can keep that region verbatim. A check should report it.
pub fn render<'g>(
    parser: &mut Parser<'_, 'g>,
    rule: &'g str,
    parsed: &Parse<'g, '_>,
    width: usize,
    build: impl for<'a, 's> Fn(SyntaxNode<'a, 'g, 's>) -> (layout::Docs<'s>, layout::Doc),
) -> Result<String, Error> {
    checked(parser, rule, intact(parsed)?, width, build, |_| {})
}

fn intact<'a, 'g, 's>(parsed: &'a Parse<'g, 's>) -> Result<SyntaxNode<'a, 'g, 's>, Error> {
    if !parsed.errors.is_empty() {
        return Err(Error::InvalidRegion);
    }
    Ok(parsed.root())
}

fn checked<'g>(
    parser: &mut Parser<'_, 'g>,
    rule: &'g str,
    before: SyntaxNode<'_, 'g, '_>,
    width: usize,
    build: impl for<'a, 's> Fn(SyntaxNode<'a, 'g, 's>) -> (layout::Docs<'s>, layout::Doc),
    changed: impl FnOnce(SyntaxNode<'_, 'g, '_>),
) -> Result<String, Error> {
    let source = before.text();
    let (docs, root) = build(before);
    let limit = Error::LayoutLimit {
        span: before.span(),
    };
    let candidate = docs.render(root, width).ok_or(limit)?;
    drop(docs);
    if candidate != source {
        before
            .span()
            .start
            .checked_add(candidate.len())
            .ok_or(Error::OffsetOverflow)?;
        let reparsed = parser
            .parse(rule, &candidate, before.span().start)
            .map_err(|_| Error::InvalidOutput)?;
        // A statement selected in a larger tree has no region wrapper.
        // Reject edits that would move trivia outside its original boundary.
        let after = if matches!(before.element().kind, SyntaxKind::Region) {
            reparsed.root()
        } else {
            reparsed
                .matched()
                .filter(|node| node.span() == reparsed.root().span())
                .ok_or(Error::BoundaryChanged)?
        };
        if !shape(before).eq(shape(after)) {
            return Err(Error::SyntaxChanged);
        }
        let (docs, root) = build(after);
        if docs.render(root, width).ok_or(limit)? != candidate {
            return Err(Error::Unstable);
        }
        changed(after);
    }
    Ok(candidate)
}

/// Compare structure, bindings and leaf spellings, ignoring whitespace trivia and positions.
pub fn same_syntax(before: &Parse<'_, '_>, after: &Parse<'_, '_>) -> bool {
    shape(before.root()).eq(shape(after.root()))
}

/// Only trivia explicitly marked `#whitespace` may be rewritten.
pub fn whitespace(n: SyntaxNode<'_, '_, '_>) -> bool {
    matches!(n.element().kind, SyntaxKind::Trivia { .. })
        && n.element().alternative_name == Some("whitespace")
}

// Preorder plus child counts determines the tree. Erase changed byte spans
// and branch text, retaining labels, bindings, origins and exact leaves.
fn shape<'a, 'g, 's>(
    root: SyntaxNode<'a, 'g, 's>,
) -> impl Iterator<Item = (SyntaxElement<'g, 's>, usize)> {
    root.walk().filter(|&n| !whitespace(n)).map(|n| {
        let mut e = n.element();
        e.span = Span::new(0, 0);
        if n.subtree_len() > 1 {
            e.text = "";
        }
        (e, n.children().filter(|&c| !whitespace(c)).count())
    })
}
