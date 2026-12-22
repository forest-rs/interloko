//! Collect object references into the same vector via events and direct reduction.

mod fixture;
mod measure;

mod verb {
    include!(concat!(env!("OUT_DIR"), "/verb.rs"));
}

use arbeto::{CollectInto, Grammar, Span, SyntaxEvent, parse_grammar_source};
use std::hint::black_box;

fn compare(grammar: &Grammar<'static>, root: &'static str, inputs: &[(&str, &str)]) -> Vec<Span> {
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
                    .visit(root, body, offset, |event| {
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
    expected
}

fn generated(inputs: &[(&str, &str)]) -> Vec<Span> {
    let mut parser = verb::Parser::default();
    let mut refs = Vec::new();
    let mut offset = 0;
    for &(_, body) in inputs {
        let mut objects = CollectInto::new(&mut refs, |m| (m.rule == "object").then_some(m.span));
        parser.reduce(body, offset, &mut objects).unwrap();
        offset += body.len();
    }
    refs
}

fn main() {
    let file = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
    let mut grammar = fixture::grammar();
    let inputs = fixture::verbs(&file);
    let expected = compare(&grammar, "verb", &inputs);
    assert_eq!(expected, generated(&inputs));
    measure::measure_batch("verb generated", || {
        black_box(generated(&inputs));
    });

    // Recognition isolates the cost of the grammar from the reducer.
    measure::measure_batch("verb recognize (interpreter)", || {
        let mut parser = grammar.parser();
        for &(_, body) in &inputs {
            parser.reduce("verb", black_box(body), 0, &mut ()).unwrap();
        }
    });
    measure::measure_batch("verb recognize (generated)", || {
        let mut parser = verb::Parser::default();
        for &(_, body) in &inputs {
            parser.reduce(black_box(body), 0, &mut ()).unwrap();
        }
    });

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
    assert_eq!(
        compare(&grammar, "objects", &[("list", &list)]).len(),
        100_000
    );
}
