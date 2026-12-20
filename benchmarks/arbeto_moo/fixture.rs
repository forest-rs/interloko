//! Shared inputs for timing, CPU sampling and heap profiling.

use arbeto::{CompiledGrammar, parse_grammar_source_full};

pub fn grammar() -> CompiledGrammar<'static> {
    CompiledGrammar::compose(
        parse_grammar_source_full(include_str!("../../examples/arbeto_moo/numbers.arbeto")),
        [parse_grammar_source_full(include_str!(
            "../../examples/arbeto_moo/verb.arbeto"
        ))],
    )
    .unwrap()
}

pub fn verbs(file: &str) -> Vec<(&str, &str)> {
    let mut inputs = Vec::new();
    // Only the pinned LambdaCore-17May04 snapshot. Exclude all record framing.
    let mut rest = &file[1_224_411..];
    assert!(rest.starts_with("#0:0\n"));
    for _ in 0..1727 {
        let (address, body) = rest.split_once('\n').unwrap();
        let end = if body.starts_with(".\n") {
            0
        } else {
            body.find("\n.\n").unwrap() + 1
        };
        let source = &body[..end];
        rest = &body[end + 2..];
        inputs.push((address, source));
    }
    assert!(rest.starts_with("0 clocks\n"));
    inputs
}
