//! Grammars shared by the build script and interpreter comparisons.
use arbeto::{Grammar, parse_grammar_source};

pub fn smalltalk() -> Grammar<'static> {
    Grammar::compile(include_str!("../arbeto_languages/smalltalk.arbeto")).unwrap()
}

pub fn shapes() -> Grammar<'static> {
    Grammar::compile(
        "
        rule root inline = value:item
        rule item inline = `(` item `)` | leaf
        rule leaf inline = keyword | word | marked | action
        rule keyword token = `new`
        rule word token = [a-z]+
        rule marked inline = [!] #bang | [?]
        rule action inline = [+] => add()
    ",
    )
    .unwrap()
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
