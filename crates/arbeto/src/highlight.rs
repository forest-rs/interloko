//! Highlight source text or an existing syntax tree in file coordinates.
//!
//! Compile the selectors once for the grammar that parses the source.
//! Use [`visit`] for strict input and [`visit_tree`] for retained or
//! recovered syntax. Both emit only the outermost selected spans.
//!
//! ## Highlight an existing tree
//!
//! Compile [`Selectors`] once for the grammar. Each pair contains the
//! grammar layer name and selector text. Use `""` for a headerless grammar.
//! A binding such as `call:callee` takes precedence over `name`. Selecting
//! an enclosing rule covers its children, so select leaves for fine detail.
//!
//! ```
//! use arbeto::{Grammar, Selectors, Span, highlight};
//!
//! let grammar = Grammar::compile("
//!     rule call = callee:name `(` name `)`
//!     rule name token = [a-z]+
//! ")?;
//! let scopes = Selectors::highlights(&grammar, &[("", "
//!     call:callee @function
//!     name @variable
//! ")])?;
//! let parsed = grammar.parser().parse("call", "f(x)", 20)?;
//! let mut spans = Vec::new();
//! highlight::visit_tree(parsed.root(), &scopes, |item, scope| {
//!     spans.push((item.span, scope));
//! });
//! assert_eq!(spans, [
//!     (Span::new(20, 21), "function"),
//!     (Span::new(22, 23), "variable"),
//! ]);
//!
//! // Starting from source alone, use the same selectors and callback.
//! let mut fresh = Vec::new();
//! highlight::visit(&grammar, "call", "f(x)", 20, &scopes, |item, scope| {
//!     fresh.push((item.span, scope));
//! })?;
//! assert_eq!(fresh, spans);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! The same call accepts [`SyntaxTree::root`](crate::SyntaxTree::root)
//! and recovered regions. The callback receives byte ranges. Use
//! [`LineIndex`](crate::LineIndex) for editor coordinates.

use crate::{Grammar, ParseError, Selectors, SyntaxElement, SyntaxEvent, SyntaxKind, SyntaxNode};
use alloc::{string::String, vec::Vec};
use core::fmt::Write;

/// Emit non-overlapping scopes in file coordinates. A binding takes precedence
/// over the child's own role. Selecting a branch covers its entire spelling.
///
/// # Panics
///
/// Panics if `offset + source.len()` exceeds [`usize::MAX`].
pub fn visit<'g, 's, 'r>(
    grammar: &Grammar<'g>,
    rule: &'g str,
    source: &'s str,
    offset: usize,
    rules: &Selectors<'r>,
    emit: impl FnMut(SyntaxElement<'g, 's>, &'r str),
) -> Result<(), ParseError<'g>> {
    let mut select = scopes(rules, emit);
    grammar.parser().visit(rule, source, offset, |event| {
        if let SyntaxEvent::Start(e) | SyntaxEvent::Token(e) = event {
            select(e);
        }
    })?;
    Ok(())
}

/// Highlight retained syntax in place, including a recovered tree or one
/// independent statement. Skipped bytes get `error`. Missing tokens have
/// no spelling and remain visible through the parser's diagnostics.
pub fn visit_tree<'g, 's, 'r>(
    root: SyntaxNode<'_, 'g, 's>,
    rules: &Selectors<'r>,
    emit: impl FnMut(SyntaxElement<'g, 's>, &'r str),
) {
    let mut select = scopes(rules, emit);
    for node in root.walk() {
        select(node.element());
    }
}

// Both sources visit elements in preorder. Nonempty siblings are disjoint,
// so the next byte offset tells us which parents are still open.
fn scopes<'a, 'g, 's, 'r>(
    rules: &'a Selectors<'r>,
    mut emit: impl FnMut(SyntaxElement<'g, 's>, &'r str) + 'a,
) -> impl FnMut(SyntaxElement<'g, 's>) + 'a
where
    'g: 'a,
    's: 'a,
{
    let mut parents: Vec<SyntaxElement<'g, 's>> = Vec::new();
    let mut covered_until = 0;
    move |element| {
        let span = element.span;
        if span.is_empty() || span.start < covered_until {
            return;
        }
        while parents.last().is_some_and(|e| e.span.end <= span.start) {
            parents.pop();
        }
        let scope = match (element.kind, parents.last()) {
            (SyntaxKind::RecoveryError, _) => Some("error"),
            (_, Some(&parent)) => rules.child(parent, element),
            (_, None) => rules.get(element),
        };
        if let Some(scope) = scope {
            emit(element, scope);
            covered_until = span.end;
        } else if matches!(element.kind, SyntaxKind::Region | SyntaxKind::Rule { .. }) {
            parents.push(element);
        }
    }
}

fn write_scope(output: &mut String, element: SyntaxElement<'_, '_>, scope: &str) {
    writeln!(
        output,
        "{}..{} {scope} {:?}",
        element.span.start, element.span.end, element.text
    )
    .unwrap();
}

/// Render highlights as byte ranges, scope names and escaped source text.
pub fn render<'g>(
    grammar: &Grammar<'g>,
    rule: &'g str,
    source: &str,
    rules: &Selectors<'_>,
) -> Result<String, ParseError<'g>> {
    let mut output = String::new();
    visit(grammar, rule, source, 0, rules, |e, scope| {
        write_scope(&mut output, e, scope)
    })?;
    Ok(output)
}

/// Render highlights directly from a retained syntax tree.
pub fn render_tree(root: SyntaxNode<'_, '_, '_>, rules: &Selectors<'_>) -> String {
    let mut output = String::new();
    visit_tree(root, rules, |e, scope| write_scope(&mut output, e, scope));
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Span;

    #[test]
    fn selectors_override_fallback_and_visitors_agree_on_offsets() {
        let grammar = Grammar::compile(
            "grammar sample
             rule item = key:`let` name
             rule name token = [a-z]+",
        )
        .unwrap();
        let rules = Selectors::highlights(&grammar, &[("sample", "item:key @keyword")])
            .unwrap()
            .with_fallback(|e| match e.kind {
                SyntaxKind::Trivia { .. } if e.alternative_name == Some("comment") => {
                    Some("comment")
                }
                SyntaxKind::Literal { .. } | SyntaxKind::Token { .. } => Some("other"),
                _ => None,
            });
        let source = "// π\nlet abc";
        let mut spans = Vec::new();
        visit(&grammar, "item", source, 5, &rules, |e, role| {
            spans.push((e.span, role))
        })
        .unwrap();
        assert_eq!(
            spans,
            [
                (Span::new(5, 10), "comment"),
                (Span::new(11, 14), "keyword"),
                (Span::new(15, 18), "other")
            ]
        );
        let tree = grammar.parser().parse("item", source, 5).unwrap();
        let mut retained = Vec::new();
        visit_tree(tree.root(), &rules, |e, role| retained.push((e.span, role)));
        assert_eq!(retained, spans);
    }

    #[test]
    fn a_bound_branch_covers_its_leaves_but_not_its_sibling() {
        let grammar = Grammar::compile(
            "grammar example
            rule item = key:pair letter
            rule pair = letter letter
            rule letter token = [a-z]",
        )
        .unwrap();
        let rules = Selectors::highlights(
            &grammar,
            &[("example", "item:key @key\npair @pair\nletter @letter")],
        )
        .unwrap();
        let mut spans = Vec::new();
        visit(&grammar, "item", "abc", 10, &rules, |e, scope| {
            spans.push((e.span, scope));
        })
        .unwrap();
        assert_eq!(
            spans,
            [(Span::new(10, 12), "key"), (Span::new(12, 13), "letter")]
        );
    }
}
