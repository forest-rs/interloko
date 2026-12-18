use super::*;
use crate::syntax::TokenKind;
use interpreter::{BRACE_CALL_SOURCE, MATCH_FORM_SOURCE, compile_loko_layers};

const PROGRAM: &str = include_str!("../../../../corpus/pass/mop/composed_dialect.loko");

#[test]
fn both_orders_agree_through_projection_and_lowering() {
    let file = SourceFileId::from_path("composed.loko");
    let forward = interpreter::compile_derived_host_grammar();
    let reverse = compile_loko_layers([BRACE_CALL_SOURCE, MATCH_FORM_SOURCE]);
    let a = base_loko_primary::parse_file(&forward, file, PROGRAM);
    let b = base_loko_primary::parse_file(&reverse, file, PROGRAM);
    assert!(
        a.syntax.diagnostics.is_empty(),
        "{:?}",
        a.syntax.diagnostics
    );
    assert!(a.syntax.tokens.iter().all(|t| t.kind != TokenKind::Error));
    assert_eq!(a.parse_tree, b.parse_tree);
    assert_eq!(a.syntax, b.syntax);
    assert_eq!(crate::ast::lower(&a.syntax), crate::ast::lower(&b.syntax));
    let tree = a.parse_tree.unwrap();
    for (rule, label, owner, count) in [
        ("select-expression", "match", "match-form", 1),
        ("call-expression", "braces", "brace-call", 2),
    ] {
        let matches = tree
            .walk()
            .filter(|node| node.is_rule(rule) && node.alternative_name.as_deref() == Some(label));
        assert_eq!(matches.count(), count, "{rule}#{label}");
        for grammar in [&forward, &reverse] {
            let branch = grammar
                .explain_alternative(rule, label)
                .unwrap()
                .active
                .unwrap();
            assert_eq!(branch.owner_grammar, Some(owner));
        }
    }
}

#[test]
fn layers_are_independent_and_match_is_contextual() {
    let base = interpreter::compile_base_loko_grammar();
    let contextual = compile_loko_layers([MATCH_FORM_SOURCE]);
    let braces = compile_loko_layers([BRACE_CALL_SOURCE]);
    let both = interpreter::compile_derived_host_grammar();
    for (text, accepted) in [
        ("match (1) 1 => 2; end", [false, true, false, true]),
        ("point { x: 1 }", [false, false, true, true]),
        ("match { 1, 2 }", [false, false, true, true]),
        ("match(1)", [true; 4]),
        ("match", [true; 4]),
        ("match-value", [true; 4]),
        ("point(x: 1)", [true; 4]),
        // A bare keyword symbol is a positional argument in both spellings.
        ("point(x:)", [true; 4]),
        ("point { x: }", [false, false, true, true]),
        ("point {}", [false; 4]),
        ("point { x: 1", [false; 4]),
        ("match (1) 1 => 2;", [false; 4]),
    ] {
        let results = [&base, &contextual, &braces, &both].map(|grammar| {
            interpreter::interpret_region_result(grammar, "expression", text, 0).is_ok()
        });
        assert_eq!(results, accepted, "{text}");
    }
}

#[test]
fn derived_host_reflects_the_actual_layer_owners() {
    let records = derived_host_records();
    let slugs = records.grammars.iter().map(|g| g.slug.as_str());
    assert!(slugs.eq(["base-loko", "match-form", "brace-call", "derived-host"]));
    assert!(
        records
            .grammars
            .iter()
            .map(|g| g.id)
            .eq(records.environment.grammar_stack.iter().copied())
    );
    let base = &records.grammars[0];
    for layer in &records.grammars[1..] {
        assert_eq!(layer.extends, [base.id]);
        assert_eq!(layer.effective_rules.len(), base.effective_rules.len());
    }
    assert!(records.grammars.last().unwrap().direct_rules.is_empty());
    for (name, owner) in [
        ("select-expression", "match-form"),
        ("call-expression", "brace-call"),
        ("function-definition", "base-loko"),
    ] {
        let effective = records
            .effective_rules
            .iter()
            .find(|r| r.grammar == records.active_grammar && r.name == name)
            .unwrap();
        assert_eq!(
            effective.resolution,
            EffectiveGrammarRuleResolution::Inherited
        );
        let direct = records
            .rules
            .iter()
            .find(|r| r.id == effective.selected_rule)
            .unwrap();
        assert_eq!(direct.grammar_slug, owner);
        assert_eq!(direct.grammar, effective.selected_rule_grammar);
    }
}
