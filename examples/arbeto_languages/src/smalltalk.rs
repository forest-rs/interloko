//! Read one Smalltalk method and report its declaration and message sends.

mod ast;
#[cfg(test)]
mod pharo;

use arbeto::Span;
use ast::Method;

pub const SAMPLE: &str = include_str!("../select.st");
const GRAMMAR: &str = include_str!("../smalltalk.grammar");

fn method(source: &str) -> Result<Method<'_>, String> {
    let grammar = super::compile(GRAMMAR, &[]);
    let tree = super::recognize(&grammar, "method", source)?;
    Method::lower(&grammar, source, Span::new(0, source.len()), &tree)
}

pub fn parse(source: &str) -> Result<String, String> {
    let method = method(source)?;
    let mut out = String::new();
    let mut label = "method ";
    method.visit_messages(|msg| {
        out.push_str(label);
        label = "send ";
        for part in &msg.selector {
            out.push_str(method.text(*part));
        }
        out.push('\n');
    });
    Ok(out)
}

#[test]
fn parses_methods_and_assembles_selectors() {
    assert_eq!(
        parse(SAMPLE).unwrap(),
        "method select:thenCollect:\nsend new:\nsend size\nsend do:\nsend value:\nsend ifTrue:\nsend add:\nsend value:\nsend asArray\n"
    );
    assert_eq!(
        parse("at: i put: value ^ items at: i put: value").unwrap(),
        "method at:put:\nsend at:put:\n"
    );
    assert_eq!(
        parse("+ other ^ self value + other value").unwrap(),
        "method +\nsend value\nsend +\nsend value\n"
    );
    assert_eq!(
        parse("printOn: s s nextPutAll: 'it''s'; space; nextPut: $!").unwrap(),
        "method printOn:\nsend nextPutAll:\nsend space\nsend nextPut:\n"
    );
    assert!(parse("values <primitive: 42> ^ { #(a 2 (b c)). #at:put:. 16rFF. #[1 2] }").is_ok());
    assert!(parse("try: x <primitive: 123 error: code> ^ self failed: code").is_ok());
    assert!(parse("fast | tmp | <primitive: 1> tmp := 0. ^ tmp").is_ok());
    assert!(parse("bad ^ [ :x | x + ]").is_err());
    assert!(parse("bad ^ self foo:").is_err());
    assert!(parse("bad ^ 1. ^ 2").is_err());
}

#[test]
fn comments_and_selector_parts_refer_to_the_original_bytes() {
    let source = "\"π\"\r\nat: i \"middle\" put: v\r\n  ^ { '\"'. $\". v }\r\n\"end\"  ";
    let m = method(source).unwrap();
    assert_eq!(m.text(m.span), source);
    let text = |spans: &[Span]| spans.iter().map(|s| m.text(*s)).collect::<Vec<_>>();
    assert_eq!(text(&m.comments), ["\"π\"", "\"middle\"", "\"end\""]);
    assert_eq!(text(&m.header.selector), ["at:", "put:"]);
    assert_eq!(
        m.header
            .arguments
            .iter()
            .map(|e| m.text(e.span))
            .collect::<Vec<_>>(),
        ["i", "v"]
    );
}

#[test]
fn keyword_arguments_preserve_precedence_and_cascade_receivers() {
    use ast::Kind;
    let m = method("build ^ List new add: a size + b put: c; yourself").unwrap();
    let Kind::Return(result) = &m.body[0].kind else {
        panic!("expected return")
    };
    let Kind::Cascade { receiver, arms } = &result.kind else {
        panic!("expected cascade")
    };
    assert_eq!(m.text(receiver.span), "List new");
    assert_eq!(m.text(arms[1][0].span), "yourself");
    let message = &arms[0][0];
    assert_eq!(m.text(message.span), "add: a size + b put: c");
    assert_eq!(m.text(message.arguments[1].span), "c");
    let Kind::Send { receiver, message } = &message.arguments[0].kind else {
        panic!("expected binary send")
    };
    assert_eq!(m.text(receiver.span), "a size");
    assert_eq!(m.text(message.selector[0]), "+");
    assert_eq!(m.text(message.arguments[0].span), "b");
}
