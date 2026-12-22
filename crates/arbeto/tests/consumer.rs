//! Exercise the packaged API as a consumer with no workspace dependencies.

use arbeto::{AppendSession, Grammar, Selectors, Span, highlight};

#[test]
fn highlight_a_resumed_record() -> Result<(), Box<dyn std::error::Error>> {
    let grammar = Grammar::compile(
        "grammar pairs
            rule file = pair*
            rule pair = key:word `,` word `;`
            rule word token = [a-z]+
         end",
    )?;
    let rules = Selectors::highlights(&grammar, &[("pairs", "pair:key @property")])?;
    let mut session = AppendSession::new(grammar.parser(), "file", "pair").unwrap();
    assert_eq!(session.append("a,b;c,").pending, Some(Span::new(4, 6)));
    assert_eq!(session.append("d;").reused_subtrees, 1);
    let file = session.finish();
    assert!(file.errors.is_empty());
    let mut keys = Vec::new();
    highlight::visit_tree(file.root(), &rules, |element, scope| {
        keys.push((element.text, scope));
    });
    assert_eq!(keys, [("a", "property"), ("c", "property")]);
    Ok(())
}

#[cfg(feature = "format")]
#[test]
fn format_a_pair() -> Result<(), Box<dyn std::error::Error>> {
    use arbeto::format::{self, layout::Docs};

    let grammar = Grammar::compile(
        "rule pair = word `,` word
         rule word token = [a-z]+",
    )?;
    let mut parser = grammar.parser();
    let result = parser.parse("pair", "hello,world", 0)?;
    let out = format::render(&mut parser, "pair", &result, 80, |root| {
        let mut docs = Docs::default();
        let mut parts = Vec::new();
        for node in root.walk().filter(|n| n.is_rule("word")) {
            if !parts.is_empty() {
                parts.push(docs.text(", "));
            }
            parts.push(docs.text(node.text()));
        }
        let pair = docs.concat(parts);
        (docs, pair)
    })?;
    assert_eq!(out, "hello, world");
    Ok(())
}
