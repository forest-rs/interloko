//! Collect object references into the same vector via events and direct reduction.

mod fixture;
mod measure;

use arbeto::{CollectInto, Grammar, SyntaxEvent, parse_grammar_source};
use std::hint::black_box;

fn compare(grammar: &Grammar<'static>, root: &'static str, inputs: &[(&str, &str)]) -> usize {
    let collect = |direct: bool| {
        let mut parser = grammar.parser();
        let mut refs = Vec::new();
        let mut offset = 0;
        for &(_, body) in inputs {
            if direct {
                let mut objects =
                    CollectInto::new(&mut refs, |m| (m.rule == "object").then_some(m.span));
                parser.reduce(root, body, offset, &mut objects).unwrap();
            } else {
                parser
                    .visit_lossless(root, body, offset, |event| {
                        if let SyntaxEvent::Token(token) = event
                            && token.kind.name() == Some("object")
                        {
                            refs.push(token.span);
                        }
                    })
                    .unwrap();
            }
            offset += body.len();
        }
        refs
    };
    let expected = collect(false);
    assert_eq!(expected, collect(true));
    println!("{root}: {} object references", expected.len());
    for (label, direct) in [("events", false), ("reduce", true)] {
        measure::measure_batch(&format!("{root} {label}"), || {
            black_box(collect(direct));
        });
    }
    expected.len()
}

fn main() {
    let file = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
    let mut grammar = fixture::grammar();
    compare(&grammar, "verb", &fixture::verbs(&file));

    // One large record stresses storage within a region. Use the same
    // object rule without parsing every item as a general expression.
    grammar
        .push_layer(parse_grammar_source(
            r"
        grammar references extends lambdamoo
        rule objects = `{` object (`,` object)* `}`
        end
    ",
        ))
        .unwrap();
    let list = format!("{{{}#2}}", "#2,".repeat(99_999));
    assert_eq!(compare(&grammar, "objects", &[("list", &list)]), 100_000);
}
