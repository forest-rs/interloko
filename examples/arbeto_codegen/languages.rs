//! Use the same strict grammars as the language examples.
use arbeto::{Grammar, parse_grammar_source};

pub fn smalltalk() -> Grammar<'static> {
    Grammar::compile(include_str!("../arbeto_languages/smalltalk.arbeto")).unwrap()
}

pub fn moo() -> Grammar<'static> {
    Grammar::compose(
        parse_grammar_source(include_str!("../arbeto_moo/numbers.arbeto")),
        [parse_grammar_source(include_str!(
            "../arbeto_moo/verb.arbeto"
        ))],
    )
    .unwrap()
}
