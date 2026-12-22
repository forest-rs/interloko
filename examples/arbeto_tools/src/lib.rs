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
    mut emit: impl FnMut(SyntaxElement<'g, 's>, &str),
) -> Result<(), ParseError<'g>> {
    let mut parents = Vec::new();
    let mut covered_until = offset;
    grammar.parser().visit(rule, source, offset, |event| {
        let element = match event {
            SyntaxEvent::Finish => {
                parents.pop();
                return;
            }
            SyntaxEvent::Start(e) | SyntaxEvent::Token(e) => e,
        };
        let span = element.span;
        if span.start >= covered_until && span.start < span.end {
            let scope = match parents.last() {
                Some(&parent) => rules.child(parent, element),
                None => rules.get(element),
            };
            if let Some(scope) = scope {
                emit(element, scope);
                covered_until = span.end;
            }
        }
        if matches!(event, SyntaxEvent::Start(_)) {
            parents.push(element);
        }
    })?;
    Ok(())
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
        writeln!(
            output,
            "{}..{} {scope} {:?}",
            e.span.start, e.span.end, e.text
        )
        .unwrap();
    })?;
    Ok(output)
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
    checked(parser, rule, parsed, width, build, |_| {})
}

fn checked<'g>(
    parser: &mut Parser<'_, 'g>,
    rule: &'g str,
    parsed: &Parse<'g, '_>,
    width: usize,
    build: impl for<'a, 's> Fn(SyntaxNode<'a, 'g, 's>) -> (layout::Docs<'s>, layout::Doc),
    changed: impl FnOnce(&Parse<'g, '_>),
) -> Result<String, String> {
    if !parsed.errors.is_empty() {
        return Err("formatting requires an intact syntax region".into());
    }
    let source = parsed.root().text();
    let (docs, root) = build(parsed.root());
    let Some(candidate) = docs.render(root, width) else {
        // Preserve the whole item if the layout budget is exhausted.
        return Ok(source.to_owned());
    };
    drop(docs);
    if candidate != source {
        let reparsed = parser
            .parse(rule, &candidate, parsed.root().span().start)
            .map_err(|_| "formatting produced invalid syntax")?;
        if !same_syntax(parsed, &reparsed) {
            return Err("formatting changed the syntax".into());
        }
        let (docs, root) = build(reparsed.root());
        if docs.render(root, width).as_deref() != Some(&candidate) {
            return Err("formatting did not stabilize".into());
        }
        changed(&reparsed);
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
