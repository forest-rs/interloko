use super::*;
use crate::syntax::TokenKind;
use grammar::{BRACE_CALL_SOURCE, MATCH_FORM_SOURCE, compile_loko_layers};

const PROGRAM: &str = include_str!("../../../../corpus/pass/mop/composed_dialect.loko");

#[test]
fn both_orders_agree_through_projection_and_lowering() {
    let file = SourceFileId::from_path("composed.loko");
    let forward = DERIVED_HOST_ENVIRONMENT_PROVIDER.compile();
    let reverse = compile_loko_layers([BRACE_CALL_SOURCE, MATCH_FORM_SOURCE]);
    let a = base_loko_primary::parse_file(&forward, file, PROGRAM);
    let b = base_loko_primary::parse_file(&reverse, file, PROGRAM);
    assert!(
        a.syntax.diagnostics.is_empty(),
        "{:?}",
        a.syntax.diagnostics
    );
    assert!(a.syntax.tokens.iter().all(|t| t.kind != TokenKind::Error));
    // Declaration IDs depend on layer order. Compare every other field,
    // including trivia, and the arity at every step of the preorder walk.
    fn shape<'a>(
        tree: &'a arbeto::SyntaxSnapshot<'static>,
    ) -> impl Iterator<Item = (arbeto::SyntaxElement<'static, 'a>, usize)> {
        tree.root().walk().map(|node| {
            let mut element = node.element();
            element.origin = None;
            (element, node.children().count())
        })
    }
    assert!(shape(a.parse_tree.as_ref().unwrap()).eq(shape(b.parse_tree.as_ref().unwrap())));
    assert_eq!(a.syntax, b.syntax);
    assert_eq!(crate::ast::lower(&a.syntax), crate::ast::lower(&b.syntax));
    let tree = a.parse_tree.unwrap();
    for (rule, label, owner, count) in [
        ("select-expression", "match", "match-form", 1),
        ("call-expression", "braces", "brace-call", 2),
    ] {
        let matches = tree
            .root()
            .walk()
            .filter(|node| node.is_rule(rule) && node.element().alternative_name == Some(label));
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
    let base = grammar::compile_base_loko_grammar();
    let contextual = compile_loko_layers([MATCH_FORM_SOURCE]);
    let braces = compile_loko_layers([BRACE_CALL_SOURCE]);
    let both = DERIVED_HOST_ENVIRONMENT_PROVIDER.compile();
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
            grammar
                .parser()
                .parse_syntax("expression", text, 0)
                .into_result()
                .is_ok()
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

// Two independent hosts can give the same source different meanings.
// A vector is one positional argument, even if it contains several values.
const VECTOR_CALL: &str = "grammar vector-call extends base-loko
rule call-expression += call-name &`{` argument:vector-expression #packed
rule vector-expression += `{` vector-items `}` #brace-vector
end";
const WITHOUT_PACKING: &str = "grammar unpacked extends vector-call
rule call-expression -= packed
end";

#[test]
fn overlapping_call_layers_choose_the_argument_shape() {
    use crate::session::{CompilerSession, FunctionValue, RuntimeMode};
    const SOURCE: &str = "define function count(#rest xs) size(xs) end;
define function pick(#key x = 0) x end;
define function main() pick { x: count { 1, 2 } } end;
define function width() size({ 1, 2 }) end;";

    const PACK: DerivedHostEnvironmentProvider =
        DerivedHostEnvironmentProvider(&[BRACE_CALL_SOURCE, VECTOR_CALL]);
    const SPREAD: DerivedHostEnvironmentProvider =
        DerivedHostEnvironmentProvider(&[VECTOR_CALL, BRACE_CALL_SOURCE]);
    const REMOVE: DerivedHostEnvironmentProvider = DerivedHostEnvironmentProvider(&[
        BRACE_CALL_SOURCE,
        VECTOR_CALL,
        MATCH_FORM_SOURCE,
        WITHOUT_PACKING,
    ]);
    // The unrelated match layer precedes the edit in host order.
    let records = REMOVE.records();
    let layer = |slug| records.grammars.iter().find(|g| g.slug == slug).unwrap();
    assert_eq!(layer("unpacked").extends, [layer("vector-call").id]);

    // Later additions take priority. Removing the winning branch exposes
    // the other layer without restoring the original grammar wholesale.
    for (registry, label, arity) in [
        (GrammarFrontendRegistry::new(&[&PACK], &[]), "packed", 1),
        (GrammarFrontendRegistry::new(&[&SPREAD], &[]), "braces", 2),
        (GrammarFrontendRegistry::new(&[&REMOVE], &[]), "braces", 2),
    ] {
        let mut session = CompilerSession::with_grammar_registry(registry);
        let id = session.add_source_with_grammar(
            "count.loko",
            SOURCE,
            GrammarEnvironmentSelection::derived_host(),
        );
        let artifacts = session.compile(id, RuntimeMode::CompileOnly).unwrap();
        assert!(!artifacts.has_errors(), "{:?}", artifacts.diagnostics);
        let parse = &artifacts.grammar_parse.frontend_parse;
        let tree = parse.parse_tree.as_ref().unwrap();
        let labels = tree
            .root()
            .walk()
            .filter(|node| node.is_rule("call-expression"))
            .filter_map(|node| node.element().alternative_name);
        // Even with packing first, the outer keyword call must fall back.
        assert!(labels.eq(["braces", label]));
        let data = source_data::dump(&parse.parse_tree_source_data().unwrap());
        assert_eq!(data.contains("binding: argument"), label == "packed");
        assert_eq!(
            artifacts.call_function("main", &[], None).unwrap().value,
            FunctionValue::Integer(arity)
        );
        // Subtracting a call alternative leaves the vector literal usable.
        assert_eq!(
            artifacts.call_function("width", &[], None).unwrap().value,
            FunctionValue::Integer(2)
        );
    }
}
