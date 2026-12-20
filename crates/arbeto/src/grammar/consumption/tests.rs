use super::*;
use crate::{interpret_region_compiled, parse_grammar_source, parse_grammar_source_full as source};

fn grammar(text: &str) -> CompiledGrammar<'_> {
    CompiledGrammar::compose(source(text), []).unwrap()
}

#[test]
fn repeated_operands_have_their_own_bounds_including_inside_predicates() {
    let g = grammar(
        "grammar example
        rule root = &([λ]+) [λ] `é` (word?)* until(`!`)
        rule word = i`word`
        end",
    );
    let facts = g.consumption();
    let root = g.effective_rule("root").unwrap();
    // A class contributes a one-byte bound even for a multibyte character.
    // The predicate consumes nothing and the literal contributes two bytes.
    assert_eq!(facts.minimum_bytes(root.declaration_id), Some(3));
    assert!(interpret_region_compiled(&g, "root", "λé", 0).is_ok());
    let [first, second] = facts.repetitions() else {
        panic!()
    };
    assert_eq!(first.minimum_bytes, Some(1));
    assert_eq!(second.minimum_bytes, Some(0));
    assert_eq!(first.branch.declaration, root.declaration_id);
    assert!(!facts.widened());
}

#[test]
fn recursive_cycles_need_a_finite_seed() {
    let g = grammar(
        "grammar recursion
        rule expr = expr `+` digit | digit
        rule digit = [0-9]
        rule cycle = next [a]
        rule next = cycle
        rule empty = empty [x] | ![y]
        rule chain = cycle | expr expr
        end",
    );
    let report = g.consumption();
    let min = |name| report.minimum_bytes(g.effective_rule(name).unwrap().declaration_id);
    assert_eq!(min("expr"), Some(1));
    assert_eq!(min("cycle"), None);
    assert_eq!(min("next"), None);
    assert_eq!(min("empty"), Some(0));
    assert_eq!(min("chain"), Some(2));
}

#[test]
fn call_sites_retain_correlated_arguments_through_forwarding_and_nesting() {
    let mut g = grammar(
        "grammar lists
        rule first = outer<[a]?, [b]>
        rule second = outer<[a], [b]?>
        rule outer<item, sep> = list<sep, identity<item>>
        rule identity<x> = x
        rule list<s, e> = e (s e)*
        end",
    );
    let report = g.consumption();
    let min = |name| report.minimum_bytes(g.effective_rule(name).unwrap().declaration_id);
    assert_eq!(min("first"), Some(0));
    assert_eq!(min("second"), Some(1));
    assert_eq!(min("list"), Some(0));
    let [site] = report.repetitions() else {
        panic!()
    };
    assert_eq!(site.minimum_bytes, Some(1));
    assert!(!report.widened());

    g.push_layer(source(
        "grammar unsafe-list extends lists
        rule third = outer<[a]?, [b]?>
        end",
    ))
    .unwrap();
    let report = g.consumption();
    assert_eq!(report.repetitions()[0].minimum_bytes, Some(0));
}

#[test]
fn branch_edits_rebind_formals_and_preserve_the_source_of_a_repeat() {
    let mut g = grammar(
        "grammar base
        rule entry = pair<digit, [x]?>
        rule digit = [0]
        rule pair<a,b> = a+ #keep | b* #drop
        end",
    );
    let original = g.effective_rule("pair").unwrap().declaration_id;
    g.push_layer(source(
        "grammar mid extends base
        rule pair<x,y> += (y x)+ #added
        end",
    ))
    .unwrap();
    let middle = g.effective_rule("pair").unwrap().declaration_id;
    g.push_layer(source(
        "grammar leaf extends mid
        rule digit := [1] [2]
        rule pair<left,right> -= drop
        end",
    ))
    .unwrap();
    let report = g.consumption();
    let [base, added] = report.repetitions() else {
        panic!()
    };
    assert_eq!(base.branch.declaration, original);
    assert_eq!(added.branch.declaration, middle);
    assert_eq!(base.minimum_bytes, Some(2));
    assert_eq!(added.minimum_bytes, Some(2));
    assert_eq!(
        report.minimum_bytes(g.effective_rule("entry").unwrap().declaration_id),
        Some(2)
    );
    assert!(!report.widened());
}

#[test]
fn recursive_argument_growth_is_bounded() {
    let g = grammar(
        "grammar growing
        rule entry = grow<[a]>
        rule grow<x> = x | grow<wrap<x>>
        rule wrap<x> = [b] x
        end",
    );
    let report = g.consumption();
    assert!(report.widened());
    assert_eq!(
        report.minimum_bytes(g.effective_rule("entry").unwrap().declaration_id),
        Some(0)
    );
}

#[test]
fn unresolved_calls_in_unchecked_grammars_cannot_prove_progress() {
    let g = CompiledGrammar::compile(parse_grammar_source("rule root = missing* | super.other+"));
    let report = g.consumption();
    assert!(report.widened());
    assert_eq!(report.repetitions().len(), 2);
    assert!(
        report
            .repetitions()
            .iter()
            .all(|site| site.minimum_bytes == Some(0))
    );
}

#[test]
fn hidden_helpers_and_super_bodies_still_dispatch_ordinary_calls() {
    let mut g = grammar(
        "grammar base
         rule digit = [1]
         rule helper local = digit digit
         rule pair = helper+
         end",
    );
    let original = g.effective_rule("pair").unwrap().declaration_id;
    g.push_layer(source(
        "grammar leaf extends base
         rule digit := [2] [3]
         rule helper := [x]
         rule pair := super.pair [!]
         end",
    ))
    .unwrap();
    let report = g.consumption();
    let current = g.effective_rule("pair").unwrap().declaration_id;
    assert_eq!(report.minimum_bytes(original), Some(4));
    assert_eq!(report.minimum_bytes(current), Some(5));
    assert_eq!(report.repetitions()[0].minimum_bytes, Some(4));
    assert!(interpret_region_compiled(&g, "pair", "2323!", 0).is_ok());
}
