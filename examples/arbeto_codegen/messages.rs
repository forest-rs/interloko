//! A composed grammar with shared prefixes and an opaque token.
use arbeto::{Grammar, parse_grammar_source};

pub fn grammar() -> Grammar<'static> {
    let base = parse_grammar_source(
        "
        grammar messages
            rule file = row+
            rule row =
                word `!` #bang
                | word `?` #question
                | word `;` #semicolon
            rule word token = letter letter*
            rule letter raw = [a-zα-ω]
        end
    ",
    );
    let extra = parse_grammar_source(
        "
        grammar extra extends messages
            rule word token := super.word | i`OK`
            rule row += start:word (`,` word)* `.` `!`? #period
        end
    ",
    );
    Grammar::compose(base, [extra]).unwrap()
}
