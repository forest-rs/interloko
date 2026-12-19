//! Expand top-level comma and semicolon shorthand while preserving RDF terms.

use std::fmt::Write;

pub const SAMPLE: &str = include_str!("../garden.ttl");

pub fn parse(source: &str) -> Result<String, String> {
    let grammar = super::compile(
        include_str!("../turtle.grammar"),
        &[include_str!("../sparql.grammar")],
    );
    let tree = super::recognize(&grammar, "document", source)?;
    let mut out = String::new();
    for node in &tree.children {
        let Some(action) = node.action(&grammar) else {
            continue;
        };
        match action.name {
            "directive" | "sparql" => writeln!(out, "{}", node.text).unwrap(),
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
    let anonymous = "[] :p 1, 2; :q 3 .\n";
    assert_eq!(parse(anonymous).unwrap(), anonymous);
    assert_eq!(
        parse(":s :p 1,2; a :Thing.").unwrap(),
        ":s :p 1 .\n:s :p 2 .\n:s a :Thing .\n"
    );
    for source in [
        "_:id :p -1.25e+2 .",
        "[] :p 'abc'^^:T .",
        "[ :p (true false) ] .",
        ":s :p '''two\nlines''' .",
    ] {
        assert!(parse(source).is_ok(), "{source}");
    }
    for source in [
        ":s :p :o",
        ":s :p 2, .",
        ":s :p [ :q :o .",
        ":s :p 'unfinished .",
    ] {
        assert!(parse(source).is_err(), "{source}");
    }
}
