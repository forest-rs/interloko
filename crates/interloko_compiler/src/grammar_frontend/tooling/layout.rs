//! Interloko's legal breaks and whitespace. Arbeto resolves the choices,
//! checks the resulting syntax and maps positions through accepted edits.

use alloc::vec::Vec;
use arbeto::{
    Grammar, Selectors, Span, SyntaxKind, SyntaxNode,
    format::{
        layout::{Doc, Docs},
        whitespace,
    },
};

pub(super) fn roles(grammar: &Grammar<'_>) -> Selectors<'static> {
    Selectors::compile(
        grammar,
        "format",
        &[
            ("base-loko", include_str!("../../../grammars/format.arbeto")),
            (
                "calculator",
                "add-op @infix
                 mul-op @infix
                 argument-list @list
                 additive-tail @tail
                 multiplicative-tail @tail",
            ),
            (
                "records",
                "record-field @slot
                 type-name @verbatim",
            ),
        ],
        |role| {
            matches!(
                role,
                "infix"
                    | "list"
                    | "verbatim"
                    | "slot"
                    | "statement"
                    | "body"
                    | "tail"
                    | "clause"
                    | "arm"
                    | "terminator"
            )
        },
    )
    .expect("built-in format selectors")
}

pub(super) fn document<'s>(
    node: SyntaxNode<'_, 'static, 's>,
    roles: &Selectors<'static>,
    crlf: bool,
) -> (Docs<'s>, Doc) {
    let mut docs = Docs::default();
    let mut line = docs.line();
    if crlf {
        let cr = docs.text("\r");
        line = docs.concat([cr, line]);
    }
    let space = docs.text(" ");
    let mut builder = Builder {
        roles,
        docs,
        line,
        space,
        parts: Vec::new(),
    };
    let root = builder.build(node, 0, 0);
    (builder.docs, root)
}

struct Builder<'a, 's> {
    roles: &'a Selectors<'static>,
    docs: Docs<'s>,
    line: Doc,
    space: Doc,
    parts: Vec<Doc>,
}

impl<'s> Builder<'_, 's> {
    fn build(&mut self, node: SyntaxNode<'_, 'static, 's>, indent: usize, depth: usize) -> Doc {
        let role = self.roles.get(node.element());
        if depth >= 96 || node.subtree_len() == 1 || role == Some("verbatim") {
            return self.docs.text(node.text());
        }

        let from = self.parts.len();
        let mut end = node.span().start;
        let mut previous = None;
        for child in node
            .children()
            .filter(|&n| !whitespace(n) && !n.span().is_empty())
        {
            let gap = node.text_at(Span::new(end, child.span().start)).unwrap();
            let next = self.role(child);
            let inner = match next {
                "body" | "slot" | "list" | "arm" => indent + 2,
                _ => indent,
            };
            let separator = match (previous, next) {
                // Preserve both sides of comments, including the newline
                // terminating a line comment. Leave outer gaps untouched.
                (None | Some("comment"), _) | (_, "comment") => None,
                (_, "," | ";" | "terminator") | (Some(","), ")" | "]" | "}") => {
                    Some(self.docs.text(""))
                }
                (_, "body") if role == Some("arm") => {
                    let line = self.docs.nest(inner, self.line);
                    Some(self.docs.choice(self.space, line))
                }
                (_, "body" | "slot" | "arm") => Some(self.docs.nest(inner, self.line)),
                (_, "clause") | (Some("body" | "slot" | "statement" | "arm" | "clause"), _) => {
                    Some(self.docs.nest(indent, self.line))
                }
                (Some(","), _) => {
                    let line = self.docs.nest(indent, self.line);
                    Some(self.docs.choice(self.space, line))
                }
                (Some("infix"), _) | (_, "infix" | "tail") => Some(self.space),
                (Some(":"), _) if node.is_rule("record-field") => Some(self.space),
                _ => None,
            };
            if let Some(doc) = separator {
                self.parts.push(doc);
            } else if !gap.is_empty() {
                self.parts.push(self.docs.text(gap));
            }
            let item = self.build(child, inner, depth + 1);
            self.parts.push(item);
            // A lookahead for `end` can leave the last arm owning the
            // following whitespace. Do not emit the same break twice.
            previous = if next == "arm" && child.text().ends_with(char::is_whitespace) {
                None
            } else {
                Some(next)
            };
            end = child.span().end;
        }
        if end < node.span().end {
            self.parts.push(
                self.docs
                    .text(node.text_at(Span::new(end, node.span().end)).unwrap()),
            );
        }
        self.docs.concat(self.parts.drain(from..))
    }

    fn role(&self, node: SyntaxNode<'_, 'static, '_>) -> &'static str {
        let element = node.element();
        if let Some(role) = self.roles.get(element) {
            return role;
        }
        match element.kind {
            SyntaxKind::Trivia { .. } => "comment",
            SyntaxKind::Literal {
                value: "::" | "=>" | "=" | ":=" | "^",
            } => "infix",
            SyntaxKind::Literal {
                value: value @ ("," | ";" | ":" | ")" | "]" | "}"),
            } => value,
            _ => "",
        }
    }
}
