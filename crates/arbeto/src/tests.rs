//! Unit tests for the `arbeto` kernel.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use crate::class::character_class_contains;
use crate::*;

// Matcher fixtures include incomplete and deliberately malformed grammars.
fn test_rules(source: &str) -> Vec<SourceAuthoredRule<'_>> {
    parse_grammar_source(source).rules
}

fn checked_child<'g>(
    rules: Vec<SourceAuthoredRule<'g>>,
    parent: &Grammar<'g>,
) -> Result<Grammar<'g>, Vec<GrammarSourceDiagnostic<'g>>> {
    let mut grammar = parent.clone();
    let layer = ParsedGrammarSource {
        header: GrammarSourceHeader {
            name: Some(if parent.name() == Some("child") {
                "grandchild"
            } else {
                "child"
            }),
            extends: None,
        },
        rules,
        ..Default::default()
    };
    match grammar.push_layer(layer) {
        Ok(()) => Ok(grammar),
        Err(GrammarError::ValidationFailed { diagnostics, .. }) => Err(diagnostics),
        Err(error) => panic!("{error}"),
    }
}

fn inspect_rules<'g, 's>(
    rules: &[SourceAuthoredRule<'g>],
    root: &'g str,
    input: &'s str,
    offset: usize,
) -> Parse<'g, 's> {
    Grammar::unchecked(rules.to_vec())
        .parser()
        .inspect(root, input, offset)
}

fn parse_rules<'g, 's>(
    rules: &[SourceAuthoredRule<'g>],
    root: &'g str,
    input: &'s str,
    offset: usize,
) -> Result<Parse<'g, 's>, ParseError<'g>> {
    inspect_rules(rules, root, input, offset).into_result()
}

#[test]
fn recovering_parse_skips_one_run_and_resumes_when_possible() {
    let g = Grammar::compile(
        "rule source-file = definition*
         rule definition = `define` name
         rule name = [A-Za-z]+",
    )
    .unwrap();
    let mut parser = g.parser();
    for (source, definitions, skipped) in [
        (
            "define alpha\nBAD STUFF\ndefine beta",
            &["define alpha", "define beta"][..],
            Some("BAD STUFF\n"),
        ),
        (
            "define alpha\nGARBAGE GARBAGE",
            &["define alpha"][..],
            Some("GARBAGE GARBAGE"),
        ),
        (
            "define alpha\ndefine beta\ndefine gamma",
            &["define alpha", "define beta", "define gamma"][..],
            None,
        ),
    ] {
        let report = parser.parse_repetition("source-file", source, 0);
        let root = report.root().find_rule("source-file").unwrap();
        assert!(
            root.named_children()
                .filter(|n| n.is_rule("definition"))
                .map(|n| n.text())
                .eq(definitions.iter().copied())
        );
        assert!(
            root.children()
                .filter(|n| n.element().kind == SyntaxKind::RecoveryError)
                .map(|n| n.text())
                .eq(skipped)
        );
        assert_eq!(report.errors.len(), usize::from(skipped.is_some()));
        assert_round_trip(report.root(), source, 0);
    }
}

#[test]
fn recovering_parse_falls_back_for_non_repetition_root() {
    let g = Grammar::compile("rule greeting = `hello`").unwrap();
    let mut parser = g.parser();
    for input in ["hello", "hello!", "?"] {
        assert_eq!(
            parser.parse_repetition("greeting", input, 0),
            parser.inspect("greeting", input, 0)
        );
    }
}

#[test]
fn packrat_memo_reuses_successful_rule_application() {
    // Both alternatives start by matching `item` at byte 0.
    // The first alternative fails on `x`; the second should reuse
    // the earlier successful `item` match before accepting `y`.
    let rules = test_rules(
        "grammar tiny\n\
         rule root = item `x` | item `y`\n\
         rule item = [a]\n\
         end\n",
    );
    let report = inspect_rules(&rules, "root", "ay", 0);

    assert!(report.errors.is_empty());
    assert_eq!(report.metrics.memo_hits, 1);
    assert_eq!(report.metrics.memo_misses, 2);
    assert_eq!(report.metrics.memo_entries, 2);
}

#[test]
fn packrat_memo_reuses_failed_rule_application() {
    // The first alternative records that `item` cannot match after consuming the prefix
    // at byte 0. The second alternative should reuse that failure
    // rather than matching `item` again.
    let rules = test_rules(
        "grammar tiny\n\
         rule root = item `x` | item `y`\n\
         rule item = [a] `z`\n\
         end\n",
    );
    let report = inspect_rules(&rules, "root", "ab", 0);

    assert!(!report.errors.is_empty());
    // The recognition and diagnostic passes each hit the failed item once.
    assert_eq!(report.metrics.memo_hits, 2);
    assert_eq!(report.metrics.memo_misses, 4);
    assert_eq!(report.metrics.memo_entries, 2);
}

#[test]
fn packrat_memo_keys_inherited_rules_by_authoring_scope() {
    // The bare `item` lookup through child and the explicit
    // `super.item` lookup both resolve to the same parent-authored
    // rule at byte 0. They should share one memo entry.
    let parent = Grammar::compile("grammar parent\nrule item = [a]\nend\n").unwrap();
    let child = Grammar::unchecked_child(
        test_rules("grammar child\nrule root = item `x` | super.item `y`\nend\n"),
        &parent,
    );
    let report = child.parser().inspect("root", "ay", 0);

    assert!(report.errors.is_empty());
    assert_eq!(report.metrics.memo_hits, 1);
    assert_eq!(report.metrics.memo_misses, 2);
    assert_eq!(report.metrics.memo_entries, 2);
}

#[test]
fn packrat_memo_distinguishes_overrides_at_the_same_declaration_index() {
    let base = Grammar::compile(
        "grammar base
         rule item = [a]
         end",
    )
    .unwrap();
    let child = Grammar::unchecked_child(
        test_rules(
            "grammar child extends base
             rule item := [a] [b]
             rule root = item | super.item
             end",
        ),
        &base,
    );

    // Both rules pass the first-character check. The override fails on
    // the second character and must not mask the parent at byte zero.
    let report = child.parser().inspect("root", "a", 0);
    assert!(report.errors.is_empty());
    assert_eq!(report.metrics.memo_entries, 3);
}

#[test]
fn compiled_name_index_disambiguates_shared_prefixes_and_duplicates() {
    // The eighth byte can also fall in the middle of a UTF-8 character.
    let entries = [
        ("keyword-end", "end"),
        ("keyword-", "-"),
        ("keyword-if", "if"),
        ("keywordé", "acute"),
        ("keywordè", "grave"),
    ];
    let grammar = Grammar::unchecked(
        entries
            .into_iter()
            .chain([("keyword-end", "ignored")])
            .map(|(name, text)| SourceAuthoredRule::new(name, RuleExpression::Literal(text)))
            .collect(),
    );
    for (name, text) in entries {
        assert!(grammar.parser().parse(name, text, 0).is_ok());
    }
    assert!(grammar.rule("keyword-else").is_none());
}

#[test]
fn linked_choice_uses_overridden_prefixes_and_the_entry_trivia_policy() {
    let base = Grammar::compile(
        "grammar base
         rule root = first | second | other
         rule first = `a`
         rule second = `b`
         rule other = `c`
         end",
    )
    .unwrap();
    let child = Grammar::unchecked_child(
        test_rules(
            "grammar child extends base
             rule second := i`cat`
             rule trivia raw = [_]+
             end",
        ),
        &base,
    );
    let parse = child.parser().parse("root", "__Cat", 10).unwrap();
    assert!(
        parse
            .matched()
            .unwrap()
            .children()
            .next()
            .unwrap()
            .is_rule("second")
    );
    assert_eq!(
        parse.matched().unwrap().children().next().unwrap().span(),
        Span::new(12, 15)
    );
    assert!(child.parser().parse("root", "b", 0).is_err());
    assert!(base.parser().parse("root", "b", 0).is_ok());
    // With default trivia, only root and the winning rule are attempted.
    assert_eq!(
        base.parser().inspect("root", "c", 0).metrics.rule_attempts,
        2
    );
}

#[test]
fn raw_predictions_follow_the_effective_callees_trivia_mode() {
    let base = Grammar::compile(
        "grammar base
         rule root raw = number | [x]
         rule number raw = digits
         rule digits raw = [0-9]+
         end",
    )
    .unwrap();
    let report = base.parser().inspect("root", "x", 0);
    assert!(report.errors.is_empty());
    assert_eq!(report.metrics.rule_attempts, 1);

    let child = Grammar::unchecked_child(
        test_rules(
            "grammar child extends base
         rule digits := [0-9]+
         end",
        ),
        &base,
    );
    assert!(child.parser().parse("root", " 12", 0).is_ok());
    assert!(base.parser().parse("root", " 12", 0).is_err());
}

#[test]
fn token_runs_share_ascii_masks_and_match_non_ascii_scalars() {
    for op in ["letter+", "[a-zπ]+"] {
        let src = alloc::format!("rule name token raw = {op}\nrule letter raw = [a-zπ]");
        let grammar = Grammar::compile(&src).unwrap();
        let report = grammar.parser().inspect("name", "oakπxρ", 0);
        assert_eq!(report.matched().unwrap().text(), "oakπx");
        assert_eq!(report.errors[0].span, Span::new(6, 8));
    }
}

#[test]
fn linked_pairs_preserve_grouping_backtracking_and_empty_iterations() {
    let rules = test_rules(
        "grammar arithmetic
         rule root = sum plus
         rule sum collapse = power (plus power)*
         rule power collapse = digit (caret power)?
         rule digit token = [0-9]
         rule plus token = `+`
         rule caret token = `^`
         rule repeated = digit (empty empty)*
         rule optional = digit (empty empty)?
         rule empty = ``
         end",
    );
    let grammar = Grammar::unchecked(rules);
    // The last plus belongs to root. The failed pair must leave no child
    // in sum, and the recursive power must retain its right grouping.
    let parse = grammar.parser().parse("root", "1+2^3^4+", 0).unwrap();
    let sum = &parse.matched().unwrap().children().next().unwrap();
    assert_eq!(sum.children().count(), 3);
    assert_eq!(sum.children().nth(2).unwrap().span(), Span::new(2, 7));
    assert_eq!(
        sum.children()
            .nth(2)
            .unwrap()
            .children()
            .nth(2)
            .unwrap()
            .span(),
        Span::new(4, 7)
    );
    let mut parser = grammar.parser();
    for (root, text) in [
        ("root", "1+2^3^4+"),
        ("root", "1 + 2 + 3 +"),
        ("root", "1+2^"),
        ("root", ""),
        ("repeated", "1"),
        ("optional", "1"),
    ] {
        assert_eq!(
            grammar.parser().parse(root, text, 7),
            parser.parse(root, text, 7)
        );
    }
}

#[test]
fn linked_pairs_apply_each_overrides_trivia_policy() {
    let base = Grammar::compile(
        "grammar base
         rule root = item (op item)*
         rule item = [a]
         rule op = `+`
         end",
    )
    .unwrap();
    let child = Grammar::unchecked_child(
        test_rules(
            "grammar child extends base
             rule op raw := `-`
             rule item := [b]
             rule trivia raw = [_]+
             end",
        ),
        &base,
    );
    let parse = child.parser().parse("root", "b-_b", 5).unwrap();
    assert_eq!(
        parse
            .matched()
            .unwrap()
            .named_children()
            .nth(2)
            .unwrap()
            .span(),
        Span::new(8, 9)
    );
    assert!(child.parser().parse("root", "b_-b", 5).is_err());
    assert!(base.parser().parse("root", "a + a", 5).is_ok());
}

#[test]
fn linked_choices_preserve_order_empty_literals_and_diagnostics() {
    let rules = test_rules(
        "grammar words
         rule root = first | second | third
         rule first = `car`
         rule second = i`cat`
         rule third = `é`
         rule nullable = first | empty
         rule empty = ``
         end",
    );
    let grammar = Grammar::unchecked(rules);
    let mut parser = grammar.parser();
    for (root, text) in [
        ("root", "car"),
        ("root", "Cat"),
        ("root", "é"),
        ("root", "bad"),
        ("root", ""),
        ("nullable", ""),
    ] {
        assert_eq!(
            grammar.parser().parse(root, text, 3),
            parser.parse(root, text, 3)
        );
    }
}

#[test]
fn choices_with_local_helpers_keep_their_authoring_scope() {
    let base = Grammar::compile(
        "grammar base
         rule root = helper | other
         rule helper local = `a`
         rule other = `b`
         end",
    )
    .unwrap();
    let child = Grammar::unchecked_child(
        test_rules(
            "grammar child extends base
             rule helper := `c`
             rule other := `d`
             end",
        ),
        &base,
    );
    assert!(child.parser().parse("root", "a", 0).is_ok());
    assert!(child.parser().parse("root", "d", 0).is_ok());
    assert!(child.parser().parse("root", "c", 0).is_err());
}

#[test]
fn packrat_memo_reuses_parametric_application() {
    // Both alternatives invoke the same `list-of<digit, `,`>` apply
    // at byte 0. The first alternative then fails on `x`; the second
    // should reuse the whole parametric application before accepting
    // `y`, not re-run the list structure and its inner digit rules.
    let rules = test_rules(
        "grammar tiny\n\
         rule root = list-of<digit, `,`> `x` | list-of<digit, `,`> `y`\n\
         rule list-of<elem, sep> = elem (sep elem)*\n\
         rule digit = [0-9]\n\
         end\n",
    );
    let report = inspect_rules(&rules, "root", "1,2y", 0);

    assert!(report.errors.is_empty());
    assert_eq!(report.metrics.memo_hits, 1);
    assert_eq!(report.metrics.memo_misses, 4);
    assert_eq!(report.metrics.memo_entries, 4);
}

#[test]
fn packrat_memo_lookups_stay_bounded_as_input_grows() {
    // Every statement backtracks across alternatives that share the
    // `name` prefix, so the memo is consulted at most positions. A
    // position-indexed memo compares at most one entry per distinct
    // rule tried at that position; a flat table would compare against
    // every entry recorded so far and grow quadratically.
    let rules = test_rules(
        "grammar tiny\n\
         rule source = statement*\n\
         rule statement = call `;` | assignment `;` | name `;`\n\
         rule call = name `(` name `)`\n\
         rule assignment = name `=` name\n\
         rule name = [a-z]+\n\
         end\n",
    );
    let rule_count = rules.len();
    let metrics_for = |statements: usize| {
        let source = "alpha = beta; f(x); gamma;\n".repeat(statements);
        let report = inspect_rules(&rules, "source", &source, 0);
        assert!(report.errors.is_empty());
        report.metrics
    };
    let sizes = [metrics_for(16), metrics_for(32), metrics_for(64)];

    for metrics in sizes {
        let lookups = metrics.memo_hits + metrics.memo_misses;
        assert!(metrics.memo_hits > 0);
        assert!(
            metrics.memo_probes <= rule_count * lookups,
            "{metrics:?} compares more than {rule_count} entries per lookup",
        );
    }
    // Memo work is linear in the input: the 32 statements added by the
    // second doubling cost exactly twice the 16 added by the first.
    let [small, medium, large] = sizes;
    let grows_linearly = |counter: fn(&ParseMetrics) -> usize| {
        counter(&large) - counter(&medium) == 2 * (counter(&medium) - counter(&small))
    };
    assert!(grows_linearly(|metrics| metrics.memo_entries));
    assert!(grows_linearly(|metrics| metrics.memo_hits));
    assert!(grows_linearly(|metrics| metrics.memo_probes));
    assert!(grows_linearly(|metrics| metrics.nodes_recorded));
}

#[test]
fn packrat_memo_hit_shares_the_recorded_subtree() {
    // The second alternative reuses the whole `list` match. The hit
    // must hand back the recorded nodes rather than copy them, so the
    // parse records exactly the nodes of the returned tree.
    let rules = test_rules(
        "grammar tiny\n\
         rule root = list `x` | list `y`\n\
         rule list = item+\n\
         rule item = [a]\n\
         end\n",
    );
    let source = alloc::format!("{}y", "a".repeat(64));
    let report = inspect_rules(&rules, "root", &source, 0);

    assert!(report.errors.is_empty());
    assert_eq!(report.metrics.memo_hits, 1);
    let root = report.matched().expect("root matched");
    let list = root.find_rule("list").expect("list child");
    assert_eq!(list.children().count(), 64);
    // 64 class leaves, 64 `item` nodes, `list`, `y`, and `root`.
    assert_eq!(root.walk().count(), 64 + 64 + 3);
    assert_eq!(report.metrics.nodes_recorded, root.walk().count());
}

#[test]
fn snapshot_queries_preserve_matched_rules_and_trivia() {
    let g = Grammar::compile(
        "rule pair = name `:` type-name
         rule name = [A-Za-z]+
         rule type-name = `<` name `>`",
    )
    .unwrap();
    let input = "radius: <integer>";
    let mut parser = g.parser();
    let original = parser.parse("pair", input, 100).unwrap();
    let snapshot = parser.parse("pair", input, 100).unwrap().into_tree();
    let pair = snapshot.root().find_rule("pair").unwrap();
    assert_eq!(pair, original.matched().unwrap());
    assert_eq!(pair.text(), input);
    assert_eq!(pair.span(), Span::new(100, 117));
    assert!(pair.rule_at_offset(99).is_none());
    assert!(pair.rule_at_offset(117).is_none());
    assert_eq!(pair.rule_at_offset(109).unwrap().text(), "integer");
    assert_eq!(pair.rule_at_offset(106).unwrap().name(), Some("pair"));
    assert_eq!(
        pair.smallest_covering_span(Span::new(109, 116))
            .unwrap()
            .text(),
        "integer"
    );
    assert_eq!(
        pair.smallest_covering_span(Span::new(107, 108))
            .unwrap()
            .element()
            .kind
            .role(),
        SyntaxRole::Trivia
    );
    assert!(
        pair.smallest_covering_span(Span::new(105, 110))
            .unwrap()
            .is_rule("pair")
    );
    assert!(pair.smallest_covering_span(Span::new(118, 118)).is_none());
}

#[test]
fn empty_selection_and_byte_lookup_distinguish_zero_width_matches() {
    let g = Grammar::compile(
        "rule pair = empty word
         rule empty = [!]?
         rule word = [a-z]+",
    )
    .unwrap();
    let tree = g.parser().inspect("pair", "abc", 10).into_tree();
    let region = tree.root();
    assert!(
        region
            .smallest_covering_span(Span::new(10, 10))
            .unwrap()
            .is_rule("empty")
    );
    assert!(region.rule_at_offset(10).unwrap().is_rule("word"));
}

#[test]
fn parses_and_interprets_tiny_grammar() {
    let grammar = "grammar tiny\nrule pair = name `:` type-name\nrule name = [A-Za-z]+ \nrule type-name = `<` name `>`\nend\n";
    let rules = test_rules(grammar);
    let parse = parse_rules(&rules, "pair", "radius: <integer>", 100).expect("pair should parse");

    assert_eq!(parse.matched().unwrap().name(), Some("pair"));
    assert_eq!(parse.matched().unwrap().span(), Span::new(100, 117));
    assert!(
        parse
            .matched()
            .unwrap()
            .children()
            .any(|child| child.is_rule("name"))
    );
}

#[test]
fn exposes_node_roles_and_queries() {
    let grammar = "grammar tiny\nrule pair = name `:` type-name\nrule name = [A-Za-z_]+ \nrule type-name = `<` name `>`\nend\n";
    let rules = test_rules(grammar);
    let parse = parse_rules(&rules, "pair", "radius: <integer>", 100).expect("pair should parse");

    assert_eq!(
        parse.matched().unwrap().element().kind.role(),
        SyntaxRole::NamedRule
    );
    assert!(parse.matched().unwrap().name().is_some());

    let colon = parse
        .matched()
        .unwrap()
        .walk()
        .filter(|node| node.element().kind.role() == SyntaxRole::Literal)
        .collect::<Vec<_>>()
        .into_iter()
        .find(|node| node.element().kind.literal() == Some(":"))
        .expect("literal colon node");
    assert_eq!(colon.text(), ":");
    assert!(colon.name().is_none());

    let class_nodes = parse
        .matched()
        .unwrap()
        .walk()
        .filter(|node| node.element().kind.role() == SyntaxRole::CharacterClass)
        .collect::<Vec<_>>();
    assert!(
        class_nodes
            .iter()
            .any(|node| node.element().kind.character_class() == Some("A-Za-z_"))
    );

    let names = parse
        .matched()
        .unwrap()
        .walk()
        .filter(|node| node.is_rule("name"))
        .collect::<Vec<_>>();
    assert_eq!(names.len(), 2);
    assert_eq!(names[0].text(), "radius");
    assert_eq!(names[1].text(), "integer");

    let covering = parse
        .matched()
        .unwrap()
        .smallest_covering_span(Span::new(109, 116))
        .expect("covering type name");
    assert_eq!(covering.name(), Some("name"));
    assert_eq!(covering.text(), "integer");

    let walked = parse
        .matched()
        .unwrap()
        .walk()
        .map(|node| alloc::format!("{}", node.element().kind.label()))
        .collect::<Vec<_>>();
    assert_eq!(walked[0], "pair");
    assert!(walked.iter().any(|item| item == "type-name"));

    assert_eq!(parse.root().walk().filter(|n| n.is_rule("pair")).count(), 1);
}

#[test]
fn reports_expected_fragments() {
    let grammar = "grammar digits\nrule digits = [0-9]+\nend\n";
    let rules = test_rules(grammar);
    let error = parse_rules(&rules, "digits", "", 30).expect_err("digits should fail");

    assert_eq!(error.span, Span::new(30, 30));
    assert_eq!(
        error.expected,
        vec![ExpectedFragment::CharacterClass("0-9")]
    );
}

#[test]
fn reports_unexpected_fragments_for_literal_failures() {
    let grammar = "
        grammar declarations
        rule word-char raw = [a-z]
        rule declaration = k`define` (k`class` | k`generic`)
        end
    ";
    let rules = test_rules(grammar);
    let error = parse_rules(&rules, "declaration", "define classs", 50).expect_err("bad keyword");

    assert_eq!(error.span, Span::new(57, 63));
    assert_eq!(
        error.expected,
        vec![
            ExpectedFragment::Literal("class"),
            ExpectedFragment::Literal("generic")
        ]
    );
}

#[test]
fn interprets_choice_optional_and_repetition() {
    let grammar = "grammar words\n\
                   rule item = (`a` | `b`) `!`?\n\
                   rule items = item+\n\
                   end\n";
    let rules = test_rules(grammar);
    let parse = parse_rules(&rules, "items", "a! b", 10).expect("items parse");

    assert_eq!(parse.matched().unwrap().span(), Span::new(10, 14));
    assert_eq!(
        parse
            .matched()
            .unwrap()
            .named_children()
            .map(|child| (child.name().unwrap_or(""), child.text()))
            .collect::<Vec<_>>(),
        vec![("item", "a!"), ("item", "b")]
    );
}

#[test]
fn reports_trailing_input_as_region_error() {
    let grammar = "grammar one\nrule root = `ok`\nend\n";
    let rules = test_rules(grammar);
    let error = parse_rules(&rules, "root", "ok nope", 5).expect_err("trailing input");

    assert_eq!(error.span, Span::new(8, 12));
    assert_eq!(error.expected, vec![ExpectedFragment::EndOfRegion]);
}

#[test]
fn reports_partial_root_for_trailing_input() {
    let grammar = "grammar one\nrule root = `ok`\nend\n";
    let rules = test_rules(grammar);
    let report = inspect_rules(&rules, "root", "ok nope", 5);

    assert!(!report.errors.is_empty());
    assert_eq!(
        report.matched().as_ref().map(|node| node.text()),
        Some("ok")
    );
    assert_eq!(
        report.errors.first().map(|error| error.span),
        Some(Span::new(8, 12))
    );
    assert_eq!(
        report.errors.first().map(|error| error.expected.as_slice()),
        Some(&[ExpectedFragment::EndOfRegion][..])
    );

    let root_failure = inspect_rules(&rules, "root", "nope", 5);
    assert!(root_failure.matched().is_none());
    assert_eq!(
        root_failure
            .errors
            .first()
            .map(|error| error.expected.as_slice()),
        Some(&[ExpectedFragment::Literal("ok")][..])
    );
}

#[test]
fn parses_action_descriptors_as_inert_data() {
    let grammar = "grammar forms\n\
                   rule form = name => emit-form(name: name, items: item*, required: true, kind: \"thing\")\n\
                   end\n";
    let rules = test_rules(grammar);
    let action = rules[0].action.as_ref().expect("action parsed");

    assert_eq!(action.name, "emit-form");
    assert_eq!(
        action.args,
        vec![
            GrammarActionArg::new("name", GrammarActionTerm::Capture { rule: "name" }),
            GrammarActionArg::new("items", GrammarActionTerm::CaptureAll { rule: "item" }),
            GrammarActionArg::new("required", GrammarActionTerm::Bool(true)),
            GrammarActionArg::new("kind", GrammarActionTerm::Literal("thing")),
        ]
    );
}

#[test]
fn ordinary_rule_cycles_fail_at_the_original_source_position() {
    for grammar in [
        "grammar cycle\nrule root = root\nend\n",
        "grammar cycle\nrule root = other\nrule other = root\nend\n",
    ] {
        let rules = test_rules(grammar);
        let error = parse_rules(&rules, "root", "x", 37).expect_err("cyclic path");
        assert_eq!(error.span, Span::new(37, 38));
        assert!(error.expected.contains(&ExpectedFragment::Rule("root")));
    }
}

#[test]
fn cyclic_choice_path_leaves_a_noncyclic_alternative_available() {
    let grammar =
        "grammar cycle\nrule root = first | `ok`\nrule first = second\nrule second = first\nend\n";
    let rules = test_rules(grammar);
    let parsed = parse_rules(&rules, "root", "ok", 37).expect("fallback alternative");
    assert_eq!(parsed.matched().unwrap().text(), "ok");
    assert_eq!(parsed.matched().unwrap().span(), Span::new(37, 39));
}

#[test]
fn left_recursive_rule_matches_left_associatively() {
    // Classic left-recursive expression grammar.
    let grammar = "grammar tiny\n\
                   rule expr = expr `+` term | term\n\
                   rule term = [0-9]\n\
                   end\n";
    let rules = test_rules(grammar);
    let parse = parse_rules(&rules, "expr", "1+2+3", 0).expect("expr parse");
    // The root represents the outermost `expr`. Left-associative: the
    // first child is itself an expr that matched `1+2`; the last two
    // tokens are the `+` literal and the `3` term.
    assert_eq!(parse.matched().unwrap().text(), "1+2+3");
    let inner_expr = parse
        .matched()
        .unwrap()
        .children()
        .find(|child| child.is_rule("expr"))
        .expect("nested expr");
    assert_eq!(inner_expr.text(), "1+2");
}

#[test]
fn left_recursive_rule_falls_through_when_seed_fails() {
    let grammar = "grammar tiny\n\
                   rule expr = expr `+` term | term\n\
                   rule term = [0-9]\n\
                   end\n";
    let rules = test_rules(grammar);
    // No digit at all → seed (term) fails; expr fails.
    let error = parse_rules(&rules, "expr", "+5", 0).expect_err("no seed");
    assert!(
        error
            .expected
            .iter()
            .any(|fragment| matches!(fragment, ExpectedFragment::CharacterClass(_)))
    );
}

#[test]
fn left_recursive_rule_stops_growing_on_tail_failure() {
    let grammar = "grammar tiny\n\
                   rule expr = expr `+` term | term\n\
                   rule term = [0-9]\n\
                   end\n";
    let rules = test_rules(grammar);
    // Seed matches `1`, tail starts `+2` which extends, then `;3`
    // doesn't match `+`, so growth stops at `1+2`.
    let parse = parse_rules(&rules, "expr", "1+2", 0).expect("partial parse");
    assert_eq!(parse.matched().unwrap().text(), "1+2");
}

#[test]
fn left_recursive_rule_with_bare_self_alternative_does_not_loop() {
    // `expr = expr | base` is a degenerate direct-LR shape: the LR
    // alternative is a bare self-reference (no Sequence wrapper).
    // The seed-and-grow path must treat it as a no-tail LR
    // alternative so the matcher exits with the base seed rather
    // than recursing into itself forever.
    let grammar = "grammar tiny\nrule expr = expr | `a`\nend\n";
    let rules = test_rules(grammar);
    let parse = parse_rules(&rules, "expr", "a", 0).expect("base seed");
    assert_eq!(parse.matched().unwrap().text(), "a");
}

#[test]
fn left_recursive_rule_with_named_self_reference_matches_and_binds() {
    // The leading self-reference carries a `lhs:` binding. The LR
    // detector must peel the Named wrapper, treat the alternative
    // as LR, and tag the previous match with `lhs` when growing.
    let grammar = "grammar tiny\n\
                   rule expr = lhs:expr `+` term | term\n\
                   rule term = [0-9]\n\
                   end\n";
    let rules = test_rules(grammar);
    let parse = parse_rules(&rules, "expr", "1+2+3", 0).expect("expr parse");
    assert_eq!(parse.matched().unwrap().text(), "1+2+3");
    let lhs = parse
        .matched()
        .unwrap()
        .child_by_binding("lhs")
        .expect("lhs binding on inner expr");
    // The bound child is itself an `expr` rule that matched `1+2`.
    assert_eq!(lhs.name(), Some("expr"));
    assert_eq!(lhs.text(), "1+2");
}

#[test]
fn left_recursive_rule_with_named_self_reference_does_not_loop_on_seed_failure() {
    // Even when the seed (term) can't match, the matcher must fail
    // cleanly instead of recursing into the Named-wrapped self
    // reference indefinitely.
    let grammar = "grammar tiny\n\
                   rule expr = lhs:expr `+` term | term\n\
                   rule term = [0-9]\n\
                   end\n";
    let rules = test_rules(grammar);
    let error = parse_rules(&rules, "expr", "+5", 0).expect_err("no seed");
    assert!(
        error
            .expected
            .iter()
            .any(|fragment| matches!(fragment, ExpectedFragment::CharacterClass(_)))
    );
}

#[test]
fn grammar_source_header_captures_name_and_parent() {
    let parsed = parse_grammar_source("grammar derived extends base-loko\nrule x = `a`\nend\n");
    assert_eq!(parsed.header.name, Some("derived"));
    assert_eq!(parsed.header.extends, Some("base-loko"));
    assert_eq!(parsed.rules.len(), 1);
    assert!(parsed.diagnostics.is_empty());
}

#[test]
fn grammar_source_header_without_extends() {
    let parsed = parse_grammar_source("grammar tiny\nrule x = `a`\nend\n");
    assert_eq!(parsed.header.name, Some("tiny"));
    assert_eq!(parsed.header.extends, None);
}

#[test]
fn compiled_grammar_with_parent_inherits_lookups() {
    let parent =
        Grammar::compile("grammar parent\nrule digit = [0-9]\nrule shared = `parent`\nend\n")
            .unwrap();
    let child_rules = test_rules("grammar child\nrule shared := `child`\nend\n");
    let child = Grammar::unchecked_child(child_rules, &parent);

    // Child override wins for `shared`.
    let shared = child.rule("shared").expect("shared in child");
    let parse = child.parser().parse("shared", "child", 0).expect("child");
    assert_eq!(parse.matched().unwrap().text(), "child");
    assert_eq!(shared.name, "shared");

    // Inherited rule resolves through the chain.
    let digit = child.rule("digit").expect("digit inherited");
    assert_eq!(digit.name, "digit");
    let parse = child.parser().parse("digit", "5", 0).expect("digit");
    assert_eq!(parse.matched().unwrap().text(), "5");
}

#[test]
fn compiled_grammar_with_parent_chains_through_ancestor_references() {
    // Parent defines `name`, child defines a rule that references `name`.
    let parent = Grammar::compile("grammar parent\nrule name = [A-Za-z]+\nend\n").unwrap();
    let child_rules = test_rules("grammar child\nrule greeting = `hi` name\nend\n");
    let child = Grammar::unchecked_child(child_rules, &parent);

    let parse = child
        .parser()
        .parse("greeting", "hi Bob", 0)
        .expect("greeting parse");
    assert_eq!(parse.matched().unwrap().text(), "hi Bob");
}

#[test]
fn inherited_arity_diagnostic_points_to_child_rule() {
    // Parent declares the parametric rule; child mis-invokes it.
    let parent =
        Grammar::compile("grammar parent\nrule list-of<elem, sep> = elem (sep elem)*\nend\n")
            .unwrap();
    let child_rules =
        test_rules("grammar child\nrule digits = list-of<digit>\nrule digit = [0-9]\nend\n");
    let child = Grammar::unchecked_child(child_rules, &parent);

    // Source-time validation didn't see list-of (it was inherited);
    // the compile-time pass picks up the mismatch.
    let diagnostics = child.validate();
    let mismatch = diagnostics
        .iter()
        .find(|d| d.code() == GrammarSourceDiagnosticCode::ParametricRuleArityMismatch)
        .expect("inherited arity diagnostic");
    let offset = "grammar child\nrule digits = ".len();
    assert_eq!(mismatch.span(), Span::new(offset, offset + "list-of".len()));
}

#[test]
fn super_rule_dispatches_to_parent_definition() {
    // Child overrides `greeting` and uses super to splice in the
    // parent's previous definition before adding its own suffix.
    let parent = Grammar::compile("grammar parent\nrule greeting = `hello`\nend\n").unwrap();
    let child_rules =
        test_rules("grammar child extends parent\nrule greeting := super.greeting `world`\nend\n");
    let child = Grammar::unchecked_child(child_rules, &parent);
    let parse = child
        .parser()
        .parse("greeting", "hello world", 0)
        .expect("super splices in parent definition");
    assert_eq!(parse.matched().unwrap().text(), "hello world");
}

#[test]
fn super_rule_keeps_local_helpers_in_the_parent_scope() {
    let parent =
        Grammar::compile("grammar parent\nrule outer = inner\nrule inner local = `1`\nend\n")
            .unwrap();
    let child_rules = test_rules(
        "grammar child extends parent\n\
         rule outer := super.outer `2`\n\
         rule inner := `9`\n\
         end\n",
    );
    let child = Grammar::unchecked_child(child_rules, &parent);
    let parse = child
        .parser()
        .parse("outer", "12", 0)
        .expect("super.outer matches parent's inner, not child's override");
    assert_eq!(parse.matched().unwrap().text(), "12");
    let child_inner_parse = child
        .parser()
        .parse("inner", "9", 0)
        .expect("child's own inner still uses the override");
    assert_eq!(child_inner_parse.matched().unwrap().text(), "9");
}

#[test]
fn super_rule_without_parent_fails_to_compile() {
    let Err(GrammarError::ValidationFailed { diagnostics, .. }) =
        Grammar::compile("grammar lonely\nrule greeting = super.greeting\nend\n")
    else {
        panic!("parent-less super reference should fail compilation")
    };
    assert_eq!(
        diagnostics[0].code(),
        GrammarSourceDiagnosticCode::UnknownSuperRule
    );
}

#[test]
fn super_rule_inside_inherited_rule_targets_the_rules_own_parent() {
    // grandparent: item = "g"
    // parent extends grandparent:
    //     item = "p"
    //     wrapper = super.item    // refers to parent's super -> grandparent.item
    // child extends parent (no overrides).
    //
    // When child invokes `wrapper`, the rule body it runs was
    // authored in `parent`. Its `super.item` must therefore reach
    // grandparent.item ("g"), not parent.item ("p"). A naive
    // implementation that used `child.parent` for super would
    // incorrectly resolve to parent.item.
    let grandparent = Grammar::compile("grammar grand\nrule item = `g`\nend\n").unwrap();
    let parent_rules = test_rules(
        "grammar parent extends grand\n\
         rule item := `p`\n\
         rule wrapper = super.item\n\
         end\n",
    );
    let parent = Grammar::unchecked_child(parent_rules, &grandparent);
    let child_rules = test_rules("grammar child extends parent\nend\n");
    let child = Grammar::unchecked_child(child_rules, &parent);

    let wrapper_match = child
        .parser()
        .parse("wrapper", "g", 0)
        .expect("inherited wrapper resolves super through its authoring parent");
    assert_eq!(wrapper_match.matched().unwrap().text(), "g");

    // Sanity: parent itself sees the same behavior.
    let parent_wrapper_match = parent
        .parser()
        .parse("wrapper", "g", 0)
        .expect("parent's own wrapper still matches");
    assert_eq!(parent_wrapper_match.matched().unwrap().text(), "g");

    // Child invoking `item` directly resolves to parent's item
    // (the closest definition in the chain), not grandparent's.
    let item_match = child
        .parser()
        .parse("item", "p", 0)
        .expect("inherited item resolves to parent's effective definition");
    assert_eq!(item_match.matched().unwrap().text(), "p");
}

#[test]
fn super_rule_inside_inherited_parametric_rule_targets_authoring_parent() {
    // Same shape as super_rule_inside_inherited_rule_targets_the_rules_own_parent,
    // but the inherited rule is *parametric* and reached via
    // Apply rather than via a plain Rule reference. Without
    // owner-aware routing in the Apply arm, super.item inside
    // wrapper<x>'s substituted body would resolve through the
    // child's parent (= parent) and incorrectly reach parent.item.
    let grandparent = Grammar::compile("grammar grand\nrule item = `g`\nend\n").unwrap();
    let parent_rules = test_rules(
        "grammar parent extends grand\n\
         rule item := `p`\n\
         rule wrapper<x> = x super.item\n\
         end\n",
    );
    let parent = Grammar::unchecked_child(parent_rules, &grandparent);
    let child_rules = test_rules("grammar child extends parent\nrule root = wrapper<`!`>\nend\n");
    let child = Grammar::unchecked_child(child_rules, &parent);

    let parse = child
        .parser()
        .parse("root", "!g", 0)
        .expect("inherited parametric wrapper resolves super through authoring parent");
    assert_eq!(parse.matched().unwrap().text(), "!g");
}

#[test]
fn inherited_parametric_rule_keeps_local_helpers_in_scope() {
    let parent = Grammar::unchecked(test_rules(
        "grammar parent\n\
         rule inner local = `1`\n\
         rule wrapper<x> = x inner\n\
         end\n",
    ));
    let child_rules = test_rules(
        "grammar child extends parent\n\
         rule inner := `9`\n\
         rule root = wrapper<`!`>\n\
         end\n",
    );
    let child = Grammar::unchecked_child(child_rules, &parent);

    let parse = child
        .parser()
        .parse("root", "!1", 0)
        .expect("inherited parametric wrapper resolves inner in parent scope");
    assert_eq!(parse.matched().unwrap().text(), "!1");

    // Sanity: child invoking inner directly still hits the override.
    let direct = child
        .parser()
        .parse("inner", "9", 0)
        .expect("child's own inner still uses override");
    assert_eq!(direct.matched().unwrap().text(), "9");
}

#[test]
fn super_rule_chained_inherited_parametrics_pop_caller_frames() {
    // Grandparent owns a base parametric `pair<x, y>`.
    // Parent inherits it and defines a wrapper parametric
    // `outer<x, y>` whose body is itself an Apply of `pair<x, y>`.
    // Child inherits both parametrics and invokes
    // `outer<digit, `,`>`. The full binding-frame stack:
    //
    //   child Apply outer<digit, `,`>
    //     -> outer is inherited from parent; body runs in parent
    //        scope with frame [{x=digit, y=`,`, caller=child}].
    //     -> outer body invokes pair<x, y>.
    //         pair is inherited (originally from grandparent);
    //         body runs in grandparent scope with frame
    //         [{x=Rule(x), y=Rule(y), caller=parent frame}].
    //     -> pair body refers to Rule(x) and Rule(y).
    //         x resolves via inner frame -> arg is Rule(x);
    //         interpret in caller (parent) frame -> outer's x
    //         binding -> arg is Rule(digit); interpret in
    //         caller (child) frame with empty bindings -> the
    //         child-defined `digit` rule matches.
    //
    // The test pins that each parameter ref pops to the right
    // frame across multiple inherited Apply hops.
    let grandparent = Grammar::compile("grammar grand\nrule pair<x, y> = x y\nend\n").unwrap();
    let parent_rules =
        test_rules("grammar parent extends grand\nrule outer<x, y> = pair<x, y>\nend\n");
    let parent = Grammar::unchecked_child(parent_rules, &grandparent);
    let child_rules = test_rules(
        "grammar child extends parent\n\
         rule digit = [0-9]\n\
         rule root = outer<digit, `,`>\n\
         end\n",
    );
    let child = Grammar::unchecked_child(child_rules, &parent);

    let parse = child
        .parser()
        .parse("root", "1,", 0)
        .expect("chained inherited parametrics route bindings through every frame");
    assert_eq!(parse.matched().unwrap().text(), "1,");
}

#[test]
fn super_rule_resolves_to_immediate_parent_in_multi_level_chain() {
    // Grandparent: digits = "1"
    // Parent extends grandparent: digits = super.digits "2" -> matches "12"
    // Child extends parent: digits = super.digits "3" -> matches "123"
    // The test pins that each grammar's `super.digits` reaches its
    // immediate parent's effective digits (the one the parent
    // would match if invoked directly), not the first ancestor's
    // direct rule, and not a flattened "current" rule.
    // Digit literals are used so the literal-boundary check
    // doesn't reject adjacent characters as identifier
    // continuations the way alphabetic literals would.
    let grandparent = Grammar::compile("grammar grand\nrule digits = `1`\nend\n").unwrap();
    let parent_rules =
        test_rules("grammar parent extends grand\nrule digits := super.digits `2`\nend\n");
    let parent = Grammar::unchecked_child(parent_rules, &grandparent);
    let child_rules =
        test_rules("grammar child extends parent\nrule digits := super.digits `3`\nend\n");
    let child = Grammar::unchecked_child(child_rules, &parent);

    let parent_match = parent
        .parser()
        .parse("digits", "12", 0)
        .expect("parent's super.digits reaches grandparent's digits");
    assert_eq!(parent_match.matched().unwrap().text(), "12");

    let child_match = child
        .parser()
        .parse("digits", "123", 0)
        .expect("child's super.digits reaches parent's effective digits");
    assert_eq!(child_match.matched().unwrap().text(), "123");
}

#[test]
fn super_rule_round_trips_through_display() {
    use alloc::string::ToString as _;
    let parsed = test_rules("grammar t\nrule r = super.greeting\nend\n");
    let body = &parsed.first().expect("rule r parsed").expression;
    assert!(matches!(body, RuleExpression::Super(name) if *name == "greeting"));
    assert_eq!(body.to_string(), "super.greeting");
}

#[test]
fn composition_rejects_inherited_arity_mismatch() {
    let parent =
        Grammar::compile("grammar parent\nrule list-of<elem, sep> = elem (sep elem)*\nend\n")
            .unwrap();
    let child_rules =
        test_rules("grammar child\nrule digits = list-of<digit>\nrule digit = [0-9]\nend\n");
    let error = checked_child(child_rules, &parent)
        .expect_err("strict compile should reject mismatched arity");
    assert!(
        error
            .iter()
            .any(|d| d.code() == GrammarSourceDiagnosticCode::ParametricRuleArityMismatch)
    );
}

#[test]
fn composition_accepts_calls_to_inherited_parametric_rules() {
    let parent =
        Grammar::compile("grammar parent\nrule list-of<elem, sep> = elem (sep elem)*\nend\n")
            .unwrap();
    let child_rules =
        test_rules("grammar child\nrule digits = list-of<digit, `,`>\nrule digit = [0-9]\nend\n");
    let compiled = checked_child(child_rules, &parent).expect("well-formed grammar compiles");
    let parse = compiled
        .parser()
        .parse("digits", "1,2,3", 0)
        .expect("digits parse");
    assert_eq!(parse.matched().unwrap().text(), "1,2,3");
}

#[test]
fn parametric_rule_definition_records_params() {
    let grammar = "grammar tiny\n\
                   rule list-of<elem, sep> = elem (sep elem)*\n\
                   rule digit = [0-9]\n\
                   end\n";
    let rules = test_rules(grammar);
    let list_of = rules
        .iter()
        .find(|rule| rule.name == "list-of")
        .expect("list-of declared");
    assert_eq!(list_of.params, vec!["elem", "sep"]);
}

#[test]
fn parametric_rule_invocation_substitutes_args() {
    let grammar = "grammar tiny\n\
                   rule list-of<elem, sep> = elem (sep elem)*\n\
                   rule digits = list-of<digit, `,`>\n\
                   rule digit = [0-9]\n\
                   end\n";
    let rules = test_rules(grammar);
    let parse = parse_rules(&rules, "digits", "1,2,3", 0).expect("digits parse");
    assert_eq!(parse.matched().unwrap().text(), "1,2,3");
    let digits = parse
        .matched()
        .unwrap()
        .walk()
        .filter(|node| node.is_rule("digit"))
        .collect::<Vec<_>>();
    assert_eq!(digits.len(), 3);
    assert_eq!(digits[0].text(), "1");
    assert_eq!(digits[1].text(), "2");
    assert_eq!(digits[2].text(), "3");
}

#[test]
fn parametric_rule_arity_mismatch_reports_diagnostic() {
    // `list-of` expects two params; invocation supplies one.
    let grammar = "grammar tiny\n\
                   rule list-of<elem, sep> = elem (sep elem)*\n\
                   rule digits = list-of<digit>\n\
                   rule digit = [0-9]\n\
                   end\n";
    let ParsedGrammarSource {
        rules, diagnostics, ..
    } = parse_grammar_source(grammar);
    // The rule still parses — diagnostics surface the arity error
    // alongside the rule list so callers can decide whether to fail.
    assert_eq!(rules.len(), 3);
    let arity_diag = diagnostics
        .iter()
        .find(|d| d.code() == GrammarSourceDiagnosticCode::ParametricRuleArityMismatch)
        .expect("arity-mismatch diagnostic");
    let span = arity_diag.span();
    assert_eq!(&grammar[span.start..span.end], "list-of");
}

#[test]
fn parametric_rule_arity_skips_unknown_targets() {
    // Apply to a rule not defined locally — could be inherited from a
    // parent grammar; do not flag here.
    let grammar = "grammar tiny\n\
                   rule digits = list-of<digit, `,`>\n\
                   rule digit = [0-9]\n\
                   end\n";
    let ParsedGrammarSource { diagnostics, .. } = parse_grammar_source(grammar);
    assert!(
        !diagnostics
            .iter()
            .any(|d| d.code() == GrammarSourceDiagnosticCode::ParametricRuleArityMismatch),
        "should not flag unknown parametric targets (may be inherited): {diagnostics:?}"
    );
}

#[test]
fn parametric_rule_display_round_trips() {
    let expr = RuleExpression::apply(
        "list-of",
        vec![RuleExpression::rule("digit"), RuleExpression::literal(",")],
    );
    assert_eq!(alloc::format!("{expr}"), "list-of<digit, `,`>");
}

#[test]
fn parametric_rules_compose_with_named_subexpressions() {
    let grammar = "grammar tiny\n\
                   rule list-of<elem, sep> = elem (sep elem)*\n\
                   rule pair = lhs:digit `:` rhs:list-of<digit, `,`>\n\
                   rule digit = [0-9]\n\
                   end\n";
    let rules = test_rules(grammar);
    let parse = parse_rules(&rules, "pair", "1:2,3,4", 0).expect("pair parse");
    // The lhs binding tags the first digit; the rhs binding tags
    // each digit that comes from inside list-of.
    let lhs = parse
        .matched()
        .unwrap()
        .child_by_binding("lhs")
        .expect("lhs digit");
    assert_eq!(lhs.text(), "1");
    let rhs_count = parse
        .matched()
        .unwrap()
        .children()
        .filter(|child| child.element().binding_name == Some("rhs"))
        .count();
    assert!(
        rhs_count >= 1,
        "rhs binding should tag at least one child, got {rhs_count}"
    );
}

#[test]
fn parses_named_subexpression_binds_children() {
    // Two `name` children share a rule; the binding picks the second.
    let grammar = "grammar tiny\n\
                   rule pair = name `::` rhs:name\n\
                   rule name = [A-Za-z]+\n\
                   end\n";
    let rules = test_rules(grammar);
    let parse = parse_rules(&rules, "pair", "first::second", 0).expect("pair parse");
    let parsed_tree = parse;
    let root = parsed_tree.matched().unwrap();

    let rhs = root.child_by_binding("rhs").expect("rhs binding present");
    assert_eq!(rhs.text(), "second");

    let names = root
        .walk()
        .filter(|node| node.is_rule("name"))
        .collect::<Vec<_>>();
    assert_eq!(names.len(), 2);
    assert_eq!(names[0].text(), "first");
    assert_eq!(names[1].text(), "second");
    // Only the second name carries the binding.
    assert_eq!(names[0].element().binding_name, None);
    assert_eq!(names[1].element().binding_name, Some("rhs"));
}

#[test]
fn action_capture_resolves_named_binding_when_in_scope() {
    let grammar = "grammar tiny\n\
                   rule binding = lhs:name `::` rhs:name => emit-binding(lhs: lhs, rhs: rhs, fallback: name)\n\
                   rule name = [A-Za-z]+\n\
                   end\n";
    let rules = test_rules(grammar);
    let action = rules
        .iter()
        .find(|rule| rule.name == "binding")
        .and_then(|rule| rule.action.as_ref())
        .expect("binding action");
    // `lhs` and `rhs` are in scope → CaptureByName.
    // `name` is the rule (not a binding) → falls back to Capture.
    assert_eq!(
        action.args,
        vec![
            GrammarActionArg::new("lhs", GrammarActionTerm::CaptureByName { name: "lhs" }),
            GrammarActionArg::new("rhs", GrammarActionTerm::CaptureByName { name: "rhs" }),
            GrammarActionArg::new("fallback", GrammarActionTerm::Capture { rule: "name" }),
        ]
    );
}

#[test]
fn named_subexpression_display_round_trips() {
    let expr = RuleExpression::sequence(vec![
        RuleExpression::named("lhs", RuleExpression::rule("name")),
        RuleExpression::literal("::"),
        RuleExpression::named("rhs", RuleExpression::rule("name")),
    ]);
    assert_eq!(alloc::format!("{expr}"), "lhs:name `::` rhs:name");
}

#[test]
fn parses_integer_action_terms() {
    let action =
        parse_grammar_action("emit-x(count: 42, offset: -1)").expect("action with integer terms");
    assert_eq!(
        action.args,
        vec![
            GrammarActionArg::new("count", GrammarActionTerm::Integer(42)),
            GrammarActionArg::new("offset", GrammarActionTerm::Integer(-1)),
        ]
    );
}

#[test]
fn parses_list_action_terms() {
    let action =
        parse_grammar_action("emit-x(items: [name, item*, 7])").expect("action with list term");
    assert_eq!(
        action.args,
        vec![GrammarActionArg::new(
            "items",
            GrammarActionTerm::List(vec![
                GrammarActionTerm::Capture { rule: "name" },
                GrammarActionTerm::CaptureAll { rule: "item" },
                GrammarActionTerm::Integer(7),
            ])
        )]
    );
}

#[test]
fn parses_record_action_terms() {
    let action = parse_grammar_action("emit-x(meta: { kind: \"slot\", count: 3 })")
        .expect("action with record term");
    let expected = GrammarActionTerm::Record(vec![
        GrammarActionArg::new("kind", GrammarActionTerm::Literal("slot")),
        GrammarActionArg::new("count", GrammarActionTerm::Integer(3)),
    ]);
    assert_eq!(action.args, vec![GrammarActionArg::new("meta", expected)]);
}

#[test]
fn parses_nested_action_call_terms() {
    let action =
        parse_grammar_action("emit-x(body: emit-y(value: name))").expect("action with nested call");
    let nested = GrammarAction::new(
        "emit-y",
        vec![GrammarActionArg::new(
            "value",
            GrammarActionTerm::Capture { rule: "name" },
        )],
    );
    assert_eq!(
        action.args,
        vec![GrammarActionArg::new(
            "body",
            GrammarActionTerm::Call(Box::new(nested))
        )]
    );
}

#[test]
fn action_terms_round_trip_through_display() {
    let action = GrammarAction::new(
        "emit-form",
        vec![
            GrammarActionArg::new("count", GrammarActionTerm::Integer(42)),
            GrammarActionArg::new(
                "items",
                GrammarActionTerm::List(vec![
                    GrammarActionTerm::Capture { rule: "name" },
                    GrammarActionTerm::Integer(7),
                ]),
            ),
            GrammarActionArg::new(
                "meta",
                GrammarActionTerm::Record(vec![GrammarActionArg::new(
                    "kind",
                    GrammarActionTerm::Literal("slot"),
                )]),
            ),
            GrammarActionArg::new(
                "body",
                GrammarActionTerm::Call(Box::new(GrammarAction::new(
                    "emit-y",
                    vec![GrammarActionArg::new(
                        "value",
                        GrammarActionTerm::Capture { rule: "name" },
                    )],
                ))),
            ),
        ],
    );
    let rendered = alloc::format!("{action}");
    let reparsed = parse_grammar_action(&rendered).expect("reparses");
    assert_eq!(action, reparsed);
}

#[test]
fn caller_owned_excluded_text_rejects_matched_rules() {
    let grammar = "grammar names\nrule name = [A-Za-z]+\nend\n";
    let rules = test_rules(grammar)
        .into_iter()
        .map(|rule| rule.with_excluded_text(vec!["define"]))
        .collect::<Vec<_>>();

    let error = parse_rules(&rules, "name", "define", 20).expect_err("excluded word");
    assert_eq!(error.span, Span::new(20, 26));
    assert_eq!(error.expected, vec![ExpectedFragment::Rule("name")]);

    let parse = parse_rules(&rules, "name", "circle", 30).expect("non-excluded name");
    assert_eq!(parse.matched().unwrap().text(), "circle");
}

#[test]
fn clean_grammar_has_no_source_diagnostics() {
    let grammar = "grammar tiny\nrule pair = name `:` name\nrule name = [A-Za-z]+\nend\n";
    let ParsedGrammarSource {
        rules, diagnostics, ..
    } = parse_grammar_source(grammar);
    assert_eq!(rules.len(), 2);
    assert!(diagnostics.is_empty());
}

#[test]
fn annotations_preceding_a_rule_keep_source_order() {
    let source = "grammar demo\r\n  @a @b=first\r\n// comment\n\n@b=second\nrule item @c = `x`\nrule other = item";
    let parsed = parse_grammar_source(source);
    assert!(parsed.diagnostics.is_empty());
    let item = &parsed.rules[0];
    assert_eq!(
        item.annotations,
        [
            RuleAnnotation::flag("a"),
            RuleAnnotation::new("b", Some("first")),
            RuleAnnotation::new("b", Some("second")),
            RuleAnnotation::flag("c"),
        ]
    );
    assert_eq!(
        &source[item.source_span.start..item.source_span.end],
        "rule item @c = `x`"
    );
    assert!(parsed.rules[1].annotations.is_empty());
}

#[test]
fn annotations_do_not_leak_across_errors_or_grammar_boundaries() {
    let source = "@a\nrule bad\nrule good = `x`\n@b\nend\n@c";
    let parsed = parse_grammar_source(source);
    assert!(parsed.rules[0].annotations.is_empty());
    let errors: Vec<_> = parsed
        .diagnostics
        .iter()
        .map(|d| (d.code(), &source[d.span().start..d.span().end]))
        .collect();
    assert_eq!(
        errors,
        [
            (GrammarSourceDiagnosticCode::MissingEquals, "rule bad"),
            (GrammarSourceDiagnosticCode::MissingAnnotatedRule, "@b"),
            (GrammarSourceDiagnosticCode::MissingAnnotatedRule, "@c"),
        ]
    );
}

#[test]
fn parse_grammar_source_preserves_rule_annotations() {
    let grammar = "\
grammar metadata
rule field @role=record-field @recover raw = name `:` type-name
rule name = [A-Za-z]+
rule type-name = `<` name `>`
end
";
    let ParsedGrammarSource {
        rules, diagnostics, ..
    } = parse_grammar_source(grammar);
    assert!(diagnostics.is_empty());
    let field = rules
        .iter()
        .find(|rule| rule.name == "field")
        .expect("field rule");

    assert_eq!(field.trivia, TriviaMode::Raw);
    assert_eq!(
        field.annotations,
        vec![
            RuleAnnotation::new("role", Some("record-field")),
            RuleAnnotation::flag("recover"),
        ]
    );
    assert_eq!(field.annotation_value("role"), Some("record-field"));
    assert!(field.annotation("recover").is_some());
    assert_eq!(
        field
            .annotations_named("role")
            .map(|annotation| annotation.value())
            .collect::<Vec<_>>(),
        vec![Some("record-field")]
    );
}

#[test]
fn parse_grammar_source_reports_missing_equals() {
    let grammar = "grammar broken\nrule bad-rule no equals here\nrule good = `ok`\nend\n";
    let ParsedGrammarSource {
        rules, diagnostics, ..
    } = parse_grammar_source(grammar);
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].name, "good");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].code(),
        GrammarSourceDiagnosticCode::MissingEquals
    );
}

#[test]
fn parse_grammar_source_reports_missing_rule_keyword() {
    let grammar = "grammar broken\nnot-a-rule = `a`\nrule good = `ok`\nend\n";
    let ParsedGrammarSource {
        rules, diagnostics, ..
    } = parse_grammar_source(grammar);
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].name, "good");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].code(),
        GrammarSourceDiagnosticCode::MissingRuleKeyword
    );
}

#[test]
fn parse_grammar_source_reports_empty_name_and_body() {
    let grammar = "grammar oops\nrule  = `a`\nrule x =\nend\n";
    let ParsedGrammarSource { diagnostics, .. } = parse_grammar_source(grammar);
    let codes = diagnostics
        .iter()
        .map(GrammarSourceDiagnostic::code)
        .collect::<Vec<_>>();
    assert_eq!(
        codes,
        vec![
            GrammarSourceDiagnosticCode::EmptyName,
            GrammarSourceDiagnosticCode::EmptyBody,
        ]
    );
}

#[test]
fn parse_grammar_source_reports_duplicate_rule_names() {
    let grammar = "grammar dup\nrule x = `a`\nrule x = `b`\nend\n";
    let ParsedGrammarSource {
        rules, diagnostics, ..
    } = parse_grammar_source(grammar);
    assert_eq!(rules.len(), 1);
    let parse = parse_rules(&rules, "x", "a", 0).expect("first rule wins");
    assert_eq!(parse.matched().unwrap().text(), "a");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].code(),
        GrammarSourceDiagnosticCode::DuplicateName
    );
}

#[test]
fn parse_grammar_source_reports_bad_rule_annotation_modifier() {
    let grammar = "grammar bad\nrule x @role= = `a`\nrule y = `b`\nend\n";
    let ParsedGrammarSource {
        rules, diagnostics, ..
    } = parse_grammar_source(grammar);
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].name, "y");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].code(),
        GrammarSourceDiagnosticCode::UnknownRuleModifier
    );
}

#[test]
fn parse_grammar_source_does_not_use_annotation_equals_as_rule_separator() {
    let grammar = "grammar bad\nrule x @role=definition\nrule y = `b`\nend\n";
    let ParsedGrammarSource {
        rules, diagnostics, ..
    } = parse_grammar_source(grammar);
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].name, "y");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].code(),
        GrammarSourceDiagnosticCode::MissingEquals
    );
}

#[test]
fn duplicate_programmatic_declarations_are_rejected() {
    let rule = SourceAuthoredRule::new("x", RuleExpression::literal("x"));
    let source = ParsedGrammarSource {
        rules: vec![rule.clone(), rule],
        ..Default::default()
    };
    let Err(GrammarError::ValidationFailed { diagnostics, .. }) = Grammar::from_source(&source)
    else {
        panic!("duplicate rule should fail validation")
    };
    assert_eq!(
        diagnostics[0].code(),
        GrammarSourceDiagnosticCode::DuplicateName
    );
}

#[test]
fn compile_checks_source_and_links_before_matching() {
    for (text, name, code) in [
        (
            "grammar broken\nrule x = `a`\nrule x = `b`",
            Some("broken"),
            GrammarSourceDiagnosticCode::DuplicateName,
        ),
        (
            "rule x = `a`\noops",
            None,
            GrammarSourceDiagnosticCode::MissingRuleKeyword,
        ),
        (
            "rule x = missing",
            None,
            GrammarSourceDiagnosticCode::UnknownRule,
        ),
        (
            "grammar a extends",
            None,
            GrammarSourceDiagnosticCode::InvalidHeader,
        ),
        (
            "grammar a\ngrammar b",
            Some("a"),
            GrammarSourceDiagnosticCode::InvalidHeader,
        ),
    ] {
        let Err(GrammarError::ValidationFailed {
            grammar,
            diagnostics,
        }) = Grammar::compile(text)
        else {
            panic!("expected rejection of {text}");
        };
        assert_eq!(grammar, name);
        assert_eq!(diagnostics[0].code(), code);
    }
    assert!(matches!(
        Grammar::compile("grammar child extends base"),
        Err(GrammarError::MissingParent {
            grammar: "child",
            parent: "base"
        })
    ));
    let g = Grammar::compile("grammar valid\nrule x = `a`").unwrap();
    assert_eq!(g.name(), Some("valid"));
    assert!(g.parser().parse("x", "a", 0).is_ok());
}

#[test]
fn parse_grammar_source_accepts_equals_in_literal_body() {
    let grammar = "grammar ops\nrule equals = `=`\nend\n";
    let ParsedGrammarSource {
        rules, diagnostics, ..
    } = parse_grammar_source(grammar);
    assert!(diagnostics.is_empty());
    let parse = parse_rules(&rules, "equals", "=", 0).expect("equals literal");
    assert_eq!(parse.matched().unwrap().text(), "=");
}

#[test]
fn parse_grammar_source_preserves_full_span_without_trailing_newline() {
    let grammar = "rule bad with no equals";
    let ParsedGrammarSource { diagnostics, .. } = parse_grammar_source(grammar);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].code(),
        GrammarSourceDiagnosticCode::MissingEquals
    );
    // The span must cover the full trimmed line, not drop the last byte.
    assert_eq!(diagnostics[0].span(), Span::new(0, grammar.len()));
}

#[test]
fn parse_grammar_source_action_survives_literal_arrow_in_body() {
    // The rule body contains a literal `=>` token *before* the real
    // transform separator. A naive split on the first `=>` would split
    // inside the literal; we must derive the action from the parsed
    // Transform expression instead.
    let grammar = "grammar tiny\n\
                   rule arrow = `=>` => emit-arrow(value: name)\n\
                   rule name = [A-Za-z]+\n\
                   end\n";
    let ParsedGrammarSource {
        rules, diagnostics, ..
    } = parse_grammar_source(grammar);
    assert!(diagnostics.is_empty());
    let arrow_rule = rules
        .iter()
        .find(|rule| rule.name == "arrow")
        .expect("arrow rule");
    let action = arrow_rule.action.as_ref().expect("emit-arrow action");
    assert_eq!(action.name, "emit-arrow");
    assert_eq!(
        action.args,
        vec![GrammarActionArg::new(
            "value",
            GrammarActionTerm::Capture { rule: "name" }
        )]
    );
}

#[test]
fn raw_rule_does_not_skip_internal_whitespace() {
    let grammar = "grammar tiny\nrule pair raw = `(` `)`\nend\n";
    let rules = test_rules(grammar);
    assert!(matches!(rules[0].trivia, TriviaMode::Raw));
    // No whitespace between `(` and `)`: matches.
    let parse = parse_rules(&rules, "pair", "()", 0).expect("()");
    assert_eq!(parse.matched().unwrap().text(), "()");
    // Whitespace between: raw rule's Literal does not skip trivia, so the
    // inner `)` literal fails.
    parse_rules(&rules, "pair", "( )", 0).expect_err("space rejected");
}

#[test]
fn non_raw_rule_skips_internal_whitespace() {
    let grammar = "grammar tiny\nrule pair = `(` `)`\nend\n";
    let rules = test_rules(grammar);
    assert!(matches!(rules[0].trivia, TriviaMode::Default));
    // Default trivia mode skips whitespace before each literal.
    let parse = parse_rules(&rules, "pair", "( )", 0).expect("space accepted");
    assert_eq!(parse.matched().unwrap().text(), "( )");
}

#[test]
fn raw_rule_matches_strings_with_until_delimiter() {
    let grammar = "grammar tiny\n\
                   rule string-literal raw = `\"` until(`\"`) `\"`\n\
                   end\n";
    let rules = test_rules(grammar);
    let parse =
        parse_rules(&rules, "string-literal", "\"hello world\"", 0).expect("string literal");
    assert_eq!(parse.matched().unwrap().text(), "\"hello world\"");
}

#[test]
fn raw_rule_modifier_unknown_modifier_diagnostic() {
    let grammar = "grammar oops\nrule foo bogus = `a`\nrule good = `b`\nend\n";
    let ParsedGrammarSource {
        rules, diagnostics, ..
    } = parse_grammar_source(grammar);
    // Rules with an unknown modifier are skipped entirely so that no
    // garbage rule named "foo bogus" leaks into lookup.
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].name, "good");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].code(),
        GrammarSourceDiagnosticCode::UnknownRuleModifier
    );
}

#[test]
fn raw_root_rejects_trailing_region_whitespace() {
    let grammar = "grammar tiny\nrule pair raw = `(` `)`\nend\n";
    let rules = test_rules(grammar);
    // Raw root rules do not let trailing whitespace slide; the trailing
    // spaces are unconsumed input and must produce an EndOfRegion error.
    let error = parse_rules(&rules, "pair", "()   ", 0).expect_err("trailing whitespace");
    assert_eq!(
        error.expected,
        vec![ExpectedFragment::EndOfRegion],
        "expected EndOfRegion, got {:?}",
        error.expected
    );
    assert_eq!(error.span.start, 2, "should point at the trailing space");
}

#[test]
fn raw_rule_failure_span_points_at_internal_whitespace() {
    let grammar = "grammar tiny\nrule pair raw = `(` `)`\nend\n";
    let rules = test_rules(grammar);
    // Inside a raw rule, the missing-literal failure should land on the
    // unexpected whitespace itself, not on a non-whitespace character past
    // any trivia skip.
    let error = parse_rules(&rules, "pair", "( )", 0).expect_err("interior space");
    assert_eq!(error.span.start, 1, "should point at the space");
    assert_eq!(error.span.end, 2);
}

#[test]
fn inspect_region_raw_root_reports_trailing_trivia() {
    // The raw root contract also applies to the report-oriented API:
    // inspect_region returns the matched root *and* a complete-region
    // failure pointing at the unconsumed trailing whitespace.
    let grammar = "grammar tiny\nrule pair raw = `(` `)`\nend\n";
    let rules = test_rules(grammar);
    let report = inspect_rules(&rules, "pair", "()   ", 0);
    let root = report.matched().expect("root matched");
    assert_eq!(root.text(), "()");
    let error = report.errors.first().expect("trailing trivia rejected");
    assert_eq!(error.expected, vec![ExpectedFragment::EndOfRegion]);
    assert_eq!(error.span.start, 2);
}

#[test]
fn cut_prevents_fallthrough_after_match() {
    let grammar = "grammar tiny\nrule x = ^`a` `b` | `c`\nend\n";
    let rules = test_rules(grammar);
    // No cut hit: the c alternative is still reachable.
    let parse = parse_rules(&rules, "x", "c", 0).expect("c branch");
    assert_eq!(parse.matched().unwrap().text(), "c");

    // Cut fires after matching `a`; `b` then fails and the choice does
    // not fall through to `c`. The expected fragment should be `b`, not `c`.
    let error = parse_rules(&rules, "x", "a", 0).expect_err("a without b");
    assert!(
        error
            .expected
            .iter()
            .any(|fragment| matches!(fragment, ExpectedFragment::Literal("b"))),
        "expected `b` in {:?}",
        error.expected,
    );
    assert!(
        !error
            .expected
            .iter()
            .any(|fragment| matches!(fragment, ExpectedFragment::Literal("c"))),
        "should not fall through to `c` in {:?}",
        error.expected,
    );
}

#[test]
fn cut_inside_optional_does_not_bubble() {
    let grammar = "grammar tiny\nrule x = (^`a` `b`)? `c`\nend\n";
    let rules = test_rules(grammar);
    // `a` matches, cut fires, then `b` fails. The Optional swallows the
    // committed failure, so `c` still matches.
    let parse = parse_rules(&rules, "x", "c", 0).expect("optional skipped");
    assert_eq!(parse.matched().unwrap().text(), "c");
}

#[test]
fn cut_inside_one_or_more_does_not_bubble() {
    // A committed failure inside the required first match of a
    // repetition must not abort the enclosing choice. After matching
    // `a` and failing `b`, the outer choice should still fall through
    // to the `a` alternative.
    let grammar = "grammar tiny\nrule x = (^`a` `b`)+ | `a`\nend\n";
    let rules = test_rules(grammar);
    let parse = parse_rules(&rules, "x", "a", 0).expect("falls through to `a`");
    assert_eq!(parse.matched().unwrap().text(), "a");
}

#[test]
fn cut_inside_lookahead_does_not_bubble() {
    // Positive lookahead is non-consuming; a committed failure inside
    // the predicate must not commit the enclosing choice.
    let grammar = "grammar tiny\nrule x = &(^`a` `b`) `c` | `a`\nend\n";
    let rules = test_rules(grammar);
    // After cut matches `a` and `b` fails inside the lookahead, the
    // committed flag is cleared and the choice falls through to `a`.
    let parse = parse_rules(&rules, "x", "a", 0).expect("falls through to `a`");
    assert_eq!(parse.matched().unwrap().text(), "a");
}

#[test]
fn cut_round_trips_in_display() {
    let expr = RuleExpression::cut(RuleExpression::literal("a"));
    assert_eq!(alloc::format!("{expr}"), "^`a`");
}

#[test]
fn positive_lookahead_accepts_without_consuming() {
    let grammar = "grammar tiny\n\
                   rule pair = &name name\n\
                   rule name = [A-Za-z]+\n\
                   end\n";
    let rules = test_rules(grammar);
    let parse = parse_rules(&rules, "pair", "hello", 0).expect("name lookahead");
    assert_eq!(parse.matched().unwrap().text(), "hello");
    // The positive lookahead leaves no children of its own; only the
    // captured `name` should remain.
    assert_eq!(
        parse
            .matched()
            .unwrap()
            .children()
            .filter(|child| child.is_rule("name"))
            .count(),
        1
    );
}

#[test]
fn negative_lookahead_rejects_match_and_reports_fragment() {
    let grammar = "grammar tiny\n\
                   rule item = !`end` name\n\
                   rule name = [A-Za-z]+\n\
                   end\n";
    let rules = test_rules(grammar);
    parse_rules(&rules, "item", "begin", 0).expect("non-end name");
    let error = parse_rules(&rules, "item", "end", 0).expect_err("end rejected");
    assert!(
        error
            .expected
            .iter()
            .any(|fragment| matches!(fragment, ExpectedFragment::NegativeLookahead)),
        "got {:?}",
        error.expected
    );
}

#[test]
fn negative_lookahead_does_not_consume() {
    let grammar = "grammar tiny\n\
                   rule both = !`x` name `!`?\n\
                   rule name = [A-Za-z]+\n\
                   end\n";
    let rules = test_rules(grammar);
    let parse = parse_rules(&rules, "both", "foo!", 0).expect("foo with bang");
    assert_eq!(parse.matched().unwrap().text(), "foo!");
}

#[test]
fn lookahead_round_trips_in_display() {
    let expr = RuleExpression::and(RuleExpression::rule("name"));
    assert_eq!(alloc::format!("{expr}"), "&name");
    let expr = RuleExpression::not(RuleExpression::literal("end"));
    assert_eq!(alloc::format!("{expr}"), "!`end`");
    let expr = RuleExpression::not(RuleExpression::choice(vec![
        RuleExpression::literal("a"),
        RuleExpression::literal("b"),
    ]));
    assert_eq!(alloc::format!("{expr}"), "!(`a` | `b`)");
}

#[test]
fn character_class_handles_trailing_dash() {
    assert!(character_class_contains("A-Z?-", '?'));
    assert!(character_class_contains("A-Z?-", '-'));
    assert!(character_class_contains("A-Z?-", 'A'));
    assert!(character_class_contains("A-Z?-", 'Z'));
    assert!(!character_class_contains("A-Z?-", '_'));
    // base_loko style: trailing dash inside larger class.
    assert!(character_class_contains("A-Za-z0-9_?-", '-'));
    assert!(character_class_contains("A-Za-z0-9_?-", '_'));
    assert!(character_class_contains("A-Za-z0-9_?-", 'x'));
    assert!(!character_class_contains("A-Za-z0-9_?-", '$'));
}

#[test]
fn character_class_supports_negation() {
    assert!(!character_class_contains("^a-z", 'a'));
    assert!(!character_class_contains("^a-z", 'm'));
    assert!(character_class_contains("^a-z", 'A'));
    assert!(character_class_contains("^a-z", '0'));
}

#[test]
fn character_classes_accept_unicode_scalar_literals_and_ranges() {
    let ParsedGrammarSource {
        rules, diagnostics, ..
    } = parse_grammar_source(r"rule name raw = [a-\u{7a}\u{C0}-Ö\u{10000}-\u{EFFFF}\u{5d}]+");
    assert!(diagnostics.is_empty());
    let text = "azÀÖ𐀀\u{effff}]";
    let parsed = parse_rules(&rules, "name", text, 0).unwrap();
    assert_eq!(parsed.matched().unwrap().span().end, text.len());
    for bad in ["A", "×", "\u{ffff}", "\u{f0000}"] {
        assert!(parse_rules(&rules, "name", bad, 0).is_err(), "{bad}");
    }
    assert!(!character_class_contains(r"^\u{0}-\u{20}", '\n'));
    assert!(character_class_contains(r"\\u{41}", '\\'));
    assert!(!character_class_contains(r"\\u{41}", 'A'));
}

#[test]
fn malformed_scalar_escapes_are_grammar_errors() {
    for escape in [
        r"\u{}",
        r"\u{1",
        r"\u{+1}",
        r"\u{zz}",
        r"\u{0000000}",
        r"\u{d800}",
        r"\u{110000}",
    ] {
        let source = alloc::format!("rule broken = [a-{escape}]");
        let ParsedGrammarSource {
            rules, diagnostics, ..
        } = parse_grammar_source(&source);
        assert!(rules.is_empty(), "{escape}");
        assert_eq!(diagnostics[0].code().as_str(), "invalid-expression");
    }
}

#[test]
fn character_class_supports_escapes() {
    assert!(character_class_contains(r"\]", ']'));
    assert!(character_class_contains(r"\-", '-'));
    assert!(character_class_contains(r"\\", '\\'));
    assert!(character_class_contains(r"\n", '\n'));
    assert!(character_class_contains(r"\t", '\t'));
    assert!(!character_class_contains(r"\]", '['));
}

#[test]
fn rule_error_reports_the_farthest_failure() {
    // The repetition stops before the broken `x`, so the rule itself
    // fails expecting `end` there; the source stopped matching after
    // that `x`, where an item's `;` was expected. A failure inside the
    // lookahead or the raw `word` token is not counted.
    let rules = test_rules(
        "grammar t\n\
         rule root = `begin` item* `end`\n\
         rule item = `x` !`?` word? `;`\n\
         rule word raw = [a-c]+\n\
         end\n",
    );
    let source = "begin x; x end";
    let error = Grammar::unchecked(rules).diagnose("root", source, 0, 0);
    assert_eq!(error.span, Span::new(11, 14));
    assert!(error.expected.contains(&ExpectedFragment::Literal(";")));
    assert!(!error.expected.contains(&ExpectedFragment::Literal("?")));
    assert!(
        !error
            .expected
            .iter()
            .any(|expected| matches!(expected, ExpectedFragment::CharacterClass(_)))
    );
    assert!(error.expected.contains(&ExpectedFragment::Rule("word")));
}

#[test]
fn character_class_supports_ascii_shorthands() {
    assert!(character_class_contains(r"\d", '5'));
    assert!(!character_class_contains(r"\d", 'x'));
    assert!(!character_class_contains(r"\d", 'd'));
    assert!(character_class_contains(r"\D", 'x'));
    assert!(!character_class_contains(r"\D", '5'));
    assert!(character_class_contains(r"\w", '_'));
    assert!(character_class_contains(r"\w", 'a'));
    assert!(character_class_contains(r"\w", '0'));
    assert!(!character_class_contains(r"\w", ' '));
    assert!(!character_class_contains(r"\W", 'W'));
    assert!(character_class_contains(r"\s", ' '));
    assert!(character_class_contains(r"\s", '\t'));
    assert!(!character_class_contains(r"\s", 's'));
    assert!(!character_class_contains(r"\S", ' '));
}

#[test]
fn character_class_preserves_existing_grammars() {
    // `[$A-Za-z_]` from base_loko `name` rule.
    assert!(character_class_contains("$A-Za-z_", '$'));
    assert!(character_class_contains("$A-Za-z_", 'a'));
    assert!(character_class_contains("$A-Za-z_", 'Z'));
    assert!(character_class_contains("$A-Za-z_", '_'));
    assert!(!character_class_contains("$A-Za-z_", '0'));
    // `[A-Za-z]` and `[0-9]` from records and calculator.
    assert!(character_class_contains("A-Za-z", 'q'));
    assert!(character_class_contains("0-9", '5'));
    assert!(!character_class_contains("0-9", 'a'));
}

#[test]
fn reused_parser_matches_fresh_parser_across_failures() {
    let grammar = "grammar tiny\n\
                   rule pair = name `:` type-name\n\
                   rule name = [A-Za-z_]+\n\
                   rule type-name = `<` name `>`\n\
                   end\n";
    let rules = test_rules(grammar);
    let compiled = Grammar::unchecked(rules);

    // Lookup parity.
    for rule in compiled.rules() {
        assert!(compiled.rule(rule.name).is_some(), "rule {}", rule.name);
    }
    assert!(compiled.rule("missing").is_none());

    let mut parser = compiled.parser();
    for input in ["radius: <integer>", "", "radius: <integer> trail"] {
        let fresh = compiled.parser().inspect("pair", input, 100);
        assert_eq!(parser.inspect("pair", input, 100), fresh);
        assert_eq!(parser.parse("pair", input, 100), fresh.into_result());
    }
}

#[test]
fn span_cover_and_intersect() {
    let lhs = Span::new(5, 10);
    let rhs = Span::new(8, 14);

    assert_eq!(lhs.cover(rhs), Span::new(5, 14));
    assert_eq!(rhs.cover(lhs), Span::new(5, 14));
    assert_eq!(lhs.intersect(rhs), Some(Span::new(8, 10)));
    assert_eq!(rhs.intersect(lhs), Some(Span::new(8, 10)));

    let disjoint = Span::new(10, 12);
    assert_eq!(lhs.intersect(disjoint), None, "touching half-open spans");
    assert_eq!(disjoint.intersect(lhs), None);

    let nested = Span::new(6, 9);
    assert_eq!(lhs.intersect(nested), Some(nested));
}

#[test]
fn descendants_in_span_returns_contained_nodes() {
    let grammar = "grammar tiny\nrule pair = name `:` name\nrule name = [A-Za-z]+\nend\n";
    let rules = test_rules(grammar);
    let parse = parse_rules(&rules, "pair", "alpha: beta", 0).expect("pair parse");

    let root = parse.matched().unwrap();
    let names: Vec<_> = root
        .walk()
        .filter(|n| n.is_rule("name") && Span::new(0, 5).contains_span(n.span()))
        .map(|n| n.text())
        .collect();
    assert_eq!(names, vec!["alpha"]);
}

#[test]
fn path_to_offset_walks_to_smallest_covering_node() {
    let grammar = "grammar tiny\nrule pair = name `:` name\nrule name = [A-Za-z]+\nend\n";
    let rules = test_rules(grammar);
    let parse = parse_rules(&rules, "pair", "alpha: beta", 0).expect("pair parse");

    let path: Vec<_> = parse.matched().unwrap().path_to_offset(8).collect();
    assert!(!path.is_empty(), "8 should be inside the second name");
    assert_eq!(path[0].name(), Some("pair"));
    let last = path.last().expect("non-empty path");
    assert!(
        last.is_rule("name") || last.element().kind.role() == SyntaxRole::CharacterClass,
        "deepest node should be inside the name token, got {:?}",
        last.element().kind
    );
    assert!(last.text().contains('e') || last.text().contains('b'));

    let outside = parse
        .matched()
        .unwrap()
        .path_to_offset(parse.matched().unwrap().span().end + 1);
    assert_eq!(outside.count(), 0);
}

#[test]
fn line_column_at_byte_offset_reports_1_based_positions() {
    let source = "abc\ndef\nghi";
    assert_eq!(line_column_at_byte_offset(source, 0), (1, 1));
    assert_eq!(line_column_at_byte_offset(source, 2), (1, 3));
    assert_eq!(line_column_at_byte_offset(source, 3), (1, 4)); // the newline itself
    assert_eq!(line_column_at_byte_offset(source, 4), (2, 1));
    assert_eq!(line_column_at_byte_offset(source, 9), (3, 2));
    // Clamped past the end.
    assert_eq!(line_column_at_byte_offset(source, source.len() + 5), (3, 4));
}

#[test]
fn grammar_source_diagnostic_code_round_trips_as_str() {
    for code in [
        GrammarSourceDiagnosticCode::MissingRuleKeyword,
        GrammarSourceDiagnosticCode::MissingEquals,
        GrammarSourceDiagnosticCode::EmptyName,
        GrammarSourceDiagnosticCode::EmptyBody,
        GrammarSourceDiagnosticCode::DuplicateName,
    ] {
        assert!(!code.as_str().is_empty());
        assert!(!code.message().is_empty());
    }
}

#[test]
fn default_trivia_policy_skips_whitespace_and_slash_comments() {
    let grammar = "grammar tiny\nrule pair = `a` `b`\nend\n";
    let compiled = Grammar::compile(grammar).unwrap();
    assert_eq!(compiled.trivia_policy(), TriviaPolicy::Default);

    let parse = compiled
        .parser()
        .parse("pair", "// lead\n  a // mid\n b // tail", 0)
        .expect("default trivia skips whitespace and // comments");
    assert_eq!(parse.matched().unwrap().text(), "a // mid\n b");
}

#[test]
fn custom_hash_comments_are_retained_as_trivia() {
    let grammar = "\
grammar hash_lang
rule trivia raw = [\\s] | hash-comment
rule hash-comment raw = `#` [^\\n]*
rule pair = name `:` name
rule name = [A-Za-z_]+
end
";
    let rules = test_rules(grammar);
    let compiled = Grammar::unchecked(rules);
    assert_eq!(
        compiled.trivia_policy(),
        TriviaPolicy::Rule(TRIVIA_RULE_NAME)
    );

    let source = "# leading\n alpha # mid\n : # after colon\n beta # trailing";
    let tree = compiled.parser().parse("pair", source, 0).unwrap();
    assert_eq!(tree.root().walk().filter(|n| n.is_rule("name")).count(), 2);
    assert!(tree.root().find_rule("trivia").is_none());
    assert!(tree.root().find_rule("hash-comment").is_none());
    assert!(
        tree.root()
            .leaves()
            .filter(|n| matches!(n.element().kind, SyntaxKind::Trivia { .. })
                && n.text().starts_with('#'))
            .map(|n| n.text())
            .eq(["# leading", "# mid", "# after colon", "# trailing"])
    );

    // Default `//` comments are NOT skipped under the custom `#` trivia rule.
    let err = compiled
        .parser()
        .parse("pair", "// not a comment\nalpha: beta", 0)
        .expect_err("// comment must be rejected when custom trivia only handles #");
    assert_eq!(err.span, Span::new(0, 2));
}

#[test]
fn custom_sql_dash_comment_trivia() {
    let grammar = "\
grammar sql_like
rule trivia raw = [\\s] | line-comment
rule line-comment raw = `--` [^\\n]*
rule query = `select` ident `from` ident
rule ident = [A-Za-z_]+
end
";
    let compiled = Grammar::compile(grammar).unwrap();
    let parse = compiled
        .parser()
        .parse(
            "query",
            "-- header\nselect -- cols\n name from -- tbl\n users -- end",
            0,
        )
        .expect("SQL -- comments should be skipped");
    let idents: Vec<&str> = parse
        .matched()
        .unwrap()
        .walk()
        .filter(|node| node.is_rule("ident"))
        .collect::<Vec<_>>()
        .into_iter()
        .map(|node| node.text())
        .collect();
    assert_eq!(idents, vec!["name", "users"]);
}

#[test]
fn custom_block_comment_trivia() {
    let grammar = "\
grammar block_lang
rule trivia raw = [\\s] | block-comment
rule block-comment raw = `/*` until(`*/`) `*/`
rule pair = `a` `b`
end
";
    let compiled = Grammar::compile(grammar).unwrap();
    let parse = compiled
        .parser()
        .parse(
            "pair",
            "/* lead */ a /* mid 1 *//* mid 2 */ b /* tail */",
            0,
        )
        .expect("/* ... */ block comments should be skipped");
    assert_eq!(
        parse.matched().unwrap().text(),
        "a /* mid 1 *//* mid 2 */ b"
    );

    // Unterminated block comment does not match `trivia` and fails cleanly.
    let err = compiled
        .parser()
        .parse("pair", "/* unterminated a b", 0)
        .expect_err("unterminated block comment must fail");
    assert_eq!(err.span, Span::new(0, 2));
}

#[test]
fn whitespace_only_trivia_rejects_comments() {
    let grammar = "\
grammar ws_only
rule trivia raw = [\\s]+
rule pair = `a` `b`
end
";
    let compiled = Grammar::compile(grammar).unwrap();
    let parse = compiled
        .parser()
        .parse("pair", " \t\n a \r\n b \t", 0)
        .expect("whitespace-only trivia skips whitespace");
    assert_eq!(parse.matched().unwrap().text(), "a \r\n b");

    let err = compiled
        .parser()
        .parse("pair", "a // comment\n b", 0)
        .expect_err("whitespace-only trivia must not skip // comments");
    assert_eq!(err.span, Span::new(2, 4));
}

#[test]
fn trivia_policy_none_disables_skipping_for_non_raw_rules() {
    let grammar = "grammar strict\nrule pair = `(` `)`\nend\n";
    let compiled = Grammar::compile(grammar)
        .unwrap()
        .with_trivia_policy(TriviaPolicy::None);
    assert_eq!(compiled.trivia_policy(), TriviaPolicy::None);

    compiled
        .parser()
        .parse("pair", "()", 0)
        .expect("adjacent literals match with TriviaPolicy::None");
    let err = compiled
        .parser()
        .parse("pair", "( )", 0)
        .expect_err("space between literals must fail under TriviaPolicy::None");
    assert_eq!(err.span, Span::new(1, 2));
}

#[test]
fn trivia_policy_custom_rule_name_via_builder() {
    let grammar = "\
grammar ohm_style
rule space raw = [\\s] | `;` [^\\n]*
rule pair = `a` `b`
end
";
    let compiled = Grammar::compile(grammar)
        .unwrap()
        .with_trivia_policy(TriviaPolicy::Rule("space"));
    assert_eq!(compiled.trivia_policy(), TriviaPolicy::Rule("space"));

    let parse = compiled
        .parser()
        .parse("pair", "; lisp comment\n a ; mid\n b", 0)
        .expect("custom named trivia rule `space` should skip ; comments");
    assert_eq!(parse.matched().unwrap().text(), "a ; mid\n b");
}

#[test]
fn custom_trivia_is_inherited_and_overridable_across_extends() {
    let parent_src = "\
grammar parent
rule trivia raw = [\\s] | `#` [^\\n]*
rule pair = `a` `b`
end
";
    let parent = Grammar::compile(parent_src).unwrap();

    // Child without its own trivia rule inherits parent's `#` comment trivia.
    let child_inherit = Grammar::unchecked_child(
        test_rules("grammar child extends parent\nrule triple = pair `c`\nend\n"),
        &parent,
    );
    assert_eq!(
        child_inherit.trivia_policy(),
        TriviaPolicy::Rule(TRIVIA_RULE_NAME)
    );
    child_inherit
        .parser()
        .parse("triple", "# lead\n a # mid\n b # more\n c", 0)
        .expect("child inherits parent trivia rule");

    // Child overrides trivia to `--` comments; the override governs even inside
    // inherited rule `pair`.
    let child_override = Grammar::unchecked_child(
        test_rules(
            "grammar child extends parent\n\
             rule trivia raw := [\\s] | `--` [^\\n]*\n\
             end\n",
        ),
        &parent,
    );
    child_override
        .parser()
        .parse("pair", "-- lead\n a -- mid\n b", 0)
        .expect("child trivia override applies inside inherited parent rule");
    child_override
        .parser()
        .parse("pair", "# old comment\n a b", 0)
        .expect_err("parent's # comment trivia is replaced by child's override");

    // Child composes parent's trivia with `super.trivia` to add block comments.
    let child_compose = Grammar::unchecked_child(
        test_rules(
            "grammar child extends parent\n\
             rule trivia raw := super.trivia | `/*` until(`*/`) `*/`\n\
             end\n",
        ),
        &parent,
    );
    child_compose
        .parser()
        .parse("pair", "# hash\n /* block */ a /* mid */ # mid2\n b", 0)
        .expect("child can extend parent trivia using super.trivia");
}

#[test]
fn nullable_and_cyclic_trivia_rules_terminate_safely() {
    // Nullable star rule: matches zero or more chars; must not spin.
    let star_grammar = "\
grammar nullable_star
rule trivia raw = ([\\s] | `#` [^\\n]*)*
rule pair = `a` `b`
end
";
    let star_compiled = Grammar::compile(star_grammar).unwrap();
    star_compiled
        .parser()
        .parse("pair", "# hi\n a  b", 0)
        .expect("nullable star trivia terminates cleanly");
    star_compiled
        .parser()
        .parse("pair", "x", 0)
        .expect_err("non-matching input terminates cleanly");

    // Purely optional trivia rule that can match zero width.
    let opt_grammar = "\
grammar nullable_opt
rule trivia raw = [x]?
rule pair = `(` `)`
end
";
    let opt_compiled = Grammar::compile(opt_grammar).unwrap();
    opt_compiled
        .parser()
        .parse("pair", "xx(x)x", 0)
        .expect("optional trivia consumes x and stops at zero progress");

    // Direct self-cycle in trivia rule must not overflow stack or spin.
    let cyclic_grammar = "\
grammar cyclic_trivia
rule trivia raw = trivia
rule pair = `(` `)`
end
";
    let cyclic_compiled = Grammar::compile(cyclic_grammar).unwrap();
    cyclic_compiled
        .parser()
        .parse("pair", "()", 0)
        .expect("cyclic trivia fails cleanly without recursing infinitely");

    // Non-`raw` trivia rule must not recursively invoke trivia skipping.
    let non_raw_trivia = "\
grammar non_raw_trivia
rule trivia = [\\s] | `#` [^\\n]*
rule pair = `a` `b`
end
";
    let non_raw_compiled = Grammar::compile(non_raw_trivia).unwrap();
    non_raw_compiled
        .parser()
        .parse("pair", " # c\n a # c2\n b", 0)
        .expect("non-raw trivia runs in raw mode internally");

    // Missing trivia rule name skips nothing without panicking.
    let missing_trivia = Grammar::compile("grammar missing\nrule pair = `(` `)`\nend\n")
        .unwrap()
        .with_trivia_policy(TriviaPolicy::Rule("does-not-exist"));
    missing_trivia
        .parser()
        .parse("pair", "()", 0)
        .expect("missing custom trivia rule skips nothing");
    missing_trivia
        .parser()
        .parse("pair", "( )", 0)
        .expect_err("missing custom trivia rule does not skip whitespace");
}

#[test]
fn raw_rules_still_bypass_custom_trivia() {
    let grammar = "\
grammar mixed_raw
rule trivia raw = [\\s] | `#` [^\\n]*
rule doc = token `:` token
rule token = token-raw
rule token-raw raw = `[` [a-z]+ `]`
end
";
    let compiled = Grammar::compile(grammar).unwrap();
    compiled
        .parser()
        .parse("doc", "# hi\n [abc] # mid\n : # gap\n [def]", 0)
        .expect("custom trivia works between wrapped raw tokens");
    compiled
        .parser()
        .parse("doc", "[# nope\nabc] : [def]", 0)
        .expect_err("raw rule must not skip custom # trivia internally");
    compiled
        .parser()
        .parse("token-raw", "# lead\n [abc]", 0)
        .expect_err("raw root rule must not skip leading custom trivia");
}

#[test]
fn recovering_parse_and_rule_error_honor_custom_trivia() {
    let grammar = "\
grammar rec_hash
rule trivia raw = [\\s] | `#` [^\\n]*
rule items = item*
rule item = `item` name `;`
rule name = [a-z]+
end
";
    let compiled = Grammar::compile(grammar).unwrap();
    let source = "# lead\nitem one;\n???\n# mid\nitem two;\n# tail";
    let report = compiled.parser().parse_repetition("items", source, 0);
    let matched: Vec<&str> = report
        .root()
        .walk()
        .filter(|node| node.is_rule("name"))
        .map(|node| node.text())
        .collect();
    assert_eq!(matched, vec!["one", "two"]);
    assert_eq!(report.errors.len(), 1);

    let err = compiled.diagnose("item", "# comment\nitem 123;", 0, 0);
    assert_eq!(err.span, Span::new(15, 18));
}

#[test]
fn override_and_extend_operators_parse_and_match() {
    let base = parse_grammar_source(
        "\
grammar base
rule trivia raw = [\\s] | `#` [^\\n]*
rule expr = number | ident
rule number = [0-9]+
rule ident = [a-z]+
end
",
    );
    let mid = parse_grammar_source(
        "\
grammar mid extends base
rule trivia raw += `/*` until(`*/`) `*/`
rule expr @role=expr += hex
rule hex raw = `0` [x] [0-9a-fA-F]+
end
",
    );
    let leaf = parse_grammar_source(
        "\
grammar leaf extends mid
rule expr += bin
rule bin raw = `0` [b] [01]+
rule ident := [a-z_] [a-z0-9_]*
end
",
    );

    assert_eq!(mid.rules[0].definition_kind, RuleDefinitionKind::Extend);
    assert_eq!(mid.rules[1].definition_kind, RuleDefinitionKind::Extend);
    assert_eq!(mid.rules[1].annotation_value("role"), Some("expr"));
    assert_eq!(leaf.rules[2].definition_kind, RuleDefinitionKind::Override);

    let compiled = Grammar::resolve_target(&[leaf, base, mid], "leaf")
        .expect("three-level inheritance stack resolves cleanly");

    // `+=` extends ordered choice across all three levels (`bin | hex | number | ident`).
    assert_eq!(
        compiled
            .parser()
            .parse("expr", "/* c */ # h\n 0b1010", 0)
            .expect("leaf bin extension and extended trivia")
            .matched()
            .unwrap()
            .text(),
        "0b1010"
    );
    assert_eq!(
        compiled
            .parser()
            .parse("expr", "0xDEAD", 0)
            .expect("mid hex extension")
            .matched()
            .unwrap()
            .text(),
        "0xDEAD"
    );
    assert_eq!(
        compiled
            .parser()
            .parse("expr", "42", 0)
            .expect("base number fallback")
            .matched()
            .unwrap()
            .text(),
        "42"
    );
    // `:=` overrode `ident` in `leaf` to allow digits and underscores.
    assert_eq!(
        compiled
            .parser()
            .parse("expr", "foo_1", 0)
            .expect("leaf ident override")
            .matched()
            .unwrap()
            .text(),
        "foo_1"
    );
}

#[test]
fn override_and_extend_unknown_super_rule_rejected() {
    let base = parse_grammar_source("grammar base\nrule a = `a`\nend\n");
    let bad_override =
        parse_grammar_source("grammar child extends base\nrule missing := `x`\nend\n");
    let bad_extend = parse_grammar_source("grammar child extends base\nrule missing += `x`\nend\n");

    let base_compiled = Grammar::from_source(base.clone()).unwrap();
    let override_err = checked_child(bad_override.rules.clone(), &base_compiled)
        .expect_err("`:=` targeting missing parent rule must fail");
    assert_eq!(
        override_err.iter().map(|d| d.code()).collect::<Vec<_>>(),
        vec![GrammarSourceDiagnosticCode::UnknownSuperRule]
    );

    let extend_err = Grammar::resolve_stack(&[base, bad_extend])
        .expect_err("`+=` targeting missing parent rule must fail in resolve_stack");
    match extend_err {
        GrammarError::ValidationFailed {
            grammar,
            diagnostics,
        } => {
            assert_eq!(grammar, Some("child"));
            assert_eq!(
                diagnostics.iter().map(|d| d.code()).collect::<Vec<_>>(),
                vec![GrammarSourceDiagnosticCode::UnknownSuperRule]
            );
        }
        other => panic!("expected ValidationFailed, got {other:?}"),
    }

    // Root grammar without parent using `:=` also reports UnknownSuperRule.
    let Err(GrammarError::ValidationFailed { diagnostics, .. }) =
        Grammar::compile("grammar lonely\nrule a := `a`\nend\n")
    else {
        panic!("override requires a parent")
    };
    assert_eq!(
        diagnostics[0].code(),
        GrammarSourceDiagnosticCode::UnknownSuperRule
    );
}

#[test]
fn direct_and_effective_rules_report_provenance_across_multi_level_chain() {
    let base = parse_grammar_source(
        "\
grammar base
rule alpha = `a`
rule beta = `b`
rule gamma = `g`
end
",
    );
    let mid = parse_grammar_source(
        "\
grammar mid extends base
rule delta = `d`
rule beta := `B`
end
",
    );
    let leaf = parse_grammar_source(
        "\
grammar leaf extends mid
rule epsilon = `e`
rule gamma := `G`
rule beta += `b2`
end
",
    );

    let leaf_compiled =
        Grammar::resolve_target(&[base, mid, leaf], "leaf").expect("three-level chain resolves");

    // Inheritance chain is base-first.
    let chain_names: Vec<Option<&str>> = leaf_compiled
        .inheritance_chain()
        .into_iter()
        .map(Grammar::name)
        .collect();
    assert_eq!(chain_names, vec![Some("base"), Some("mid"), Some("leaf")]);
    assert_eq!(leaf_compiled.parent().and_then(Grammar::name), Some("mid"));

    // Direct rules keep exact declaration order in `leaf` and exclude inherited rules.
    let direct_names: Vec<&str> = leaf_compiled
        .direct_rules()
        .iter()
        .map(|rule| rule.name)
        .collect();
    assert_eq!(direct_names, vec!["epsilon", "gamma", "beta"]);
    assert!(leaf_compiled.direct_rule("epsilon").is_some());
    assert!(leaf_compiled.direct_rule("alpha").is_none());
    assert!(leaf_compiled.direct_rule("delta").is_none());

    // Effective rules keep base-first order with overrides in-place and new rules appended.
    let effective = leaf_compiled.effective_rules();
    let effective_names: Vec<&str> = effective.iter().map(|entry| entry.rule.name).collect();
    assert_eq!(
        effective_names,
        vec!["alpha", "beta", "gamma", "delta", "epsilon"]
    );

    // `alpha`: inherited from grandparent (`base`, depth 2).
    let alpha = leaf_compiled.effective_rule("alpha").expect("alpha");
    assert_eq!(alpha.resolution, EffectiveRuleResolution::Inherited);
    assert_eq!(alpha.owner_depth, 2);
    assert_eq!(alpha.owner_grammar, Some("base"));
    assert_eq!(alpha.overridden, None);

    // `delta`: inherited from parent (`mid`, depth 1).
    let delta = leaf_compiled.effective_rule("delta").expect("delta");
    assert_eq!(delta.resolution, EffectiveRuleResolution::Inherited);
    assert_eq!(delta.owner_depth, 1);
    assert_eq!(delta.owner_grammar, Some("mid"));
    assert_eq!(delta.overridden, None);

    // `beta`: extended in `leaf`, overriding `mid`'s override (depth 1).
    let beta = leaf_compiled.effective_rule("beta").expect("beta");
    assert_eq!(beta.resolution, EffectiveRuleResolution::Override);
    assert_eq!(beta.owner_depth, 0);
    assert_eq!(beta.owner_grammar, Some("leaf"));
    let beta_overridden = beta.overridden.expect("beta overrides mid");
    assert_eq!(beta_overridden.owner_depth, 1);
    assert_eq!(beta_overridden.owner_grammar, Some("mid"));

    // `gamma`: overridden in `leaf`, overriding `base` directly (depth 2).
    let gamma = leaf_compiled.effective_rule("gamma").expect("gamma");
    assert_eq!(gamma.resolution, EffectiveRuleResolution::Override);
    assert_eq!(gamma.owner_depth, 0);
    assert_eq!(gamma.owner_grammar, Some("leaf"));
    let gamma_overridden = gamma.overridden.expect("gamma overrides base");
    assert_eq!(gamma_overridden.owner_depth, 2);
    assert_eq!(gamma_overridden.owner_grammar, Some("base"));

    // `epsilon`: direct new rule introduced in `leaf`.
    let epsilon = leaf_compiled.effective_rule("epsilon").expect("epsilon");
    assert_eq!(epsilon.resolution, EffectiveRuleResolution::Direct);
    assert_eq!(epsilon.owner_depth, 0);
    assert_eq!(epsilon.owner_grammar, Some("leaf"));
    assert_eq!(epsilon.overridden, None);
}

#[test]
fn resolve_stack_reports_inheritance_errors_and_preserves_order() {
    // Out-of-order valid stack preserves input order.
    let child = parse_grammar_source("grammar child extends base\nrule b = `b`\nend\n");
    let base = parse_grammar_source("grammar base\nrule a = `a`\nend\n");
    let resolved = Grammar::resolve_stack(&[child.clone(), base.clone()])
        .expect("out-of-order stack resolves");
    assert_eq!(resolved[0].name(), Some("child"));
    assert_eq!(resolved[1].name(), Some("base"));

    // Missing grammar header name.
    let unnamed = parse_grammar_source("rule a = `a`\n");
    assert_eq!(
        Grammar::resolve_stack(&[unnamed]),
        Err(GrammarError::MissingGrammarName { index: 0 })
    );

    // Duplicate grammar name.
    assert_eq!(
        Grammar::resolve_stack(&[base.clone(), base.clone()]),
        Err(GrammarError::DuplicateGrammarName { name: "base" })
    );

    // Missing parent grammar.
    assert_eq!(
        Grammar::resolve_stack(&[child]),
        Err(GrammarError::MissingParent {
            grammar: "child",
            parent: "base",
        })
    );

    // Self-inheritance cycle.
    let self_cycle = parse_grammar_source("grammar loop extends loop\nrule a = `a`\nend\n");
    assert_eq!(
        Grammar::resolve_stack(&[self_cycle]),
        Err(GrammarError::InheritanceCycle {
            chain: vec!["loop", "loop"],
        })
    );

    // Multi-grammar cycle.
    let a = parse_grammar_source("grammar a extends b\nrule r = `a`\nend\n");
    let b = parse_grammar_source("grammar b extends c\nrule r = `b`\nend\n");
    let c = parse_grammar_source("grammar c extends b\nrule r = `c`\nend\n");
    let cycle_err = Grammar::resolve_stack(&[a, b, c]).expect_err("cycle must fail");
    assert_eq!(
        cycle_err,
        GrammarError::InheritanceCycle {
            chain: vec!["b", "c", "b"],
        }
    );
    assert!(alloc::format!("{cycle_err}").contains("b -> c -> b"));

    // Unknown target grammar.
    assert_eq!(
        Grammar::resolve_target(&[base], "missing"),
        Err(GrammarError::UnknownGrammar { name: "missing" })
    );

    // Source diagnostic surfaces as ValidationFailed.
    let malformed = parse_grammar_source("grammar broken\nnot-a-rule\nend\n");
    match Grammar::resolve_stack(&[malformed]) {
        Err(GrammarError::ValidationFailed {
            grammar,
            diagnostics,
        }) => {
            assert_eq!(grammar, Some("broken"));
            assert_eq!(
                diagnostics.iter().map(|d| d.code()).collect::<Vec<_>>(),
                vec![GrammarSourceDiagnosticCode::MissingRuleKeyword]
            );
        }
        other => panic!("expected ValidationFailed, got {other:?}"),
    }

    // Cross-grammar parametric arity mismatch surfaces as ValidationFailed.
    let param_base = parse_grammar_source("grammar pbase\nrule pair<x, y> = x y\nend\n");
    let param_child =
        parse_grammar_source("grammar pchild extends pbase\nrule root = pair<`a`>\nend\n");
    match Grammar::resolve_stack(&[param_base, param_child]) {
        Err(GrammarError::ValidationFailed {
            grammar,
            diagnostics,
        }) => {
            assert_eq!(grammar, Some("pchild"));
            assert_eq!(
                diagnostics.iter().map(|d| d.code()).collect::<Vec<_>>(),
                vec![GrammarSourceDiagnosticCode::ParametricRuleArityMismatch]
            );
        }
        other => panic!("expected ValidationFailed, got {other:?}"),
    }
}

#[test]
fn parametric_calls_require_the_declared_arity_even_without_validation() {
    for definition in ["take<`a`, `b`>", "take<>", "take"] {
        let source = alloc::format!("rule root = {definition}\nrule take<x> = `a`\n");
        let rules = test_rules(&source);
        assert!(parse_rules(&rules, "root", "a", 0).is_err(), "{definition}");
        assert!(parse_rules(&rules, "take", "a", 0).is_err());
    }
}

#[test]
fn parametric_calls_respect_rule_boundaries() {
    // An inner cut cannot suppress the caller's fallback, on either success or failure.
    for body in ["^x", "^x `!`"] {
        let grammar = alloc::format!("rule root = token<`a`> `?` | `a`\nrule token<x> = {body}\n");
        let rules = test_rules(&grammar);
        assert!(parse_rules(&rules, "root", "a", 0).is_ok(), "{body}");
    }
}

#[test]
fn parametric_calls_use_the_targets_trivia_and_exclusions() {
    let rules = test_rules("rule root = pair<[0-9]>\nrule pair<x> raw = x `!`\n");
    assert!(parse_rules(&rules, "root", "1 !", 0).is_err());

    let mut rules = test_rules("rule root raw = pair<[0-9]>\nrule pair<x> = x `!`\n");
    assert!(parse_rules(&rules, "root", " 1 !", 0).is_ok());
    rules[1].excluded_text.push("1 !");
    assert!(parse_rules(&rules, "root", " 1 !", 0).is_err());
}

#[test]
fn parametric_memo_separates_same_inner_call_with_different_bindings() {
    let rules = test_rules(
        "rule root = wrap<`!`> | wrap<`?`>\nrule wrap<x> = inner<x>\nrule inner<y> = y\n",
    );
    assert!(parse_rules(&rules, "root", "?", 0).is_ok());
}

#[test]
fn parametric_cycles_fail_only_the_recursive_path() {
    for body in ["loop<x>", "other<x>", "loop<(x x)>"] {
        let grammar = alloc::format!(
            "rule root = loop<`!`> | `?`\nrule loop<x> = {body}\nrule other<y> = loop<y>\n"
        );
        let rules = test_rules(&grammar);
        let error = parse_rules(&rules, "root", "!", 17).unwrap_err();
        assert_eq!(error.span, Span::new(17, 18));
        assert!(parse_rules(&rules, "root", "?", 0).is_ok());
    }
}

#[test]
fn parametric_recursion_can_consume_input_and_nest_finite_arguments() {
    let rules = test_rules(
        "rule root = chain<id<id<[0-9]>>, `,`>\nrule chain<x, sep> = x (sep chain<x, sep>)?\nrule id<t> = t\n",
    );
    let input = "1,2,3,4,5,6,7,8,9,1,2,3,4,5,6,7,8,9,1,2,3,4,5,6,7,8";
    assert!(parse_rules(&rules, "root", input, 0).is_ok());
}

#[test]
fn composed_rule_signature_cannot_invalidate_inherited_calls() {
    let base =
        parse_grammar_source("grammar base\nrule pair<x> = x x\nrule root = pair<[0-9]>\nend");
    let child = parse_grammar_source("grammar child extends base\nrule pair<x, y> := x y\nend");
    let Err(GrammarError::ValidationFailed { diagnostics, .. }) =
        Grammar::resolve_target(&[base, child], "child")
    else {
        panic!("incompatible signature accepted")
    };
    assert_eq!(
        diagnostics[0].code(),
        GrammarSourceDiagnosticCode::ParametricRuleArityMismatch
    );
}

#[test]
fn validation_checks_nested_references_after_composition() {
    let base = Grammar::compile("rule use<x> = x\nrule token = [a-z]").unwrap();
    let rules = test_rules(
        "rule ordinary = missing\nrule nested = use<(&missing | token)>\nrule application = missing<token>\nrule parent = super.missing\nrule bare = use\nrule shadow<use> = use\n",
    );
    let grammar = Grammar::unchecked_child(rules.clone(), &base);
    let errors = grammar.validate();
    let codes: Vec<_> = errors.iter().map(|d| d.code().as_str()).collect();
    assert_eq!(
        codes,
        [
            "unknown-rule",
            "unknown-rule",
            "unknown-rule",
            "unknown-super-rule",
            "parametric-rule-arity-mismatch"
        ]
    );
    for (error, rule) in errors.iter().zip(&rules) {
        assert!(rule.source_span.contains_span(error.span()));
        assert_eq!(
            Some(error.span()),
            rule.fragment_span(error.reference().unwrap())
        );
    }
    assert!(checked_child(rules, &base).is_err());
}

#[test]
fn validation_does_not_resolve_an_inherited_reference_against_a_child() {
    let parent = Grammar::unchecked(test_rules("rule inherited = missing"));
    let child = Grammar::unchecked_child(test_rules("rule missing = [a-z]"), &parent);
    let errors = child.validate();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].code().as_str(), "unknown-rule");
}

#[test]
fn recovery_requires_the_first_item_for_plus_even_at_eof() {
    let grammar =
        Grammar::compile("rule many = item*\nrule some = item+\nrule item = [a-z]\n").unwrap();
    for source in ["", "  // empty", "// λ\n"] {
        let report = grammar
            .parser()
            .parse_repetition_with("some", source, 17, || panic!("no skipped input"));
        let end = 17 + source.len();
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].span, Span::new(end, end));
        let mut items = report
            .matched()
            .unwrap()
            .children()
            .filter(|n| n.element().kind.role() != SyntaxRole::Trivia);
        let missing = items.next().unwrap();
        assert_eq!(missing.element().kind, SyntaxKind::Missing { rule: "item" });
        assert_eq!(missing.span(), Span::new(end, end));
        assert!(missing.text().is_empty());
        assert!(items.next().is_none());
        assert_eq!(
            report
                .root()
                .leaves()
                .map(|n| n.text())
                .collect::<alloc::string::String>(),
            source
        );
        assert!(
            grammar
                .parser()
                .parse_repetition("many", source, 17)
                .errors
                .is_empty()
        );
    }
}

#[test]
fn recovery_preserves_skipped_unicode_and_ignores_zero_width_resyncs() {
    let grammar = Grammar::compile("rule root = item*\nrule item = [0-9]?\n").unwrap();
    let report = grammar.parser().parse_repetition("root", "  é🐾2", 10);
    let children: Vec<_> = report
        .root()
        .find_rule("root")
        .unwrap()
        .children()
        .filter(|child| child.element().kind.role() != SyntaxRole::Trivia)
        .collect();
    assert_eq!(report.errors.len(), 1);
    assert_eq!(children.len(), 2);
    assert_eq!(children[0].element().kind.role(), SyntaxRole::RecoveryError);
    assert_eq!(children[0].text(), "é🐾");
    assert_eq!(children[0].span(), Span::new(12, 18));
    assert_eq!(children[1].text(), "2");
}

#[test]
fn recovery_uses_local_helpers_and_entry_grammars_trivia() {
    let parent = Grammar::compile("rule root = item+\nrule item local = [a] `!`\n").unwrap();
    let grammar = Grammar::unchecked_child(
        test_rules("rule item := [b]\nrule trivia raw = [#]\n"),
        &parent,
    );
    let report = grammar.parser().parse_repetition("root", "#a!#a;#a!", 30);
    assert_eq!(report.errors.len(), 1);
    assert_eq!(report.errors[0].span, Span::new(35, 36));
    assert!(
        report.errors[0]
            .expected
            .contains(&ExpectedFragment::Literal("!"))
    );
    let children: Vec<_> = report
        .root()
        .find_rule("root")
        .unwrap()
        .children()
        .filter(|child| child.element().kind.role() != SyntaxRole::Trivia)
        .collect();
    assert_eq!(children.len(), 3);
    assert_eq!(children[0].text(), "a!");
    assert_eq!(children[2].text(), "a!");
}

#[test]
fn repeated_diagnostics_preserve_absolute_spans_after_multibyte_prefixes() {
    let grammar = Grammar::compile(
        "rule file = item*
         rule item = `λ` `;`",
    )
    .unwrap();
    let input = "λ;λ,λ;λ)λ;";
    let report = grammar.parser().parse_repetition("file", input, 17);
    assert_eq!(report.errors.len(), 2);
    for (error, start) in report.errors.iter().zip([3, 9]) {
        assert_eq!(error.span, Span::new(17 + start + 2, 17 + start + 3));
        assert_eq!(error, &grammar.diagnose("item", input, start, 17));
        assert!(error.expected.contains(&ExpectedFragment::Literal(";")));
    }
}

#[test]
fn error_positions_are_bounded_utf8_offsets() {
    let rules = test_rules("rule root = [0-9]");
    let grammar = Grammar::unchecked(rules.clone());
    for (position, expected) in [(1, Span::new(10, 12)), (99, Span::new(12, 12))] {
        assert_eq!(grammar.diagnose("root", "é", position, 10).span, expected);
    }
}

#[test]
fn an_empty_inline_item_satisfies_a_required_repetition_once() {
    for item in ["[a]?", "![a]"] {
        let source = alloc::format!("rule file = item+\nrule item inline = {item}");
        let grammar = Grammar::compile(&source).unwrap();
        let mut parser = grammar.parser();
        for input in ["", "   "] {
            let tree = parser.parse_repetition_with("file", input, 100, || panic!("valid"));
            assert!(tree.errors.is_empty());
            assert_eq!(tree.matched().unwrap().text(), input);
            assert_eq!(
                tree.root()
                    .leaves()
                    .map(|n| n.text())
                    .collect::<alloc::string::String>(),
                input
            );
            assert_eq!(tree.metrics.rule_attempts, 1);
        }
    }
}

#[test]
fn recovery_preserves_raw_item_boundaries_and_nullable_first_matches() {
    let grammar = Grammar::compile("rule root = item+\nrule item raw = [a ]?\n").unwrap();
    for input in ["", "a a "] {
        let strict = grammar.parser().parse("root", input, 4).unwrap();
        let recovered = grammar.parser().parse_repetition("root", input, 4);
        assert!(recovered.errors.is_empty());
        assert_eq!(recovered.root(), strict.root());
    }
}

#[test]
fn class_contents_never_split_grammar_expressions() {
    for (expression, input) in [
        ("[|]", "|"),
        ("[=>]", ">"),
        ("[<] [>]", "<>"),
        ("[(] | [)]", "("),
        (r"[\] |]", "|"),
        ("[\u{60}|]", "|"),
        ("pair<[,], [|]>", ",|"),
        ("pair<[<], [>]>", "<>"),
    ] {
        let grammar = alloc::format!("rule root = {expression}\nrule pair<a, b> = a b\n");
        let ParsedGrammarSource {
            rules, diagnostics, ..
        } = parse_grammar_source(&grammar);
        assert!(diagnostics.is_empty(), "{expression}: {diagnostics:?}");
        assert!(
            parse_rules(&rules, "root", input, 0).is_ok(),
            "{expression}"
        );
    }
}

#[test]
fn printing_preserves_grouping_and_prefix_precedence() {
    for input in [
        "(`a` `b`)*",
        "!(`a` `b`)",
        "pair:(a b)",
        "(^item)?",
        "(&item)*",
        "(lhs:name)+",
        "a (b c)",
        "(a | b) | c",
        "a | (b => token)",
        "((a b)? | c)+",
        "list<(`a` `b`)+, [,]>",
    ] {
        let expression = parse_rule_expression(input);
        let displayed = alloc::format!("{expression}");
        assert_eq!(
            parse_rule_expression(&displayed),
            expression,
            "{input} printed as {displayed}"
        );
    }
}

#[test]
fn inert_transforms_preserve_direct_left_recursion() {
    for body in [
        "lhs:expr `+` number | number => sum(lhs: lhs)",
        "(lhs:expr `+` number => sum(lhs: lhs)) | number",
    ] {
        let grammar = alloc::format!("rule expr = {body}\nrule number = [0-9]");
        let rules = test_rules(&grammar);
        let parsed_tree = parse_rules(&rules, "expr", "1+2+3", 0).unwrap();
        let tree = parsed_tree.matched().unwrap();
        assert_eq!(tree.child_by_binding("lhs").unwrap().text(), "1+2");
    }
}

#[test]
fn left_recursion_obeys_ordered_choice_and_committed_failures() {
    let rules = test_rules("rule expr = [0-9] | expr `+` [0-9]");
    assert!(parse_rules(&rules, "expr", "1+2", 0).is_err());

    let rules = test_rules("rule expr = expr `+` [0-9] | ^`!` [0-9] | `!`");
    assert!(parse_rules(&rules, "expr", "!", 0).is_err());

    let rules =
        test_rules("rule root = expr | [0-9] `+`\nrule expr = expr ^`+` [0-9] | expr `+` | [0-9]");
    let error = parse_rules(&rules, "expr", "1+", 20).unwrap_err();
    assert_eq!(error.span, Span::new(22, 22));
    let parsed_tree = parse_rules(&rules, "root", "1+", 0).unwrap();
    let tree = parsed_tree.matched().unwrap();
    assert!(
        tree.walk()
            .filter(|node| node.is_rule("expr"))
            .collect::<Vec<_>>()
            .is_empty(),
        "the cut stays within expr"
    );
}

#[test]
fn malformed_action_arguments_are_never_silently_dropped() {
    for action in [
        "emit(good: value, broken)",
        "emit(value: )",
        "emit(: value)",
        "emit(data: {good: value, bad})",
        "emit(data: [ok, inner(bad)])",
        "emit(a: value,, b: value)",
        "emit(a: value, a: other)",
        "emit(meta: {a: true, a: false})",
        "emit(a: [name)",
        "emit(a: \"missing)",
    ] {
        assert!(parse_grammar_action(action).is_none(), "{action}");
        let source = alloc::format!("rule broken = [a] => {action}\nrule valid = [b]");
        let ParsedGrammarSource {
            rules, diagnostics, ..
        } = parse_grammar_source(&source);
        assert_eq!(diagnostics.len(), 1, "{action}");
        assert_eq!(diagnostics[0].code().as_str(), "invalid-action");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].name, "valid");
    }
    assert!(parse_grammar_action("emit()").is_some());
    assert!(parse_grammar_action("emit(xs: [], meta: {})").is_some());
}

#[test]
fn damaged_grammar_diagnostics_always_select_utf8_source_ranges() {
    let source = "grammar sample\r\n@role=value\r\nrule root = pair<word, `λ`> #named => build()\r\nrule pair<x, y> = x (y x)*\r\nrule word token = [a-zπ]+";
    for (start, c) in source.char_indices() {
        for replacement in ["", "🦀", "<", "]", "`", "\n", "=>"] {
            let mut edited = alloc::string::String::from(source);
            edited.replace_range(start..start + c.len_utf8(), replacement);
            let parsed = parse_grammar_source(&edited);
            for diagnostic in &parsed.diagnostics {
                let span = diagnostic.span();
                assert!(
                    edited.get(span.start..span.end).is_some(),
                    "{diagnostic:?} in {edited:?}"
                );
            }
            if let Ok(grammar) = Grammar::from_source(parsed) {
                let _ = grammar.parser().inspect("root", "aλb", 17);
                #[cfg(feature = "codegen")]
                let _ = crate::codegen::parser(&grammar, "root");
            }
        }
    }
}

#[test]
fn malformed_parameter_lists_and_missing_operands_have_source_diagnostics() {
    for line in [
        "rule bad<x, x> = x",
        "rule bad<x,,y> = x",
        "rule bad<x y> = x",
        "rule bad = `a` |",
        "rule bad = | `a`",
        "rule bad = (`a` | | `b`)",
        "rule bad = [a-z",
        "rule bad = `unclosed",
        "rule bad = (name",
        "rule bad = &",
        "rule bad = take<name,,name>",
    ] {
        let source = alloc::format!("{line}\nrule valid = [b]");
        let ParsedGrammarSource {
            rules, diagnostics, ..
        } = parse_grammar_source(&source);
        assert_eq!(diagnostics.len(), 1, "{line}");
        let span = diagnostics[0].span();
        assert!(Span::new(0, line.len()).contains_span(span), "{line}");
        assert_eq!(rules.len(), 1, "{line}");
        assert_eq!(rules[0].name, "valid");
    }
}

#[test]
fn composed_rule_dispatches_from_inherited_entry_and_recovery() {
    let base = parse_grammar_source(
        "grammar base\nrule program = expr+\nrule expr = digit\nrule digit local = [0-9]\nend",
    );
    let mid = parse_grammar_source(
        "grammar mid extends base\nrule expr += hex\nrule hex raw = `0` [x] [a-f]+\nrule pair = expr expr\nend",
    );
    let leaf = parse_grammar_source(
        "grammar leaf extends mid\nrule expr += `yes`\nrule digit := `no`\nrule original = super.expr\nend",
    );
    let g = Grammar::resolve_target(&[leaf, base, mid], "leaf").unwrap();
    let text = "yes 0xff 7";
    let parsed = g.parser().parse("program", text, 12).unwrap();
    assert_eq!(parsed.matched().unwrap().named_children().count(), 3);
    let report = g.parser().parse_repetition("program", text, 12);
    assert!(report.errors.is_empty());
    let strict = g.parser().inspect("program", text, 12);
    assert_eq!(report.root(), strict.root());
    assert!(g.parser().parse("pair", "yes yes", 0).is_ok());
    assert!(g.parser().parse("program", "no", 0).is_err());
    assert!(g.parser().parse("original", "yes", 0).is_err());
    assert!(g.parser().parse("original", "0xff", 0).is_ok());
}

#[test]
fn composed_rule_dispatch_preserves_parameters_and_checks_arity() {
    let base =
        Grammar::compile("rule root = wrap<digit>\nrule wrap<x> = x\nrule digit local = [0-9]")
            .unwrap();
    let child = checked_child(
        test_rules("rule wrap<value> := `(` value `)`\nrule digit := [a-z]"),
        &base,
    )
    .unwrap();
    assert!(child.parser().parse("root", "(7)", 0).is_ok());
    assert!(child.parser().parse("root", "(x)", 0).is_err());
    let errors = checked_child(test_rules("rule wrap := `bad`"), &child).unwrap_err();
    assert_eq!(
        errors[0].code(),
        GrammarSourceDiagnosticCode::ParametricRuleArityMismatch
    );
}

#[test]
fn calls_inside_super_keep_the_entry_grammar() {
    let base = Grammar::compile("rule expr = `(` expr `)` | [0-9]").unwrap();
    let child = checked_child(test_rules("rule expr := `yes` | super.expr"), &base).unwrap();
    assert!(child.parser().parse("expr", "(yes)", 0).is_ok());
    assert!(base.parser().parse("expr", "(yes)", 0).is_err());
}

#[test]
fn alternative_labels_parse_and_round_trip_without_creating_captures() {
    use alloc::string::ToString;
    let text = "lhs:digit `+` digit #sum | digit #atom => emit(value: lhs)";
    let expression = parse_rule_expression(text);
    assert_eq!(expression.to_string(), text);
    assert_eq!(parse_rule_expression(&expression.to_string()), expression);
    let source = alloc::format!("rule expr = {text}\nrule digit = [0-9]");
    let ParsedGrammarSource {
        rules, diagnostics, ..
    } = parse_grammar_source(&source);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let parsed_tree = parse_rules(&rules, "expr", "2+3", 0).unwrap();
    let tree = parsed_tree.matched().unwrap();
    assert_eq!(tree.children().count(), 3);
    assert_eq!(
        tree.children().next().unwrap().element().binding_name,
        Some("lhs")
    );
    assert!(tree.child_by_binding("sum").is_none());
    assert_eq!(tree.element().alternative_name, Some("sum"));
    let parsed_tree = parse_rules(&rules, "expr", "2", 0).unwrap();
    let single = parsed_tree.matched().unwrap();
    assert_eq!(single.children().count(), 1);
    assert_eq!(
        single.children().next().unwrap().element().binding_name,
        None
    );
    assert_eq!(single.element().alternative_name, Some("atom"));
    let snapshot = Grammar::unchecked(rules)
        .parser()
        .inspect("expr", "2+3", 0)
        .into_tree();
    assert_eq!(
        snapshot
            .root()
            .find_rule("expr")
            .unwrap()
            .element()
            .alternative_name,
        Some("sum")
    );
    assert_eq!(expression.alternatives().len(), 2);
}

#[test]
fn rejects_invalid_alternative_labels() {
    for body in [
        "#orphan",
        "a #",
        "a #bad!",
        "a #first #second",
        "(a #nested)*",
        "a #foo b",
    ] {
        let input = alloc::format!("rule expr = {body}");
        let ParsedGrammarSource { diagnostics, .. } = parse_grammar_source(&input);
        assert!(!diagnostics.is_empty(), "{body}");
    }
    let ParsedGrammarSource { diagnostics, .. } =
        parse_grammar_source("rule root = [a] #same | [b] #same");
    assert_eq!(diagnostics[0].code().as_str(), "duplicate-alternative");
}

#[test]
fn labeled_left_recursion_tracks_seed_and_each_growth() {
    let rules = test_rules(
        "rule expr = lhs:expr `+` digit #add | expr `-` digit #subtract | digit #atom\nrule digit = [0-9]",
    );
    let parsed_tree = parse_rules(&rules, "expr", "1+2-3", 0).unwrap();
    let root = parsed_tree.matched().unwrap();
    assert_eq!(root.element().alternative_name, Some("subtract"));
    let add = &root.children().next().unwrap();
    assert_eq!(add.element().alternative_name, Some("add"));
    let seed = add.child_by_binding("lhs").unwrap();
    assert_eq!(seed.element().alternative_name, Some("atom"));
    assert_eq!(seed.text(), "1");
}

#[test]
fn labels_survive_applied_rule_memoization_and_backtracking() {
    let rules = test_rules(
        "rule root = pair<[0-9]> `!` #first | pair<[0-9]> `?` #second\nrule pair<x> = x x #double",
    );
    let report = inspect_rules(&rules, "root", "12?", 0);
    assert!(report.metrics.memo_hits > 0);
    let root = report.matched().unwrap();
    assert_eq!(root.element().alternative_name, Some("second"));
    assert_eq!(root.children().count(), 2);
    assert_eq!(
        root.children().next().unwrap().element().alternative_name,
        Some("double")
    );
    assert_eq!(root.children().next().unwrap().text(), "12");
}

#[test]
fn named_alternatives_follow_extension_order_and_stop_at_replacement() {
    let base =
        parse_grammar_source("grammar base\nrule root = item+ #items\nrule item = [0-9] #digit");
    let mid = parse_grammar_source("grammar mid extends base\nrule item += [a-z] #letter");
    let leaf = parse_grammar_source("grammar leaf extends mid\nrule item += [!] #bang");
    let grammar = Grammar::resolve_target(&[base, mid, leaf], "leaf").unwrap();
    let labels = grammar.named_alternatives("item");
    let origins: Vec<_> = labels
        .iter()
        .map(|a| (a.name, a.owner_depth, a.owner_grammar))
        .collect();
    assert_eq!(
        origins,
        [
            ("bang", 0, Some("leaf")),
            ("letter", 1, Some("mid")),
            ("digit", 2, Some("base"))
        ]
    );
    let report = grammar.parser().parse_repetition("root", "!%a7", 0);
    assert_eq!(report.errors.len(), 1);
    let root = report.root().find_rule("root").unwrap();
    assert_eq!(root.element().alternative_name, Some("items"));
    assert!(root.children().map(|n| n.element().alternative_name).eq([
        Some("bang"),
        None,
        Some("letter"),
        Some("digit")
    ]));

    let duplicate = test_rules("rule item += [x] #digit");
    let errors = checked_child(duplicate, &grammar).unwrap_err();
    assert_eq!(
        errors[0].code(),
        GrammarSourceDiagnosticCode::DuplicateAlternative
    );
    let replacement = test_rules("rule item := [1-9] #digit");
    let child = checked_child(replacement, &grammar).unwrap();
    assert_eq!(child.named_alternatives("item").len(), 1);
}

#[test]
fn labeling_a_grouped_choice_keeps_direct_left_recursion() {
    let rules = test_rules("rule expr = (expr `+` [0-9] | [0-9]) #sum");
    let parsed_tree = parse_rules(&rules, "expr", "1+2", 0).unwrap();
    let root = parsed_tree.matched().unwrap();
    assert_eq!(root.element().alternative_name, Some("sum"));
    assert_eq!(
        root.children().next().unwrap().element().alternative_name,
        Some("sum")
    );
}

#[test]
fn inherited_entry_uses_composed_rules_but_super_selects_the_previous_body() {
    let base = parse_grammar_source(
        "grammar base\nrule root = outer\nrule outer = inner\nrule inner = [a]",
    );
    let child = parse_grammar_source(
        "grammar child extends base\nrule outer := super.outer [!]\nrule inner := [b]",
    );
    let grammar = Grammar::resolve_target(&[base, child], "child").unwrap();
    let parsed_tree = grammar.parser().parse("root", "b!", 0).unwrap();
    let root = parsed_tree.matched().unwrap();
    assert_eq!(
        root.children()
            .next()
            .unwrap()
            .children()
            .next()
            .unwrap()
            .name(),
        Some("outer")
    );
    assert!(grammar.parser().parse("root", "a!", 0).is_err());
}

#[test]
fn explicit_override_required_even_when_the_rule_is_inherited_indirectly() {
    let base = Grammar::compile("rule item = [a]").unwrap();
    let mid = Grammar::unchecked_child(vec![], &base);
    let errors = checked_child(test_rules("rule item = [b]"), &mid).unwrap_err();
    assert_eq!(errors[0].code().as_str(), "implicit-override");
    let ParsedGrammarSource { diagnostics, .. } = parse_grammar_source("rule item open = [a]");
    assert_eq!(
        diagnostics[0].code(),
        GrammarSourceDiagnosticCode::UnknownRuleModifier
    );
}

#[test]
fn slots_survive_overrides_and_declarations_follow_their_layer() {
    let mut g = Grammar::compose(
        parse_grammar_source(
            "grammar base
             rule root = value | other
             rule value = [a]
             rule other = [b]
             end",
        ),
        [],
    )
    .unwrap();
    let root = g.effective_rule("root").unwrap().declaration_id;
    let value = g.rule_id("value").unwrap();
    let original = g.effective_rule_by_id(value).unwrap().declaration_id;

    g.push_layer(parse_grammar_source(
        "grammar middle extends base
         rule extra = [x]
         end",
    ))
    .unwrap();
    let extra = g.rule_id("extra").unwrap();
    g.push_layer(parse_grammar_source(
        "grammar leaf extends middle
         rule value := [c]
         end",
    ))
    .unwrap();
    let current = g.effective_rule_by_id(value).unwrap();
    let replacement = current.declaration_id;
    assert_ne!(original, replacement);
    assert_eq!(g.rule_id("value"), Some(value));
    assert_eq!(g.effective_rule("root").unwrap().declaration_id, root);
    assert_eq!(current.overridden.unwrap().owner_depth, 2);
    assert_eq!(
        g.declaration(original),
        Some(current.overridden.unwrap().rule)
    );
    assert_eq!(g.declaration(replacement), g.direct_rule("value"));
    assert!(g.parser().parse("root", "c", 0).is_ok());
    for entry in g.effective_rules() {
        assert_eq!(g.effective_rule_by_id(entry.id), Some(entry));
    }

    assert!(g.pop_layer());
    assert!(g.declaration(replacement).is_none());
    assert_eq!(
        g.effective_rule_by_id(value).unwrap().declaration_id,
        original
    );
    assert!(g.pop_layer());
    assert!(g.effective_rule_by_id(extra).is_none());
    assert!(g.parser().parse("root", "a", 0).is_ok());
}

#[test]
fn edits_preserve_original_branch_indices_and_bindings() {
    let mut g = Grammar::compose(
        parse_grammar_source(
            "grammar base
             rule helper local = [a]
             rule term = [0]
             rule atom = helper #base | [b] #gone | [q]
             end",
        ),
        [parse_grammar_source(
            "grammar middle extends base
             rule helper local := [m]
             rule atom += super.helper [!] #marked | helper #middle | term #dynamic => emit()
             end",
        )],
    )
    .unwrap();
    let atom = g.rule_id("atom").unwrap();
    let before: Vec<_> = g.alternative_ids(atom).collect();
    g.push_layer(parse_grammar_source(
        "grammar leaf extends middle
         rule helper := [x]
         rule term := [z]
         rule atom -= gone
         end",
    ))
    .unwrap();
    let ids: Vec<_> = g.alternative_ids(atom).collect();
    assert_eq!(ids, [before[0], before[1], before[2], before[3], before[5]]);
    assert_eq!(ids[4].index, 2);
    assert_ne!(ids[0].declaration, ids[3].declaration);
    assert_eq!(
        g.explain_alternative("atom", "base")
            .unwrap()
            .active
            .unwrap()
            .id,
        ids[3]
    );

    for (id, text) in ids.iter().zip(["a!", "m", "z", "a", "q"]) {
        let source = g.declaration(id.declaration).unwrap();
        let branch = &source.expression.alternatives()[id.index];
        let parsed_tree = g.parser().parse("atom", text, 0).unwrap();
        let node = parsed_tree.matched().unwrap();
        assert_eq!(node.element().alternative_name, branch.alternative_name());
        assert_eq!(node.action(&g), source.action.as_ref());
    }
    assert!(g.parser().parse("atom", "b", 0).is_err());
    assert!(g.pop_layer());
    assert!(g.alternative_ids(atom).eq(before));
}

#[test]
fn composed_choices_keep_branch_owners_without_implicit_rule_nodes() {
    let base = parse_grammar_source(
        "grammar base\nrule token local = [a]\nrule atom = token #first | [b] #second",
    );
    let middle = parse_grammar_source(
        "grammar mid extends base\nrule token local := [m]\nrule atom += super.token [!] #marked | token #middle",
    );
    let leaf = parse_grammar_source(
        "grammar leaf extends mid\nrule token := [z]\nrule atom += token #last",
    );
    let grammar = Grammar::resolve_target(&[base, middle, leaf], "leaf").unwrap();
    for (text, label) in [
        ("a", "first"),
        ("b", "second"),
        ("a!", "marked"),
        ("m", "middle"),
        ("z", "last"),
    ] {
        let parsed_tree = grammar.parser().parse("atom", text, 0).unwrap();
        let root = parsed_tree.matched().unwrap();
        assert_eq!(root.element().alternative_name, Some(label));
        assert!(!root.children().any(|node| node.is_rule("atom")));
    }
    assert_eq!(
        grammar
            .rule("atom")
            .unwrap()
            .expression
            .alternatives()
            .len(),
        5
    );
    assert_eq!(
        grammar
            .direct_rule("atom")
            .unwrap()
            .expression
            .alternatives()
            .len(),
        1
    );
}

#[test]
fn extending_a_labeled_group_keeps_its_left_recursion_and_scope() {
    let base =
        Grammar::compile("rule expr = (expr `+` digit | digit) #sum\nrule digit local = [0-9]")
            .unwrap();
    let grammar = checked_child(
        test_rules("rule expr += expr `*` [0-9] #product | [x] #variable\nrule digit := [a-z]"),
        &base,
    )
    .unwrap();
    let parsed_tree = grammar.parser().parse("expr", "1+2+3", 0).unwrap();
    let root = parsed_tree.matched().unwrap();
    assert_eq!(root.element().alternative_name, Some("sum"));
    assert_eq!(
        root.children().next().unwrap().element().alternative_name,
        Some("sum")
    );
    assert_eq!(root.children().next().unwrap().text(), "1+2");
    // The group grows before the outer choice. A product cannot restart it.
    assert!(grammar.parser().parse("expr", "1*2+3", 0).is_err());
    let product = grammar.parser().parse("expr", "1+2*3", 0).unwrap();
    assert_eq!(
        product.matched().unwrap().element().alternative_name,
        Some("product")
    );
    assert_eq!(
        product
            .matched()
            .unwrap()
            .children()
            .next()
            .unwrap()
            .element()
            .alternative_name,
        Some("sum")
    );
    let variable = grammar.parser().parse("expr", "x", 0).unwrap();
    assert_eq!(
        variable.matched().unwrap().element().alternative_name,
        Some("variable")
    );
}

#[test]
fn prepended_atoms_take_priority_over_inherited_recursive_branches() {
    let base = Grammar::compile("rule expr = expr `+` [0-9] #plus | [0-9] #number").unwrap();
    let g = checked_child(test_rules("rule expr += [x] #variable"), &base).unwrap();
    assert!(g.parser().parse("expr", "1+1", 0).is_ok());
    let report = g.parser().inspect("expr", "x+1", 0);
    let root = report.matched().unwrap();
    assert_eq!(root.element().alternative_name, Some("variable"));
    assert_eq!(root.text(), "x");
    assert!(!report.errors.is_empty());
}

#[test]
fn composing_direct_left_recursion_grows_from_inherited_seeds() {
    let parent = Grammar::compile("rule expr = expr `+` [0-9] #plus | [0-9] #number").unwrap();
    let g = checked_child(test_rules("rule expr += expr `-` [0-9] #minus"), &parent).unwrap();
    let parsed_tree = g.parser().parse("expr", "1-2+3", 0).unwrap();
    let root = parsed_tree.matched().unwrap();
    assert_eq!(root.element().alternative_name, Some("plus"));
    assert_eq!(
        root.children().next().unwrap().element().alternative_name,
        Some("minus")
    );
    assert_eq!(
        root.children()
            .next()
            .unwrap()
            .children()
            .next()
            .unwrap()
            .element()
            .alternative_name,
        Some("number")
    );
}

#[test]
fn editing_a_choice_recomputes_direct_left_recursion() {
    let base = Grammar::compile("rule expr = [0-9] #number").unwrap();
    let sums = checked_child(test_rules("rule expr += expr `+` [0-9] #plus"), &base).unwrap();
    let digits = checked_child(test_rules("rule expr -= plus"), &sums).unwrap();
    assert!(sums.parser().parse("expr", "1+2", 0).is_ok());
    assert!(digits.parser().parse("expr", "1+2", 0).is_err());
    assert!(digits.parser().parse("expr", "1", 0).is_ok());
}

#[test]
fn unchecked_composition_does_not_bind_missing_arguments() {
    let parent = Grammar::compile("rule pair<x,y> = x y").unwrap();
    let g = Grammar::unchecked_child(
        test_rules("rule root = pair<[a]>\nrule pair<item> += [z]"),
        &parent,
    );
    assert_eq!(
        g.validate()[0].code(),
        GrammarSourceDiagnosticCode::ParametricRuleArityMismatch
    );
    assert!(g.parser().parse("root", "aa", 0).is_err());
}

#[test]
fn composing_parameterized_choices_preserves_each_declared_parameter_name() {
    let parent = Grammar::compile("rule root = pair<[0-9]>\nrule pair<x> = x x #double").unwrap();
    let g = checked_child(test_rules("rule pair<item> += item `!` #marked"), &parent).unwrap();
    for (input, label) in [("44", "double"), ("7!", "marked")] {
        let parsed_tree = g.parser().parse("root", input, 0).unwrap();
        let root = parsed_tree.matched().unwrap();
        assert_eq!(
            root.children().next().unwrap().element().alternative_name,
            Some(label)
        );
    }
}

#[test]
fn extending_a_token_retains_its_policy_and_branch_actions() {
    let base = Grammar::compile("rule token raw local = [a] [b] #old => emit()").unwrap();
    let g = checked_child(test_rules("rule token += [c] [d] #new"), &base).unwrap();
    let token = g.rule("token").unwrap();
    assert!(token.local);
    assert!(token.action.is_none());
    assert!(g.parser().parse("token", "a b", 0).is_err());
    assert!(g.parser().parse("token", "c d", 0).is_err());
    let branches = token.expression.alternatives();
    assert!(matches!(branches[1], RuleExpression::Transform { .. }));
    assert_eq!(branches[1].alternative_name(), Some("old"));
    assert_eq!(
        g.parser()
            .parse("token", "ab", 0)
            .unwrap()
            .matched()
            .unwrap()
            .element()
            .alternative_name,
        Some("old")
    );
}

#[test]
fn unchecked_subtraction_cannot_mask_an_earlier_definition() {
    let mut rules = test_rules("rule item = [a]");
    rules.extend(test_rules("rule item -= missing"));
    let grammar = Grammar::unchecked(rules);
    assert_eq!(
        grammar.direct_rule("item").unwrap().definition_kind,
        RuleDefinitionKind::Define
    );
    assert!(grammar.parser().parse("item", "a", 0).is_ok());
}

#[test]
fn subtraction_without_a_target_never_calls_its_selectors() {
    let text = "rule zero = [0]\nrule item -= zero";
    let rules = test_rules(text);
    assert!(parse_rules(&rules, "item", "0", 0).is_err());

    let base = Grammar::compile("rule zero = [0]").unwrap();
    let edit = test_rules("rule item -= zero");
    for grammar in [
        Grammar::unchecked(rules),
        Grammar::unchecked_child(edit, &base),
    ] {
        assert_eq!(
            grammar.validate()[0].code(),
            GrammarSourceDiagnosticCode::UnknownSuperRule
        );
        assert_eq!(
            grammar
                .direct_rule("item")
                .unwrap()
                .expression
                .alternatives()
                .len(),
            1
        );
        assert!(
            grammar
                .rule("item")
                .unwrap()
                .expression
                .alternatives()
                .is_empty()
        );
        assert!(grammar.parser().parse("item", "0", 0).is_err());

        // A later edit must not import the selector as an inherited branch.
        let extended = Grammar::unchecked_child(test_rules("rule item += [1] #one"), &grammar);
        assert!(extended.parser().parse("item", "1", 0).is_ok());
        assert!(extended.parser().parse("item", "0", 0).is_err());
    }
}

#[test]
fn subtraction_preserves_parameter_bindings_on_surviving_branches() {
    let base = Grammar::compile("rule root = pair<[0-9]>\nrule pair<x> = x x #double | x #single")
        .unwrap();
    let g = checked_child(test_rules("rule pair<item> -= double"), &base).unwrap();
    let parsed_tree = g.parser().parse("root", "7", 0).unwrap();
    let root = parsed_tree.matched().unwrap();
    assert_eq!(
        root.children().next().unwrap().element().alternative_name,
        Some("single")
    );
    assert!(g.parser().parse("root", "77", 0).is_err());
}

#[test]
fn recovery_falls_back_to_inspection_with_multiple_surviving_branches() {
    let base =
        Grammar::compile("rule root = item+ #items | [!] #stop | [?] #help\nrule item = [a]")
            .unwrap();
    let g = checked_child(test_rules("rule root -= help"), &base).unwrap();
    for input in ["a!a", "!", "?"] {
        let mut parser = g.parser();
        assert_eq!(
            parser.parse_repetition("root", input, 0),
            parser.inspect("root", input, 0)
        );
    }
}

#[test]
fn subtracting_labels_preserves_identity_order_and_scope_across_layers() {
    let sources = [
        parse_grammar_source(
            "grammar base\nrule atom = token #a | token #b | [c] => emit()\nrule token local = [a]",
        ),
        parse_grammar_source("grammar added extends base\nrule atom += [d] #d | [e] #e"),
        parse_grammar_source("grammar gap extends added\nrule token := [z]"),
        parse_grammar_source(
            "grammar leaf extends gap\nrule atom -= a | e\nrule original = super.atom\nrule a<x> = x",
        ),
    ];
    let g = Grammar::resolve_target(&sources, "leaf").unwrap();
    let names = g.named_alternatives("atom");
    assert_eq!(
        names
            .iter()
            .map(|alt| (alt.name, alt.owner_grammar, alt.owner_depth))
            .collect::<Vec<_>>(),
        [("d", Some("added"), 2), ("b", Some("base"), 3)]
    );
    for (input, label) in [("a", Some("b")), ("c", None), ("d", Some("d"))] {
        let parsed_tree = g.parser().parse("atom", input, 0).unwrap();
        let root = parsed_tree.matched().unwrap();
        assert_eq!(root.element().alternative_name, label);
    }
    assert!(g.parser().parse("atom", "e", 0).is_err());
    assert!(g.parser().parse("original", "e", 0).is_ok());
    let next = checked_child(test_rules("rule atom += [f] #a"), &g).unwrap();
    assert_eq!(next.named_alternatives("atom")[0].name, "a");
    assert!(next.parser().parse("atom", "f", 0).is_ok());
}

#[test]
fn subtraction_rejects_invalid_selectors_and_empty_choices() {
    use GrammarSourceDiagnosticCode as Code;
    let base = Grammar::compile("rule item = [0] #zero | [1] #one").unwrap();
    for (input, code) in [
        ("rule item -= missing", Code::UnknownAlternative),
        ("rule item -= zero | zero", Code::DuplicateAlternative),
        ("rule item -= one | zero", Code::EmptyChoice),
        ("rule other -= zero", Code::UnknownSuperRule),
    ] {
        let errors = checked_child(test_rules(input), &base).unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].code(), code);
    }
    for selectors in ["zero |", "one zero", "`one`", "zero => emit()", "#zero"] {
        let source = alloc::format!("rule item -= {selectors}");
        let ParsedGrammarSource {
            diagnostics: errors,
            ..
        } = parse_grammar_source(&source);
        assert_eq!(errors[0].code(), Code::InvalidSelector);
    }
}

#[test]
fn recovery_uses_the_surviving_branch_author() {
    let base =
        Grammar::compile("rule root = [!] #stop | item+ #items\nrule item local = [a]").unwrap();
    let g = checked_child(test_rules("rule root-=stop\nrule item := [b]"), &base).unwrap();
    let report = g.parser().parse_repetition("root", "a!a", 0);
    let root = report.root().find_rule("root").unwrap();
    assert_eq!(root.element().alternative_name, Some("items"));
    assert_eq!(report.errors.len(), 1);
    assert_eq!(root.children().nth(1).unwrap().text(), "!");
}

#[test]
fn host_order_composes_independent_layers_and_anchors_super() {
    let base = parse_grammar_source("grammar base\nrule token = [a] #base");
    let first = parse_grammar_source("grammar one extends base\nrule token += [b] #one");
    let second = parse_grammar_source(
        "grammar two extends base\nrule token += [b] #two\nrule prior = super.token",
    );
    let sources = [base, first, second];
    let header_only = Grammar::resolve_target(&sources, "two").unwrap();
    let [base, first, second] = &sources;
    assert_eq!(header_only.header(), second.header);
    assert_eq!(header_only.parent().unwrap().header(), base.header);
    assert!(header_only.parser().parse("prior", "b", 0).is_err());
    let g = Grammar::compose(base, [first, second]).unwrap();
    assert_eq!(g.header(), second.header);
    assert_eq!(g.parent().unwrap().header(), first.header);
    assert_eq!(
        g.parser()
            .parse("token", "b", 0)
            .unwrap()
            .matched()
            .unwrap()
            .element()
            .alternative_name,
        Some("two")
    );
    assert_eq!(
        g.parser()
            .parse("prior", "b", 0)
            .unwrap()
            .matched()
            .unwrap()
            .children()
            .next()
            .unwrap()
            .element()
            .alternative_name,
        Some("one")
    );
    let reversed = Grammar::compose(base, [second, first]).unwrap();
    assert_eq!(
        reversed
            .parser()
            .parse("token", "b", 0)
            .unwrap()
            .matched()
            .unwrap()
            .element()
            .alternative_name,
        Some("one")
    );
    assert!(reversed.parser().parse("prior", "b", 0).is_err());
}

#[test]
fn composition_reports_the_first_invalid_layer() {
    use GrammarError as Error;
    let base = parse_grammar_source("grammar base\nrule item = [a]");
    let compose = |text| Grammar::compose(&base, [])?.push_layer(parse_grammar_source(text));
    assert!(Grammar::compose(&base, []).is_ok());
    assert!(matches!(
        compose("rule other = [b]"),
        Err(Error::MissingGrammarName { index: 1 })
    ));
    assert!(matches!(
        compose("grammar base"),
        Err(Error::DuplicateGrammarName { .. })
    ));
    assert!(matches!(
        compose("grammar next extends missing"),
        Err(Error::MissingParent { .. })
    ));
    for source in [
        "grammar bad\nrule item += ",
        "grammar bad\nrule item -= absent",
    ] {
        assert!(matches!(
            compose(source),
            Err(Error::ValidationFailed {
                grammar: Some("bad"),
                ..
            })
        ));
    }
}

#[test]
fn explanations_distinguish_removed_active_and_unknown_commands() {
    use AlternativeChangeKind::{Added, Defined, Removed};
    let base = parse_grammar_source("grammar Turtle\nrule command = [f] #forward | [w] #wait");
    let color = parse_grammar_source("grammar Color extends Turtle\nrule command += [c] #color");
    let print = parse_grammar_source("grammar Print extends Turtle\nrule command -= wait");
    let removal = print.rules[0].source_span;
    let grammar = Grammar::compose(base, [color, print]).unwrap();
    let wait = grammar.explain_alternative("command", "wait").unwrap();
    assert!(wait.active.is_none());
    assert_eq!(
        wait.changes
            .iter()
            .map(|e| (e.kind, e.owner_grammar, e.owner_depth))
            .collect::<Vec<_>>(),
        [(Defined, Some("Turtle"), 2), (Removed, Some("Print"), 0)]
    );
    assert_eq!(wait.changes[1].rule.source_span, removal);
    assert_eq!(
        wait.changes[1].rule.definition_kind,
        RuleDefinitionKind::Subtract
    );
    let color = grammar.explain_alternative("command", "color").unwrap();
    assert_eq!(color.changes.len(), 1);
    assert_eq!(color.changes[0].kind, Added);
    assert_eq!(
        color.active.unwrap(),
        grammar.named_alternatives("command")[0]
    );
    assert!(grammar.explain_alternative("command", "jump").is_none());
    assert!(grammar.explain_alternative("unknown", "color").is_none());
}

#[test]
fn identical_choices_can_have_different_removal_histories() {
    let base = parse_grammar_source("grammar Base\nrule cmd = [f] #go | [w] #wait | [p] #pause");
    let first = parse_grammar_source("grammar First\nrule cmd -= wait");
    let second = parse_grammar_source("grammar Second\nrule cmd -= pause");
    let a = Grammar::compose(&base, [&first, &second]).unwrap();
    let b = Grammar::compose(&base, [&second, &first]).unwrap();
    assert_eq!(a.named_alternatives("cmd"), b.named_alternatives("cmd"));
    for (grammar, depth) in [(&a, 1), (&b, 0)] {
        let wait = grammar.explain_alternative("cmd", "wait").unwrap();
        assert!(wait.active.is_none());
        assert_eq!(wait.changes[1].owner_grammar, Some("First"));
        assert_eq!(wait.changes[1].owner_depth, depth);
    }
}

#[test]
fn explanations_preserve_replacements_and_reintroductions() {
    use AlternativeChangeKind::{Added, Defined, Removed, Replaced};
    let grammar = Grammar::compose(
        parse_grammar_source("grammar base\nrule value = [a] #a | [b] #b"),
        [
            parse_grammar_source("grammar same\nrule value := [a] #a | [c] #c"),
            parse_grammar_source("grammar reset\nrule value := super.value"),
            parse_grammar_source("grammar restored\nrule value += [d] #a => emit()"),
            parse_grammar_source("grammar last\nrule other = value"),
        ],
    )
    .unwrap();
    let a = grammar.explain_alternative("value", "a").unwrap();
    assert_eq!(
        a.changes.iter().map(|e| e.kind).collect::<Vec<_>>(),
        [Defined, Replaced, Removed, Added]
    );
    assert_eq!(a.active.unwrap().owner_grammar, Some("restored"));
    assert_eq!(a.active.unwrap().owner_depth, 1);
    let b = grammar.explain_alternative("value", "b").unwrap();
    assert_eq!(b.changes[1].kind, Removed);
    assert_eq!(
        b.changes[1].rule.definition_kind,
        RuleDefinitionKind::Override
    );
    assert!(b.active.is_none());
    assert!(grammar.explain_alternative("other", "a").is_none());
}

#[test]
#[cfg(target_has_atomic = "ptr")]
fn inherited_labels_share_their_authored_bodies() {
    let base = parse_grammar_source("grammar base\nrule item = [a] [b] #pair");
    let layer = parse_grammar_source("grammar more\nrule item += [c] #single");
    let grammar = Grammar::compose(&base, [&layer]).unwrap();
    let inherited = grammar.named_alternatives("item")[1].expression;
    let original = grammar.parent().unwrap().named_alternatives("item")[0].expression;
    assert!(core::ptr::eq(inherited, original));
}

#[test]
fn explanations_keep_depth_and_order_across_deep_stacks() {
    let base = parse_grammar_source("grammar base\nrule item = [a] #a | [b] #b");
    let texts: Vec<_> = (0..32)
        .map(|i| alloc::format!("grammar layer{i}\nrule item := [c] #a"))
        .collect();
    let layers: Vec<_> = texts
        .iter()
        .map(|text| parse_grammar_source(text))
        .collect();
    let grammar = Grammar::compose(&base, &layers).unwrap();
    let a = grammar.explain_alternative("item", "a").unwrap();
    assert!(
        a.changes
            .iter()
            .map(|change| change.owner_depth)
            .eq((0..=32).rev())
    );
    assert_eq!(a.active.unwrap().owner_grammar, Some("layer31"));
    let b = grammar.explain_alternative("item", "b").unwrap();
    assert_eq!(b.changes.len(), 2);
    assert_eq!(b.changes[1].owner_depth, 31);
    assert!(b.active.is_none());
}

#[test]
fn failed_unchecked_edits_do_not_report_removals() {
    let base = Grammar::compile("rule value = [a] #a | [b] #b").unwrap();
    let g = Grammar::unchecked_child(test_rules("rule value -= a | missing"), &base);
    let a = g.explain_alternative("value", "a").unwrap();
    assert_eq!(a.changes.len(), 1);
    assert_eq!(a.active.unwrap().owner_grammar, None);
    assert_eq!(a.active.unwrap().owner_depth, 1);
}

#[test]
fn pushing_and_popping_layers_reuses_earlier_grammars() {
    let turtle = parse_grammar_source(
        "grammar Turtle\nrule drawing = command+\nrule command = [f] #forward | [w] #wait",
    );
    let color = parse_grammar_source("grammar Color extends Turtle\nrule command += [c] #color");
    let print = parse_grammar_source("grammar Print extends Turtle\nrule command -= wait");
    let mut g = Grammar::compose(&turtle, []).unwrap();
    let original = g.direct_rules().as_ptr();
    assert_eq!(original, turtle.rules.as_ptr());
    assert!(!g.pop_layer());
    g.push_layer(&color).unwrap();
    let colored = g.direct_rules().as_ptr();
    assert_eq!(colored, color.rules.as_ptr());
    g.push_layer(&print).unwrap();
    assert_eq!(g.header(), print.header);
    assert_eq!(g, Grammar::compose(&turtle, [&color, &print]).unwrap());
    assert!(g.parser().parse("drawing", "fcw", 0).is_err());
    assert!(
        g.explain_alternative("command", "wait")
            .unwrap()
            .active
            .is_none()
    );
    assert!(g.pop_layer());
    assert_eq!(g.header(), color.header);
    assert_eq!(g.direct_rules().as_ptr(), colored);
    assert!(g.parser().parse("drawing", "fcw", 0).is_ok());
    assert_eq!(
        g.explain_alternative("command", "wait")
            .unwrap()
            .changes
            .len(),
        1
    );
    assert!(g.pop_layer());
    assert_eq!(g.direct_rules().as_ptr(), original);
    assert!(g.explain_alternative("command", "color").is_none());
    g.push_layer(&print).unwrap();
    assert!(g.parser().parse("drawing", "f", 0).is_ok());
    assert!(g.parser().parse("drawing", "c", 0).is_err());
    assert!(g.parser().parse("drawing", "w", 0).is_err());
}

#[test]
fn failed_pushes_restore_the_full_stack() {
    let mut g = Grammar::compose(
        parse_grammar_source("grammar base\nrule item = [a] #a"),
        [parse_grammar_source("grammar more\nrule item += [b] #b")],
    )
    .unwrap();
    let before = g.clone();
    let original = g.direct_rules().as_ptr();
    for source in [
        "rule unnamed = [x]",
        "grammar base",
        "grammar bad extends missing",
        "grammar bad\nrule item += ",
        "grammar bad\nrule item -= a | b",
        "grammar bad\nrule item := missing",
        "grammar bad\nrule item += [a] #b",
    ] {
        assert!(g.push_layer(parse_grammar_source(source)).is_err());
        assert_eq!(g, before);
        assert_eq!(g.direct_rules().as_ptr(), original);
    }
}

#[test]
fn unchanged_rules_use_their_original_storage_through_multiple_layers() {
    let base = parse_grammar_source("grammar base\nrule root = item\nrule item = [a] #a");
    let extra = parse_grammar_source("grammar extra\nrule item += [b] #b");
    let empty = parse_grammar_source("grammar empty");
    let g = Grammar::compose(base, [extra, empty]).unwrap();
    let [base, extra, leaf] = g.inheritance_chain()[..] else {
        panic!("three layers")
    };
    assert!(core::ptr::eq(
        leaf.rule("root").unwrap(),
        base.direct_rule("root").unwrap()
    ));
    assert!(core::ptr::eq(
        leaf.rule("item").unwrap(),
        extra.rule("item").unwrap()
    ));
    assert_eq!(
        leaf.rules().map(|r| r.name).collect::<Vec<_>>(),
        ["root", "item"]
    );
    assert!(leaf.parser().parse("root", "b", 0).is_ok());
}

#[test]
fn dialects_can_share_sources_and_own_additional_layers() {
    let base = parse_grammar_source("grammar base\nrule root = item\nrule item = [a] #a");
    let extra = parse_grammar_source("grammar extra\nrule item += [b] #b");
    let plain = Grammar::compose(&base, []).unwrap();
    let mut extended = Grammar::compose(&base, [&extra]).unwrap();
    assert!(core::ptr::eq(
        plain.rule("root").unwrap(),
        extended.rule("root").unwrap()
    ));
    assert!(core::ptr::eq(
        extended.direct_rule("item").unwrap(),
        &extra.rules[0]
    ));
    extended
        .push_layer(parse_grammar_source("grammar final\nrule item -= a"))
        .unwrap();
    assert!(extended.parser().parse("root", "a", 0).is_err());
    assert!(plain.parser().parse("root", "a", 0).is_ok());
    assert!(extended.pop_layer());
    assert!(extended.parser().parse("root", "a", 0).is_ok());
}

#[test]
fn borrowed_dialects_can_use_a_shorter_lifetime_than_the_base() {
    fn dialect<'g>(
        base: &'g ParsedGrammarSource<'static>,
        layer: &'g ParsedGrammarSource<'g>,
    ) -> Grammar<'g> {
        Grammar::compose(base, [layer]).unwrap()
    }
    let base = parse_grammar_source("grammar base\nrule item = [a] #a");
    let text = alloc::string::String::from("grammar extra\nrule item += [b] #b");
    let extra = parse_grammar_source(&text);
    let borrowed = dialect(&base, &extra);
    let owned = Grammar::compose(
        parse_grammar_source("grammar base\nrule item = [a] #a"),
        [parse_grammar_source(&text)],
    )
    .unwrap();
    assert_eq!(borrowed, owned);
    assert_eq!(
        borrowed.explain_alternative("item", "b"),
        owned.explain_alternative("item", "b")
    );
}

#[test]
fn matched_actions_follow_the_winning_declaration_including_super() {
    let g = Grammar::compose(
        parse_grammar_source("grammar base\nrule term = [a] #same => old()"),
        [
            parse_grammar_source("grammar next extends base\nrule term := [a] #same => new()\nrule prior = super.term"),
            parse_grammar_source("grammar extra\nrule term += [b] | [c] #drop => other()"),
            parse_grammar_source("grammar strict\nrule term -= drop"),
        ],
    ).unwrap();
    assert!(g.rule("term").unwrap().action.is_none());
    for (rule, text, expected) in [
        ("term", "a", "new"),
        ("prior", "a", "old"),
        ("term", "b", "other"),
    ] {
        let parse = g.parser().parse(rule, text, 0).unwrap();
        let node = parse
            .matched()
            .unwrap()
            .walk()
            .find(|n| n.is_rule("term"))
            .unwrap();
        assert_eq!(node.action(&g).unwrap().name, expected);
        let snapshot = g.parser().inspect(rule, text, 0).into_tree();
        assert_eq!(
            snapshot.root().find_rule("term").unwrap().action(&g),
            node.action(&g)
        );
        assert!(node.children().next().unwrap().action(&g).is_none());
    }
    assert!(g.parser().parse("term", "c", 0).is_err());
}

#[test]
fn actions_survive_left_recursion_and_recovery() {
    let g = Grammar::compose(
        parse_grammar_source(
            "grammar base\nrule lines = expr+ => collect()\nrule expr = [0-9] => digit()",
        ),
        [parse_grammar_source(
            "grammar add\nrule expr += expr `+` [0-9] => add()",
        )],
    )
    .unwrap();
    let report = g.parser().parse_repetition("lines", "1+2 ? 3", 0);
    assert_eq!(report.errors.len(), 1);
    let root = report.root();
    let actions: Vec<_> = root
        .walk()
        .filter_map(|n| n.action(&g).map(|a| a.name))
        .collect();
    assert_eq!(actions, ["collect", "add", "digit", "digit"]);
}

#[test]
fn an_action_keeps_an_unlabeled_application_visible() {
    let g = Grammar::compile(
        "rule start = wrap<digit>\nrule digit = [0-9]\nrule wrap<x> = `(` value:x `)` => wrap(value: value)",
    ).unwrap();
    let parse = g.parser().parse("start", "(2)", 0).unwrap();
    let wrapper = &parse.matched().unwrap().children().next().unwrap();
    assert!(wrapper.is_rule("wrap"));
    assert_eq!(wrapper.action(&g).unwrap().name, "wrap");
    assert_eq!(wrapper.child_by_binding("value").unwrap().text(), "2");
}

#[test]
fn named_arguments_select_first_or_all_direct_children_by_binding_or_rule() {
    let grammar = Grammar::compose(parse_grammar_source(
        "grammar rows\nrule row = part (`,` part:word)* => row(all: word*, rest: part*, first: part, flag: true)\nrule part = word\nrule word = [a-z]+"
    ), []).unwrap();
    for (text, expected) in [("a,b,c", &["b", "c"][..]), ("a", &[][..])] {
        let parsed_tree = grammar.parser().parse("row", text, 0).unwrap();
        let node = parsed_tree.matched().unwrap();
        let action = node.action(&grammar).unwrap();
        assert!(node.captures(action, "missing").is_none());
        assert!(node.captures(action, "flag").is_none());
        let snapshot = grammar.parser().inspect("row", text, 0).into_tree();
        let row = snapshot.root().find_rule("row").unwrap();
        for (name, values) in [
            ("rest", expected),
            ("first", &expected[..expected.len().min(1)]),
            ("all", expected),
        ] {
            assert!(
                node.captures(action, name)
                    .unwrap()
                    .map(|n| n.text())
                    .eq(values.iter().copied())
            );
            assert!(
                row.captures(action, name)
                    .unwrap()
                    .map(|n| n.text())
                    .eq(values.iter().copied())
            );
        }
    }
}

fn assert_round_trip(region: SyntaxNode<'_, '_, '_>, source: &str, offset: usize) {
    assert_eq!(region.element().kind, SyntaxKind::Region);
    assert_eq!(region.span(), Span::new(offset, offset + source.len()));
    assert!(
        region
            .text_at(Span::new(region.span().end, region.span().end + 1))
            .is_none()
    );
    for n in region.walk() {
        assert_eq!(region.text_at(n.span()), Some(n.text()));
    }
    let mut pos = offset;
    for leaf in region.leaves() {
        assert_eq!(leaf.span(), Span::new(pos, pos + leaf.text().len()));
        pos = leaf.span().end;
    }
    assert_eq!(pos, offset + source.len());
    assert_eq!(
        region
            .leaves()
            .map(|n| n.text())
            .collect::<alloc::string::String>(),
        source
    );
}

#[test]
fn lossless_default_preserves_boundaries_comments_and_captures() {
    let g = Grammar::compile(
        "rule pair = key:word `=` value:word => pair(value: value)\nrule word = [a-z]+",
    )
    .unwrap();
    let text = "\t// π\r\n a  =// note\n b // end";
    let syntax = g.parser().parse("pair", text, 23).unwrap();
    let region = syntax.root();
    assert_round_trip(region, text, 23);
    let trivia: Vec<_> = region
        .leaves()
        .filter(|n| n.element().kind.role() == SyntaxRole::Trivia)
        .map(|n| (n.element().alternative_name.unwrap(), n.text()))
        .collect();
    assert_eq!(
        trivia,
        [
            ("whitespace", "\t"),
            ("comment", "// π"),
            ("whitespace", "\r\n "),
            ("whitespace", "  "),
            ("comment", "// note"),
            ("whitespace", "\n "),
            ("whitespace", " "),
            ("comment", "// end")
        ]
    );
    let pair = region.find_rule("pair").unwrap();
    assert_eq!(
        pair.children()
            .filter(|n| n.element().kind.role() != SyntaxRole::Trivia)
            .count(),
        3
    );
    assert_eq!(
        pair.captures(pair.action(&g).unwrap(), "value")
            .unwrap()
            .next()
            .unwrap()
            .text(),
        "b"
    );
}

#[test]
fn lossless_custom_trivia_uses_winning_layers_and_ignores_speculation() {
    let g = Grammar::compose(
        parse_grammar_source("grammar base\nrule trivia raw = [\\s]+ #space\nrule pair = (`a` `x`) | (`a` quoted)\nrule quoted = token\nrule token raw = `'` [^']* `'`"),
        [parse_grammar_source("grammar extras\nrule trivia += `#` [^\\n]* #comment")],
    ).unwrap();
    let text = "# first\na # second\n '# raw'  ";
    let syntax = g.parser().parse("pair", text, 0).unwrap();
    let region = syntax.root();
    assert_round_trip(region, text, 0);
    let comments = region
        .leaves()
        .filter(|n| n.element().alternative_name == Some("comment"))
        .map(|n| n.text());
    assert!(comments.eq(["# first", "# second"]));
    assert_eq!(region.find_rule("token").unwrap().text(), "'# raw'");
}

#[test]
fn lossless_keeps_empty_regions_raw_tokens_and_failed_input() {
    let g = Grammar::compile("rule doc = item*\nrule item = `a`\nrule raw raw = `a`").unwrap();
    for (rule, text) in [
        ("doc", ""),
        ("doc", " // only"),
        ("doc", " a // gap\n @broken"),
        ("raw", "a "),
        ("item", "😢"),
    ] {
        let report = g.parser().inspect(rule, text, 10);
        assert_eq!(
            report.errors.first(),
            g.parser().parse(rule, text, 10).err().as_ref()
        );
        let root = report.root();
        assert_round_trip(root, text, 10);
        assert_eq!(
            root.leaves()
                .any(|n| n.element().kind.role() == SyntaxRole::RecoveryError),
            !report.errors.is_empty()
        );
    }
}

#[test]
fn literal_prefixes_and_quasiquotes_match_inside_raw_tokens() {
    let grammar = Grammar::compile(
        r"
        rule hex raw = `#x` [0-9a-fA-F]+
        rule scalar raw = `#\x` [0-9a-fA-F]+
        rule quasiquote = [`] hex
        rule digits = `0x` [0-9]+
    ",
    )
    .unwrap();
    for (rule, text) in [
        ("hex", "#x41"),
        ("scalar", r"#\x0664"),
        ("quasiquote", "`#x41"),
        ("digits", "0x12"),
    ] {
        let mut p = grammar.parser();
        assert_eq!(p.parse(rule, text, 17).unwrap().root().text(), text);
        p.visit(rule, text, 17, |_| {}).unwrap();
        p.reduce(rule, text, 17, &mut ()).unwrap();
    }
}

#[test]
fn keywords_follow_the_dialects_word_char_rule() {
    let base = parse_grammar_source(
        "
        grammar base
        rule keyword = name:k`if` rest?
        rule word-char raw = [A-Za-z0-9_]
        rule rest raw = [π?!]+
    ",
    );
    let mut grammar = Grammar::from_source(base).unwrap();
    let tree = grammar.parser().parse("keyword", "ifπ", 17).unwrap();
    assert_eq!(
        tree.matched()
            .unwrap()
            .child_by_binding("name")
            .unwrap()
            .text(),
        "if"
    );
    grammar
        .push_layer(parse_grammar_source(
            "
        grammar dialect extends base
        rule word-char += [π]
    ",
        ))
        .unwrap();
    assert!(grammar.parser().parse("keyword", "ifπ", 0).is_err());
    assert!(grammar.parser().parse("keyword", "if?", 0).is_ok());
    assert!(Grammar::compile("rule missing = k`if`").is_err());
}

#[test]
fn ascii_caseless_literals_preserve_spelling_and_use_explicit_boundaries() {
    let expr = parse_rule_expression("i`a | π`");
    assert_eq!(expr, RuleExpression::ascii_caseless_literal("a | π"));
    assert_eq!(alloc::format!("{expr}"), "i`a | π`");
    let g = Grammar::compile(
        "rule word = i`return` ![A-Za-z_0-9] `-`? [0-9]\nrule raw raw = i`a | π`\nrule exact = `if`",
    ).unwrap();
    let input = "  ReTuRn-1";
    let syntax = g.parser().parse("word", input, 9).unwrap();
    let root = syntax.root();
    let keyword = root
        .leaves()
        .find(|n| n.element().kind.literal() == Some("return"))
        .unwrap();
    assert_eq!(
        (keyword.text(), keyword.span()),
        ("ReTuRn", Span::new(11, 17))
    );
    assert!(g.parser().parse("word", "return1", 0).is_err());
    assert!(g.parser().parse("raw", "A | π", 0).is_ok());
    for text in [" A | π", "a | Π", "a | 🌲"] {
        assert!(g.parser().parse("raw", text, 0).is_err());
    }
    assert!(g.parser().parse("exact", "IF", 0).is_err());
}

#[test]
fn region_replay_preserves_ordered_expectations_and_offsets() {
    let rules = test_rules("rule value = `a` `b` | `a` `c` | `x`");
    let g = Grammar::unchecked(rules);
    let error = g.parser().parse("value", "a d", 90).unwrap_err();
    assert_eq!(error.span, Span::new(92, 93));
    assert_eq!(
        error.expected,
        [
            ExpectedFragment::Literal("b"),
            ExpectedFragment::Literal("c")
        ]
    );
}

#[test]
fn event_output_matches_the_tree_without_emitting_speculation() {
    let g = Grammar::compile(
        "rule trivia raw = [ ]+ #space | [!] #comment\nrule root = child `x` | part:child empty #chosen\nrule child = i`cat`\nrule empty = ![0-9]",
    ).unwrap();
    let source = "! CaT !";
    let syntax = g.parser().parse("root", source, 30).unwrap();
    let tree = syntax.root();
    let mut nodes = tree.walk();
    let mut depth = 0;
    let mut output = alloc::string::String::new();
    g.parser()
        .visit("root", source, 30, |event| {
            let item = match event {
                SyntaxEvent::Start(e) => {
                    depth += 1;
                    e
                }
                SyntaxEvent::Token(e) => {
                    output.push_str(e.text);
                    e
                }
                SyntaxEvent::Finish => {
                    assert!(depth > 0);
                    depth -= 1;
                    return;
                }
            };
            let n = nodes.next().unwrap().element();
            assert_eq!(item, n);
            let expected = match n.kind {
                SyntaxKind::Trivia { rule: Some(name) } => g
                    .alternative_ids(g.rule_id(name).unwrap())
                    .nth(usize::from(n.text == "!")),
                _ => n.kind.name().and_then(|name| {
                    g.alternative_ids(g.rule_id(name).unwrap())
                        .nth(usize::from(name == "root"))
                }),
            };
            assert_eq!(item.origin, expected);
        })
        .unwrap();
    assert_eq!(depth, 0);
    assert!(nodes.next().is_none());
    assert_eq!(output, source);
    for bad in ["dog", "cat ?"] {
        assert!(
            g.parser()
                .visit("root", bad, 30, |_| panic!("premature output"))
                .is_err()
        );
    }
}

#[test]
fn recovery_diagnoses_only_winning_fallbacks_and_preserves_surrounding_trivia() {
    let g = Grammar::compile(
        "rule root = (bad `!` | group)*\nrule group = `(` (item | bad)* `)`\nrule item = [a-z] `;`\nrule bad @recover=item = [^;)]+ `;`",
    ).unwrap();
    let text = " (a; π; b;) (1; c;) ?";
    let report = g.parser().parse_recovering("root", text, 73);
    let root = report.root();
    assert_eq!(
        root.leaves()
            .map(|n| n.text())
            .collect::<alloc::string::String>(),
        text
    );
    assert_eq!(root.walk().filter(|n| n.is_rule("item")).count(), 3);
    assert_eq!(report.errors.len(), 3);
    let skipped = root
        .walk()
        .filter(|n| n.element().kind == SyntaxKind::RecoveryError)
        .map(|n| n.text())
        .collect::<Vec<_>>();
    assert_eq!(skipped, ["π;", "1;", "?"]);
    assert_eq!(report.errors[0].span.start, 73 + text.find('π').unwrap());
    assert!(
        report.errors[0]
            .expected
            .contains(&ExpectedFragment::CharacterClass("a-z"))
    );
}

#[test]
fn shape_modifiers_are_exclusive_and_independent_of_trivia() {
    let ParsedGrammarSource {
        rules,
        diagnostics: errors,
        ..
    } = parse_grammar_source(
        "rule bad token inline = [x]
         rule repeated collapse collapse = [y]
         rule good raw token local = [z]",
    );
    assert_eq!(errors.len(), 2);
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].shape, RuleShape::Token);
    assert_eq!(rules[0].trivia, TriviaMode::Raw);
    assert!(rules[0].local);
}

#[test]
fn lexical_rules_have_independent_trivia_and_shape() {
    let parsed = parse_grammar_source(
        "rule bad raw lexical = [x]
         rule reversed lexical raw = [y]
         rule repeated lexical lexical = [z]
         rule duplicate raw raw = [z]
         rule helper local local = [z]
         rule price token lexical local = [0-9]+ `.` [0-9]+",
    );
    assert_eq!(parsed.diagnostics.len(), 5);
    assert!(
        parsed
            .diagnostics
            .iter()
            .all(|error| error.code() == GrammarSourceDiagnosticCode::UnknownRuleModifier)
    );
    assert_eq!(parsed.rules.len(), 1);
    assert_eq!(parsed.rules[0].trivia, TriviaMode::Lexical);
    assert_eq!(parsed.rules[0].shape, RuleShape::Token);
    assert!(parsed.rules[0].local);
}

#[test]
fn lexical_calls_keep_their_own_trivia_after_composition() {
    let grammar = Grammar::compose(
        parse_grammar_source(
            "grammar base
            rule key lexical = `a` `:` value #original
            rule value = [0-9]
            end",
        ),
        [parse_grammar_source(
            "grammar dialect extends base
            rule key += `b` `:` value #added
            end",
        )],
    )
    .unwrap();
    let mut parser = grammar.parser();
    for key in ["a", "b"] {
        let source = alloc::format!(" {key}: 1 ");
        let tree = parser.parse("key", &source, 10).unwrap();
        assert_eq!(tree.matched().unwrap().text(), &source[1..5]);
        let bad = alloc::format!(" {key} : 1 ");
        let error = parser.parse("key", &bad, 10).unwrap_err();
        assert_eq!(error.span.start, 12);
    }
}

#[test]
fn named_tokens_keep_spans_actions_bindings_and_surrounding_trivia() {
    let g = Grammar::compile(
        "rule root = value:word => use(value: value)
         rule word token = [a-z]+ => read()
         rule trivia raw = [_]+ #space",
    )
    .unwrap();
    let text = "__abc_";
    let parsed = g.parser().parse("root", text, 10).unwrap();
    let root = parsed.root().find_rule("root").unwrap();
    let word = root
        .captures(root.action(&g).unwrap(), "value")
        .unwrap()
        .next()
        .unwrap();
    assert_eq!(word.span(), Span::new(12, 15));
    assert_eq!(word.action(&g).unwrap().name, "read");
    assert!(word.is_rule("word") && word.children().next().is_none());
    assert!(matches!(word.element().kind, SyntaxKind::Token { .. }));
    let mut leaves = Vec::new();
    let metrics = g
        .parser()
        .visit("root", text, 10, |event| {
            if let SyntaxEvent::Token(e) = event {
                leaves.push((e.kind, e.span, e.text, e.binding_name));
            }
        })
        .unwrap();
    assert_eq!(
        leaves,
        parsed
            .root()
            .leaves()
            .map(|n| n.element())
            .map(|n| (n.kind, n.span, n.text, n.binding_name))
            .collect::<Vec<_>>()
    );
    assert_eq!(leaves.len(), 3);
    // Direct terminals do not allocate a node per character.
    let long = g.parser().inspect("root", "__abcdefghij_", 0);
    assert_eq!(metrics.nodes_recorded, long.metrics.nodes_recorded);
}

#[test]
fn inline_groups_replay_child_links_with_the_callers_binding() {
    let rules = test_rules(
        "rule root = left:pair [x] | right:pair [y]
         rule pair inline = part part
         rule part token = [ab]",
    );
    let g = Grammar::unchecked(rules.clone());
    let report = g.parser().inspect("root", "aby", 0);
    assert_eq!(report.metrics.memo_hits, 1);
    let parsed = report.into_result().unwrap();
    assert_eq!(parsed, parse_rules(&rules, "root", "aby", 0).unwrap());
    assert_eq!(parsed.matched().unwrap().children().count(), 3);
    for child in parsed.matched().unwrap().named_children().take(2) {
        assert!(child.is_rule("part"));
        assert_eq!(child.element().binding_name, Some("right"));
    }
    // Explicit entry points retain their named root.
    assert!(
        g.parser()
            .parse("pair", "ab", 0)
            .unwrap()
            .matched()
            .unwrap()
            .is_rule("pair")
    );
}

#[test]
fn collapsing_keeps_operators_labels_actions_and_inner_bindings() {
    let g = Grammar::compile(
        "rule root = expr
         rule expr collapse = expr [*] atom | atom
         rule atom inline = annotated | labeled | bound | digit
         rule annotated collapse = [a] => emit()
         rule labeled inline = [b] #letter
         rule bound collapse = inner:[c]
         rule digit token = [0-9]",
    )
    .unwrap();
    let parse = g.parser().parse("root", "a*b*c*1", 0).unwrap();
    assert_eq!(
        parse
            .matched()
            .unwrap()
            .walk()
            .filter(|node| node.is_rule("expr"))
            .count(),
        3
    );
    assert!(parse.matched().unwrap().find_rule("atom").is_none());
    assert_eq!(
        parse
            .matched()
            .unwrap()
            .find_rule("annotated")
            .unwrap()
            .action(&g)
            .unwrap()
            .name,
        "emit"
    );
    assert_eq!(
        parse
            .matched()
            .unwrap()
            .find_rule("labeled")
            .unwrap()
            .element()
            .alternative_name,
        Some("letter")
    );
    assert_eq!(
        parse
            .matched()
            .unwrap()
            .find_rule("bound")
            .unwrap()
            .children()
            .next()
            .unwrap()
            .element()
            .binding_name,
        Some("inner")
    );
    assert!(parse.matched().unwrap().find_rule("digit").is_some());
}

#[test]
fn composed_token_scans_follow_overrides_and_keep_the_outer_span() {
    let base = parse_grammar_source(
        "grammar base
         rule list = object (`,` object)*
         rule object token = spelling
         rule spelling raw = `#` `-`? digits
         rule digits raw = [0-9]+
         end",
    );
    let child = parse_grammar_source(
        "grammar hex extends base
         rule digits raw := [0-9a-f]+
         end",
    );
    let g = Grammar::compose(base, [child]).unwrap();
    let mut parser = g.parser();
    let input = " #-ab, #f, #12";
    let mut names = Vec::new();
    let metrics = parser
        .visit("list", input, 20, |event| {
            if let SyntaxEvent::Token(t) = event
                && t.kind.name() == Some("object")
            {
                names.push((t.text, t.span, t.origin.unwrap()));
            }
        })
        .unwrap();
    assert_eq!(names.len(), 3);
    assert_eq!(names[0].0, "#-ab");
    assert_eq!(names[0].1, Span::new(21, 25));
    assert_eq!(
        g.declaration(names[0].2.declaration).unwrap().name,
        "object"
    );
    assert_eq!(metrics.memo_entries, 1);
    let mut calls = Vec::new();
    let traced = parser.inspect_with_reads("list", input, 20, |r| calls.push(r));
    assert_eq!(traced, parser.inspect("list", input, 20));
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0].examined, Span::new(21, 26));
    let mut values = Vec::new();
    let mut refs = CollectInto::new(&mut values, |m| {
        (m.rule == "object").then_some((m.text, m.span, m.origin))
    });
    parser.reduce("list", input, 20, &mut refs).unwrap();
    assert_eq!(names, values);
    assert!(parser.parse("list", "#- 1", 0).is_err());
}

#[test]
fn token_scans_preserve_internal_trivia_and_fall_back_for_nonraw_helpers() {
    let grammar = Grammar::compile(
        "rule root = pair word
         rule pair token = `:` `-`
         rule word token = body
         rule body = [a] `!`",
    )
    .unwrap();
    let mut p = grammar.parser();
    let parsed = p.parse("root", ": - a !", 0).unwrap();
    let root = parsed.matched().unwrap();
    assert_eq!(root.find_rule("pair").unwrap().text(), ": -");
    assert_eq!(root.find_rule("word").unwrap().text(), "a !");
    // root, pair, word and body. Flattening word would skip body.
    assert_eq!(parsed.metrics.rule_attempts, 4);
    assert_eq!(parsed.metrics.memo_entries, 1);
}

#[test]
fn opaque_calls_keep_only_the_token_and_the_leading_trivia() {
    let grammar = Grammar::compile(
        "rule trivia raw = [ ]+ #space
         rule root = wrapped
         rule wrapped token = apply<expr>
         rule apply<t> = t #wrapped
         rule expr raw = expr `+` digits | digits
         rule digits raw = [0-9]+",
    )
    .unwrap();
    let mut parser = grammar.parser();
    let input = " 12+345+67";
    let mut leaves = Vec::new();
    let metrics = parser
        .visit("root", input, 11, |event| {
            if let SyntaxEvent::Token(t) = event {
                leaves.push((t.text, t.alternative_name));
            }
        })
        .unwrap();
    assert_eq!(leaves, [(" ", Some("space")), ("12+345+67", None)]);
    assert_eq!(metrics.nodes_recorded, 3);
    let mut reads = Vec::new();
    let parsed = parser.inspect_with_reads("root", input, 11, |r| reads.push(r));
    assert_eq!(parsed.matched().unwrap().children().count(), 1);
    let digits = grammar.effective_rule("digits").unwrap().declaration_id;
    assert_eq!(reads.iter().filter(|r| r.declaration == digits).count(), 3);
}

#[test]
fn revisiting_a_token_helper_works_in_either_order() {
    for (first, second, visible) in [("word", "wrapped", false), ("wrapped", "word", true)] {
        let source = alloc::format!(
            "rule root = {first} [!] | {second} [?]
             rule wrapped token = apply<word>
             rule apply<t> = t
             rule word raw = [a] [b]"
        );
        let g = Grammar::compile(&source).unwrap();
        let mut p = g.parser();
        let parsed = p.parse("root", "ab?", 0).unwrap();
        assert_eq!(parsed.root().find_rule("word").is_some(), visible);
        let mut names = Vec::new();
        p.visit("root", "ab?", 0, |event| {
            if let SyntaxEvent::Token(t) = event {
                names.push(t.kind.name());
            }
        })
        .unwrap();
        if visible {
            assert_eq!(names, [None, None, None]);
        } else {
            assert_eq!(names, [Some("wrapped"), None]);
        }
    }
}

#[test]
fn token_alternatives_do_not_hide_memoized_helpers_from_later_calls() {
    let g = Grammar::compile(
        "rule root = wrapped [x] | helper [y]
         rule wrapped token = helper
         rule helper raw = [a] [b]",
    )
    .unwrap();
    let parsed = g.parser().parse("root", "aby", 0).unwrap();
    let helper = parsed.root().find_rule("helper").unwrap();
    assert_eq!(helper.children().count(), 2);
    assert_eq!(helper.text(), "ab");
}

#[test]
fn edited_shapes_and_token_runs_follow_the_effective_rules() {
    let g = Grammar::compose(
        parse_grammar_source(
            "grammar base
             rule root = item+
             rule item inline = word
             rule word raw token = [a] rest*
             rule rest raw = [a-z]
             end",
        ),
        [parse_grammar_source(
            "grammar child extends base
             rule item += digit
             rule digit token = [0-9]
             rule rest raw := [é]
             end",
        )],
    )
    .unwrap();
    let parsed = g.parser().parse("root", "aé7", 5).unwrap();
    assert_eq!(parsed.matched().unwrap().children().count(), 2);
    assert_eq!(
        parsed.matched().unwrap().children().next().unwrap().span(),
        Span::new(5, 8)
    );
    assert!(
        parsed
            .matched()
            .unwrap()
            .children()
            .nth(1)
            .unwrap()
            .is_rule("digit")
    );
    let recovered = g.parser().parse_repetition("root", "aé?7", 5);
    assert_eq!(recovered.errors.len(), 1);
    let mut children = recovered.root().find_rule("root").unwrap().children();
    let first = children.next().unwrap();
    assert_eq!(
        first.element().kind,
        parsed
            .matched()
            .unwrap()
            .children()
            .next()
            .unwrap()
            .element()
            .kind
    );
    assert_eq!(
        first.span(),
        parsed.matched().unwrap().children().next().unwrap().span()
    );
    assert_eq!(
        first.text(),
        parsed.matched().unwrap().children().next().unwrap().text()
    );
    assert_eq!(children.next().unwrap().text(), "?");
    assert!(children.next().unwrap().is_rule("digit"));
}

#[test]
fn token_applications_preserve_grammar_arguments_and_diagnostics() {
    let g = Grammar::compile(
        "rule root = run<[a]> run<[b]>
         rule run<part> token = part+",
    )
    .unwrap();
    let parsed = g.parser().parse("root", "aaabb", 0).unwrap();
    assert_eq!(
        parsed.root().leaves().map(|n| n.text()).collect::<Vec<_>>(),
        ["aaa", "bb"]
    );
    assert_eq!(
        g.parser().parse("root", "aaac", 9).unwrap_err().span.start,
        12
    );
}

#[test]
fn first_sets_skip_misses_but_preserve_diagnostic_replay() {
    let rules = test_rules(
        "rule root = bad [x] | word
         rule bad = digit | punctuation
         rule digit = [0-9]
         rule punctuation = [!] #bang | [?] #question
         rule word = ![q] [a-z]+",
    );
    let g = Grammar::unchecked(rules.clone());
    let parsed = g.parser().inspect("root", "abc", 0);
    assert!(parsed.errors.is_empty());
    // Only root and word run. Prediction rejects bad before dispatch.
    assert_eq!(parsed.metrics.rule_attempts, 2);
    assert_eq!(parsed.metrics.memo_entries, 1);
    for text in ["", "q", "!", "5", " // note\n#", "λ"] {
        assert_eq!(
            g.parser().parse("root", text, 12),
            parse_rules(&rules, "root", text, 12),
        );
    }
}

#[test]
fn first_sets_respect_super_dynamic_dispatch_and_local_bindings() {
    let grammar = Grammar::compose(
        parse_grammar_source(
            "grammar base
             rule root = wrapper | helper
             rule wrapper = word
             rule helper local = [l]
             rule word = [a]
             end",
        ),
        [parse_grammar_source(
            "grammar child extends base
             rule word := [b]
             rule helper := [c]
             rule original = super.wrapper
             end",
        )],
    )
    .unwrap();
    // Both inherited and explicit super calls dispatch word in the child.
    for rule in ["root", "original", "wrapper"] {
        assert!(grammar.parser().parse(rule, "b", 0).is_ok());
    }
    assert!(grammar.parser().parse("root", "l", 0).is_ok());
    assert!(grammar.parser().parse("root", "c", 0).is_err());
}

#[test]
fn first_sets_look_through_nullable_prefixes_without_rejecting_empty_matches() {
    let rules = test_rules(
        "rule root raw = declaration | [x] | padding
         rule declaration raw = ![q] (modifier | [!]?) padding i`rel`
         rule modifier raw = `custom`
         rule padding raw = [ ]*",
    );
    let g = Grammar::unchecked(rules);
    // Neither a modifier nor the required keyword can start with x.
    let parsed = g.parser().inspect("root", "x", 0);
    assert!(parsed.errors.is_empty());
    assert_eq!(parsed.metrics.rule_attempts, 1);

    for text in ["", " ", "x", "rel", "REL", "!rel", " rel", "custom rel"] {
        assert!(g.parser().parse("root", text, 12).is_ok(), "{text:?}");
    }
    for text in [" !rel", "q", "λ"] {
        assert!(g.parser().parse("root", text, 12).is_err(), "{text:?}");
    }
}

#[test]
fn first_sets_allow_nullable_unicode_and_trivia_switches() {
    let rules = test_rules(
        "rule root raw = word tail?
         rule word = &[A-Za-z] i`abc` | [é] | [0-9]?
         rule tail raw = [!]
         rule trivia raw = [_]+ #spaces",
    );
    let g = Grammar::unchecked(rules.clone());
    for text in ["__AbC!", "__é", "_4", "", "!", "___"] {
        let syntax = g.parser().parse("root", text, 7).unwrap();
        let tree = syntax.root();
        assert_eq!(
            tree.leaves()
                .map(|leaf| leaf.text())
                .collect::<alloc::string::String>(),
            text
        );
        assert_eq!(
            g.parser().parse("root", text, 7),
            parse_rules(&rules, "root", text, 7)
        );
    }
}

#[test]
fn name_index_collisions_keep_the_first_declaration() {
    // These names share the same low hash bits, including the missing name.
    let g = Grammar::unchecked(
        [("a", "first"), ("i", "second"), ("a", "ignored")]
            .into_iter()
            .map(|(name, text)| SourceAuthoredRule::new(name, RuleExpression::Literal(text)))
            .collect(),
    );
    assert!(g.parser().parse("a", "first", 0).is_ok());
    assert!(g.parser().parse("i", "second", 0).is_ok());
    assert!(g.rule("q").is_none());
}

#[test]
fn reference_diagnostics_distinguish_calls_in_a_single_rule() {
    let Err(GrammarError::ValidationFailed { diagnostics, .. }) =
        Grammar::compile("rule value = missing | other<`!`> | super.base")
    else {
        panic!("expected validation errors")
    };
    assert_eq!(
        diagnostics
            .iter()
            .filter_map(GrammarSourceDiagnostic::reference)
            .collect::<Vec<_>>(),
        ["missing", "other", "base"]
    );
    assert!(alloc::format!("{}", diagnostics[0]).contains("missing"));
}

#[test]
fn multiline_rules_borrow_the_original_text_and_keep_declaration_boundaries() {
    let source = "rule root =
    item
    `;`
=> save(value: item)
    @group
    rule item =
        `π` #pi
        // | ( => ignored
    | `//` #slash
    end"
    .replace('\n', "\r\n");
    let parsed = parse_grammar_source(&source);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let [root, item] = &parsed.rules[..] else {
        panic!()
    };
    assert_eq!(
        &source[root.source_span.start..root.source_span.end],
        source.split("\r\n    @").next().unwrap()
    );
    assert_eq!(item.source_span.end, source.find("\r\n    end").unwrap());
    assert_eq!(item.annotations.len(), 1);
    assert_eq!(root.action.as_ref().unwrap().name, "save");
    let grammar = Grammar::from_source(parsed).unwrap();
    let parse = grammar.parser().parse("root", "π;", 0).unwrap();
    assert_eq!(
        parse
            .root()
            .find_rule("item")
            .unwrap()
            .element()
            .alternative_name,
        Some("pi")
    );
}

#[test]
fn a_bad_continuation_leaves_the_next_rule_intact() {
    let source = "rule bad =\n    `α` |\n    rule good = [a-z]\nunknown";
    let parsed = parse_grammar_source(source);
    assert_eq!(parsed.rules.len(), 1);
    assert_eq!(parsed.rules[0].name, "good");
    assert_eq!(
        parsed.diagnostics[0].span(),
        Span::new(0, source.find('|').unwrap() + 1)
    );
    assert_eq!(
        parsed.diagnostics[1].code(),
        GrammarSourceDiagnosticCode::MissingRuleKeyword
    );
}

#[test]
fn nested_grammar_input_is_bounded_before_building_recursive_values() {
    use alloc::format;
    for body in [
        format!("{}[a]", "!".repeat(4096)),
        format!("[a]{}", "?".repeat(4096)),
        format!("{}[a]{}", "(".repeat(4096), ")".repeat(4096)),
        format!("{}[a]{}", "id<".repeat(4096), ">".repeat(4096)),
    ] {
        let source = format!("rule bad = {body}\nrule good = [b]");
        let parsed = parse_grammar_source(&source);
        assert_eq!(
            parsed.diagnostics[0].code(),
            GrammarSourceDiagnosticCode::InvalidExpression
        );
        assert_eq!(parsed.rules[0].name, "good");
    }
    for arg in [
        format!("{}true{}", "[".repeat(4096), "]".repeat(4096)),
        format!("{}true{}", "f(x:".repeat(4096), ")".repeat(4096)),
        format!("{}true{}", "{x:".repeat(4096), "}".repeat(4096)),
    ] {
        let action = format!("build(value: {arg})");
        assert!(parse_grammar_action(&action).is_none());
        let source = format!("rule bad = [a] => {action}");
        assert_eq!(
            parse_grammar_source(&source).diagnostics[0].code(),
            GrammarSourceDiagnosticCode::InvalidAction
        );
    }
}

#[test]
#[should_panic(expected = "source offset overflow")]
fn overflowing_source_is_rejected_before_visiting() {
    let grammar = Grammar::compile("rule name = [a-z]+").unwrap();
    let _ = grammar
        .parser()
        .visit("name", "a", usize::MAX, |_| panic!("unexpected event"));
}

#[test]
#[should_panic(expected = "source offset overflow")]
fn a_diagnostic_suffix_cannot_wrap_its_absolute_start() {
    let grammar = Grammar::compile("rule name = [a-z]+").unwrap();
    let _ = grammar.diagnose("name", "?", 1, usize::MAX);
}

#[test]
fn an_incomplete_record_keeps_its_whole_suffix_and_reports_the_inner_error() {
    let grammar = Grammar::compile(
        "
        rule file = entry+
        rule entry = name `:` num `;`
        rule name token = [a-z]+
        rule num token = [0-9]+
    ",
    )
    .unwrap();
    let mut parser = grammar.parser();
    for count in [1, 5000] {
        let prefix = "a:1; ".repeat(count);
        for (suffix, width) in [("b:💥;", 4), ("b:1", 0)] {
            let input = alloc::format!("{prefix}{suffix}");
            let start = 107 + prefix.len();
            let bad = start + if width == 0 { 3 } else { 2 };
            let error = parser.parse("file", &input, 107).unwrap_err();
            assert_eq!(error.span, Span::new(bad, bad + width));
            let tree = parser.inspect("file", &input, 107);
            assert_eq!(tree.errors, vec![error.clone()]);
            let skipped = tree.root().children().last().unwrap();
            assert_eq!(skipped.text(), suffix);
            assert_eq!(skipped.span().start, start);
            assert_eq!(
                tree.root()
                    .leaves()
                    .map(|n| n.text())
                    .collect::<alloc::string::String>(),
                input
            );
            assert_eq!(
                parser
                    .visit("file", &input, 107, |_| panic!("partial event"))
                    .unwrap_err(),
                error
            );
            assert_eq!(
                parser.parse_repetition("file", &input, 107).errors,
                vec![error]
            );
        }
    }
}
