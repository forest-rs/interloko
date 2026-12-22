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
) -> Result<arbeto_example_tools::FormatEdits<'_>, String> {
    if let Some(span) = range
        && source.get(span.start..span.end).is_none()
    {
        return Err("expected a UTF-8 byte range within the document".into());
    }
    let grammar = grammar();
    let rules = format::rules(&grammar)?;
    let mut parser = grammar.parser();
    let tree = if range.is_some() {
        recover(source)
    } else {
        super::recognize(&grammar, "document", source)?
    };
    let mut edits = arbeto_example_tools::FormatEdits::new(source);
    let crlf = source.contains("\r\n");
    let mut enabled = true;
    // Leading comments belong to the region. Between statements they
    // belong to the document. Ignore markers inside terms and lists.
    let leading = tree
        .root()
        .children()
        .take_while(|n| !n.is_rule("document"));
    let items = tree.matched().into_iter().flat_map(|n| n.children());
    for item in leading.chain(items) {
        if item.element().alternative_name == Some("comment") {
            match item.text().trim_end() {
                "# fmt: off" => enabled = false,
                "# fmt: on" => enabled = true,
                _ => {}
            }
        }
        if !enabled || !item.is_rule("triple-statement") {
            continue;
        }
        let span = item.span();
        if let Some(selection) = range {
            let selected = if selection.is_empty() {
                span.contains_offset(selection.start)
            } else {
                selection.start < span.end && span.start < selection.end
            };
            if !selected {
                continue;
            }
        }
        // Recovery locates intact siblings. Only the strict production can
        // authorize an edit, and its budget applies to this statement alone.
        let parsed = parser
            .parse("triple-statement", item.text(), span.start)
            .map_err(|error| super::diagnostic(source, &error, None))?;
        edits.format(&mut parser, "triple-statement", &parsed, width, |root| {
            format::document(&rules, root, crlf)
        })?;
    }
    Ok(edits)
}

fn highlight_rules(
    grammar: &arbeto::Grammar<'_>,
) -> Result<arbeto_example_tools::Rules<'static>, String> {
    arbeto_example_tools::Rules::highlights(
        grammar,
        &[
            ("turtle", include_str!("../turtle/highlight.arbeto")),
            (
                "sparql-directives",
                include_str!("../sparql/highlight.arbeto"),
            ),
        ],
    )
}

/// Show RDF terms and directives before expanding the graph.
pub fn highlight(source: &str) -> Result<String, String> {
    let grammar = grammar();
    if let Ok(scopes) =
        arbeto_example_tools::highlight(&grammar, "document", source, &highlight_rules(&grammar)?)
    {
        return Ok(scopes);
    }
    let grammar = editing_grammar();
    let rules = highlight_rules(&grammar)?;
    let tree = grammar.parser().parse_recovering("document", source, 0);
    Ok(arbeto_example_tools::highlight_tree(tree.root(), &rules))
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
