//! Lay out Turtle lists without expanding shorthand or changing RDF terms.

use arbeto::{Grammar, Span, SyntaxKind, SyntaxNode};
use arbeto_example_tools::{
    Rules,
    layout::{Doc, Docs},
    whitespace,
};

pub(super) fn rules(grammar: &Grammar<'_>) -> Result<Rules<'static>, String> {
    Rules::compile(
        grammar,
        "format",
        &[("turtle", include_str!("../../turtle/format.arbeto"))],
        |role| {
            matches!(
                role,
                "statement"
                    | "triple"
                    | "predicates"
                    | "objects"
                    | "brackets"
                    | "collection"
                    | "verbatim"
            )
        },
    )
}

pub(super) fn document<'s>(rules: &Rules<'_>, root: SyntaxNode<'_, '_, 's>) -> (Docs<'s>, Doc) {
    let mut docs = Docs::default();
    let space = docs.text(" ");
    let tight = docs.text("");
    let mut line = docs.line();
    if root.text().contains("\r\n") {
        let cr = docs.text("\r");
        line = docs.concat([cr, line]);
    }
    let mut builder = Builder {
        docs,
        rules,
        space,
        tight,
        line,
        parts: Vec::new(),
    };
    let (_, body) = builder.build(root, 0, false);
    (builder.docs, body)
}

struct Builder<'a, 's> {
    docs: Docs<'s>,
    rules: &'a Rules<'a>,
    space: Doc,
    tight: Doc,
    line: Doc,
    parts: Vec<(Doc, Doc)>,
}

impl<'s> Builder<'_, 's> {
    // The inline spelling contains no optional breaks, even in nested lists.
    // A broken group lets each of its children choose independently.
    fn build(
        &mut self,
        node: SyntaxNode<'_, '_, 's>,
        depth: usize,
        in_brackets: bool,
    ) -> (Doc, Doc) {
        let role = self.rules.get(node.element());
        if node.subtree_len() == 1 || role == Some("verbatim") || depth >= 96 {
            let doc = self.docs.text(node.text());
            return (doc, doc);
        }
        let from = self.parts.len();
        let mut has_break = false;
        let mut end = node.span().start;
        let mut previous = None;
        for child in node.children().filter(|&c| !whitespace(c)) {
            let gap = node.text_at(Span::new(end, child.span().start)).unwrap();
            let next = child.element().kind;
            let (flat, broken) = self.gap(role, previous, next, gap);
            has_break |= flat != broken;
            let (short, flexible) = self.build(child, depth + 1, role == Some("brackets"));
            let inline = self.join(flat, short);
            let block = if flat == broken && short == flexible {
                inline
            } else {
                let chunk = self.join(broken, flexible);
                let continuation = flat != broken || (role.is_some() && gap.contains('\n'));
                // Predicates inside brackets already share an indentation.
                if continuation
                    && !in_brackets
                    && !matches!(next, SyntaxKind::Literal { value: "]" | ")" })
                {
                    self.docs.nest(4, chunk)
                } else {
                    chunk
                }
            };
            self.parts.push((inline, block));
            previous = Some(next);
            end = child.span().end;
        }
        if end < node.span().end {
            let tail = self
                .docs
                .text(node.text_at(Span::new(end, node.span().end)).unwrap());
            self.parts.push((tail, tail));
        }
        let parts = &self.parts[from..];
        let flat = self.docs.concat(parts.iter().map(|p| p.0));
        let result = if parts.iter().all(|p| p.0 == p.1) {
            flat
        } else {
            let broken = self.docs.concat(parts.iter().map(|p| p.1));
            if has_break {
                self.docs.choice(flat, broken)
            } else {
                broken
            }
        };
        self.parts.truncate(from);
        (flat, result)
    }

    fn join(&mut self, gap: Doc, body: Doc) -> Doc {
        if gap == self.tight {
            body
        } else {
            self.docs.concat([gap, body])
        }
    }

    fn gap(
        &mut self,
        role: Option<&str>,
        previous: Option<SyntaxKind<'_>>,
        next: SyntaxKind<'_>,
        gap: &'s str,
    ) -> (Doc, Doc) {
        use SyntaxKind::{Literal, Trivia};
        // A '#' consumes the rest of its line. Keep both adjacent gaps,
        // including the newline that makes the following term visible.
        if role.is_none()
            || previous.is_none()
            || matches!(previous, Some(Trivia { .. }))
            || matches!(next, Trivia { .. })
            || gap.contains(['\r', '\n', '\t'])
        {
            let keep = if gap.is_empty() {
                self.tight
            } else {
                self.docs.text(gap)
            };
            return (keep, keep);
        }
        let space = self.space;
        let tight = self.tight;
        match (role, previous, next) {
            (Some("objects"), _, Literal { value: "," }) => (tight, tight),
            (Some("objects"), Some(Literal { value: "," }), _)
            | (Some("predicates"), Some(Literal { value: ";" }), _)
            | (Some("brackets"), _, _) => (space, self.line),
            (Some("collection"), Some(Literal { value: "(" }), Literal { value: ")" }) => {
                (tight, tight)
            }
            (Some("collection"), Some(Literal { value: "(" }), _)
            | (Some("collection"), _, Literal { value: ")" }) => (tight, self.line),
            (Some("collection"), _, _) => (space, self.line),
            _ => (space, space),
        }
    }
}

#[test]
fn nested_groups_wrap_together() {
    let input = "<s><p><a>,<b>,<c>;<q>[<r>1,2,3;<t>4].";
    assert_eq!(
        super::format(input, 22).unwrap(),
        "<s> <p> <a>,\n    <b>,\n    <c> ;\n    <q> [\n        <r> 1, 2, 3 ;\n        <t> 4\n    ] ."
    );
    assert_eq!(
        super::format(input, 80).unwrap(),
        "<s> <p> <a>, <b>, <c> ; <q> [ <r> 1, 2, 3 ; <t> 4 ] ."
    );
}

#[test]
fn line_comments_preserve_their_neighbors_and_line_endings() {
    let input = "# header\r\n<s><p><one>, # keep π\r\n    <two>;<q>(<three> <four>). # end";
    let output = super::format(input, 16).unwrap();
    assert!(output.contains("<one>, # keep π\r\n    <two>"));
    assert!(output.contains("(\r\n"));
    assert!(!output.replace("\r\n", "").contains('\n'));
    assert!(output.starts_with("# header\r\n"));
    assert!(output.ends_with(" . # end"));
}

#[test]
fn preserve_rdf_terms_and_expanded_triples() {
    let input = r#"PREFIX ex: <https://example.org/>
ex:s ex:p "a,b;#"@eo,"""one
two"""^^ex:t;ex:q 3.14,<a#b>."#;
    let output = super::format(input, 25).unwrap();
    assert_ne!(output, input);
    assert_eq!(super::parse(input).unwrap(), super::parse(&output).unwrap());
    assert!(super::format("<a><b>,.", 80).is_err());
}

#[test]
fn comments_between_list_items_survive_wrapping() {
    let grammar = super::grammar();
    let rules = rules(&grammar).unwrap();
    let mut parser = grammar.parser();
    let tokens = [
        "<s>", "<p>", "[", "<q>", "(", "1", "2", ")", ",", "3", ";", "<r>", "4", "]", ".",
    ];
    for split in 1..tokens.len() {
        let input = format!(
            "{} # π\n  {}",
            tokens[..split].join(" "),
            tokens[split..].join(" ")
        );
        let parsed = parser.parse("document", &input, 0).unwrap();
        for width in [12, 20, 40, 80] {
            let result = arbeto_example_tools::format_checked(
                &mut parser,
                "document",
                &parsed,
                width,
                |root| document(&rules, root),
            )
            .unwrap_or_else(|e| panic!("{input} at {width}: {e}"));
            assert!(result.contains(" # π\n  "));
        }
    }
}
