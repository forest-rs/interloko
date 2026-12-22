//! Lay out Turtle lists without expanding shorthand or changing RDF terms.

use arbeto::Selectors;
use arbeto::format::{
    FormatEdits,
    layout::{Doc, Docs},
    whitespace,
};
use arbeto::{Grammar, Parse, Parser, Span, SyntaxKind, SyntaxNode};

/// One view of an immutable file revision. The tree owns the syntax.
/// Cursors here borrow the enabled statements in source order.
pub(super) struct StatementIndex<'a, 's> {
    source: &'s str,
    crlf: bool,
    statements: Vec<SyntaxNode<'a, 'static, 's>>,
}

impl<'a, 's> StatementIndex<'a, 's> {
    pub(super) fn new(tree: &'a Parse<'static, 's>) -> Self {
        let root = tree.root_at(0).expect("a file fits at offset zero");
        let source = root.text();
        let mut statements = Vec::new();
        let mut enabled = true;
        // Leading comments belong to the region. Between statements they
        // belong to the document. Ignore markers inside terms and lists.
        let leading = root.children().take_while(|n| !n.is_rule("document"));
        let items = root
            .named_children()
            .next()
            .into_iter()
            .flat_map(|n| n.children());
        for item in leading.chain(items) {
            if item.element().alternative_name == Some("comment") {
                match item.text().trim_end() {
                    "# fmt: off" => enabled = false,
                    "# fmt: on" => enabled = true,
                    _ => {}
                }
            }
            if enabled && item.is_rule("triple-statement") {
                statements.push(item);
            }
        }
        Self {
            source,
            crlf: source.contains("\r\n"),
            statements,
        }
    }

    fn selected(&self, selection: Span) -> Result<&[SyntaxNode<'a, 'static, 's>], String> {
        if self.source.get(selection.start..selection.end).is_none() {
            return Err("expected a UTF-8 byte range within the document".into());
        }
        let start = self
            .statements
            .partition_point(|n| n.span().end <= selection.start);
        let rest = &self.statements[start..];
        // A caret includes a statement starting exactly at the caret.
        let count = rest.partition_point(|n| {
            let start = n.span().start;
            start < selection.end || (selection.is_empty() && start == selection.start)
        });
        Ok(&rest[..count])
    }

    pub(super) fn edits(
        &self,
        parser: &mut Parser<'_, 'static>,
        rules: &Selectors<'_>,
        width: usize,
        range: Option<Span>,
    ) -> Result<FormatEdits<'s>, String> {
        let nodes = match range {
            Some(range) => self.selected(range)?,
            None => &self.statements,
        };
        let mut edits = FormatEdits::new(self.source);
        for &item in nodes {
            match edits.format_node(parser, item, width, |root| document(rules, root, self.crlf)) {
                Ok(()) | Err(arbeto::format::Error::LayoutLimit { .. }) => {}
                Err(error) => return Err(error.to_string()),
            }
        }
        Ok(edits)
    }
}

pub(super) fn rules(grammar: &Grammar<'_>) -> Result<Selectors<'static>, String> {
    Selectors::compile(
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
    .map_err(|error| error.to_string())
}

pub(super) fn document<'s>(
    rules: &Selectors<'_>,
    root: SyntaxNode<'_, '_, 's>,
    crlf: bool,
) -> (Docs<'s>, Doc) {
    let mut docs = Docs::default();
    let space = docs.text(" ");
    let tight = docs.text("");
    let mut line = docs.line();
    if crlf {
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
    rules: &'a Selectors<'a>,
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

#[cfg(test)]
fn format(source: &str, width: usize) -> Result<String, String> {
    Ok(super::format_edits(source, width, None)?.apply())
}

#[test]
fn nested_groups_wrap_together() {
    let input = "<s><p><a>,<b>,<c>;<q>[<r>1,2,3;<t>4].";
    assert_eq!(
        format(input, 22).unwrap(),
        "<s> <p> <a>,\n    <b>,\n    <c> ;\n    <q> [\n        <r> 1, 2, 3 ;\n        <t> 4\n    ] ."
    );
    assert_eq!(
        format(input, 80).unwrap(),
        "<s> <p> <a>, <b>, <c> ; <q> [ <r> 1, 2, 3 ; <t> 4 ] ."
    );
}

#[test]
fn line_comments_preserve_their_neighbors_and_line_endings() {
    let input = "# header\r\n<s><p><one>, # keep π\r\n    <two>;<q>(<three> <four>). # end";
    let output = format(input, 16).unwrap();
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
    let output = format(input, 25).unwrap();
    assert_ne!(output, input);
    assert_eq!(super::parse(input).unwrap(), super::parse(&output).unwrap());
    assert!(format("<a><b>,.", 80).is_err());
}

#[test]
fn comments_between_list_items_survive_wrapping() {
    let grammar = super::grammar();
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
            let result =
                format(&input, width).unwrap_or_else(|e| panic!("{input} at {width}: {e}"));
            let after = parser.parse("document", &result, 0).unwrap();
            assert!(arbeto::format::same_syntax(&parsed, &after));
            assert!(result.contains(" # π\n  "));
        }
    }
}

#[test]
fn a_caret_selects_one_statement_in_a_damaged_file() {
    let input = "# π\n<s><p>'x.y', .\n<s><p>1,2.\n<s><p>1,2.";
    let caret = input.find("1,2").unwrap();
    let edits = super::format_edits(input, 80, Some(Span::new(caret, caret))).unwrap();
    let output = edits.apply();
    assert_eq!(output, "# π\n<s><p>'x.y', .\n<s> <p> 1, 2 .\n<s><p>1,2.");
    assert!(arbeto::format::same_syntax(
        &super::recover(input),
        &super::recover(&output)
    ));
    assert!(format(input, 80).is_err());
    assert!(super::format_edits(input, 80, Some(Span::new(3, 3))).is_err());
    assert_eq!(
        super::format_edits(input, 80, Some(Span::new(6, 6)))
            .unwrap()
            .edits()
            .len(),
        0
    );
}

#[test]
fn suppression_is_top_level_and_independent_of_selection() {
    let input = "# fmt: off\n<s><p>1.\n# fmt: on\n<s><p>2.\n<s><p>3.";
    let start = input.find("<s>").unwrap();
    let end = input.rfind("<s>").unwrap();
    let edits = super::format_edits(input, 80, Some(Span::new(start, end))).unwrap();
    assert_eq!(
        edits.apply(),
        "# fmt: off\n<s><p>1.\n# fmt: on\n<s> <p> 2 .\n<s><p>3."
    );
    assert!(
        edits
            .edits()
            .all(|(span, _)| span.start > start && span.end < end)
    );
    let input = "<a><b>1, # fmt: off\n  2.\n<s><p>3.";
    assert!(format(input, 80).unwrap().ends_with("<s> <p> 3 ."));
}

#[test]
fn one_statement_exhausting_its_budget_cannot_starve_the_next() {
    let long = format!(
        "<a><b>\"{}\".",
        "x".repeat(arbeto::format::layout::DEFAULT_BUDGET)
    );
    let source = format!("{long}\r\n<s><p><one>,<two>.");
    let out = format(&source, 14).unwrap();
    assert_eq!(out, format!("{long}\r\n<s> <p> <one>,\r\n    <two> ."));
}

#[test]
fn every_selection_matches_a_linear_scan_of_the_same_revision() {
    let source = "<x><p>1.<s><q>2.\n# fmt: off\n<a><b>3.\n# fmt: on\n<z><p>, . <x><p>1.";
    let grammar = super::grammar();
    let tree = super::recover(source);
    let index = StatementIndex::new(&tree);
    let expected = ["<x><p>1.", "<s><q>2.", "<x><p>1."];
    assert!(index.statements.iter().map(|n| n.text()).eq(expected));
    let mut parser = grammar.parser();
    let rules = rules(&grammar).unwrap();
    for start in 0..=source.len() {
        for end in start..=source.len() {
            let selection = Span::new(start, end);
            let selected = index.selected(selection).unwrap();
            let slow = index.statements.iter().filter(|n| {
                let span = n.span();
                span.contains_offset(start) || (start < span.start && span.start < end)
            });
            assert!(selected.iter().map(|n| n.span()).eq(slow.map(|n| n.span())));
        }
    }
    // Compare against the standalone parse of each original statement.
    for statement in &index.statements {
        let span = statement.span();
        let mut expected = FormatEdits::new(source);
        let parsed = parser
            .parse("triple-statement", statement.text(), span.start)
            .unwrap();
        expected
            .format(&mut parser, "triple-statement", &parsed, 40, |root| {
                document(&rules, root, false)
            })
            .unwrap();
        let actual = index.edits(&mut parser, &rules, 40, Some(span)).unwrap();
        assert!(actual.edits().eq(expected.edits()));
    }
}
