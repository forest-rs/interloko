//! Offer a break before each keyword of a send or each arm of a cascade.
//! The method header, existing line breaks, comments and literals stay intact.

use arbeto::Selectors;
use arbeto::format::{
    layout::{Doc, Docs},
    whitespace,
};
use arbeto::{Grammar, Span, SyntaxKind, SyntaxNode};

pub(super) fn rules(grammar: &Grammar<'_>) -> Result<Selectors<'static>, String> {
    Selectors::compile(
        grammar,
        "format",
        &[("smalltalk", include_str!("../../smalltalk/format.arbeto"))],
        |role| {
            matches!(
                role,
                "binary" | "operator" | "send" | "keyword" | "arm" | "verbatim"
            )
        },
    )
    .map_err(|error| error.to_string())
}

pub(super) fn document<'s>(rules: &Selectors<'_>, root: SyntaxNode<'_, '_, 's>) -> (Docs<'s>, Doc) {
    let mut docs = Docs::default();
    let space = docs.text(" ");
    let source = root.text();
    let newline = docs.text(if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    });
    let mut builder = Builder {
        docs,
        rules,
        source,
        base: root.span().start,
        newline,
        continuation: None,
        parts: Vec::new(),
        space,
    };
    let (body, _) = builder.build(root, None, 0, None);
    (builder.docs, body)
}

#[derive(Clone, Copy)]
struct Continuation {
    end: usize,
    line: Doc,
    unit: Doc,
}

struct Builder<'a, 's> {
    docs: Docs<'s>,
    rules: &'a Selectors<'a>,
    source: &'s str,
    base: usize,
    newline: Doc,
    continuation: Option<Continuation>,
    // Reuse a single stack while collecting children in each expression.
    parts: Vec<(Doc, Doc)>,
    space: Doc,
}

impl<'s> Builder<'_, 's> {
    // Return two layouts only while a keyword send is waiting to join its
    // receiver. Each enclosing expression can independently choose its layout.
    fn build(
        &mut self,
        node: SyntaxNode<'_, '_, 's>,
        role: Option<&str>,
        depth: usize,
        outer: Option<Continuation>,
    ) -> (Doc, Doc) {
        if node.subtree_len() == 1 || role == Some("verbatim") || depth >= 96 {
            let text = self.docs.text(node.text());
            return (text, text);
        }

        let from = self.parts.len();
        let mut previous = None;
        let mut end = node.span().start;
        for child in node.children().filter(|&child| !whitespace(child)) {
            let element = child.element();
            let next = if matches!(element.kind, SyntaxKind::Trivia { .. }) {
                Some("comment")
            } else {
                self.rules.child(node.element(), element)
            };
            let gap = node.text_at(Span::new(end, element.span.start)).unwrap();
            // Only replace horizontal spaces. Comments keep both their gaps.
            let keep = end == node.span().start
                || gap.bytes().any(|b| b != b' ')
                || previous == Some("comment")
                || next == Some("comment");
            match (previous, next) {
                (_, Some("send" | "arm" | "keyword")) if !keep => {
                    let line = self.continuation(end, outer).line;
                    self.parts.push((self.space, line));
                }
                (Some("operator" | "keyword"), _) | (_, Some("binary")) if !keep => {
                    self.parts.push((self.space, self.space));
                }
                _ if !gap.is_empty() => {
                    let text = self.docs.text(gap);
                    self.parts.push((text, text));
                }
                _ => {}
            }
            // A nested send inside an argument belongs one level below
            // its keyword. A physical newline starts a fresh indentation.
            let indent = if previous == Some("keyword") {
                Some(self.continuation(end, outer))
            } else {
                outer
            };
            let layouts = self.build(child, next, depth + 1, indent);
            self.parts.push(layouts);
            previous = next;
            end = element.span.end;
        }
        if end < node.span().end {
            let text = self
                .docs
                .text(node.text_at(Span::new(end, node.span().end)).unwrap());
            self.parts.push((text, text));
        }
        let parts = &self.parts[from..];
        let flat = self.docs.concat(parts.iter().map(|p| p.0));
        let broken = if parts.iter().any(|p| p.0 != p.1) {
            self.docs.concat(parts.iter().map(|p| p.1))
        } else {
            flat
        };
        self.parts.truncate(from);
        if role == Some("send") || flat == broken {
            return (flat, broken);
        }
        let layout = self.docs.choice(flat, broken);
        (layout, layout)
    }

    fn continuation(&mut self, position: usize, outer: Option<Continuation>) -> Continuation {
        if let Some(parent) = outer
            && position <= parent.end
        {
            let line = self.docs.concat([parent.line, parent.unit]);
            return Continuation { line, ..parent };
        }
        // Gaps arrive in source order. Share one break per physical line,
        // even for a long cascade with hundreds of message sends.
        let offset = position - self.base;
        if let Some(cached) = self.continuation
            && position <= cached.end
        {
            return cached;
        }
        let start = self.source[..offset]
            .rfind(['\n', '\r'])
            .map_or(0, |i| i + 1);
        let end = self.source[offset..]
            .find(['\n', '\r'])
            .map_or(self.source.len(), |i| offset + i);
        let line = &self.source[start..end];
        let indent = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
        let base = self.docs.text(indent);
        let extra = self
            .docs
            .text(if indent.contains('\t') { "\t" } else { "    " });
        let next = Continuation {
            end: self.base + end,
            line: self.docs.concat([self.newline, base, extra]),
            unit: extra,
        };
        self.continuation = Some(next);
        next
    }
}

#[test]
fn sends_wrap_together_and_follow_the_input_indent() {
    let source = "put\r\n\t^ items at:1 put:value+2\r\n";
    assert_eq!(
        super::format(source, 80).unwrap(),
        "put\r\n\t^ items at: 1 put: value + 2\r\n"
    );
    assert_eq!(
        super::format(source, 22).unwrap(),
        "put\r\n\t^ items\r\n\t\tat: 1\r\n\t\tput: value + 2\r\n"
    );
}

#[test]
fn a_cascade_can_break_after_the_receiver_and_each_semicolon() {
    let source = "write: s s nextPutAll: a;space;nextPut: $!";
    assert_eq!(
        super::format(source, 22).unwrap(),
        "write: s s\n    nextPutAll: a;\n    space;\n    nextPut: $!"
    );
}

#[test]
fn preserve_literals_and_gaps_around_comments() {
    assert_eq!(super::format("m ^ x\u{c}+2", 80).unwrap(), "m ^ x\u{c}+ 2");
    let source = "m\n\t^ 'x+y'  \"π\" ,  'a;b' ,$+\n";
    assert_eq!(
        super::format(source, 80).unwrap(),
        "m\n\t^ 'x+y'  \"π\" , 'a;b' , $+\n"
    );
}

#[test]
fn a_damaged_method_returns_a_diagnostic_instead_of_a_formatted_prefix() {
    let source = "m ^ self at:";
    assert_eq!(
        super::format(source, 80).unwrap_err(),
        super::parse(source).unwrap_err()
    );
}

#[test]
fn nested_send_parts_indent_below_the_owning_keyword() {
    let source = "m ^ a b: x c: (self do:hello with:there) d:foo";
    assert_eq!(
        super::format(source, 22).unwrap(),
        "m ^ a\n    b: x\n    c: (self\n        do: hello\n        with: there)\n    d: foo"
    );
}
