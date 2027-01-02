//! Expand top-level comma and semicolon shorthand while preserving RDF terms.

mod format;

use arbeto::{Parse, Span};
use std::collections::BTreeSet;
use std::fmt::Write;

pub const SAMPLE: &str = include_str!("../garden.ttl");

fn grammar() -> arbeto::Grammar<'static> {
    super::compile(
        include_str!("../turtle.arbeto"),
        &[include_str!("../sparql.arbeto")],
    )
}

/// Format complete statements intersecting a byte selection, or a strict
/// document when no range is given. The selection may be a single caret.
pub fn format_edits(
    source: &str,
    width: usize,
    range: Option<Span>,
) -> Result<arbeto::format::FormatEdits<'_>, String> {
    let grammar = grammar();
    let tree = if range.is_some() {
        recover(source)
    } else {
        super::recognize(&grammar, "document", source)?
    };
    let index = format::StatementIndex::new(&tree);
    index.edits(
        &mut grammar.parser(),
        &format::rules(&grammar)?,
        width,
        range,
    )
}

fn highlight_rules(grammar: &arbeto::Grammar<'_>) -> Result<arbeto::Selectors<'static>, String> {
    arbeto::Selectors::highlights(
        grammar,
        &[
            ("turtle", include_str!("../turtle/highlight.arbeto")),
            (
                "sparql-directives",
                include_str!("../sparql/highlight.arbeto"),
            ),
        ],
    )
    .map_err(|error| error.to_string())
}

/// Show RDF terms and directives before expanding the graph.
pub fn highlight(source: &str) -> Result<String, String> {
    let grammar = editing_grammar();
    let rules = highlight_rules(&grammar)?;
    let tree = grammar.parser().parse_recovering("document", source, 0);
    let root = tree.root();
    let mut out = String::new();
    arbeto::highlight::visit_layers(
        root,
        root.span(),
        &rules,
        |role| role == "string",
        |span, role| {
            writeln!(
                out,
                "{}..{} {role} {:?}",
                span.start,
                span.end,
                &source[span.start..span.end]
            )
            .unwrap();
        },
    );
    Ok(out)
}

#[test]
fn escape_highlighting_resumes_the_string() {
    let output = highlight(r#"<s><p>"a\nb"."#).unwrap();
    assert!(output.contains("8..10 string.escape"), "{output}");
    assert!(output.contains("10..12 string "), "{output}");
}

// Preserve the relationship between expanded triples and their shared
// source statement. A term points to its complete original spelling.
struct Document<'s> {
    syntax: Parse<'static, 's>,
    items: Vec<Item>,
}

enum Item {
    Directive(Span),
    Anonymous(Span),
    Triple {
        statement: Span,
        subject: Span,
        predicate: Span,
        object: Span,
    },
}

fn document(source: &str) -> Result<Document<'_>, String> {
    let grammar = grammar();
    let tree = super::recognize(&grammar, "document", source)?;
    let mut items = Vec::new();
    let mut prefixes = BTreeSet::new();
    for node in tree.root().walk() {
        let Some(action) = node.action(&grammar) else {
            continue;
        };
        match action.name {
            "directive" | "sparql" => {
                // A BASE directive has no prefix to declare.
                for prefix in node
                    .captures(action, "prefix")
                    .ok_or("expected prefix capture")?
                {
                    prefixes.insert(prefix.text());
                }
                items.push(Item::Directive(node.span()));
            }
            "use" => {
                let prefix = node
                    .captures(action, "prefix")
                    .and_then(|mut c| c.next())
                    .ok_or("missing prefix")?;
                if !prefixes.contains(prefix.text()) {
                    return Err(format!(
                        "undeclared prefix {} at byte {}",
                        prefix.text(),
                        prefix.span().start
                    ));
                }
            }
            "iri-escape" | "string-scalar" => {
                // The grammar checks the backslash, escape kind and digit count.
                let scalar = u32::from_str_radix(&node.text()[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
                    .ok_or_else(|| {
                        format!(
                            "invalid Unicode escape {} at byte {}",
                            node.text(),
                            node.span().start
                        )
                    })?;
                if action.name == "iri-escape" && (scalar <= ' ' || r#"<>"{}|^\`"#.contains(scalar))
                {
                    return Err(format!(
                        "forbidden IRI character {} at byte {}",
                        node.text(),
                        node.span().start
                    ));
                }
            }
            "link" => {} // Expanded by the enclosing statement.
            "statement" => {
                let subject = node
                    .captures(action, "subject")
                    .and_then(|mut c| c.next())
                    .ok_or("missing subject")?;
                // Repeating an anonymous subject would allocate a different
                // blank node for each property. Keep its source intact.
                if subject.text().starts_with(['[', '(']) {
                    items.push(Item::Anonymous(node.span()));
                    continue;
                }
                let properties = node
                    .captures(action, "properties")
                    .and_then(|mut c| c.next())
                    .ok_or("missing properties")?;
                for pair in properties.named_children() {
                    let Some(link) = pair.action(&grammar) else {
                        continue;
                    };
                    let predicate = pair
                        .captures(link, "predicate")
                        .and_then(|mut c| c.next())
                        .ok_or("missing predicate")?;
                    for object in pair
                        .captures(link, "objects")
                        .ok_or("expected object captures")?
                    {
                        items.push(Item::Triple {
                            statement: node.span(),
                            subject: subject.span(),
                            predicate: predicate.span(),
                            object: object.span(),
                        });
                    }
                }
            }
            name => return Err(format!("unknown statement action {name}")),
        }
    }
    Ok(Document {
        syntax: tree,
        items,
    })
}

pub fn round_trip(source: &str) -> Result<String, String> {
    Ok(document(source)?
        .syntax
        .root()
        .leaves()
        .map(|n| n.text())
        .collect())
}

pub fn parse(source: &str) -> Result<String, String> {
    let doc = document(source)?;
    let mut out = String::new();
    let text = |span| doc.syntax.root().text_at(span).expect("term in document");
    for item in doc.items {
        match item {
            Item::Directive(span) => writeln!(out, "{}", text(span)),
            Item::Anonymous(span) => writeln!(out, "{} .", text(span)),
            Item::Triple {
                statement,
                subject,
                predicate,
                object,
            } => {
                debug_assert!(
                    [subject, predicate, object]
                        .into_iter()
                        .all(|s| statement.contains_span(s))
                );
                writeln!(
                    out,
                    "{} {} {} .",
                    text(subject),
                    text(predicate),
                    text(object)
                )
            }
        }
        .unwrap();
    }
    Ok(out)
}

#[test]
fn recognizes_rdf_terms_and_expands_shorthand() {
    let garden = parse(SAMPLE).unwrap();
    assert!(garden.contains("ex:garden schema:name \"Ĝardeno\"@eo ."));
    assert!(garden.contains("ex:garden ex:keepers (ex:ana ex:ben) ."));
    let declared = |text: &str| {
        let directive = "@prefix : <https://example.org/> .\n";
        parse(&format!("{directive}{text}")).map(|s| s.strip_prefix(directive).unwrap().to_owned())
    };
    let anonymous = "[] :p 1, 2; :q 3 .\n";
    assert_eq!(declared(anonymous).unwrap(), anonymous);
    assert_eq!(
        declared(":s :p 1,2; a :Thing.").unwrap(),
        ":s :p 1 .\n:s :p 2 .\n:s a :Thing .\n"
    );
    for source in [
        "_:id :p -1.25e+2 .",
        "[] :p 'abc'^^:T .",
        "[ :p (true false) ] .",
        ":s :p '''two\nlines''' .",
    ] {
        assert!(declared(source).is_ok(), "{source}");
    }
    for source in [
        ":s :p :o",
        ":s :p 2, .",
        ":s :p [ :q :o .",
        ":s :p 'unfinished .",
    ] {
        assert!(declared(source).is_err(), "{source}");
    }
}

#[test]
fn prefixes_are_checked_in_document_order_including_nested_objects() {
    assert!(parse("bAsE <urn:base:>\npReFiX ex: <urn:ex:>\nex:a ex:p ex:b .").is_ok());
    let text = "PREFIX ĝ: <urn:example:>\nĝ:a..b ĝ:p [ ĝ:k ĝ:𐀀 ] .";
    assert!(parse(text).is_ok());
    for text in [
        ":s :p :o . @prefix : <urn:example:> .",
        "BASE <urn:example:> :s :p :o .",
        "PREFIX p: <urn:example:> p:s p:p (p:o q:other) .",
    ] {
        assert!(parse(text).unwrap_err().contains("undeclared prefix"));
    }
}

#[test]
fn unicode_escapes_are_checked_in_context() {
    assert!(parse(r#"<s> <p> "\u0020\U0001F332" ."#).is_ok());
    assert!(parse(r#"<s> <p> "\uD800" ."#).is_err());
    assert!(parse(r"<s> <p> <a\u0020b> .").is_err());
    assert!(parse(r"<s> <p> <a\u003Cb> .").is_err());
}

#[test]
fn restrict_and_restore_directives() {
    use arbeto::{AlternativeChangeKind, parse_grammar_source};

    let mut grammar = grammar();
    let sparql = "PREFIX ex: <urn:example:>";
    let turtle = "@prefix ex: <urn:example:> .";
    assert!(super::recognize(&grammar, "document", sparql).is_ok());

    grammar
        .push_layer(parse_grammar_source(
            "grammar restricted extends sparql-directives\nrule directive -= sparql",
        ))
        .unwrap();
    assert!(super::recognize(&grammar, "document", sparql).is_err());
    assert!(super::recognize(&grammar, "document", turtle).is_ok());
    let history = grammar.explain_alternative("directive", "sparql").unwrap();
    assert!(history.active.is_none());
    assert!(
        history
            .changes
            .iter()
            .map(|change| (change.owner_grammar, change.kind))
            .eq([
                (Some("sparql-directives"), AlternativeChangeKind::Added),
                (Some("restricted"), AlternativeChangeKind::Removed),
            ])
    );

    assert!(grammar.pop_layer());
    let tree = super::recognize(&grammar, "document", sparql).unwrap();
    assert_eq!(
        tree.root()
            .find_rule("directive")
            .unwrap()
            .action(&grammar)
            .unwrap()
            .name,
        "sparql"
    );
}

#[test]
fn expanded_triples_share_source_locations_and_keep_comments() {
    let input = "# source\r\n<s> <p> \"π#1\", # next\r\n  <o2>; <q> <o3>.  ";
    let doc = document(input).unwrap();
    let terms = doc
        .items
        .iter()
        .filter_map(|item| match *item {
            Item::Triple {
                statement,
                subject,
                predicate,
                object,
            } => Some((statement, subject, predicate, object)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(terms.len(), 3);
    let (statement, subject, predicate, object) = terms[0];
    assert_eq!(
        doc.syntax.root().text_at(statement),
        Some("<s> <p> \"π#1\", # next\r\n  <o2>; <q> <o3>")
    );
    assert_eq!(doc.syntax.root().text_at(object), Some("\"π#1\""));
    assert_eq!(terms[1].0, statement);
    assert_eq!(terms[1].1, subject);
    assert_eq!(terms[1].2, predicate);
    assert_eq!(terms[2].1, subject);
    assert_ne!(terms[2].2, predicate);
    assert_eq!(doc.syntax.root().text_at(terms[1].3), Some("<o2>"));
    assert!(
        doc.syntax
            .root()
            .leaves()
            .filter(|n| n.element().alternative_name == Some("comment"))
            .map(|n| n.text())
            .eq(["# source", "# next"])
    );
    assert_eq!(round_trip(input).unwrap(), input);
}

fn editing_grammar() -> arbeto::Grammar<'static> {
    let mut g = grammar();
    g.push_layer(arbeto::parse_grammar_source(include_str!(
        "../turtle-recover.arbeto"
    )))
    .expect("valid editing layer");
    g
}

pub fn recover(source: &str) -> Parse<'static, '_> {
    editing_grammar()
        .parser()
        .parse_recovering("document", source, 0)
}

#[test]
fn damaged_triple_does_not_end_at_a_dot_inside_a_literal() {
    let text = "<s> <p> 'x.y' , . # comment\n <s> <p> <o> .";
    let recovery = recover(text);
    assert_eq!(recovery.errors.len(), 1);
    let tree = recovery.root();
    assert_eq!(
        tree.find_rule("triple-statement").unwrap().text(),
        "<s> <p> <o> ."
    );
    assert_eq!(tree.leaves().map(|n| n.text()).collect::<String>(), text);
}

#[test]
fn editing_and_formatting_keep_highlights_and_diagnostics_in_utf16_coordinates() {
    use arbeto::format::FormatEdits;
    use arbeto::{Document, LineIndex, Position, PositionEncoding::Utf16, highlight};
    use arbeto_codegen_example::turtle::Language;

    let language = Language::new().unwrap();
    let grammar = language.grammar();
    let colors = highlight_rules(grammar).unwrap();
    let layouts = format::rules(grammar).unwrap();
    let mut parser = grammar.parser();
    let pos = |line, column| Position { line, column };

    // The editor knows these statement boundaries. Arbitrary Turtle terms
    // can contain newlines, so splitting an unknown file by line is unsound.
    let first = "<s><p>\"🍂\",2.";
    let next = "<π><q>3.";
    let last = "<x><y>?.";
    for mut doc in [
        language.document(),
        Document::new(grammar.parser(), "triple-statement"),
    ] {
        let mut source = format!("{first}\r\n{next}\r\n{last}");
        let mut lines = LineIndex::new(&source);
        let spans = [0, 1, 2].map(|i| lines.line_span(i).unwrap());
        doc.update(0, &source, &spans).unwrap();
        let error = || pos(2, 6)..pos(2, 7);

        // Translate a client edit, commit its record, then update the host.
        let removed = lines.span(pos(0, 7)..pos(0, 9), Utf16).unwrap();
        let i = doc.region_for_edit(removed).unwrap();
        let mut record = doc.region(i).unwrap().root().text().to_owned();
        record.replace_range(removed.start..removed.end, "木🌲");
        doc.replace_region(doc.revision(), i, &record).unwrap();
        source.replace_range(removed.start..removed.end, "木🌲");
        lines.replace(removed, "木🌲").unwrap();

        let node = doc
            .region(i)
            .unwrap()
            .root()
            .named_children()
            .next()
            .unwrap();
        let mut edits = FormatEdits::new(&source);
        edits
            .format_node(&mut parser, node, 80, |n| {
                format::document(&layouts, n, true)
            })
            .unwrap();
        let formatted = edits.apply();
        let changed = formatted.split_once("\r\n").unwrap().0;
        assert_eq!(changed, "<s> <p> \"木🌲\", 2 .");

        for text in [changed, first] {
            let old = doc.region(i).unwrap().root().span();
            let update = doc.replace_region(doc.revision(), i, text).unwrap();
            assert_eq!(update.parsed, 0..1);
            lines.replace(old, text).unwrap();
            source.replace_range(old.start..old.end, text);
            let fresh = parser
                .parse("triple-statement", next, text.len() + 2)
                .unwrap();
            let reused = doc.region(1).unwrap().root();
            assert_eq!(reused, fresh.root());
            let mut number = None;
            highlight::visit_tree(reused, &colors, |e, scope| {
                if scope == "number" {
                    number = lines.range(e.span, Utf16);
                }
            });
            assert_eq!(number.unwrap(), pos(1, 6)..pos(1, 7));
            let diagnostic = doc.region(2).unwrap().errors().next().unwrap();
            assert_eq!(lines.range(diagnostic.span, Utf16).unwrap(), error());
            assert_eq!(&source[diagnostic.span.start..diagnostic.span.end], "?");
        }
        assert_eq!(doc.region(1).unwrap().root().span(), spans[1]);
        doc.replace_region(doc.revision(), 2, "<x><y>4.").unwrap();
        assert!(doc.regions().all(|r| !r.has_errors()));
    }
}
