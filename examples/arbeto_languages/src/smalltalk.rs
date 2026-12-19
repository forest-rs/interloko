//! Extract the method selector and message sends in parse-tree order.

pub const SAMPLE: &str = include_str!("../select.st");

pub fn parse(source: &str) -> Result<String, String> {
    let grammar = super::compile(include_str!("../smalltalk.grammar"), &[]);
    let tree = super::recognize(&grammar, "method", source)?;
    let mut out = String::new();
    for node in tree.walk() {
        let Some(action) = node.action(&grammar) else {
            continue;
        };
        let mut parts = node
            .captures(action, "selector")
            .ok_or("expected a selector capture")?;
        let first = parts.next().ok_or("empty selector")?;
        out.push_str(action.name);
        out.push(' ');
        out.push_str(first.text);
        for part in parts {
            out.push_str(part.text);
        }
        out.push('\n');
    }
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
