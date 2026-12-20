//! Compare public parse results without depending on arena IDs or work counters.

use arbeto::{
    CompiledGrammar, RuleNode, RuleNodeKind, Span, SyntaxCursor, SyntaxEvent,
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
fn events<'g, 's>(
    node: &RuleNode<'g, 's>,
    cursor: SyntaxCursor<'_, 'g, 's>,
    out: &mut Vec<SyntaxEvent<'g, 's>>,
) {
    let element = cursor.element();
    assert_eq!(element.kind, node.kind);
    assert_eq!(element.text, node.text);
    assert_eq!(element.span, node.span);
    assert_eq!(element.binding_name, node.binding_name);
    assert_eq!(element.alternative_name, node.alternative_name);
    if matches!(node.kind, RuleNodeKind::Region | RuleNodeKind::Rule { .. }) {
        out.push(SyntaxEvent::Start(element));
        let mut children = cursor.children();
        for child in &node.children {
            events(child, children.next().unwrap(), out);
        }
        assert!(children.next().is_none());
        out.push(SyntaxEvent::Finish);
    } else {
        out.push(SyntaxEvent::Token(element));
    }
}

fn check<'s>(
    parser: &mut arbeto::Parser<'_, 'static>,
    rule: &'static str,
    input: &'s str,
    offset: usize,
) -> arbeto::ParseReport<'static, 's> {
    let g = parser.grammar();
    let report = parser.parse_lossless(rule, input, offset);
    assert_eq!(report, inspect_region_lossless(g, rule, input, offset));
    let region = report.root.as_ref().unwrap();
    assert_eq!(region.span, Span::new(offset, offset + input.len()));
    assert_eq!(region.leaves().map(|n| n.text).collect::<String>(), input);
    for n in region.walk() {
        assert_eq!(region.text_at(n.span), Some(n.text));
    }

    let mut actual = Vec::new();
    let result = parser.visit_lossless(rule, input, offset, |e| actual.push(e));
    assert_eq!(
        result,
        visit_region_lossless(g, rule, input, offset, |_| {})
    );
    let plain = inspect_region_compiled(g, rule, input, offset);
    assert_eq!(parser.parse(rule, input, offset), plain);
    assert_eq!(plain.error, report.error, "{rule} on {input:?}");
    assert_eq!(result.err(), report.error, "{rule} on {input:?}");
    let strict = interpret_region_lossless(g, rule, input, offset);
    if let Some(error) = &report.error {
        assert_eq!(&strict.unwrap_err(), error);
        assert!(actual.is_empty(), "emitted a failed attempt on {input:?}");
    } else {
        assert_eq!(&strict.unwrap().root, region);
        let mut expected = Vec::new();
        events(
            region,
            parser.parse_syntax(rule, input, offset).root(),
            &mut expected,
        );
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
    let mut parser = g.parser();
    for (input, label, action) in [
        ("7", "digit", "integer"),
        ("a", "word", "identifier"),
        ("7", "digit", "integer"),
    ] {
        let root = check(&mut parser, "root", input, 31).root.unwrap();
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
        assert!(!check(&mut parser, "root", input, 31).is_success());
    }
}

const NUMBERS: &str = include_str!("../../arbeto_moo/numbers.arbeto");
const VERB: &str = include_str!("../../arbeto_moo/verb.arbeto");

#[test]
fn inserting_parens_changes_the_choice_before_the_edit() {
    let g = grammar(NUMBERS, &[VERB]);
    let mut parser = g.parser();
    for (input, call) in [
        ("return foo;", false),
        ("return foo();", true),
        ("return foo;", false),
    ] {
        let tree = check(&mut parser, "verb", input, 9).root.unwrap();
        assert_eq!(tree.find_rule("builtin").is_some(), call);
        assert_eq!(
            tree.find_rule("identifier").unwrap().span,
            Span::new(16, 19)
        );
    }
}

#[test]
fn missing_terminator_preserves_the_following_clause() {
    let g = grammar(
        NUMBERS,
        &[VERB, include_str!("../../arbeto_moo/recover.arbeto")],
    );
    let good = "if (x) return 1; else return 2; endif";
    let broken = "if (x) return 1 else return 2; endif";
    let mut parser = g.parser();
    for (source, errors) in [(good, 0), (broken, 1), (good, 0)] {
        let report = check(&mut parser, "block", source, 12).with_recovery(&g);
        let root = report.root.unwrap();
        assert_eq!(report.errors.len(), errors);
        assert_eq!(root.leaves().map(|n| n.text).collect::<String>(), source);
        let tail = root.find_rule("otherwise").unwrap();
        assert_eq!(tail.find_rule("return").unwrap().text, "return 2;");
        assert_eq!(tail.span.start, 12 + source.find("else").unwrap());
    }
}

#[test]
fn smalltalk_cascade_edits_agree_with_uncompiled_rules() {
    let rules = arbeto::parse_grammar_source(include_str!("../smalltalk.arbeto"));
    let g = CompiledGrammar::compile(rules.clone());
    let source = r#"build ^ List new add: "π" x; yourself"#;
    let mut parser = g.parser();
    let mut compare = |input: &str| {
        // Slice evaluation bypasses compiled dispatch and first-set filters.
        // The two engines may do different amounts of work.
        let reference = arbeto::inspect_region(&rules, "method", input, 17);
        let compiled = inspect_region_compiled(&g, "method", input, 17);
        assert_eq!(compiled.error, reference.error, "{input:?}");
        assert_eq!(compiled.root, reference.root, "{input:?}");
        check(&mut parser, "method", input, 17);
    };
    let mut edited = source.to_owned();
    for (at, ch) in source.char_indices() {
        edited.remove(at);
        compare(&edited);
        edited.insert(at, ch);
    }
    let tree = check(&mut parser, "method", &edited, 17).root.unwrap();
    assert!(tree.find_rule("cascade").is_some());
    assert!(
        tree.leaves()
            .any(|n| n.alternative_name == Some("comment") && n.text == "\"π\"")
    );
}
