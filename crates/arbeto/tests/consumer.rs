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

#[test]
fn underline_an_embedded_error_in_utf16() -> Result<(), Box<dyn std::error::Error>> {
    use arbeto::{LineIndex, Position, PositionEncoding::Utf16};
    let source = "file\r\n🦀 量";
    let start = source.find('量').unwrap();
    let grammar = Grammar::compile("rule number = [0-9]+")?;
    let error = grammar
        .parser()
        .parse("number", &source[start..], start)
        .unwrap_err();
    let index = LineIndex::new(source);
    let range = index.range(error.span, Utf16).unwrap();
    assert_eq!(range.start, Position { line: 1, column: 3 });
    assert_eq!(range.end, Position { line: 1, column: 4 });
    assert_eq!(index.span(range, Utf16), Some(error.span));
    Ok(())
}

#[test]
fn resolve_request_names_before_parsing() -> Result<(), Box<dyn std::error::Error>> {
    use arbeto::{Document, RootError};

    let grammar = Grammar::compile(
        "
        rule pair = twice<word>
        rule twice<x> = x x
        rule word = [a-z]+
    ",
    )?;
    let mut parser = grammar.parser();
    for (name, input) in [("pair", "a b"), ("word", "a")] {
        let request = name.to_owned();
        let root = parser.grammar().root_rule(&request)?;
        drop(request);
        parser.parse(root, input, 0)?;
    }
    assert_eq!(
        grammar.root_rule("missing"),
        Err(RootError::Unknown("missing".into()))
    );
    assert_eq!(
        grammar.root_rule("twice"),
        Err(RootError::RequiresArguments {
            rule: "twice".into(),
            arity: 1,
        })
    );
    for name in ["missing", "twice"] {
        assert!(Document::with_subtrees(grammar.parser(), name, "word").is_none());
        assert!(AppendSession::new(grammar.parser(), name, "word").is_none());
    }
    Ok(())
}
