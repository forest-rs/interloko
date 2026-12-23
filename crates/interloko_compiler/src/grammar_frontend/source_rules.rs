//! Parse the same source rules for the compiler and the fixed parser example.

const LOKO_RESERVED_WORDS: &[&str] = &[
    "define",
    "function",
    "class",
    "slot",
    "constant",
    "generic",
    "method",
    "let",
    "if",
    "elseif",
    "else",
    "unless",
    "case",
    "otherwise",
    "select",
    "handle",
    "with",
    "restart",
    "when",
    "block",
    "cleanup",
    "exception",
    "begin",
    "while",
    "until",
    "for",
    "end",
];

pub(crate) fn parse_source_rules(source: &'static str) -> arbeto::ParsedGrammarSource<'static> {
    let mut parsed = arbeto::parse_grammar_source(source);
    for rule in &mut parsed.rules {
        if rule.name == "name" {
            rule.excluded_text.extend_from_slice(LOKO_RESERVED_WORDS);
        }
    }
    parsed
}
