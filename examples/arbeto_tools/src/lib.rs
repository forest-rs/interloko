//! Shared machinery for the Arbeto command-line examples.
//! The language supplies the grammar, role files and legal layouts.

mod edits;
pub mod layout;
mod rules;

use arbeto::{
    Grammar, Parse, ParseError, Parser, Span, SyntaxElement, SyntaxEvent, SyntaxKind, SyntaxNode,
};
pub use edits::{Affinity, FormatEdits};
pub use rules::Rules;
use std::fmt::Write;

/// Emit non-overlapping scopes in file coordinates. A binding takes precedence
/// over the child's own role. Selecting a branch covers its entire spelling.
pub fn visit_highlights<'g, 's>(
    grammar: &Grammar<'g>,
    rule: &'g str,
    source: &'s str,
    offset: usize,
    rules: &Rules<'_>,
    emit: impl FnMut(SyntaxElement<'g, 's>, &str),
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
pub fn visit_tree_highlights<'g, 's>(
    root: SyntaxNode<'_, 'g, 's>,
    rules: &Rules<'_>,
    emit: impl FnMut(SyntaxElement<'g, 's>, &str),
) {
    let mut select = scopes(rules, emit);
    for node in root.walk() {
        select(node.element());
    }
}

// Both sources visit elements in preorder. Nonempty siblings are disjoint,
// so the next byte offset tells us which parents are still open.
fn scopes<'a, 'g, 's>(
    rules: &'a Rules<'_>,
    mut emit: impl FnMut(SyntaxElement<'g, 's>, &str) + 'a,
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
pub fn highlight<'g>(
    grammar: &Grammar<'g>,
    rule: &'g str,
    source: &str,
    rules: &Rules<'_>,
) -> Result<String, ParseError<'g>> {
    let mut output = String::new();
    visit_highlights(grammar, rule, source, 0, rules, |e, scope| {
        write_scope(&mut output, e, scope)
    })?;
    Ok(output)
}

/// Render highlights directly from a retained syntax tree.
pub fn highlight_tree(root: SyntaxNode<'_, '_, '_>, rules: &Rules<'_>) -> String {
    let mut output = String::new();
    visit_tree_highlights(root, rules, |e, scope| write_scope(&mut output, e, scope));
    output
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bound_branch_covers_its_leaves_but_not_its_sibling() {
        let grammar = Grammar::compile(
            "grammar example
            rule item = key:pair letter
            rule pair = letter letter
            rule letter token = [a-z]",
        )
        .unwrap();
        let rules = Rules::highlights(
            &grammar,
            &[("example", "item:key @key\npair @pair\nletter @letter")],
        )
        .unwrap();
        let mut spans = Vec::new();
        visit_highlights(&grammar, "item", "abc", 10, &rules, |e, scope| {
            spans.push((e.span, scope.to_owned()));
        })
        .unwrap();
        assert_eq!(
            spans,
            [
                (Span::new(10, 12), "key".into()),
                (Span::new(12, 13), "letter".into())
            ]
        );
    }
}
