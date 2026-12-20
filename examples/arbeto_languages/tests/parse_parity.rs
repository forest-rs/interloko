//! Compare public parse results without depending on arena IDs or work counters.

use arbeto::{
    CompiledGrammar, RuleNode, RuleNodeKind, Span, SyntaxElement, SyntaxEvent,
    inspect_region_compiled, inspect_region_lossless, interpret_region_lossless,
    parse_grammar_source_full, visit_region_lossless,
};

fn grammar(base: &'static str, layers: &[&'static str]) -> CompiledGrammar<'static> {
    CompiledGrammar::compose(
        parse_grammar_source_full(base),
        layers.iter().copied().map(parse_grammar_source_full),
    )
    .unwrap()
}

// Walking in preorder alone misses a Finish emitted at the wrong depth.
// Empty named rules still have a Start and a Finish.
fn events<'g, 's>(node: &RuleNode<'g, 's>, out: &mut Vec<SyntaxEvent<'g, 's>>) {
    let element = SyntaxElement {
        kind: node.kind,
        span: node.span,
        text: node.text,
        alternative_name: node.alternative_name,
        binding_name: node.binding_name,
    };
    if matches!(node.kind, RuleNodeKind::Region | RuleNodeKind::Rule { .. }) {
        out.push(SyntaxEvent::Start(element));
        for child in &node.children {
            events(child, out);
        }
        out.push(SyntaxEvent::Finish);
    } else {
        out.push(SyntaxEvent::Token(element));
    }
}

fn check<'s>(
    g: &CompiledGrammar<'static>,
    rule: &'static str,
    input: &'s str,
    offset: usize,
) -> arbeto::ParseReport<'static, 's> {
    let report = inspect_region_lossless(g, rule, input, offset);
    let region = report.root.as_ref().unwrap();
    assert_eq!(region.span, Span::new(offset, offset + input.len()));
    assert_eq!(region.leaves().map(|n| n.text).collect::<String>(), input);
    for n in region.walk() {
        assert_eq!(region.text_at(n.span), Some(n.text));
    }

    let mut actual = Vec::new();
    let result = visit_region_lossless(g, rule, input, offset, |e| actual.push(e));
    let plain = inspect_region_compiled(g, rule, input, offset);
    assert_eq!(plain.error, report.error, "{rule} on {input:?}");
    assert_eq!(result.err(), report.error, "{rule} on {input:?}");
    let strict = interpret_region_lossless(g, rule, input, offset);
    if let Some(error) = &report.error {
        assert_eq!(&strict.unwrap_err(), error);
        assert!(actual.is_empty(), "emitted a failed attempt on {input:?}");
    } else {
        assert_eq!(&strict.unwrap().root, region);
        let mut expected = Vec::new();
        events(region, &mut expected);
        assert_eq!(actual, expected, "{rule} on {input:?}");
    }
    report
}

#[test]
fn edits_retain_branch_origins_bindings_and_empty_rules() {
    let g = grammar(
        "grammar base
         rule root = field:value end-marker
         rule end-marker = ![a-z]
         rule value = [0-9] #digit => integer()
         end",
        &["grammar child extends base
           rule value += [a-z] #word => identifier()
           end"],
    );
    for (input, label, action) in [
        ("7", "digit", "integer"),
        ("a", "word", "identifier"),
        ("7", "digit", "integer"),
    ] {
        let root = check(&g, "root", input, 31).root.unwrap();
        let field = root
            .find_rule("root")
            .unwrap()
            .find_by_binding("field")
            .unwrap();
        assert_eq!(field.alternative_name, Some(label));
        assert_eq!(field.action(&g).unwrap().name, action);
        assert_eq!(field.span, Span::new(31, 32));
    }
    for input in ["", "a?", "é", "aa"] {
        assert!(!check(&g, "root", input, 31).is_success());
    }
}
