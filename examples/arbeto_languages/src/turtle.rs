//! Expand top-level comma and semicolon shorthand while preserving RDF terms.

use std::collections::BTreeSet;
use std::fmt::Write;

pub const SAMPLE: &str = include_str!("../garden.ttl");

fn grammar() -> arbeto::CompiledGrammar<'static> {
    super::compile(
        include_str!("../turtle.grammar"),
        &[include_str!("../sparql.grammar")],
    )
}

pub fn parse(source: &str) -> Result<String, String> {
    let grammar = grammar();
    let tree = super::recognize(&grammar, "document", source)?;
    let mut out = String::new();
    let mut prefixes = BTreeSet::new();
    for node in tree.walk() {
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
                    prefixes.insert(prefix.text);
                }
                writeln!(out, "{}", node.text).unwrap();
            }
            "use" => {
                let prefix = node
                    .captures(action, "prefix")
                    .and_then(|mut c| c.next())
                    .ok_or("missing prefix")?;
                if !prefixes.contains(prefix.text) {
                    return Err(format!(
                        "undeclared prefix {} at byte {}",
                        prefix.text, prefix.span.start
                    ));
                }
            }
            "iri-escape" | "string-scalar" => {
                // The grammar checks the backslash, escape kind and digit count.
                let scalar = u32::from_str_radix(&node.text[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
                    .ok_or_else(|| format!("invalid Unicode escape {}", node.text))?;
                if action.name == "iri-escape" && (scalar <= ' ' || r#"<>"{}|^\`"#.contains(scalar))
                {
                    return Err(format!("forbidden IRI character {}", node.text));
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
                if subject.text.starts_with(['[', '(']) {
                    writeln!(out, "{} .", node.text).unwrap();
                    continue;
                }
                let properties = node
                    .captures(action, "properties")
                    .and_then(|mut c| c.next())
                    .ok_or("missing properties")?;
                for pair in &properties.children {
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
                        writeln!(out, "{} {} {} .", subject.text, predicate.text, object.text)
                            .unwrap();
                    }
                }
            }
            name => return Err(format!("unknown statement action {name}")),
        }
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
    use arbeto::{AlternativeChangeKind, parse_grammar_source_full};

    let mut grammar = grammar();
    let sparql = "PREFIX ex: <urn:example:>";
    let turtle = "@prefix ex: <urn:example:> .";
    assert!(super::recognize(&grammar, "document", sparql).is_ok());

    grammar
        .push_layer(parse_grammar_source_full(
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
    assert_eq!(tree.children[0].action(&grammar).unwrap().name, "sparql");
}
