//! Checked layout for the Arbeto examples.

mod edits;
pub mod layout;

use arbeto::{Parse, Parser, Span, SyntaxElement, SyntaxKind, SyntaxNode};
pub use edits::{Affinity, FormatEdits};

/// Render a complete parse. Reject edits that change syntax or fail to stabilize.
/// Preserve the input when the first layout exceeds its work budget.
pub fn format_checked<'g>(
    parser: &mut Parser<'_, 'g>,
    rule: &'g str,
    parsed: &Parse<'g, '_>,
    width: usize,
    build: impl for<'a, 's> Fn(SyntaxNode<'a, 'g, 's>) -> (layout::Docs<'s>, layout::Doc),
) -> Result<String, String> {
    checked(parser, rule, intact(parsed)?, width, build, |_| {})
}

fn intact<'a, 'g, 's>(parsed: &'a Parse<'g, 's>) -> Result<SyntaxNode<'a, 'g, 's>, String> {
    if !parsed.errors.is_empty() {
        return Err("formatting requires an intact syntax region".into());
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
) -> Result<String, String> {
    let source = before.text();
    let (docs, root) = build(before);
    let Some(candidate) = docs.render(root, width) else {
        // Preserve the whole item if the layout budget is exhausted.
        return Ok(source.to_owned());
    };
    drop(docs);
    if candidate != source {
        let reparsed = parser
            .parse(rule, &candidate, before.span().start)
            .map_err(|_| "formatting produced invalid syntax")?;
        // A statement selected in a larger tree has no region wrapper.
        // Reject edits that would move trivia outside its original boundary.
        let after = if matches!(before.element().kind, SyntaxKind::Region) {
            reparsed.root()
        } else {
            reparsed
                .matched()
                .filter(|node| node.span() == reparsed.root().span())
                .ok_or("formatting changed the statement boundary")?
        };
        if !shape(before).eq(shape(after)) {
            return Err("formatting changed the syntax".into());
        }
        let (docs, root) = build(after);
        if docs.render(root, width).as_deref() != Some(&candidate) {
            return Err("formatting did not stabilize".into());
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
