//! Unit tests for the `arbeto` kernel.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use crate::class::character_class_contains;
use crate::*;

#[test]
fn recovering_parse_skips_broken_middle_and_resumes() {
    // source-file = definition*; definition starts with `define`.
    // The middle "BAD STUFF" can't match definition; recovery
    // skips it, emits one RecoveryError node, and matches the
    // trailing definition.
    let grammar = CompiledGrammar::compile(parse_grammar_source(
        "grammar tiny\n\
         rule source-file = definition*\n\
         rule definition = `define` name\n\
         rule name = [A-Za-z]+\n\
         end\n",
    ));
    let source = "define alpha\nBAD STUFF\ndefine beta";
    let report = interpret_region_recovering(&grammar, "source-file", source, 0);

    let root = report
        .root
        .as_ref()
        .expect("recovery always returns a root");
    let definitions: Vec<_> = root
        .children
        .iter()
        .filter(|child| child.is_rule("definition"))
        .collect();
    assert_eq!(definitions.len(), 2, "two definitions matched");
    assert!(definitions[0].text.starts_with("define alpha"));
    assert!(definitions[1].text.starts_with("define beta"));

    let recoveries: Vec<_> = root
        .children
        .iter()
        .filter(|child| child.role() == RuleNodeRole::RecoveryError)
        .collect();
    assert_eq!(recoveries.len(), 1, "one skipped region in between");
    let recovery = recoveries[0];
    assert!(
        recovery.text.contains("BAD STUFF"),
        "recovery node covers the skipped text: {:?}",
        recovery.text,
    );

    assert!(!report.errors.is_empty(), "recovery records the failure");
}

#[test]
fn recovering_parse_emits_trailing_error_when_no_resync() {
    // source-file = definition*; the trailing junk does not
    // begin another definition, so recovery scans to EOF and
    // emits one trailing RecoveryError node.
    let grammar = CompiledGrammar::compile(parse_grammar_source(
        "grammar tiny\n\
         rule source-file = definition*\n\
         rule definition = `define` name\n\
         rule name = [A-Za-z]+\n\
         end\n",
    ));
    let source = "define alpha\nGARBAGE GARBAGE";
    let report = interpret_region_recovering(&grammar, "source-file", source, 0);

    let root = report
        .root
        .as_ref()
        .expect("recovery always returns a root");
    let definitions: Vec<_> = root
        .children
        .iter()
        .filter(|child| child.is_rule("definition"))
        .collect();
    assert_eq!(definitions.len(), 1);

    let recoveries: Vec<_> = root
        .children
        .iter()
        .filter(|child| child.role() == RuleNodeRole::RecoveryError)
        .collect();
    assert_eq!(recoveries.len(), 1);
    assert!(recoveries[0].text.contains("GARBAGE"));
}

#[test]
fn recovering_parse_falls_back_for_non_repetition_root() {
    // Root rule is a single literal — not a repetition. Recovery
    // falls back to inspect-style parsing. Successful input
    // produces a root with no errors.
    let grammar = CompiledGrammar::compile(parse_grammar_source(
        "grammar tiny\nrule greeting = `hello`\nend\n",
    ));
    let report = interpret_region_recovering(&grammar, "greeting", "hello", 0);
    assert!(report.errors.is_empty());
    let root = report.root.expect("greeting matched");
    assert_eq!(root.text, "hello");
}

#[test]
fn recovering_parse_round_trips_clean_input() {
    // No recovery needed; recovery report should match ordinary
    // parse output for the well-formed prefix.
    let grammar = CompiledGrammar::compile(parse_grammar_source(
        "grammar tiny\n\
         rule source-file = definition*\n\
         rule definition = `define` name\n\
         rule name = [A-Za-z]+\n\
         end\n",
    ));
    let report = interpret_region_recovering(
        &grammar,
        "source-file",
        "define alpha\ndefine beta\ndefine gamma",
        0,
    );
    assert!(report.errors.is_empty());
    let root = report.root.expect("clean input parses");
    let definition_count = root
        .children
        .iter()
        .filter(|child| child.is_rule("definition"))
        .count();
    assert_eq!(definition_count, 3);
    assert!(
        root.children
            .iter()
            .all(|child| child.role() != RuleNodeRole::RecoveryError),
        "no recovery nodes on clean input",
    );
}

#[test]
fn packrat_memo_reuses_successful_rule_application() {
    // Both alternatives start by matching `item` at byte 0.
    // The first alternative fails on `x`; the second should reuse
    // the earlier successful `item` match before accepting `y`.
    let rules = parse_grammar_source(
        "grammar tiny\n\
         rule root = item `x` | item `y`\n\
         rule item = [a]\n\
         end\n",
    );
    let report = inspect_region(&rules, "root", "ay", 0);

    assert!(report.is_success());
    assert_eq!(report.metrics.memo_hits, 1);
    assert_eq!(report.metrics.memo_misses, 2);
    assert_eq!(report.metrics.memo_entries, 2);
}

#[test]
fn packrat_memo_reuses_failed_rule_application() {
    // The first alternative records that `item` cannot match at
    // byte 0. The second alternative should reuse that failure
    // rather than matching `item` again.
    let rules = parse_grammar_source(
        "grammar tiny\n\
         rule root = item `x` | item `y`\n\
         rule item = [a]\n\
         end\n",
    );
    let report = inspect_region(&rules, "root", "by", 0);

    assert!(!report.is_success());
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
    let parent = CompiledGrammar::compile(parse_grammar_source(
        "grammar parent\nrule item = [a]\nend\n",
    ));
    let child = CompiledGrammar::compile_with_parent(
        parse_grammar_source("grammar child\nrule root = item `x` | super.item `y`\nend\n"),
        &parent,
    );
    let report = inspect_region_compiled(&child, "root", "ay", 0);

    assert!(report.is_success());
    assert_eq!(report.metrics.memo_hits, 1);
    assert_eq!(report.metrics.memo_misses, 2);
    assert_eq!(report.metrics.memo_entries, 2);
}

#[test]
fn packrat_memo_distinguishes_overrides_at_the_same_declaration_index() {
    let base = CompiledGrammar::compile(parse_grammar_source(
        "grammar base
         rule item = [a]
         end",
    ));
    let child = CompiledGrammar::compile_with_parent(
        parse_grammar_source(
            "grammar child extends base
             rule item := [a] [b]
             rule root = item | super.item
             end",
        ),
        &base,
    );

    // Both rules pass the first-character check. The override fails on
    // the second character and must not mask the parent at byte zero.
    let report = inspect_region_compiled(&child, "root", "a", 0);
    assert!(report.is_success());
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
    let grammar = CompiledGrammar::compile(
        entries
            .into_iter()
            .chain([("keyword-end", "ignored")])
            .map(|(name, text)| SourceAuthoredRule::new(name, RuleExpression::Literal(text)))
            .collect(),
    );
    for (name, text) in entries {
        assert!(interpret_region_compiled(&grammar, name, text, 0).is_ok());
    }
    assert!(grammar.rule("keyword-else").is_none());
}

#[test]
fn linked_choice_uses_overridden_prefixes_and_the_entry_trivia_policy() {
    let base = CompiledGrammar::compile(parse_grammar_source(
        "grammar base
         rule root = first | second | other
         rule first = `a`
         rule second = `b`
         rule other = `c`
         end",
    ));
    let child = CompiledGrammar::compile_with_parent(
        parse_grammar_source(
            "grammar child extends base
             rule second := i`cat`
             rule trivia raw = [_]+
             end",
        ),
        &base,
    );
    let parse = interpret_region_compiled(&child, "root", "__Cat", 10).unwrap();
    assert!(parse.root.children[0].is_rule("second"));
    assert_eq!(parse.root.children[0].span, Span::new(12, 15));
    assert!(interpret_region_compiled(&child, "root", "b", 0).is_err());
    assert!(interpret_region_compiled(&base, "root", "b", 0).is_ok());
    // With default trivia, only root and the winning rule are attempted.
    assert_eq!(
        inspect_region_compiled(&base, "root", "c", 0)
            .metrics
            .rule_attempts,
        2
    );
}

#[test]
fn linked_pairs_preserve_grouping_backtracking_and_empty_iterations() {
    let rules = parse_grammar_source(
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
    let grammar = CompiledGrammar::compile(rules.clone());
    // The last plus belongs to root. The failed pair must leave no child
    // in sum, and the recursive power must retain its right grouping.
    let parse = interpret_region_compiled(&grammar, "root", "1+2^3^4+", 0).unwrap();
    let sum = &parse.root.children[0];
    assert_eq!(sum.children.len(), 3);
    assert_eq!(sum.children[2].span, Span::new(2, 7));
    assert_eq!(sum.children[2].children[2].span, Span::new(4, 7));
    for (root, text) in [
        ("root", "1+2^3^4+"),
        ("root", "1 + 2 + 3 +"),
        ("root", "1+2^"),
        ("root", ""),
        ("repeated", "1"),
        ("optional", "1"),
    ] {
        assert_eq!(
            interpret_region_compiled(&grammar, root, text, 7),
            interpret_region(&rules, root, text, 7)
        );
    }
}

#[test]
fn linked_pairs_apply_each_overrides_trivia_policy() {
    let base = CompiledGrammar::compile(parse_grammar_source(
        "grammar base
         rule root = item (op item)*
         rule item = [a]
         rule op = `+`
         end",
    ));
    let child = CompiledGrammar::compile_with_parent(
        parse_grammar_source(
            "grammar child extends base
             rule op raw := `-`
             rule item := [b]
             rule trivia raw = [_]+
             end",
        ),
        &base,
    );
    let parse = interpret_region_compiled(&child, "root", "b-_b", 5).unwrap();
    assert_eq!(parse.root.children[2].span, Span::new(8, 9));
    assert!(interpret_region_compiled(&child, "root", "b_-b", 5).is_err());
    assert!(interpret_region_compiled(&base, "root", "a + a", 5).is_ok());
}

#[test]
fn linked_choices_preserve_order_empty_literals_and_diagnostics() {
    let rules = parse_grammar_source(
        "grammar words
         rule root = first | second | third
         rule first = `car`
         rule second = i`cat`
         rule third = `é`
         rule nullable = first | empty
         rule empty = ``
         end",
    );
    let grammar = CompiledGrammar::compile(rules.clone());
    for (root, text) in [
        ("root", "car"),
        ("root", "Cat"),
        ("root", "é"),
        ("root", "bad"),
        ("root", ""),
        ("nullable", ""),
    ] {
        assert_eq!(
            interpret_region_compiled(&grammar, root, text, 3),
            interpret_region(&rules, root, text, 3)
        );
    }
}

#[test]
fn choices_with_local_helpers_keep_their_authoring_scope() {
    let base = CompiledGrammar::compile(parse_grammar_source(
        "grammar base
         rule root = helper | other
         rule helper local = `a`
         rule other = `b`
         end",
    ));
    let child = CompiledGrammar::compile_with_parent(
        parse_grammar_source(
            "grammar child extends base
             rule helper := `c`
             rule other := `d`
             end",
        ),
        &base,
    );
    assert!(interpret_region_compiled(&child, "root", "a", 0).is_ok());
    assert!(interpret_region_compiled(&child, "root", "d", 0).is_ok());
    assert!(interpret_region_compiled(&child, "root", "c", 0).is_err());
}

#[test]
fn packrat_memo_reuses_parametric_application() {
    // Both alternatives invoke the same `list-of<digit, `,`>` apply
    // at byte 0. The first alternative then fails on `x`; the second
    // should reuse the whole parametric application before accepting
    // `y`, not re-run the list structure and its inner digit rules.
    let rules = parse_grammar_source(
        "grammar tiny\n\
         rule root = list-of<digit, `,`> `x` | list-of<digit, `,`> `y`\n\
         rule list-of<elem, sep> = elem (sep elem)*\n\
         rule digit = [0-9]\n\
         end\n",
    );
    let report = inspect_region(&rules, "root", "1,2y", 0);

    assert!(report.is_success());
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
    let rules = parse_grammar_source(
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
        let report = inspect_region(&rules, "source", &source, 0);
        assert!(report.is_success());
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
    let rules = parse_grammar_source(
        "grammar tiny\n\
         rule root = list `x` | list `y`\n\
         rule list = item+\n\
         rule item = [a]\n\
         end\n",
    );
    let source = alloc::format!("{}y", "a".repeat(64));
    let report = inspect_region(&rules, "root", &source, 0);

    assert!(report.is_success());
    assert_eq!(report.metrics.memo_hits, 1);
    let root = report.root.expect("root matched");
    let list = root.find_rule("list").expect("list child");
    assert_eq!(list.children.len(), 64);
    // 64 class leaves, 64 `item` nodes, `list`, `y`, and `root`.
    assert_eq!(root.walk().count(), 64 + 64 + 3);
    assert_eq!(report.metrics.nodes_recorded, root.walk().count());
}

#[test]
fn owned_rule_node_round_trips_from_borrowed_tree() {
    // Build a borrowed parse tree, convert to the owned form,
    // and confirm the structure and texts survive intact.
    let grammar = "grammar tiny\nrule pair = name `:` type-name\nrule name = [A-Za-z]+ \nrule type-name = `<` name `>`\nend\n";
    let rules = parse_grammar_source(grammar);
    let parse =
        interpret_region(&rules, "pair", "radius: <integer>", 0).expect("pair should parse");
    let owned = parse.root.to_owned_tree();

    assert_eq!(owned.name(), Some("pair"));
    assert_eq!(owned.span, Span::new(0, 17));
    assert_eq!(owned.text, "radius: <integer>");
    assert!(owned.walk().any(|node| node.is_rule("type-name")));
}

#[test]
fn owned_rule_node_rule_at_offset_returns_deepest_named_rule() {
    // `radius: <integer>` — at the `r` (offset 0) the deepest
    // named rule is `name`. At the `i` inside `<integer>`
    // (offset 9) the deepest named rule is the inner `name`
    // child of `type-name`. At the `:` (offset 6) no named
    // rule contains the offset; the only thing covering it is
    // a literal child, so rule_at_offset returns the enclosing
    // `pair` rule.
    let grammar = "grammar tiny\nrule pair = name `:` type-name\nrule name = [A-Za-z]+ \nrule type-name = `<` name `>`\nend\n";
    let rules = parse_grammar_source(grammar);
    let parse =
        interpret_region(&rules, "pair", "radius: <integer>", 0).expect("pair should parse");
    let owned = parse.root.to_owned_tree();

    let at_radius = owned.rule_at_offset(0).expect("rule at radius");
    assert_eq!(at_radius.name(), Some("name"));
    assert_eq!(at_radius.text, "radius");

    let at_integer = owned.rule_at_offset(9).expect("rule at integer");
    // The inner `name` inside `type-name` is the deepest named
    // rule at this offset.
    assert_eq!(at_integer.name(), Some("name"));
    assert_eq!(at_integer.text, "integer");

    let at_colon = owned.rule_at_offset(6).expect("pair encloses colon");
    assert_eq!(at_colon.name(), Some("pair"));
}

#[test]
fn owned_rule_node_path_and_enclosing_span_helpers_match_borrowed() {
    // Sanity-check that the owned-form path_to_offset and
    // smallest_covering_span agree with the borrowed-form
    // versions on the same source. Mirrors the borrowed tests
    // so future changes to either side stay in lockstep.
    let grammar = "grammar tiny\nrule pair = name `:` type-name\nrule name = [A-Za-z]+ \nrule type-name = `<` name `>`\nend\n";
    let rules = parse_grammar_source(grammar);
    let parse =
        interpret_region(&rules, "pair", "radius: <integer>", 0).expect("pair should parse");
    let owned = parse.root.to_owned_tree();

    let borrowed_path = parse.root.path_to_offset(9);
    let owned_path = owned.path_to_offset(9);
    assert_eq!(borrowed_path.len(), owned_path.len());
    for (borrowed_node, owned_node) in borrowed_path.iter().zip(owned_path.iter()) {
        assert_eq!(borrowed_node.name(), owned_node.name());
        assert_eq!(borrowed_node.span, owned_node.span);
    }

    let span = Span::new(9, 16);
    let borrowed_cover = parse
        .root
        .smallest_covering_span(span)
        .expect("borrowed covers");
    let owned_cover = owned.smallest_covering_span(span).expect("owned covers");
    assert_eq!(borrowed_cover.name(), owned_cover.name());
    assert_eq!(borrowed_cover.span, owned_cover.span);
}

#[test]
fn parses_and_interprets_tiny_grammar() {
    let grammar = "grammar tiny\nrule pair = name `:` type-name\nrule name = [A-Za-z]+ \nrule type-name = `<` name `>`\nend\n";
    let rules = parse_grammar_source(grammar);
    let parse =
        interpret_region(&rules, "pair", "radius: <integer>", 100).expect("pair should parse");

    assert_eq!(parse.root.name(), Some("pair"));
    assert_eq!(parse.root.span, Span::new(100, 117));
    assert!(
        parse
            .root
            .children
            .iter()
            .any(|child| child.is_rule("name"))
    );
}

#[test]
fn exposes_node_roles_and_queries() {
    let grammar = "grammar tiny\nrule pair = name `:` type-name\nrule name = [A-Za-z_]+ \nrule type-name = `<` name `>`\nend\n";
    let rules = parse_grammar_source(grammar);
    let parse =
        interpret_region(&rules, "pair", "radius: <integer>", 100).expect("pair should parse");

    assert_eq!(parse.root.role(), RuleNodeRole::NamedRule);
    assert!(parse.root.is_named());

    let colon = parse
        .root
        .find_by_role(RuleNodeRole::Literal)
        .into_iter()
        .find(|node| node.literal() == Some(":"))
        .expect("literal colon node");
    assert_eq!(colon.text, ":");
    assert!(colon.is_anonymous());

    let class_nodes = parse.root.find_by_role(RuleNodeRole::CharacterClass);
    assert!(
        class_nodes
            .iter()
            .any(|node| node.character_class() == Some("A-Za-z_"))
    );

    let names = parse.root.find_rules("name");
    assert_eq!(names.len(), 2);
    assert_eq!(names[0].text, "radius");
    assert_eq!(names[1].text, "integer");

    let covering = parse
        .root
        .smallest_covering_span(Span::new(109, 116))
        .expect("covering type name");
    assert_eq!(covering.name(), Some("name"));
    assert_eq!(covering.text, "integer");

    let walked = parse
        .root
        .walk()
        .map(|node| alloc::format!("{}", node.kind.label()))
        .collect::<Vec<_>>();
    assert_eq!(walked[0], "pair");
    assert!(walked.iter().any(|item| item == "type-name"));

    let all_counts = rule_counts(&parse.root);
    assert!(
        all_counts
            .iter()
            .any(|count| count.node_kind == RuleNodeKind::Literal { value: ":" })
    );
    let named_counts = named_rule_counts(&parse.root);
    assert!(named_counts.iter().all(|count| count.rule_name().is_some()));
    assert!(
        named_counts
            .iter()
            .any(|count| count.rule_name() == Some("pair"))
    );
}

#[test]
fn reports_expected_fragments() {
    let grammar = "grammar digits\nrule digits = [0-9]+\nend\n";
    let rules = parse_grammar_source(grammar);
    let error = interpret_region(&rules, "digits", "", 30).expect_err("digits should fail");

    assert_eq!(error.span, Span::new(30, 30));
    assert_eq!(
        error.expected,
        vec![ExpectedFragment::CharacterClass("0-9")]
    );
}

#[test]
fn reports_unexpected_fragments_for_literal_failures() {
    let grammar = "grammar declarations\n\
                   rule declaration = `define` (`class` | `generic`)\n\
                   end\n";
    let rules = parse_grammar_source(grammar);
    let error =
        interpret_region(&rules, "declaration", "define classs", 50).expect_err("bad keyword");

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
    let rules = parse_grammar_source(grammar);
    let parse = interpret_region(&rules, "items", "a! b", 10).expect("items parse");

    assert_eq!(parse.root.span, Span::new(10, 14));
    assert_eq!(
        parse
            .root
            .children
            .iter()
            .map(|child| (child.name().unwrap_or(""), child.text))
            .collect::<Vec<_>>(),
        vec![("item", "a!"), ("item", "b")]
    );
}

#[test]
fn reports_trailing_input_as_region_error() {
    let grammar = "grammar one\nrule root = `ok`\nend\n";
    let rules = parse_grammar_source(grammar);
    let error = interpret_region(&rules, "root", "ok nope", 5).expect_err("trailing input");

    assert_eq!(error.span, Span::new(8, 12));
    assert_eq!(error.expected, vec![ExpectedFragment::EndOfRegion]);
}

#[test]
fn reports_partial_root_for_trailing_input() {
    let grammar = "grammar one\nrule root = `ok`\nend\n";
    let rules = parse_grammar_source(grammar);
    let report = inspect_region(&rules, "root", "ok nope", 5);

    assert!(!report.is_success());
    assert_eq!(report.root.as_ref().map(|node| node.text), Some("ok"));
    assert_eq!(
        report.error.as_ref().map(|error| error.span),
        Some(Span::new(8, 12))
    );
    assert_eq!(
        report.error.as_ref().map(|error| error.expected.as_slice()),
        Some(&[ExpectedFragment::EndOfRegion][..])
    );

    let root_failure = inspect_region(&rules, "root", "nope", 5);
    assert!(root_failure.root.is_none());
    assert_eq!(
        root_failure
            .error
            .as_ref()
            .map(|error| error.expected.as_slice()),
        Some(&[ExpectedFragment::Literal("ok")][..])
    );
}

#[test]
fn parses_action_descriptors_as_inert_data() {
    let grammar = "grammar forms\n\
                   rule form = name => emit-form(name: name, items: item*, required: true, kind: \"thing\")\n\
                   end\n";
    let rules = parse_grammar_source(grammar);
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
        let rules = parse_grammar_source(grammar);
        let error = interpret_region(&rules, "root", "x", 37).expect_err("cyclic path");
        assert_eq!(error.span, Span::new(37, 38));
        assert!(error.expected.contains(&ExpectedFragment::Rule("root")));
    }
}

#[test]
fn cyclic_choice_path_leaves_a_noncyclic_alternative_available() {
    let grammar =
        "grammar cycle\nrule root = first | `ok`\nrule first = second\nrule second = first\nend\n";
    let rules = parse_grammar_source(grammar);
    let parsed = interpret_region(&rules, "root", "ok", 37).expect("fallback alternative");
    assert_eq!(parsed.root.text, "ok");
    assert_eq!(parsed.root.span, Span::new(37, 39));
}

#[test]
fn left_recursive_rule_matches_left_associatively() {
    // Classic left-recursive expression grammar.
    let grammar = "grammar tiny\n\
                   rule expr = expr `+` term | term\n\
                   rule term = [0-9]\n\
                   end\n";
    let rules = parse_grammar_source(grammar);
    let parse = interpret_region(&rules, "expr", "1+2+3", 0).expect("expr parse");
    // The root represents the outermost `expr`. Left-associative: the
    // first child is itself an expr that matched `1+2`; the last two
    // tokens are the `+` literal and the `3` term.
    assert_eq!(parse.root.text, "1+2+3");
    let inner_expr = parse
        .root
        .children
        .iter()
        .find(|child| child.is_rule("expr"))
        .expect("nested expr");
    assert_eq!(inner_expr.text, "1+2");
}

#[test]
fn left_recursive_rule_falls_through_when_seed_fails() {
    let grammar = "grammar tiny\n\
                   rule expr = expr `+` term | term\n\
                   rule term = [0-9]\n\
                   end\n";
    let rules = parse_grammar_source(grammar);
    // No digit at all → seed (term) fails; expr fails.
    let error = interpret_region(&rules, "expr", "+5", 0).expect_err("no seed");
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
    let rules = parse_grammar_source(grammar);
    // Seed matches `1`, tail starts `+2` which extends, then `;3`
    // doesn't match `+`, so growth stops at `1+2`.
    let parse = interpret_region(&rules, "expr", "1+2", 0).expect("partial parse");
    assert_eq!(parse.root.text, "1+2");
}

#[test]
fn left_recursive_rule_with_bare_self_alternative_does_not_loop() {
    // `expr = expr | base` is a degenerate direct-LR shape: the LR
    // alternative is a bare self-reference (no Sequence wrapper).
    // The seed-and-grow path must treat it as a no-tail LR
    // alternative so the matcher exits with the base seed rather
    // than recursing into itself forever.
    let grammar = "grammar tiny\nrule expr = expr | `a`\nend\n";
    let rules = parse_grammar_source(grammar);
    let parse = interpret_region(&rules, "expr", "a", 0).expect("base seed");
    assert_eq!(parse.root.text, "a");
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
    let rules = parse_grammar_source(grammar);
    let parse = interpret_region(&rules, "expr", "1+2+3", 0).expect("expr parse");
    assert_eq!(parse.root.text, "1+2+3");
    let lhs = parse
        .root
        .find_by_binding("lhs")
        .expect("lhs binding on inner expr");
    // The bound child is itself an `expr` rule that matched `1+2`.
    assert_eq!(lhs.name(), Some("expr"));
    assert_eq!(lhs.text, "1+2");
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
    let rules = parse_grammar_source(grammar);
    let error = interpret_region(&rules, "expr", "+5", 0).expect_err("no seed");
    assert!(
        error
            .expected
            .iter()
            .any(|fragment| matches!(fragment, ExpectedFragment::CharacterClass(_)))
    );
}

#[test]
fn grammar_source_header_captures_name_and_parent() {
    let parsed =
        parse_grammar_source_full("grammar derived extends base-loko\nrule x = `a`\nend\n");
    assert_eq!(parsed.header.name, Some("derived"));
    assert_eq!(parsed.header.extends, Some("base-loko"));
    assert_eq!(parsed.rules.len(), 1);
    assert!(parsed.diagnostics.is_empty());
}

#[test]
fn grammar_source_header_without_extends() {
    let parsed = parse_grammar_source_full("grammar tiny\nrule x = `a`\nend\n");
    assert_eq!(parsed.header.name, Some("tiny"));
    assert_eq!(parsed.header.extends, None);
}

#[test]
fn compiled_grammar_with_parent_inherits_lookups() {
    let parent = CompiledGrammar::compile(parse_grammar_source(
        "grammar parent\nrule digit = [0-9]\nrule shared = `parent`\nend\n",
    ));
    let child_rules = parse_grammar_source("grammar child\nrule shared := `child`\nend\n");
    let child = CompiledGrammar::compile_with_parent(child_rules, &parent);

    // Child override wins for `shared`.
    let shared = child.rule("shared").expect("shared in child");
    let parse = interpret_region_compiled(&child, "shared", "child", 0).expect("child");
    assert_eq!(parse.root.text, "child");
    assert_eq!(shared.name, "shared");

    // Inherited rule resolves through the chain.
    let digit = child.rule("digit").expect("digit inherited");
    assert_eq!(digit.name, "digit");
    let parse = interpret_region_compiled(&child, "digit", "5", 0).expect("digit");
    assert_eq!(parse.root.text, "5");
}

#[test]
fn compiled_grammar_with_parent_chains_through_ancestor_references() {
    // Parent defines `name`, child defines a rule that references `name`.
    let parent = CompiledGrammar::compile(parse_grammar_source(
        "grammar parent\nrule name = [A-Za-z]+\nend\n",
    ));
    let child_rules = parse_grammar_source("grammar child\nrule greeting = `hi` name\nend\n");
    let child = CompiledGrammar::compile_with_parent(child_rules, &parent);

    let parse = interpret_region_compiled(&child, "greeting", "hi Bob", 0).expect("greeting parse");
    assert_eq!(parse.root.text, "hi Bob");
}

#[test]
fn compiled_grammar_validate_parametric_arity_catches_inherited_mismatch() {
    // Parent declares the parametric rule; child mis-invokes it.
    let parent = CompiledGrammar::compile(parse_grammar_source(
        "grammar parent\nrule list-of<elem, sep> = elem (sep elem)*\nend\n",
    ));
    let child_rules = parse_grammar_source(
        "grammar child\nrule digits = list-of<digit>\nrule digit = [0-9]\nend\n",
    );
    let child = CompiledGrammar::compile_with_parent(child_rules, &parent);

    // Source-time validation didn't see list-of (it was inherited);
    // the compile-time pass picks up the mismatch.
    let diagnostics = child.validate_parametric_arity();
    let mismatch = diagnostics
        .iter()
        .find(|d| d.code() == GrammarSourceDiagnosticCode::ParametricRuleArityMismatch)
        .expect("inherited arity diagnostic");
    // Span points at the offending rule in the child.
    let digits = child.rule("digits").expect("digits rule");
    assert_eq!(mismatch.span(), digits.source_span);
}

#[test]
fn compiled_grammar_validate_parametric_arity_is_quiet_when_well_formed() {
    let parent = CompiledGrammar::compile(parse_grammar_source(
        "grammar parent\nrule list-of<elem, sep> = elem (sep elem)*\nend\n",
    ));
    let child_rules = parse_grammar_source(
        "grammar child\nrule digits = list-of<digit, `,`>\nrule digit = [0-9]\nend\n",
    );
    let child = CompiledGrammar::compile_with_parent(child_rules, &parent);
    assert!(child.validate_parametric_arity().is_empty());
}

#[test]
fn super_rule_dispatches_to_parent_definition() {
    // Child overrides `greeting` and uses super to splice in the
    // parent's previous definition before adding its own suffix.
    let parent = CompiledGrammar::compile(parse_grammar_source(
        "grammar parent\nrule greeting = `hello`\nend\n",
    ));
    let child_rules = parse_grammar_source(
        "grammar child extends parent\nrule greeting := super.greeting `world`\nend\n",
    );
    let child = CompiledGrammar::compile_with_parent(child_rules, &parent);
    let parse = interpret_region_compiled(&child, "greeting", "hello world", 0)
        .expect("super splices in parent definition");
    assert_eq!(parse.root.text, "hello world");
}

#[test]
fn super_rule_keeps_local_helpers_in_the_parent_scope() {
    let parent = CompiledGrammar::compile(parse_grammar_source(
        "grammar parent\nrule outer = inner\nrule inner local = `1`\nend\n",
    ));
    let child_rules = parse_grammar_source(
        "grammar child extends parent\n\
         rule outer := super.outer `2`\n\
         rule inner := `9`\n\
         end\n",
    );
    let child = CompiledGrammar::compile_with_parent(child_rules, &parent);
    let parse = interpret_region_compiled(&child, "outer", "12", 0)
        .expect("super.outer matches parent's inner, not child's override");
    assert_eq!(parse.root.text, "12");
    let child_inner_parse = interpret_region_compiled(&child, "inner", "9", 0)
        .expect("child's own inner still uses the override");
    assert_eq!(child_inner_parse.root.text, "9");
}

#[test]
fn super_rule_without_parent_fails_to_match() {
    let grammar = CompiledGrammar::compile(parse_grammar_source(
        "grammar lonely\nrule greeting = super.greeting\nend\n",
    ));
    let result = interpret_region_compiled(&grammar, "greeting", "hello", 0);
    assert!(
        result.is_err(),
        "super reference against a parent-less grammar must fail to match",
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
    let grandparent = CompiledGrammar::compile(parse_grammar_source(
        "grammar grand\nrule item = `g`\nend\n",
    ));
    let parent_rules = parse_grammar_source(
        "grammar parent extends grand\n\
         rule item := `p`\n\
         rule wrapper = super.item\n\
         end\n",
    );
    let parent = CompiledGrammar::compile_with_parent(parent_rules, &grandparent);
    let child_rules = parse_grammar_source("grammar child extends parent\nend\n");
    let child = CompiledGrammar::compile_with_parent(child_rules, &parent);

    let wrapper_match = interpret_region_compiled(&child, "wrapper", "g", 0)
        .expect("inherited wrapper resolves super through its authoring parent");
    assert_eq!(wrapper_match.root.text, "g");

    // Sanity: parent itself sees the same behavior.
    let parent_wrapper_match = interpret_region_compiled(&parent, "wrapper", "g", 0)
        .expect("parent's own wrapper still matches");
    assert_eq!(parent_wrapper_match.root.text, "g");

    // Child invoking `item` directly resolves to parent's item
    // (the closest definition in the chain), not grandparent's.
    let item_match = interpret_region_compiled(&child, "item", "p", 0)
        .expect("inherited item resolves to parent's effective definition");
    assert_eq!(item_match.root.text, "p");
}

#[test]
fn super_rule_inside_inherited_parametric_rule_targets_authoring_parent() {
    // Same shape as super_rule_inside_inherited_rule_targets_the_rules_own_parent,
    // but the inherited rule is *parametric* and reached via
    // Apply rather than via a plain Rule reference. Without
    // owner-aware routing in the Apply arm, super.item inside
    // wrapper<x>'s substituted body would resolve through the
    // child's parent (= parent) and incorrectly reach parent.item.
    let grandparent = CompiledGrammar::compile(parse_grammar_source(
        "grammar grand\nrule item = `g`\nend\n",
    ));
    let parent_rules = parse_grammar_source(
        "grammar parent extends grand\n\
         rule item := `p`\n\
         rule wrapper<x> = x super.item\n\
         end\n",
    );
    let parent = CompiledGrammar::compile_with_parent(parent_rules, &grandparent);
    let child_rules =
        parse_grammar_source("grammar child extends parent\nrule root = wrapper<`!`>\nend\n");
    let child = CompiledGrammar::compile_with_parent(child_rules, &parent);

    let parse = interpret_region_compiled(&child, "root", "!g", 0)
        .expect("inherited parametric wrapper resolves super through authoring parent");
    assert_eq!(parse.root.text, "!g");
}

#[test]
fn inherited_parametric_rule_keeps_local_helpers_in_scope() {
    let parent = CompiledGrammar::compile(parse_grammar_source(
        "grammar parent\n\
         rule inner local = `1`\n\
         rule wrapper<x> = x inner\n\
         end\n",
    ));
    let child_rules = parse_grammar_source(
        "grammar child extends parent\n\
         rule inner := `9`\n\
         rule root = wrapper<`!`>\n\
         end\n",
    );
    let child = CompiledGrammar::compile_with_parent(child_rules, &parent);

    let parse = interpret_region_compiled(&child, "root", "!1", 0)
        .expect("inherited parametric wrapper resolves inner in parent scope");
    assert_eq!(parse.root.text, "!1");

    // Sanity: child invoking inner directly still hits the override.
    let direct = interpret_region_compiled(&child, "inner", "9", 0)
        .expect("child's own inner still uses override");
    assert_eq!(direct.root.text, "9");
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
    let grandparent = CompiledGrammar::compile(parse_grammar_source(
        "grammar grand\nrule pair<x, y> = x y\nend\n",
    ));
    let parent_rules =
        parse_grammar_source("grammar parent extends grand\nrule outer<x, y> = pair<x, y>\nend\n");
    let parent = CompiledGrammar::compile_with_parent(parent_rules, &grandparent);
    let child_rules = parse_grammar_source(
        "grammar child extends parent\n\
         rule digit = [0-9]\n\
         rule root = outer<digit, `,`>\n\
         end\n",
    );
    let child = CompiledGrammar::compile_with_parent(child_rules, &parent);

    let parse = interpret_region_compiled(&child, "root", "1,", 0)
        .expect("chained inherited parametrics route bindings through every frame");
    assert_eq!(parse.root.text, "1,");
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
    let grandparent = CompiledGrammar::compile(parse_grammar_source(
        "grammar grand\nrule digits = `1`\nend\n",
    ));
    let parent_rules = parse_grammar_source(
        "grammar parent extends grand\nrule digits := super.digits `2`\nend\n",
    );
    let parent = CompiledGrammar::compile_with_parent(parent_rules, &grandparent);
    let child_rules = parse_grammar_source(
        "grammar child extends parent\nrule digits := super.digits `3`\nend\n",
    );
    let child = CompiledGrammar::compile_with_parent(child_rules, &parent);

    let parent_match = interpret_region_compiled(&parent, "digits", "12", 0)
        .expect("parent's super.digits reaches grandparent's digits");
    assert_eq!(parent_match.root.text, "12");

    let child_match = interpret_region_compiled(&child, "digits", "123", 0)
        .expect("child's super.digits reaches parent's effective digits");
    assert_eq!(child_match.root.text, "123");
}

#[test]
fn super_rule_round_trips_through_display() {
    use alloc::string::ToString as _;
    let parsed = parse_grammar_source("grammar t\nrule r = super.greeting\nend\n");
    let body = &parsed.first().expect("rule r parsed").expression;
    assert!(matches!(body, RuleExpression::Super(name) if *name == "greeting"));
    assert_eq!(body.to_string(), "super.greeting");
}

#[test]
fn try_compile_with_parent_returns_err_on_inherited_arity_mismatch() {
    let parent = CompiledGrammar::compile(parse_grammar_source(
        "grammar parent\nrule list-of<elem, sep> = elem (sep elem)*\nend\n",
    ));
    let child_rules = parse_grammar_source(
        "grammar child\nrule digits = list-of<digit>\nrule digit = [0-9]\nend\n",
    );
    let error = CompiledGrammar::try_compile_with_parent(child_rules, &parent)
        .expect_err("strict compile should reject mismatched arity");
    assert!(
        error
            .iter()
            .any(|d| d.code() == GrammarSourceDiagnosticCode::ParametricRuleArityMismatch)
    );
}

#[test]
fn try_compile_with_parent_returns_ok_when_well_formed() {
    let parent = CompiledGrammar::compile(parse_grammar_source(
        "grammar parent\nrule list-of<elem, sep> = elem (sep elem)*\nend\n",
    ));
    let child_rules = parse_grammar_source(
        "grammar child\nrule digits = list-of<digit, `,`>\nrule digit = [0-9]\nend\n",
    );
    let compiled = CompiledGrammar::try_compile_with_parent(child_rules, &parent)
        .expect("well-formed grammar compiles");
    let parse = interpret_region_compiled(&compiled, "digits", "1,2,3", 0).expect("digits parse");
    assert_eq!(parse.root.text, "1,2,3");
}

#[test]
fn parametric_rule_definition_records_params() {
    let grammar = "grammar tiny\n\
                   rule list-of<elem, sep> = elem (sep elem)*\n\
                   rule digit = [0-9]\n\
                   end\n";
    let rules = parse_grammar_source(grammar);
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
    let rules = parse_grammar_source(grammar);
    let parse = interpret_region(&rules, "digits", "1,2,3", 0).expect("digits parse");
    assert_eq!(parse.root.text, "1,2,3");
    let digits = parse.root.find_rules("digit");
    assert_eq!(digits.len(), 3);
    assert_eq!(digits[0].text, "1");
    assert_eq!(digits[1].text, "2");
    assert_eq!(digits[2].text, "3");
}

#[test]
fn parametric_rule_arity_mismatch_reports_diagnostic() {
    // `list-of` expects two params; invocation supplies one.
    let grammar = "grammar tiny\n\
                   rule list-of<elem, sep> = elem (sep elem)*\n\
                   rule digits = list-of<digit>\n\
                   rule digit = [0-9]\n\
                   end\n";
    let (rules, diagnostics) = parse_grammar_source_with_diagnostics(grammar);
    // The rule still parses — diagnostics surface the arity error
    // alongside the rule list so callers can decide whether to fail.
    assert_eq!(rules.len(), 3);
    let arity_diag = diagnostics
        .iter()
        .find(|d| d.code() == GrammarSourceDiagnosticCode::ParametricRuleArityMismatch)
        .expect("arity-mismatch diagnostic");
    // The diagnostic points at the offending rule's source span.
    let digits = rules
        .iter()
        .find(|rule| rule.name == "digits")
        .expect("digits rule");
    assert_eq!(arity_diag.span(), digits.source_span);
}

#[test]
fn parametric_rule_arity_skips_unknown_targets() {
    // Apply to a rule not defined locally — could be inherited from a
    // parent grammar; do not flag here.
    let grammar = "grammar tiny\n\
                   rule digits = list-of<digit, `,`>\n\
                   rule digit = [0-9]\n\
                   end\n";
    let (_rules, diagnostics) = parse_grammar_source_with_diagnostics(grammar);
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
    let rules = parse_grammar_source(grammar);
    let parse = interpret_region(&rules, "pair", "1:2,3,4", 0).expect("pair parse");
    // The lhs binding tags the first digit; the rhs binding tags
    // each digit that comes from inside list-of.
    let lhs = parse.root.find_by_binding("lhs").expect("lhs digit");
    assert_eq!(lhs.text, "1");
    let rhs_count = parse
        .root
        .children
        .iter()
        .filter(|child| child.binding_name == Some("rhs"))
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
    let rules = parse_grammar_source(grammar);
    let parse = interpret_region(&rules, "pair", "first::second", 0).expect("pair parse");
    let root = parse.root;

    let rhs = root.find_by_binding("rhs").expect("rhs binding present");
    assert_eq!(rhs.text, "second");

    let names = root.find_rules("name");
    assert_eq!(names.len(), 2);
    assert_eq!(names[0].text, "first");
    assert_eq!(names[1].text, "second");
    // Only the second name carries the binding.
    assert_eq!(names[0].binding_name, None);
    assert_eq!(names[1].binding_name, Some("rhs"));
}

#[test]
fn action_capture_resolves_named_binding_when_in_scope() {
    let grammar = "grammar tiny\n\
                   rule binding = lhs:name `::` rhs:name => emit-binding(lhs: lhs, rhs: rhs, fallback: name)\n\
                   rule name = [A-Za-z]+\n\
                   end\n";
    let rules = parse_grammar_source(grammar);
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
    let rules = parse_grammar_source(grammar)
        .into_iter()
        .map(|rule| rule.with_excluded_text(vec!["define"]))
        .collect::<Vec<_>>();

    let error = interpret_region(&rules, "name", "define", 20).expect_err("excluded word");
    assert_eq!(error.span, Span::new(20, 26));
    assert_eq!(error.expected, vec![ExpectedFragment::Rule("name")]);

    let parse = interpret_region(&rules, "name", "circle", 30).expect("non-excluded name");
    assert_eq!(parse.root.text, "circle");
}

#[test]
fn parse_grammar_source_with_diagnostics_is_empty_on_clean_grammar() {
    let grammar = "grammar tiny\nrule pair = name `:` name\nrule name = [A-Za-z]+\nend\n";
    let (rules, diagnostics) = parse_grammar_source_with_diagnostics(grammar);
    assert_eq!(rules.len(), 2);
    assert!(diagnostics.is_empty());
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
    let (rules, diagnostics) = parse_grammar_source_with_diagnostics(grammar);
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
    let (rules, diagnostics) = parse_grammar_source_with_diagnostics(grammar);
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
    let (rules, diagnostics) = parse_grammar_source_with_diagnostics(grammar);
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
    let (_rules, diagnostics) = parse_grammar_source_with_diagnostics(grammar);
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
    let (rules, diagnostics) = parse_grammar_source_with_diagnostics(grammar);
    assert_eq!(rules.len(), 1);
    let parse = interpret_region(&rules, "x", "a", 0).expect("first rule wins");
    assert_eq!(parse.root.text, "a");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].code(),
        GrammarSourceDiagnosticCode::DuplicateName
    );
}

#[test]
fn parse_grammar_source_reports_bad_rule_annotation_modifier() {
    let grammar = "grammar bad\nrule x @role= = `a`\nrule y = `b`\nend\n";
    let (rules, diagnostics) = parse_grammar_source_with_diagnostics(grammar);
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
    let (rules, diagnostics) = parse_grammar_source_with_diagnostics(grammar);
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].name, "y");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].code(),
        GrammarSourceDiagnosticCode::MissingEquals
    );
}

#[test]
fn parse_grammar_source_legacy_shim_discards_diagnostics() {
    let grammar = "grammar broken\nrule x = `a`\nrule x = `b`\nend\n";
    let rules = parse_grammar_source(grammar);
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].name, "x");
}

#[test]
fn parse_grammar_source_accepts_equals_in_literal_body() {
    let grammar = "grammar ops\nrule equals = `=`\nend\n";
    let (rules, diagnostics) = parse_grammar_source_with_diagnostics(grammar);
    assert!(diagnostics.is_empty());
    let parse = interpret_region(&rules, "equals", "=", 0).expect("equals literal");
    assert_eq!(parse.root.text, "=");
}

#[test]
fn parse_grammar_source_preserves_full_span_without_trailing_newline() {
    let grammar = "rule bad with no equals";
    let (_rules, diagnostics) = parse_grammar_source_with_diagnostics(grammar);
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
    let (rules, diagnostics) = parse_grammar_source_with_diagnostics(grammar);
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
    let rules = parse_grammar_source(grammar);
    assert!(matches!(rules[0].trivia, TriviaMode::Raw));
    // No whitespace between `(` and `)`: matches.
    let parse = interpret_region(&rules, "pair", "()", 0).expect("()");
    assert_eq!(parse.root.text, "()");
    // Whitespace between: raw rule's Literal does not skip trivia, so the
    // inner `)` literal fails.
    interpret_region(&rules, "pair", "( )", 0).expect_err("space rejected");
}

#[test]
fn non_raw_rule_skips_internal_whitespace() {
    let grammar = "grammar tiny\nrule pair = `(` `)`\nend\n";
    let rules = parse_grammar_source(grammar);
    assert!(matches!(rules[0].trivia, TriviaMode::Default));
    // Default trivia mode skips whitespace before each literal.
    let parse = interpret_region(&rules, "pair", "( )", 0).expect("space accepted");
    assert_eq!(parse.root.text, "( )");
}

#[test]
fn raw_rule_matches_strings_with_until_delimiter() {
    let grammar = "grammar tiny\n\
                   rule string-literal raw = `\"` until(`\"`) `\"`\n\
                   end\n";
    let rules = parse_grammar_source(grammar);
    let parse =
        interpret_region(&rules, "string-literal", "\"hello world\"", 0).expect("string literal");
    assert_eq!(parse.root.text, "\"hello world\"");
}

#[test]
fn raw_rule_modifier_unknown_modifier_diagnostic() {
    let grammar = "grammar oops\nrule foo bogus = `a`\nrule good = `b`\nend\n";
    let (rules, diagnostics) = parse_grammar_source_with_diagnostics(grammar);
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
    let rules = parse_grammar_source(grammar);
    // Raw root rules do not let trailing whitespace slide; the trailing
    // spaces are unconsumed input and must produce an EndOfRegion error.
    let error = interpret_region(&rules, "pair", "()   ", 0).expect_err("trailing whitespace");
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
    let rules = parse_grammar_source(grammar);
    // Inside a raw rule, the missing-literal failure should land on the
    // unexpected whitespace itself, not on a non-whitespace character past
    // any trivia skip.
    let error = interpret_region(&rules, "pair", "( )", 0).expect_err("interior space");
    assert_eq!(error.span.start, 1, "should point at the space");
    assert_eq!(error.span.end, 2);
}

#[test]
fn inspect_region_raw_root_reports_trailing_trivia() {
    // The raw root contract also applies to the report-oriented API:
    // inspect_region returns the matched root *and* a complete-region
    // failure pointing at the unconsumed trailing whitespace.
    let grammar = "grammar tiny\nrule pair raw = `(` `)`\nend\n";
    let rules = parse_grammar_source(grammar);
    let report = inspect_region(&rules, "pair", "()   ", 0);
    let root = report.root.as_ref().expect("root matched");
    assert_eq!(root.text, "()");
    let error = report.error.as_ref().expect("trailing trivia rejected");
    assert_eq!(error.expected, vec![ExpectedFragment::EndOfRegion]);
    assert_eq!(error.span.start, 2);
}

#[test]
fn cut_prevents_fallthrough_after_match() {
    let grammar = "grammar tiny\nrule x = ^`a` `b` | `c`\nend\n";
    let rules = parse_grammar_source(grammar);
    // No cut hit: the c alternative is still reachable.
    let parse = interpret_region(&rules, "x", "c", 0).expect("c branch");
    assert_eq!(parse.root.text, "c");

    // Cut fires after matching `a`; `b` then fails and the choice does
    // not fall through to `c`. The expected fragment should be `b`, not `c`.
    let error = interpret_region(&rules, "x", "a", 0).expect_err("a without b");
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
    let rules = parse_grammar_source(grammar);
    // `a` matches, cut fires, then `b` fails. The Optional swallows the
    // committed failure, so `c` still matches.
    let parse = interpret_region(&rules, "x", "c", 0).expect("optional skipped");
    assert_eq!(parse.root.text, "c");
}

#[test]
fn cut_inside_one_or_more_does_not_bubble() {
    // A committed failure inside the required first match of a
    // repetition must not abort the enclosing choice. After matching
    // `a` and failing `b`, the outer choice should still fall through
    // to the `a` alternative.
    let grammar = "grammar tiny\nrule x = (^`a` `b`)+ | `a`\nend\n";
    let rules = parse_grammar_source(grammar);
    let parse = interpret_region(&rules, "x", "a", 0).expect("falls through to `a`");
    assert_eq!(parse.root.text, "a");
}

#[test]
fn cut_inside_lookahead_does_not_bubble() {
    // Positive lookahead is non-consuming; a committed failure inside
    // the predicate must not commit the enclosing choice.
    let grammar = "grammar tiny\nrule x = &(^`a` `b`) `c` | `a`\nend\n";
    let rules = parse_grammar_source(grammar);
    // After cut matches `a` and `b` fails inside the lookahead, the
    // committed flag is cleared and the choice falls through to `a`.
    let parse = interpret_region(&rules, "x", "a", 0).expect("falls through to `a`");
    assert_eq!(parse.root.text, "a");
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
    let rules = parse_grammar_source(grammar);
    let parse = interpret_region(&rules, "pair", "hello", 0).expect("name lookahead");
    assert_eq!(parse.root.text, "hello");
    // The positive lookahead leaves no children of its own; only the
    // captured `name` should remain.
    assert_eq!(
        parse
            .root
            .children
            .iter()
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
    let rules = parse_grammar_source(grammar);
    interpret_region(&rules, "item", "begin", 0).expect("non-end name");
    let error = interpret_region(&rules, "item", "end", 0).expect_err("end rejected");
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
    let rules = parse_grammar_source(grammar);
    let parse = interpret_region(&rules, "both", "foo!", 0).expect("foo with bang");
    assert_eq!(parse.root.text, "foo!");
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
    let (rules, diagnostics) = parse_grammar_source_with_diagnostics(
        r"rule name raw = [a-\u{7a}\u{C0}-Ö\u{10000}-\u{EFFFF}\u{5d}]+",
    );
    assert!(diagnostics.is_empty());
    let text = "azÀÖ𐀀\u{effff}]";
    let parsed = interpret_region(&rules, "name", text, 0).unwrap();
    assert_eq!(parsed.root.span.end, text.len());
    for bad in ["A", "×", "\u{ffff}", "\u{f0000}"] {
        assert!(interpret_region(&rules, "name", bad, 0).is_err(), "{bad}");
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
        let (rules, diagnostics) = parse_grammar_source_with_diagnostics(&source);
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
    let rules = parse_grammar_source(
        "grammar t\n\
         rule root = `begin` item* `end`\n\
         rule item = `x` !`?` word? `;`\n\
         rule word raw = [a-c]+\n\
         end\n",
    );
    let source = "begin x; x end";
    let error = interpret_rule_error(&rules, "root", source, 0, 0);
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
fn compiled_grammar_matches_slice_behavior() {
    let grammar = "grammar tiny\n\
                   rule pair = name `:` type-name\n\
                   rule name = [A-Za-z_]+\n\
                   rule type-name = `<` name `>`\n\
                   end\n";
    let rules = parse_grammar_source(grammar);
    let compiled = CompiledGrammar::compile(rules.clone());

    // Lookup parity.
    for rule in compiled.rules() {
        assert!(compiled.rule(rule.name).is_some(), "rule {}", rule.name);
    }
    assert!(compiled.rule("missing").is_none());

    // Parse parity for success.
    let from_slice =
        interpret_region(&rules, "pair", "radius: <integer>", 100).expect("slice parse");
    let from_compiled = interpret_region_compiled(&compiled, "pair", "radius: <integer>", 100)
        .expect("compiled parse");
    assert_eq!(from_slice, from_compiled);

    // Parse parity for failure.
    let slice_err = interpret_region(&rules, "pair", "", 0).expect_err("slice err");
    let compiled_err =
        interpret_region_compiled(&compiled, "pair", "", 0).expect_err("compiled err");
    assert_eq!(slice_err, compiled_err);

    // Inspect parity for trailing input.
    let slice_report = inspect_region(&rules, "pair", "radius: <integer> trail", 0);
    let compiled_report = inspect_region_compiled(&compiled, "pair", "radius: <integer> trail", 0);
    assert_eq!(slice_report, compiled_report);

    // interpret_rule_error parity.
    let slice_rule_err = interpret_rule_error(&rules, "name", "123", 0, 0);
    let compiled_rule_err = interpret_rule_error_compiled(&compiled, "name", "123", 0, 0);
    assert_eq!(slice_rule_err, compiled_rule_err);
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
    let rules = parse_grammar_source(grammar);
    let parse = interpret_region(&rules, "pair", "alpha: beta", 0).expect("pair parse");

    let outer = parse.root.descendants_in_span(parse.root.span);
    assert!(
        outer.len() >= 3,
        "outer span should contain at least the two names and root, got {}",
        outer.len()
    );
    assert!(outer.iter().any(|node| node.is_rule("pair")));

    let alpha_only = parse.root.descendants_in_span(Span::new(0, 5));
    let names: Vec<_> = alpha_only
        .iter()
        .filter(|node| node.is_rule("name"))
        .map(|node| node.text)
        .collect();
    assert_eq!(names, vec!["alpha"]);
}

#[test]
fn path_to_offset_walks_to_smallest_covering_node() {
    let grammar = "grammar tiny\nrule pair = name `:` name\nrule name = [A-Za-z]+\nend\n";
    let rules = parse_grammar_source(grammar);
    let parse = interpret_region(&rules, "pair", "alpha: beta", 0).expect("pair parse");

    let path = parse.root.path_to_offset(8);
    assert!(!path.is_empty(), "8 should be inside the second name");
    assert_eq!(path[0].name(), Some("pair"));
    let last = path.last().expect("non-empty path");
    assert!(
        last.is_rule("name") || last.role() == RuleNodeRole::CharacterClass,
        "deepest node should be inside the name token, got {:?}",
        last.kind
    );
    assert!(last.text.contains('e') || last.text.contains('b'));

    let outside = parse.root.path_to_offset(parse.root.span.end + 1);
    assert!(outside.is_empty());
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
    let compiled = CompiledGrammar::compile(parse_grammar_source(grammar));
    assert_eq!(compiled.trivia_policy(), TriviaPolicy::Default);

    let parse = interpret_region_compiled(&compiled, "pair", "// lead\n  a // mid\n b // tail", 0)
        .expect("default trivia skips whitespace and // comments");
    assert_eq!(parse.root.text, "a // mid\n b");
}

#[test]
fn custom_hash_comment_trivia_works_for_slice_and_compiled() {
    let grammar = "\
grammar hash_lang
rule trivia raw = [\\s] | hash-comment
rule hash-comment raw = `#` [^\\n]*
rule pair = name `:` name
rule name = [A-Za-z_]+
end
";
    let rules = parse_grammar_source(grammar);
    let compiled = CompiledGrammar::compile(rules.clone());
    assert_eq!(
        compiled.trivia_policy(),
        TriviaPolicy::Rule(TRIVIA_RULE_NAME)
    );

    let source = "# leading\n alpha # mid\n : # after colon\n beta # trailing";
    let from_slice = interpret_region(&rules, "pair", source, 0).expect("slice parse");
    let from_compiled =
        interpret_region_compiled(&compiled, "pair", source, 0).expect("compiled parse");
    assert_eq!(from_slice, from_compiled);
    assert_eq!(from_compiled.root.find_rules("name").len(), 2);
    // Trivia nodes must never leak into the parse tree.
    assert!(from_compiled.root.find_rules("trivia").is_empty());
    assert!(from_compiled.root.find_rules("hash-comment").is_empty());

    // Default `//` comments are NOT skipped under the custom `#` trivia rule.
    let err = interpret_region_compiled(&compiled, "pair", "// not a comment\nalpha: beta", 0)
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
    let compiled = CompiledGrammar::compile(parse_grammar_source(grammar));
    let parse = interpret_region_compiled(
        &compiled,
        "query",
        "-- header\nselect -- cols\n name from -- tbl\n users -- end",
        0,
    )
    .expect("SQL -- comments should be skipped");
    let idents: Vec<&str> = parse
        .root
        .find_rules("ident")
        .into_iter()
        .map(|node| node.text)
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
    let compiled = CompiledGrammar::compile(parse_grammar_source(grammar));
    let parse = interpret_region_compiled(
        &compiled,
        "pair",
        "/* lead */ a /* mid 1 *//* mid 2 */ b /* tail */",
        0,
    )
    .expect("/* ... */ block comments should be skipped");
    assert_eq!(parse.root.text, "a /* mid 1 *//* mid 2 */ b");

    // Unterminated block comment does not match `trivia` and fails cleanly.
    let err = interpret_region_compiled(&compiled, "pair", "/* unterminated a b", 0)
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
    let compiled = CompiledGrammar::compile(parse_grammar_source(grammar));
    let parse = interpret_region_compiled(&compiled, "pair", " \t\n a \r\n b \t", 0)
        .expect("whitespace-only trivia skips whitespace");
    assert_eq!(parse.root.text, "a \r\n b");

    let err = interpret_region_compiled(&compiled, "pair", "a // comment\n b", 0)
        .expect_err("whitespace-only trivia must not skip // comments");
    assert_eq!(err.span, Span::new(2, 4));
}

#[test]
fn trivia_policy_none_disables_skipping_for_non_raw_rules() {
    let grammar = "grammar strict\nrule pair = `(` `)`\nend\n";
    let compiled = CompiledGrammar::compile(parse_grammar_source(grammar))
        .with_trivia_policy(TriviaPolicy::None);
    assert_eq!(compiled.trivia_policy(), TriviaPolicy::None);

    interpret_region_compiled(&compiled, "pair", "()", 0)
        .expect("adjacent literals match with TriviaPolicy::None");
    let err = interpret_region_compiled(&compiled, "pair", "( )", 0)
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
    let compiled = CompiledGrammar::compile(parse_grammar_source(grammar))
        .with_trivia_policy(TriviaPolicy::Rule("space"));
    assert_eq!(compiled.trivia_policy(), TriviaPolicy::Rule("space"));

    let parse = interpret_region_compiled(&compiled, "pair", "; lisp comment\n a ; mid\n b", 0)
        .expect("custom named trivia rule `space` should skip ; comments");
    assert_eq!(parse.root.text, "a ; mid\n b");
}

#[test]
fn custom_trivia_is_inherited_and_overridable_across_extends() {
    let parent_src = "\
grammar parent
rule trivia raw = [\\s] | `#` [^\\n]*
rule pair = `a` `b`
end
";
    let parent = CompiledGrammar::compile(parse_grammar_source(parent_src));

    // Child without its own trivia rule inherits parent's `#` comment trivia.
    let child_inherit = CompiledGrammar::compile_with_parent(
        parse_grammar_source("grammar child extends parent\nrule triple = pair `c`\nend\n"),
        &parent,
    );
    assert_eq!(
        child_inherit.trivia_policy(),
        TriviaPolicy::Rule(TRIVIA_RULE_NAME)
    );
    interpret_region_compiled(
        &child_inherit,
        "triple",
        "# lead\n a # mid\n b # more\n c",
        0,
    )
    .expect("child inherits parent trivia rule");

    // Child overrides trivia to `--` comments; the override governs even inside
    // inherited rule `pair`.
    let child_override = CompiledGrammar::compile_with_parent(
        parse_grammar_source(
            "grammar child extends parent\n\
             rule trivia raw := [\\s] | `--` [^\\n]*\n\
             end\n",
        ),
        &parent,
    );
    interpret_region_compiled(&child_override, "pair", "-- lead\n a -- mid\n b", 0)
        .expect("child trivia override applies inside inherited parent rule");
    interpret_region_compiled(&child_override, "pair", "# old comment\n a b", 0)
        .expect_err("parent's # comment trivia is replaced by child's override");

    // Child composes parent's trivia with `super.trivia` to add block comments.
    let child_compose = CompiledGrammar::compile_with_parent(
        parse_grammar_source(
            "grammar child extends parent\n\
             rule trivia raw := super.trivia | `/*` until(`*/`) `*/`\n\
             end\n",
        ),
        &parent,
    );
    interpret_region_compiled(
        &child_compose,
        "pair",
        "# hash\n /* block */ a /* mid */ # mid2\n b",
        0,
    )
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
    let star_compiled = CompiledGrammar::compile(parse_grammar_source(star_grammar));
    interpret_region_compiled(&star_compiled, "pair", "# hi\n a  b", 0)
        .expect("nullable star trivia terminates cleanly");
    interpret_region_compiled(&star_compiled, "pair", "x", 0)
        .expect_err("non-matching input terminates cleanly");

    // Purely optional trivia rule that can match zero width.
    let opt_grammar = "\
grammar nullable_opt
rule trivia raw = [x]?
rule pair = `(` `)`
end
";
    let opt_compiled = CompiledGrammar::compile(parse_grammar_source(opt_grammar));
    interpret_region_compiled(&opt_compiled, "pair", "xx(x)x", 0)
        .expect("optional trivia consumes x and stops at zero progress");

    // Direct self-cycle in trivia rule must not overflow stack or spin.
    let cyclic_grammar = "\
grammar cyclic_trivia
rule trivia raw = trivia
rule pair = `(` `)`
end
";
    let cyclic_compiled = CompiledGrammar::compile(parse_grammar_source(cyclic_grammar));
    interpret_region_compiled(&cyclic_compiled, "pair", "()", 0)
        .expect("cyclic trivia fails cleanly without recursing infinitely");

    // Non-`raw` trivia rule must not recursively invoke trivia skipping.
    let non_raw_trivia = "\
grammar non_raw_trivia
rule trivia = [\\s] | `#` [^\\n]*
rule pair = `a` `b`
end
";
    let non_raw_compiled = CompiledGrammar::compile(parse_grammar_source(non_raw_trivia));
    interpret_region_compiled(&non_raw_compiled, "pair", " # c\n a # c2\n b", 0)
        .expect("non-raw trivia runs in raw mode internally");

    // Missing trivia rule name skips nothing without panicking.
    let missing_trivia = CompiledGrammar::compile(parse_grammar_source(
        "grammar missing\nrule pair = `(` `)`\nend\n",
    ))
    .with_trivia_policy(TriviaPolicy::Rule("does-not-exist"));
    interpret_region_compiled(&missing_trivia, "pair", "()", 0)
        .expect("missing custom trivia rule skips nothing");
    interpret_region_compiled(&missing_trivia, "pair", "( )", 0)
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
    let compiled = CompiledGrammar::compile(parse_grammar_source(grammar));
    interpret_region_compiled(&compiled, "doc", "# hi\n [abc] # mid\n : # gap\n [def]", 0)
        .expect("custom trivia works between wrapped raw tokens");
    interpret_region_compiled(&compiled, "doc", "[# nope\nabc] : [def]", 0)
        .expect_err("raw rule must not skip custom # trivia internally");
    interpret_region_compiled(&compiled, "token-raw", "# lead\n [abc]", 0)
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
    let compiled = CompiledGrammar::compile(parse_grammar_source(grammar));
    let source = "# lead\nitem one;\n???\n# mid\nitem two;\n# tail";
    let report = interpret_region_recovering(&compiled, "items", source, 0);
    let root = report.root.expect("recovering root");
    let matched: Vec<&str> = root
        .find_rules("name")
        .into_iter()
        .map(|node| node.text)
        .collect();
    assert_eq!(matched, vec!["one", "two"]);
    assert_eq!(report.errors.len(), 1);

    let err = interpret_rule_error_compiled(&compiled, "item", "# comment\nitem 123;", 0, 0);
    assert_eq!(err.span, Span::new(15, 18));
}

#[test]
fn override_and_extend_operators_parse_and_match() {
    let base = parse_grammar_source_full(
        "\
grammar base
rule trivia raw = [\\s] | `#` [^\\n]*
rule expr = number | ident
rule number = [0-9]+
rule ident = [a-z]+
end
",
    );
    let mid = parse_grammar_source_full(
        "\
grammar mid extends base
rule trivia raw += `/*` until(`*/`) `*/`
rule expr @role=expr += hex
rule hex raw = `0` [x] [0-9a-fA-F]+
end
",
    );
    let leaf = parse_grammar_source_full(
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

    let compiled = CompiledGrammar::resolve_target(&[leaf, base, mid], "leaf")
        .expect("three-level inheritance stack resolves cleanly");

    // `+=` extends ordered choice across all three levels (`bin | hex | number | ident`).
    assert_eq!(
        interpret_region_compiled(&compiled, "expr", "/* c */ # h\n 0b1010", 0)
            .expect("leaf bin extension and extended trivia")
            .root
            .text,
        "0b1010"
    );
    assert_eq!(
        interpret_region_compiled(&compiled, "expr", "0xDEAD", 0)
            .expect("mid hex extension")
            .root
            .text,
        "0xDEAD"
    );
    assert_eq!(
        interpret_region_compiled(&compiled, "expr", "42", 0)
            .expect("base number fallback")
            .root
            .text,
        "42"
    );
    // `:=` overrode `ident` in `leaf` to allow digits and underscores.
    assert_eq!(
        interpret_region_compiled(&compiled, "expr", "foo_1", 0)
            .expect("leaf ident override")
            .root
            .text,
        "foo_1"
    );
}

#[test]
fn override_and_extend_unknown_super_rule_rejected() {
    let base = parse_grammar_source_full("grammar base\nrule a = `a`\nend\n");
    let bad_override =
        parse_grammar_source_full("grammar child extends base\nrule missing := `x`\nend\n");
    let bad_extend =
        parse_grammar_source_full("grammar child extends base\nrule missing += `x`\nend\n");

    let base_compiled = CompiledGrammar::compile_named("base", base.rules.clone());
    let override_err =
        CompiledGrammar::try_compile_with_parent(bad_override.rules.clone(), &base_compiled)
            .expect_err("`:=` targeting missing parent rule must fail");
    assert_eq!(
        override_err.iter().map(|d| d.code()).collect::<Vec<_>>(),
        vec![GrammarSourceDiagnosticCode::UnknownSuperRule]
    );

    let extend_err = CompiledGrammar::resolve_stack(&[base, bad_extend])
        .expect_err("`+=` targeting missing parent rule must fail in resolve_stack");
    match extend_err {
        GrammarInheritanceError::ValidationFailed {
            grammar,
            diagnostics,
        } => {
            assert_eq!(grammar, "child");
            assert_eq!(
                diagnostics.iter().map(|d| d.code()).collect::<Vec<_>>(),
                vec![GrammarSourceDiagnosticCode::UnknownSuperRule]
            );
        }
        other => panic!("expected ValidationFailed, got {other:?}"),
    }

    // Root grammar without parent using `:=` also reports UnknownSuperRule.
    let root_bad =
        CompiledGrammar::compile(parse_grammar_source("grammar lonely\nrule a := `a`\nend\n"));
    assert_eq!(
        root_bad
            .validate_inheritance()
            .iter()
            .map(|d| d.code())
            .collect::<Vec<_>>(),
        vec![GrammarSourceDiagnosticCode::UnknownSuperRule]
    );
}

#[test]
fn direct_and_effective_rules_report_provenance_across_multi_level_chain() {
    let base = parse_grammar_source_full(
        "\
grammar base
rule alpha = `a`
rule beta = `b`
rule gamma = `g`
end
",
    );
    let mid = parse_grammar_source_full(
        "\
grammar mid extends base
rule delta = `d`
rule beta := `B`
end
",
    );
    let leaf = parse_grammar_source_full(
        "\
grammar leaf extends mid
rule epsilon = `e`
rule gamma := `G`
rule beta += `b2`
end
",
    );

    let leaf_compiled = CompiledGrammar::resolve_target(&[base, mid, leaf], "leaf")
        .expect("three-level chain resolves");

    // Inheritance chain is base-first.
    let chain_names: Vec<Option<&str>> = leaf_compiled
        .inheritance_chain()
        .into_iter()
        .map(CompiledGrammar::name)
        .collect();
    assert_eq!(chain_names, vec![Some("base"), Some("mid"), Some("leaf")]);
    assert_eq!(
        leaf_compiled.parent().and_then(CompiledGrammar::name),
        Some("mid")
    );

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
    let child = parse_grammar_source_full("grammar child extends base\nrule b = `b`\nend\n");
    let base = parse_grammar_source_full("grammar base\nrule a = `a`\nend\n");
    let resolved = CompiledGrammar::resolve_stack(&[child.clone(), base.clone()])
        .expect("out-of-order stack resolves");
    assert_eq!(resolved[0].name(), Some("child"));
    assert_eq!(resolved[1].name(), Some("base"));

    // Missing grammar header name.
    let unnamed = parse_grammar_source_full("rule a = `a`\n");
    assert_eq!(
        CompiledGrammar::resolve_stack(&[unnamed]),
        Err(GrammarInheritanceError::MissingGrammarName { index: 0 })
    );

    // Duplicate grammar name.
    assert_eq!(
        CompiledGrammar::resolve_stack(&[base.clone(), base.clone()]),
        Err(GrammarInheritanceError::DuplicateGrammarName { name: "base" })
    );

    // Missing parent grammar.
    assert_eq!(
        CompiledGrammar::resolve_stack(&[child]),
        Err(GrammarInheritanceError::MissingParent {
            grammar: "child",
            parent: "base",
        })
    );

    // Self-inheritance cycle.
    let self_cycle = parse_grammar_source_full("grammar loop extends loop\nrule a = `a`\nend\n");
    assert_eq!(
        CompiledGrammar::resolve_stack(&[self_cycle]),
        Err(GrammarInheritanceError::InheritanceCycle {
            chain: vec!["loop", "loop"],
        })
    );

    // Multi-grammar cycle.
    let a = parse_grammar_source_full("grammar a extends b\nrule r = `a`\nend\n");
    let b = parse_grammar_source_full("grammar b extends c\nrule r = `b`\nend\n");
    let c = parse_grammar_source_full("grammar c extends b\nrule r = `c`\nend\n");
    let cycle_err = CompiledGrammar::resolve_stack(&[a, b, c]).expect_err("cycle must fail");
    assert_eq!(
        cycle_err,
        GrammarInheritanceError::InheritanceCycle {
            chain: vec!["b", "c", "b"],
        }
    );
    assert!(alloc::format!("{cycle_err}").contains("b -> c -> b"));

    // Unknown target grammar.
    assert_eq!(
        CompiledGrammar::resolve_target(&[base], "missing"),
        Err(GrammarInheritanceError::UnknownGrammar { name: "missing" })
    );

    // Source diagnostic surfaces as ValidationFailed.
    let malformed = parse_grammar_source_full("grammar broken\nnot-a-rule\nend\n");
    match CompiledGrammar::resolve_stack(&[malformed]) {
        Err(GrammarInheritanceError::ValidationFailed {
            grammar,
            diagnostics,
        }) => {
            assert_eq!(grammar, "broken");
            assert_eq!(
                diagnostics.iter().map(|d| d.code()).collect::<Vec<_>>(),
                vec![GrammarSourceDiagnosticCode::MissingRuleKeyword]
            );
        }
        other => panic!("expected ValidationFailed, got {other:?}"),
    }

    // Cross-grammar parametric arity mismatch surfaces as ValidationFailed.
    let param_base = parse_grammar_source_full("grammar pbase\nrule pair<x, y> = x y\nend\n");
    let param_child =
        parse_grammar_source_full("grammar pchild extends pbase\nrule root = pair<`a`>\nend\n");
    match CompiledGrammar::resolve_stack(&[param_base, param_child]) {
        Err(GrammarInheritanceError::ValidationFailed {
            grammar,
            diagnostics,
        }) => {
            assert_eq!(grammar, "pchild");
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
        let rules = parse_grammar_source(&source);
        assert!(
            interpret_region(&rules, "root", "a", 0).is_err(),
            "{definition}"
        );
        assert!(interpret_region(&rules, "take", "a", 0).is_err());
    }
}

#[test]
fn parametric_calls_respect_rule_boundaries() {
    // An inner cut cannot suppress the caller's fallback, on either success or failure.
    for body in ["^x", "^x `!`"] {
        let grammar = alloc::format!("rule root = token<`a`> `?` | `a`\nrule token<x> = {body}\n");
        let rules = parse_grammar_source(&grammar);
        assert!(interpret_region(&rules, "root", "a", 0).is_ok(), "{body}");
    }
}

#[test]
fn parametric_calls_use_the_targets_trivia_and_exclusions() {
    let rules = parse_grammar_source("rule root = pair<[0-9]>\nrule pair<x> raw = x `!`\n");
    assert!(interpret_region(&rules, "root", "1 !", 0).is_err());

    let mut rules = parse_grammar_source("rule root raw = pair<[0-9]>\nrule pair<x> = x `!`\n");
    assert!(interpret_region(&rules, "root", " 1 !", 0).is_ok());
    rules[1].excluded_text.push("1 !");
    assert!(interpret_region(&rules, "root", " 1 !", 0).is_err());
}

#[test]
fn parametric_memo_separates_same_inner_call_with_different_bindings() {
    let rules = parse_grammar_source(
        "rule root = wrap<`!`> | wrap<`?`>\nrule wrap<x> = inner<x>\nrule inner<y> = y\n",
    );
    assert!(interpret_region(&rules, "root", "?", 0).is_ok());
}

#[test]
fn parametric_cycles_fail_only_the_recursive_path() {
    for body in ["loop<x>", "other<x>", "loop<(x x)>"] {
        let grammar = alloc::format!(
            "rule root = loop<`!`> | `?`\nrule loop<x> = {body}\nrule other<y> = loop<y>\n"
        );
        let rules = parse_grammar_source(&grammar);
        let error = interpret_region(&rules, "root", "!", 17).unwrap_err();
        assert_eq!(error.span, Span::new(17, 18));
        assert!(interpret_region(&rules, "root", "?", 0).is_ok());
    }
}

#[test]
fn parametric_recursion_can_consume_input_and_nest_finite_arguments() {
    let rules = parse_grammar_source(
        "rule root = chain<id<id<[0-9]>>, `,`>\nrule chain<x, sep> = x (sep chain<x, sep>)?\nrule id<t> = t\n",
    );
    let input = "1,2,3,4,5,6,7,8,9,1,2,3,4,5,6,7,8,9,1,2,3,4,5,6,7,8";
    assert!(interpret_region(&rules, "root", input, 0).is_ok());
}

#[test]
fn composed_rule_signature_cannot_invalidate_inherited_calls() {
    let base =
        parse_grammar_source_full("grammar base\nrule pair<x> = x x\nrule root = pair<[0-9]>\nend");
    let child =
        parse_grammar_source_full("grammar child extends base\nrule pair<x, y> := x y\nend");
    let Err(GrammarInheritanceError::ValidationFailed { diagnostics, .. }) =
        CompiledGrammar::resolve_target(&[base, child], "child")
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
    let base =
        CompiledGrammar::compile(parse_grammar_source("rule use<x> = x\nrule token = [a-z]"));
    let rules = parse_grammar_source(
        "rule ordinary = missing\nrule nested = use<(&missing | token)>\nrule application = missing<token>\nrule parent = super.missing\nrule bare = use\nrule shadow<use> = use\n",
    );
    let grammar = CompiledGrammar::compile_with_parent(rules.clone(), &base);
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
        assert_eq!(error.span(), rule.source_span);
    }
    assert!(CompiledGrammar::try_compile_with_parent(rules, &base).is_err());
}

#[test]
fn validation_does_not_resolve_an_inherited_reference_against_a_child() {
    let parent = CompiledGrammar::compile(parse_grammar_source("rule inherited = missing"));
    let child =
        CompiledGrammar::compile_with_parent(parse_grammar_source("rule missing = [a-z]"), &parent);
    let errors = child.validate();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].code().as_str(), "unknown-rule");
}

#[test]
fn recovery_requires_the_first_item_for_plus_even_at_eof() {
    let grammar = CompiledGrammar::compile(parse_grammar_source(
        "rule many = item*\nrule some = item+\nrule item = [a-z]\n",
    ));
    for source in ["", "  // empty"] {
        let report = interpret_region_recovering(&grammar, "some", source, 17);
        let end = 17 + source.len();
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].span, Span::new(end, end));
        assert!(report.root.unwrap().children.is_empty());
        assert!(
            interpret_region_recovering(&grammar, "many", source, 17)
                .errors
                .is_empty()
        );
    }
}

#[test]
fn recovery_preserves_skipped_unicode_and_ignores_zero_width_resyncs() {
    let grammar = CompiledGrammar::compile(parse_grammar_source(
        "rule root = item*\nrule item = [0-9]?\n",
    ));
    let report = interpret_region_recovering(&grammar, "root", "  é🐾2", 10);
    let children = report.root.unwrap().children;
    assert_eq!(report.errors.len(), 1);
    assert_eq!(children.len(), 2);
    assert_eq!(children[0].role(), RuleNodeRole::RecoveryError);
    assert_eq!(children[0].text, "é🐾");
    assert_eq!(children[0].span, Span::new(12, 18));
    assert_eq!(children[1].text, "2");
}

#[test]
fn recovery_uses_local_helpers_and_entry_grammars_trivia() {
    let parent = CompiledGrammar::compile(parse_grammar_source(
        "rule root = item+\nrule item local = [a] `!`\n",
    ));
    let grammar = CompiledGrammar::compile_with_parent(
        parse_grammar_source("rule item := [b]\nrule trivia raw = [#]\n"),
        &parent,
    );
    let report = interpret_region_recovering(&grammar, "root", "#a!#a;#a!", 30);
    assert_eq!(report.errors.len(), 1);
    assert_eq!(report.errors[0].span, Span::new(35, 36));
    assert!(
        report.errors[0]
            .expected
            .contains(&ExpectedFragment::Literal("!"))
    );
    let children = report.root.unwrap().children;
    assert_eq!(children.len(), 3);
    assert_eq!(children[0].text, "a!");
    assert_eq!(children[2].text, "a!");
}

#[test]
fn error_positions_are_bounded_utf8_offsets() {
    let rules = parse_grammar_source("rule root = [0-9]");
    let grammar = CompiledGrammar::compile(rules.clone());
    for (position, expected) in [(1, Span::new(10, 12)), (99, Span::new(12, 12))] {
        assert_eq!(
            interpret_rule_error(&rules, "root", "é", position, 10).span,
            expected
        );
        assert_eq!(
            interpret_rule_error_compiled(&grammar, "root", "é", position, 10).span,
            expected
        );
    }
}

#[test]
fn recovery_preserves_raw_item_boundaries_and_nullable_first_matches() {
    let grammar = CompiledGrammar::compile(parse_grammar_source(
        "rule root = item+\nrule item raw = [a ]?\n",
    ));
    for input in ["", "a a "] {
        let strict = interpret_region_compiled(&grammar, "root", input, 4).unwrap();
        let recovered = interpret_region_recovering(&grammar, "root", input, 4);
        assert!(recovered.errors.is_empty());
        assert_eq!(recovered.root.unwrap().children, strict.root.children);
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
        let (rules, diagnostics) = parse_grammar_source_with_diagnostics(&grammar);
        assert!(diagnostics.is_empty(), "{expression}: {diagnostics:?}");
        assert!(
            interpret_region(&rules, "root", input, 0).is_ok(),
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
        let rules = parse_grammar_source(&grammar);
        let tree = interpret_region(&rules, "expr", "1+2+3", 0).unwrap().root;
        assert_eq!(tree.find_by_binding("lhs").unwrap().text, "1+2");
    }
}

#[test]
fn left_recursion_obeys_ordered_choice_and_committed_failures() {
    let rules = parse_grammar_source("rule expr = [0-9] | expr `+` [0-9]");
    assert!(interpret_region(&rules, "expr", "1+2", 0).is_err());

    let rules = parse_grammar_source("rule expr = expr `+` [0-9] | ^`!` [0-9] | `!`");
    assert!(interpret_region(&rules, "expr", "!", 0).is_err());

    let rules = parse_grammar_source(
        "rule root = expr | [0-9] `+`\nrule expr = expr ^`+` [0-9] | expr `+` | [0-9]",
    );
    let error = interpret_region(&rules, "expr", "1+", 20).unwrap_err();
    assert_eq!(error.span, Span::new(22, 22));
    let tree = interpret_region(&rules, "root", "1+", 0).unwrap().root;
    assert!(
        tree.find_rules("expr").is_empty(),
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
        let (rules, diagnostics) = parse_grammar_source_with_diagnostics(&source);
        assert_eq!(diagnostics.len(), 1, "{action}");
        assert_eq!(diagnostics[0].code().as_str(), "invalid-action");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].name, "valid");
    }
    assert!(parse_grammar_action("emit()").is_some());
    assert!(parse_grammar_action("emit(xs: [], meta: {})").is_some());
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
        let (rules, diagnostics) = parse_grammar_source_with_diagnostics(&source);
        assert_eq!(diagnostics.len(), 1, "{line}");
        assert_eq!(diagnostics[0].span(), Span::new(0, line.len()));
        assert_eq!(rules.len(), 1, "{line}");
        assert_eq!(rules[0].name, "valid");
    }
}

#[test]
fn composed_rule_dispatches_from_inherited_entry_and_recovery() {
    let base = parse_grammar_source_full(
        "grammar base\nrule program = expr+\nrule expr = digit\nrule digit local = [0-9]\nend",
    );
    let mid = parse_grammar_source_full(
        "grammar mid extends base\nrule expr += hex\nrule hex raw = `0` [x] [a-f]+\nrule pair = expr expr\nend",
    );
    let leaf = parse_grammar_source_full(
        "grammar leaf extends mid\nrule expr += `yes`\nrule digit := `no`\nrule original = super.expr\nend",
    );
    let g = CompiledGrammar::resolve_target(&[leaf, base, mid], "leaf").unwrap();
    let text = "yes 0xff 7";
    let parsed = interpret_region_compiled(&g, "program", text, 12).unwrap();
    assert_eq!(parsed.root.children.len(), 3);
    let report = interpret_region_recovering(&g, "program", text, 12);
    assert!(report.errors.is_empty());
    assert_eq!(report.root.unwrap(), parsed.root);
    assert!(interpret_region_compiled(&g, "pair", "yes yes", 0).is_ok());
    assert!(interpret_region_compiled(&g, "program", "no", 0).is_err());
    assert!(interpret_region_compiled(&g, "original", "yes", 0).is_err());
    assert!(interpret_region_compiled(&g, "original", "0xff", 0).is_ok());
}

#[test]
fn composed_rule_dispatch_preserves_parameters_and_checks_arity() {
    let base = CompiledGrammar::compile(parse_grammar_source(
        "rule root = wrap<digit>\nrule wrap<x> = x\nrule digit local = [0-9]",
    ));
    let child = CompiledGrammar::try_compile_with_parent(
        parse_grammar_source("rule wrap<value> := `(` value `)`\nrule digit := [a-z]"),
        &base,
    )
    .unwrap();
    assert!(interpret_region_compiled(&child, "root", "(7)", 0).is_ok());
    assert!(interpret_region_compiled(&child, "root", "(x)", 0).is_err());
    let errors = CompiledGrammar::try_compile_with_parent(
        parse_grammar_source("rule wrap := `bad`"),
        &child,
    )
    .unwrap_err();
    assert_eq!(
        errors[0].code(),
        GrammarSourceDiagnosticCode::ParametricRuleArityMismatch
    );
}

#[test]
fn calls_inside_super_keep_the_entry_grammar() {
    let base = CompiledGrammar::compile(parse_grammar_source("rule expr = `(` expr `)` | [0-9]"));
    let child = CompiledGrammar::try_compile_with_parent(
        parse_grammar_source("rule expr := `yes` | super.expr"),
        &base,
    )
    .unwrap();
    assert!(interpret_region_compiled(&child, "expr", "(yes)", 0).is_ok());
    assert!(interpret_region_compiled(&base, "expr", "(yes)", 0).is_err());
}

#[test]
fn alternative_labels_parse_and_round_trip_without_creating_captures() {
    use alloc::string::ToString;
    let text = "lhs:digit `+` digit #sum | digit #atom => emit(value: lhs)";
    let expression = parse_rule_expression(text);
    assert_eq!(expression.to_string(), text);
    assert_eq!(parse_rule_expression(&expression.to_string()), expression);
    let source = alloc::format!("rule expr = {text}\nrule digit = [0-9]");
    let (rules, diagnostics) = parse_grammar_source_with_diagnostics(&source);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let tree = interpret_region(&rules, "expr", "2+3", 0).unwrap().root;
    assert_eq!(tree.children.len(), 3);
    assert_eq!(tree.children[0].binding_name, Some("lhs"));
    assert!(tree.find_by_binding("sum").is_none());
    assert_eq!(tree.alternative_name, Some("sum"));
    assert_eq!(
        tree.to_owned_tree().alternative_name.as_deref(),
        Some("sum")
    );
    let single = interpret_region(&rules, "expr", "2", 0).unwrap().root;
    assert_eq!(single.children.len(), 1);
    assert_eq!(single.children[0].binding_name, None);
    assert_eq!(single.alternative_name, Some("atom"));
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
        let (_, diagnostics) = parse_grammar_source_with_diagnostics(&input);
        assert!(!diagnostics.is_empty(), "{body}");
    }
    let (_, diagnostics) =
        parse_grammar_source_with_diagnostics("rule root = [a] #same | [b] #same");
    assert_eq!(diagnostics[0].code().as_str(), "duplicate-alternative");
}

#[test]
fn labeled_left_recursion_tracks_seed_and_each_growth() {
    let rules = parse_grammar_source(
        "rule expr = lhs:expr `+` digit #add | expr `-` digit #subtract | digit #atom\nrule digit = [0-9]",
    );
    let root = interpret_region(&rules, "expr", "1+2-3", 0).unwrap().root;
    assert_eq!(root.alternative_name, Some("subtract"));
    let add = &root.children[0];
    assert_eq!(add.alternative_name, Some("add"));
    let seed = add.find_by_binding("lhs").unwrap();
    assert_eq!(seed.alternative_name, Some("atom"));
    assert_eq!(seed.text, "1");
}

#[test]
fn labels_survive_applied_rule_memoization_and_backtracking() {
    let rules = parse_grammar_source(
        "rule root = pair<[0-9]> `!` #first | pair<[0-9]> `?` #second\nrule pair<x> = x x #double",
    );
    let report = inspect_region(&rules, "root", "12?", 0);
    assert!(report.metrics.memo_hits > 0);
    let root = report.root.unwrap();
    assert_eq!(root.alternative_name, Some("second"));
    assert_eq!(root.children.len(), 2);
    assert_eq!(root.children[0].alternative_name, Some("double"));
    assert_eq!(root.children[0].text, "12");
}

#[test]
fn named_alternatives_follow_extension_order_and_stop_at_replacement() {
    let base = parse_grammar_source_full(
        "grammar base\nrule root = item+ #items\nrule item = [0-9] #digit",
    );
    let mid = parse_grammar_source_full("grammar mid extends base\nrule item += [a-z] #letter");
    let leaf = parse_grammar_source_full("grammar leaf extends mid\nrule item += [!] #bang");
    let grammar = CompiledGrammar::resolve_target(&[base, mid, leaf], "leaf").unwrap();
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
    let report = interpret_region_recovering(&grammar, "root", "!%a7", 0);
    assert_eq!(report.errors.len(), 1);
    let root = report.root.unwrap();
    assert_eq!(root.alternative_name, Some("items"));
    assert_eq!(root.children[0].alternative_name, Some("bang"));
    assert_eq!(root.children[1].alternative_name, None);
    assert_eq!(root.children[2].alternative_name, Some("letter"));
    assert_eq!(root.children[3].alternative_name, Some("digit"));

    let duplicate = parse_grammar_source("rule item += [x] #digit");
    let errors = CompiledGrammar::try_compile_with_parent(duplicate, &grammar).unwrap_err();
    assert_eq!(
        errors[0].code(),
        GrammarSourceDiagnosticCode::DuplicateAlternative
    );
    let replacement = parse_grammar_source("rule item := [1-9] #digit");
    let child = CompiledGrammar::try_compile_with_parent(replacement, &grammar).unwrap();
    assert_eq!(child.named_alternatives("item").len(), 1);
}

#[test]
fn labeling_a_grouped_choice_keeps_direct_left_recursion() {
    let rules = parse_grammar_source("rule expr = (expr `+` [0-9] | [0-9]) #sum");
    let root = interpret_region(&rules, "expr", "1+2", 0).unwrap().root;
    assert_eq!(root.alternative_name, Some("sum"));
    assert_eq!(root.children[0].alternative_name, Some("sum"));
}

#[test]
fn inherited_entry_uses_composed_rules_but_super_selects_the_previous_body() {
    let base = parse_grammar_source_full(
        "grammar base\nrule root = outer\nrule outer = inner\nrule inner = [a]",
    );
    let child = parse_grammar_source_full(
        "grammar child extends base\nrule outer := super.outer [!]\nrule inner := [b]",
    );
    let grammar = CompiledGrammar::resolve_target(&[base, child], "child").unwrap();
    let root = interpret_region_compiled(&grammar, "root", "b!", 0)
        .unwrap()
        .root;
    assert_eq!(root.children[0].children[0].name(), Some("outer"));
    assert!(interpret_region_compiled(&grammar, "root", "a!", 0).is_err());
}

#[test]
fn explicit_override_required_even_when_the_rule_is_inherited_indirectly() {
    let base = CompiledGrammar::compile(parse_grammar_source("rule item = [a]"));
    let mid = CompiledGrammar::compile_with_parent(vec![], &base);
    let errors =
        CompiledGrammar::try_compile_with_parent(parse_grammar_source("rule item = [b]"), &mid)
            .unwrap_err();
    assert_eq!(errors[0].code().as_str(), "implicit-override");
    let (_, diagnostics) = parse_grammar_source_with_diagnostics("rule item open = [a]");
    assert_eq!(
        diagnostics[0].code(),
        GrammarSourceDiagnosticCode::UnknownRuleModifier
    );
}

#[test]
fn slots_survive_overrides_and_declarations_follow_their_layer() {
    let mut g = CompiledGrammar::compose(
        parse_grammar_source_full(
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

    g.push_layer(parse_grammar_source_full(
        "grammar middle extends base
         rule extra = [x]
         end",
    ))
    .unwrap();
    let extra = g.rule_id("extra").unwrap();
    g.push_layer(parse_grammar_source_full(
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
    assert!(interpret_region_compiled(&g, "root", "c", 0).is_ok());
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
    assert!(interpret_region_compiled(&g, "root", "a", 0).is_ok());
}

#[test]
fn edits_preserve_original_branch_indices_and_bindings() {
    let mut g = CompiledGrammar::compose(
        parse_grammar_source_full(
            "grammar base
             rule helper local = [a]
             rule term = [0]
             rule atom = helper #base | [b] #gone | [q]
             end",
        ),
        [parse_grammar_source_full(
            "grammar middle extends base
             rule helper local := [m]
             rule atom += super.helper [!] #marked | helper #middle | term #dynamic => emit()
             end",
        )],
    )
    .unwrap();
    let atom = g.rule_id("atom").unwrap();
    let before: Vec<_> = g.alternative_ids(atom).collect();
    g.push_layer(parse_grammar_source_full(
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
        let node = interpret_region_compiled(&g, "atom", text, 0).unwrap().root;
        assert_eq!(node.alternative_name, branch.alternative_name());
        assert_eq!(node.action(&g), source.action.as_ref());
    }
    assert!(interpret_region_compiled(&g, "atom", "b", 0).is_err());
    assert!(g.pop_layer());
    assert!(g.alternative_ids(atom).eq(before));
}

#[test]
fn composed_choices_keep_branch_owners_without_implicit_rule_nodes() {
    let base = parse_grammar_source_full(
        "grammar base\nrule token local = [a]\nrule atom = token #first | [b] #second",
    );
    let middle = parse_grammar_source_full(
        "grammar mid extends base\nrule token local := [m]\nrule atom += super.token [!] #marked | token #middle",
    );
    let leaf = parse_grammar_source_full(
        "grammar leaf extends mid\nrule token := [z]\nrule atom += token #last",
    );
    let grammar = CompiledGrammar::resolve_target(&[base, middle, leaf], "leaf").unwrap();
    for (text, label) in [
        ("a", "first"),
        ("b", "second"),
        ("a!", "marked"),
        ("m", "middle"),
        ("z", "last"),
    ] {
        let root = interpret_region_compiled(&grammar, "atom", text, 0)
            .unwrap()
            .root;
        assert_eq!(root.alternative_name, Some(label));
        assert!(!root.children.iter().any(|node| node.is_rule("atom")));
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
    let base = CompiledGrammar::compile(parse_grammar_source(
        "rule expr = (expr `+` digit | digit) #sum\nrule digit local = [0-9]",
    ));
    let grammar = CompiledGrammar::try_compile_with_parent(
        parse_grammar_source(
            "rule expr += expr `*` [0-9] #product | [x] #variable\nrule digit := [a-z]",
        ),
        &base,
    )
    .unwrap();
    let root = interpret_region_compiled(&grammar, "expr", "1+2+3", 0)
        .unwrap()
        .root;
    assert_eq!(root.alternative_name, Some("sum"));
    assert_eq!(root.children[0].alternative_name, Some("sum"));
    assert_eq!(root.children[0].text, "1+2");
    // The group grows before the outer choice. A product cannot restart it.
    assert!(interpret_region_compiled(&grammar, "expr", "1*2+3", 0).is_err());
    let product = interpret_region_compiled(&grammar, "expr", "1+2*3", 0).unwrap();
    assert_eq!(product.root.alternative_name, Some("product"));
    assert_eq!(product.root.children[0].alternative_name, Some("sum"));
    let variable = interpret_region_compiled(&grammar, "expr", "x", 0).unwrap();
    assert_eq!(variable.root.alternative_name, Some("variable"));
}

#[test]
fn prepended_atoms_take_priority_over_inherited_recursive_branches() {
    let base = CompiledGrammar::compile(parse_grammar_source(
        "rule expr = expr `+` [0-9] #plus | [0-9] #number",
    ));
    let g = CompiledGrammar::try_compile_with_parent(
        parse_grammar_source("rule expr += [x] #variable"),
        &base,
    )
    .unwrap();
    assert!(interpret_region_compiled(&g, "expr", "1+1", 0).is_ok());
    let report = inspect_region_compiled(&g, "expr", "x+1", 0);
    let root = report.root.unwrap();
    assert_eq!(root.alternative_name, Some("variable"));
    assert_eq!(root.text, "x");
    assert!(report.error.is_some());
}

#[test]
fn composing_direct_left_recursion_grows_from_inherited_seeds() {
    let parent = CompiledGrammar::compile(parse_grammar_source(
        "rule expr = expr `+` [0-9] #plus | [0-9] #number",
    ));
    let g = CompiledGrammar::try_compile_with_parent(
        parse_grammar_source("rule expr += expr `-` [0-9] #minus"),
        &parent,
    )
    .unwrap();
    let root = interpret_region_compiled(&g, "expr", "1-2+3", 0)
        .unwrap()
        .root;
    assert_eq!(root.alternative_name, Some("plus"));
    assert_eq!(root.children[0].alternative_name, Some("minus"));
    assert_eq!(
        root.children[0].children[0].alternative_name,
        Some("number")
    );
}

#[test]
fn editing_a_choice_recomputes_direct_left_recursion() {
    let base = CompiledGrammar::compile(parse_grammar_source("rule expr = [0-9] #number"));
    let sums = CompiledGrammar::try_compile_with_parent(
        parse_grammar_source("rule expr += expr `+` [0-9] #plus"),
        &base,
    )
    .unwrap();
    let digits =
        CompiledGrammar::try_compile_with_parent(parse_grammar_source("rule expr -= plus"), &sums)
            .unwrap();
    assert!(interpret_region_compiled(&sums, "expr", "1+2", 0).is_ok());
    assert!(interpret_region_compiled(&digits, "expr", "1+2", 0).is_err());
    assert!(interpret_region_compiled(&digits, "expr", "1", 0).is_ok());
}

#[test]
fn unchecked_composition_does_not_bind_missing_arguments() {
    let parent = CompiledGrammar::compile(parse_grammar_source("rule pair<x,y> = x y"));
    let g = CompiledGrammar::compile_with_parent(
        parse_grammar_source("rule root = pair<[a]>\nrule pair<item> += [z]"),
        &parent,
    );
    assert_eq!(
        g.validate()[0].code(),
        GrammarSourceDiagnosticCode::ParametricRuleArityMismatch
    );
    assert!(interpret_region_compiled(&g, "root", "aa", 0).is_err());
}

#[test]
fn composing_parameterized_choices_preserves_each_declared_parameter_name() {
    let parent = CompiledGrammar::compile(parse_grammar_source(
        "rule root = pair<[0-9]>\nrule pair<x> = x x #double",
    ));
    let g = CompiledGrammar::try_compile_with_parent(
        parse_grammar_source("rule pair<item> += item `!` #marked"),
        &parent,
    )
    .unwrap();
    for (input, label) in [("44", "double"), ("7!", "marked")] {
        let root = interpret_region_compiled(&g, "root", input, 0)
            .unwrap()
            .root;
        assert_eq!(root.children[0].alternative_name, Some(label));
    }
}

#[test]
fn extending_a_token_retains_its_policy_and_branch_actions() {
    let base = CompiledGrammar::compile(parse_grammar_source(
        "rule token raw local = [a] [b] #old => emit()",
    ));
    let g = CompiledGrammar::try_compile_with_parent(
        parse_grammar_source("rule token += [c] [d] #new"),
        &base,
    )
    .unwrap();
    let token = g.rule("token").unwrap();
    assert!(token.local);
    assert!(token.action.is_none());
    assert!(interpret_region_compiled(&g, "token", "a b", 0).is_err());
    assert!(interpret_region_compiled(&g, "token", "c d", 0).is_err());
    let branches = token.expression.alternatives();
    assert!(matches!(branches[1], RuleExpression::Transform { .. }));
    assert_eq!(branches[1].alternative_name(), Some("old"));
    assert_eq!(
        interpret_region_compiled(&g, "token", "ab", 0)
            .unwrap()
            .root
            .alternative_name,
        Some("old")
    );
}

#[test]
fn unchecked_subtraction_cannot_mask_an_earlier_definition() {
    let mut rules = parse_grammar_source("rule item = [a]");
    rules.extend(parse_grammar_source("rule item -= missing"));
    let grammar = CompiledGrammar::compile(rules);
    assert_eq!(
        grammar.direct_rule("item").unwrap().definition_kind,
        RuleDefinitionKind::Define
    );
    assert!(interpret_region_compiled(&grammar, "item", "a", 0).is_ok());
}

#[test]
fn subtraction_without_a_target_never_calls_its_selectors() {
    let text = "rule zero = [0]\nrule item -= zero";
    let rules = parse_grammar_source(text);
    assert!(interpret_region(&rules, "item", "0", 0).is_err());

    let base = CompiledGrammar::compile(parse_grammar_source("rule zero = [0]"));
    let edit = parse_grammar_source("rule item -= zero");
    for grammar in [
        CompiledGrammar::compile(rules),
        CompiledGrammar::compile_with_parent(edit, &base),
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
        assert!(interpret_region_compiled(&grammar, "item", "0", 0).is_err());

        // A later edit must not import the selector as an inherited branch.
        let extended = CompiledGrammar::compile_with_parent(
            parse_grammar_source("rule item += [1] #one"),
            &grammar,
        );
        assert!(interpret_region_compiled(&extended, "item", "1", 0).is_ok());
        assert!(interpret_region_compiled(&extended, "item", "0", 0).is_err());
    }
}

#[test]
fn subtraction_preserves_parameter_bindings_on_surviving_branches() {
    let base = CompiledGrammar::compile(parse_grammar_source(
        "rule root = pair<[0-9]>\nrule pair<x> = x x #double | x #single",
    ));
    let g = CompiledGrammar::try_compile_with_parent(
        parse_grammar_source("rule pair<item> -= double"),
        &base,
    )
    .unwrap();
    let root = interpret_region_compiled(&g, "root", "7", 0).unwrap().root;
    assert_eq!(root.children[0].alternative_name, Some("single"));
    assert!(interpret_region_compiled(&g, "root", "77", 0).is_err());
}

#[test]
fn recovery_falls_back_to_inspection_with_multiple_surviving_branches() {
    let base = CompiledGrammar::compile(parse_grammar_source(
        "rule root = item+ #items | [!] #stop | [?] #help\nrule item = [a]",
    ));
    let g =
        CompiledGrammar::try_compile_with_parent(parse_grammar_source("rule root -= help"), &base)
            .unwrap();
    for input in ["a!a", "!", "?"] {
        let inspected = inspect_region_compiled(&g, "root", input, 0);
        let recovered = interpret_region_recovering(&g, "root", input, 0);
        assert_eq!(recovered.root, inspected.root);
        assert!(recovered.errors.into_iter().eq(inspected.error));
    }
}

#[test]
fn subtracting_labels_preserves_identity_order_and_scope_across_layers() {
    let sources = [
        parse_grammar_source_full(
            "grammar base\nrule atom = token #a | token #b | [c] => emit()\nrule token local = [a]",
        ),
        parse_grammar_source_full("grammar added extends base\nrule atom += [d] #d | [e] #e"),
        parse_grammar_source_full("grammar gap extends added\nrule token := [z]"),
        parse_grammar_source_full(
            "grammar leaf extends gap\nrule atom -= a | e\nrule original = super.atom\nrule a<x> = x",
        ),
    ];
    let g = CompiledGrammar::resolve_target(&sources, "leaf").unwrap();
    let names = g.named_alternatives("atom");
    assert_eq!(
        names
            .iter()
            .map(|alt| (alt.name, alt.owner_grammar, alt.owner_depth))
            .collect::<Vec<_>>(),
        [("d", Some("added"), 2), ("b", Some("base"), 3)]
    );
    for (input, label) in [("a", Some("b")), ("c", None), ("d", Some("d"))] {
        let root = interpret_region_compiled(&g, "atom", input, 0)
            .unwrap()
            .root;
        assert_eq!(root.alternative_name, label);
    }
    assert!(interpret_region_compiled(&g, "atom", "e", 0).is_err());
    assert!(interpret_region_compiled(&g, "original", "e", 0).is_ok());
    let next =
        CompiledGrammar::try_compile_with_parent(parse_grammar_source("rule atom += [f] #a"), &g)
            .unwrap();
    assert_eq!(next.named_alternatives("atom")[0].name, "a");
    assert!(interpret_region_compiled(&next, "atom", "f", 0).is_ok());
}

#[test]
fn subtraction_rejects_invalid_selectors_and_empty_choices() {
    use GrammarSourceDiagnosticCode as Code;
    let base = CompiledGrammar::compile(parse_grammar_source("rule item = [0] #zero | [1] #one"));
    for (input, code) in [
        ("rule item -= missing", Code::UnknownAlternative),
        ("rule item -= zero | zero", Code::DuplicateAlternative),
        ("rule item -= one | zero", Code::EmptyChoice),
        ("rule other -= zero", Code::UnknownSuperRule),
    ] {
        let errors = CompiledGrammar::try_compile_with_parent(parse_grammar_source(input), &base)
            .unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].code(), code);
    }
    for selectors in ["zero |", "one zero", "`one`", "zero => emit()", "#zero"] {
        let source = alloc::format!("rule item -= {selectors}");
        let (_, errors) = parse_grammar_source_with_diagnostics(&source);
        assert_eq!(errors[0].code(), Code::InvalidSelector);
    }
}

#[test]
fn recovery_uses_the_surviving_branch_author() {
    let base = CompiledGrammar::compile(parse_grammar_source(
        "rule root = [!] #stop | item+ #items\nrule item local = [a]",
    ));
    let g = CompiledGrammar::try_compile_with_parent(
        parse_grammar_source("rule root-=stop\nrule item := [b]"),
        &base,
    )
    .unwrap();
    let report = interpret_region_recovering(&g, "root", "a!a", 0);
    let root = report.root.unwrap();
    assert_eq!(root.alternative_name, Some("items"));
    assert_eq!(report.errors.len(), 1);
    assert_eq!(root.children[1].text, "!");
}

#[test]
fn host_order_composes_independent_layers_and_anchors_super() {
    let base = parse_grammar_source_full("grammar base\nrule token = [a] #base");
    let first = parse_grammar_source_full("grammar one extends base\nrule token += [b] #one");
    let second = parse_grammar_source_full(
        "grammar two extends base\nrule token += [b] #two\nrule prior = super.token",
    );
    let sources = [base, first, second];
    let header_only = CompiledGrammar::resolve_target(&sources, "two").unwrap();
    let [base, first, second] = &sources;
    assert_eq!(header_only.header(), second.header);
    assert_eq!(header_only.parent().unwrap().header(), base.header);
    assert!(interpret_region_compiled(&header_only, "prior", "b", 0).is_err());
    let g = CompiledGrammar::compose(base, [first, second]).unwrap();
    assert_eq!(g.header(), second.header);
    assert_eq!(g.parent().unwrap().header(), first.header);
    assert_eq!(
        interpret_region_compiled(&g, "token", "b", 0)
            .unwrap()
            .root
            .alternative_name,
        Some("two")
    );
    assert_eq!(
        interpret_region_compiled(&g, "prior", "b", 0)
            .unwrap()
            .root
            .children[0]
            .alternative_name,
        Some("one")
    );
    let reversed = CompiledGrammar::compose(base, [second, first]).unwrap();
    assert_eq!(
        interpret_region_compiled(&reversed, "token", "b", 0)
            .unwrap()
            .root
            .alternative_name,
        Some("one")
    );
    assert!(interpret_region_compiled(&reversed, "prior", "b", 0).is_err());
}

#[test]
fn composition_reports_the_first_invalid_layer() {
    use GrammarInheritanceError as Error;
    let base = parse_grammar_source_full("grammar base\nrule item = [a]");
    let compose =
        |text| CompiledGrammar::compose(&base, [])?.push_layer(parse_grammar_source_full(text));
    assert!(CompiledGrammar::compose(&base, []).is_ok());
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
            Err(Error::ValidationFailed { grammar: "bad", .. })
        ));
    }
}

#[test]
fn explanations_distinguish_removed_active_and_unknown_commands() {
    use AlternativeChangeKind::{Added, Defined, Removed};
    let base = parse_grammar_source_full("grammar Turtle\nrule command = [f] #forward | [w] #wait");
    let color =
        parse_grammar_source_full("grammar Color extends Turtle\nrule command += [c] #color");
    let print = parse_grammar_source_full("grammar Print extends Turtle\nrule command -= wait");
    let removal = print.rules[0].source_span;
    let grammar = CompiledGrammar::compose(base, [color, print]).unwrap();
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
    let base =
        parse_grammar_source_full("grammar Base\nrule cmd = [f] #go | [w] #wait | [p] #pause");
    let first = parse_grammar_source_full("grammar First\nrule cmd -= wait");
    let second = parse_grammar_source_full("grammar Second\nrule cmd -= pause");
    let a = CompiledGrammar::compose(&base, [&first, &second]).unwrap();
    let b = CompiledGrammar::compose(&base, [&second, &first]).unwrap();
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
    let grammar = CompiledGrammar::compose(
        parse_grammar_source_full("grammar base\nrule value = [a] #a | [b] #b"),
        [
            parse_grammar_source_full("grammar same\nrule value := [a] #a | [c] #c"),
            parse_grammar_source_full("grammar reset\nrule value := super.value"),
            parse_grammar_source_full("grammar restored\nrule value += [d] #a => emit()"),
            parse_grammar_source_full("grammar last\nrule other = value"),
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
    let base = parse_grammar_source_full("grammar base\nrule item = [a] [b] #pair");
    let layer = parse_grammar_source_full("grammar more\nrule item += [c] #single");
    let grammar = CompiledGrammar::compose(&base, [&layer]).unwrap();
    let inherited = grammar.named_alternatives("item")[1].expression;
    let original = grammar.parent().unwrap().named_alternatives("item")[0].expression;
    assert!(core::ptr::eq(inherited, original));
}

#[test]
fn explanations_keep_depth_and_order_across_deep_stacks() {
    let base = parse_grammar_source_full("grammar base\nrule item = [a] #a | [b] #b");
    let texts: Vec<_> = (0..32)
        .map(|i| alloc::format!("grammar layer{i}\nrule item := [c] #a"))
        .collect();
    let layers: Vec<_> = texts
        .iter()
        .map(|text| parse_grammar_source_full(text))
        .collect();
    let grammar = CompiledGrammar::compose(&base, &layers).unwrap();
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
    let base = CompiledGrammar::compile(parse_grammar_source("rule value = [a] #a | [b] #b"));
    let g = CompiledGrammar::compile_with_parent(
        parse_grammar_source("rule value -= a | missing"),
        &base,
    );
    let a = g.explain_alternative("value", "a").unwrap();
    assert_eq!(a.changes.len(), 1);
    assert_eq!(a.active.unwrap().owner_grammar, None);
    assert_eq!(a.active.unwrap().owner_depth, 1);
}

#[test]
fn pushing_and_popping_layers_reuses_earlier_grammars() {
    let turtle = parse_grammar_source_full(
        "grammar Turtle\nrule drawing = command+\nrule command = [f] #forward | [w] #wait",
    );
    let color =
        parse_grammar_source_full("grammar Color extends Turtle\nrule command += [c] #color");
    let print = parse_grammar_source_full("grammar Print extends Turtle\nrule command -= wait");
    let mut g = CompiledGrammar::compose(&turtle, []).unwrap();
    let original = g.direct_rules().as_ptr();
    assert_eq!(original, turtle.rules.as_ptr());
    assert!(!g.pop_layer());
    g.push_layer(&color).unwrap();
    let colored = g.direct_rules().as_ptr();
    assert_eq!(colored, color.rules.as_ptr());
    g.push_layer(&print).unwrap();
    assert_eq!(g.header(), print.header);
    assert_eq!(
        g,
        CompiledGrammar::compose(&turtle, [&color, &print]).unwrap()
    );
    assert!(interpret_region_compiled(&g, "drawing", "fcw", 0).is_err());
    assert!(
        g.explain_alternative("command", "wait")
            .unwrap()
            .active
            .is_none()
    );
    assert!(g.pop_layer());
    assert_eq!(g.header(), color.header);
    assert_eq!(g.direct_rules().as_ptr(), colored);
    assert!(interpret_region_compiled(&g, "drawing", "fcw", 0).is_ok());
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
    assert!(interpret_region_compiled(&g, "drawing", "f", 0).is_ok());
    assert!(interpret_region_compiled(&g, "drawing", "c", 0).is_err());
    assert!(interpret_region_compiled(&g, "drawing", "w", 0).is_err());
}

#[test]
fn failed_pushes_restore_the_full_stack() {
    let mut g = CompiledGrammar::compose(
        parse_grammar_source_full("grammar base\nrule item = [a] #a"),
        [parse_grammar_source_full(
            "grammar more\nrule item += [b] #b",
        )],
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
        assert!(g.push_layer(parse_grammar_source_full(source)).is_err());
        assert_eq!(g, before);
        assert_eq!(g.direct_rules().as_ptr(), original);
    }
}

#[test]
fn unchanged_rules_use_their_original_storage_through_multiple_layers() {
    let base = parse_grammar_source_full("grammar base\nrule root = item\nrule item = [a] #a");
    let extra = parse_grammar_source_full("grammar extra\nrule item += [b] #b");
    let empty = parse_grammar_source_full("grammar empty");
    let g = CompiledGrammar::compose(base, [extra, empty]).unwrap();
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
    assert!(interpret_region_compiled(leaf, "root", "b", 0).is_ok());
}

#[test]
fn dialects_can_share_sources_and_own_additional_layers() {
    let base = parse_grammar_source_full("grammar base\nrule root = item\nrule item = [a] #a");
    let extra = parse_grammar_source_full("grammar extra\nrule item += [b] #b");
    let plain = CompiledGrammar::compose(&base, []).unwrap();
    let mut extended = CompiledGrammar::compose(&base, [&extra]).unwrap();
    assert!(core::ptr::eq(
        plain.rule("root").unwrap(),
        extended.rule("root").unwrap()
    ));
    assert!(core::ptr::eq(
        extended.direct_rule("item").unwrap(),
        &extra.rules[0]
    ));
    extended
        .push_layer(parse_grammar_source_full("grammar final\nrule item -= a"))
        .unwrap();
    assert!(interpret_region_compiled(&extended, "root", "a", 0).is_err());
    assert!(interpret_region_compiled(&plain, "root", "a", 0).is_ok());
    assert!(extended.pop_layer());
    assert!(interpret_region_compiled(&extended, "root", "a", 0).is_ok());
}

#[test]
fn borrowed_dialects_can_use_a_shorter_lifetime_than_the_base() {
    fn dialect<'g>(
        base: &'g ParsedGrammarSource<'static>,
        layer: &'g ParsedGrammarSource<'g>,
    ) -> CompiledGrammar<'g> {
        CompiledGrammar::compose(base, [layer]).unwrap()
    }
    let base = parse_grammar_source_full("grammar base\nrule item = [a] #a");
    let text = alloc::string::String::from("grammar extra\nrule item += [b] #b");
    let extra = parse_grammar_source_full(&text);
    let borrowed = dialect(&base, &extra);
    let owned = CompiledGrammar::compose(
        parse_grammar_source_full("grammar base\nrule item = [a] #a"),
        [parse_grammar_source_full(&text)],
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
    let g = CompiledGrammar::compose(
        parse_grammar_source_full("grammar base\nrule term = [a] #same => old()"),
        [
            parse_grammar_source_full("grammar next extends base\nrule term := [a] #same => new()\nrule prior = super.term"),
            parse_grammar_source_full("grammar extra\nrule term += [b] | [c] #drop => other()"),
            parse_grammar_source_full("grammar strict\nrule term -= drop"),
        ],
    ).unwrap();
    assert!(g.rule("term").unwrap().action.is_none());
    for (rule, text, expected) in [
        ("term", "a", "new"),
        ("prior", "a", "old"),
        ("term", "b", "other"),
    ] {
        let parse = interpret_region_compiled(&g, rule, text, 0).unwrap();
        let node = parse.root.walk().find(|n| n.is_rule("term")).unwrap();
        assert_eq!(node.action(&g).unwrap().name, expected);
        assert_eq!(node.to_owned_tree().action(&g), node.action(&g));
        assert!(node.children[0].action(&g).is_none());
    }
    assert!(interpret_region_compiled(&g, "term", "c", 0).is_err());
}

#[test]
fn actions_survive_left_recursion_and_recovery() {
    let g = CompiledGrammar::compose(
        parse_grammar_source_full(
            "grammar base\nrule lines = expr+ => collect()\nrule expr = [0-9] => digit()",
        ),
        [parse_grammar_source_full(
            "grammar add\nrule expr += expr `+` [0-9] => add()",
        )],
    )
    .unwrap();
    let report = interpret_region_recovering(&g, "lines", "1+2 ? 3", 0);
    assert_eq!(report.errors.len(), 1);
    let root = report.root.unwrap();
    let actions: Vec<_> = root
        .walk()
        .filter_map(|n| n.action(&g).map(|a| a.name))
        .collect();
    assert_eq!(actions, ["collect", "add", "digit", "digit"]);
}

#[test]
fn an_action_keeps_an_unlabeled_application_visible() {
    let g = CompiledGrammar::compile(parse_grammar_source(
        "rule start = wrap<digit>\nrule digit = [0-9]\nrule wrap<x> = `(` value:x `)` => wrap(value: value)",
    ));
    let parse = interpret_region_compiled(&g, "start", "(2)", 0).unwrap();
    let wrapper = &parse.root.children[0];
    assert!(wrapper.is_rule("wrap"));
    assert_eq!(wrapper.action(&g).unwrap().name, "wrap");
    assert_eq!(wrapper.find_by_binding("value").unwrap().text, "2");
}

#[test]
fn named_arguments_select_first_or_all_direct_children_by_binding_or_rule() {
    let grammar = CompiledGrammar::compose(parse_grammar_source_full(
        "grammar rows\nrule row = part (`,` part:word)* => row(all: word*, rest: part*, first: part, flag: true)\nrule part = word\nrule word = [a-z]+"
    ), []).unwrap();
    for (text, expected) in [("a,b,c", &["b", "c"][..]), ("a", &[][..])] {
        let node = interpret_region_compiled(&grammar, "row", text, 0)
            .unwrap()
            .root;
        let action = node.action(&grammar).unwrap();
        assert!(node.captures(action, "missing").is_none());
        assert!(node.captures(action, "flag").is_none());
        let owned = node.to_owned_tree();
        for (name, values) in [
            ("rest", expected),
            ("first", &expected[..expected.len().min(1)]),
            ("all", expected),
        ] {
            assert!(
                node.captures(action, name)
                    .unwrap()
                    .map(|n| n.text)
                    .eq(values.iter().copied())
            );
            assert!(
                owned
                    .captures(action, name)
                    .unwrap()
                    .map(|n| n.text.as_str())
                    .eq(values.iter().copied())
            );
        }
    }
}

fn assert_round_trip(region: SyntaxCursor<'_, '_, '_>, source: &str, offset: usize) {
    assert_eq!(region.element().kind, RuleNodeKind::Region);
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
    let g = CompiledGrammar::compile(parse_grammar_source(
        "rule pair = key:word `=` value:word => pair(value: value)\nrule word = [a-z]+",
    ));
    let text = "\t// π\r\n a  =// note\n b // end";
    let syntax = g
        .parser()
        .parse_syntax("pair", text, 23)
        .into_result()
        .unwrap();
    let region = syntax.root();
    assert_round_trip(region, text, 23);
    let trivia: Vec<_> = region
        .leaves()
        .filter(|n| n.element().kind.role() == RuleNodeRole::Trivia)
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
    let plain = interpret_region_compiled(&g, "pair", text, 23)
        .unwrap()
        .root;
    assert_eq!(pair.span(), plain.span);
    assert_eq!(plain.children.len(), 3);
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
    let g = CompiledGrammar::compose(
        parse_grammar_source_full("grammar base\nrule trivia raw = [\\s]+ #space\nrule pair = (`a` `x`) | (`a` quoted)\nrule quoted = token\nrule token raw = `'` [^']* `'`"),
        [parse_grammar_source_full("grammar extras\nrule trivia += `#` [^\\n]* #comment")],
    ).unwrap();
    let text = "# first\na # second\n '# raw'  ";
    let syntax = g
        .parser()
        .parse_syntax("pair", text, 0)
        .into_result()
        .unwrap();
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
    let g = CompiledGrammar::compile(parse_grammar_source(
        "rule doc = item*\nrule item = `a`\nrule raw raw = `a`",
    ));
    for (rule, text) in [
        ("doc", ""),
        ("doc", " // only"),
        ("doc", " a // gap\n @broken"),
        ("raw", "a "),
        ("item", "😢"),
    ] {
        let report = g.parser().parse_syntax(rule, text, 10);
        let ordinary = inspect_region_compiled(&g, rule, text, 10);
        assert_eq!(report.errors, ordinary.error.as_slice());
        let root = report.root();
        assert_round_trip(root, text, 10);
        assert_eq!(
            root.leaves()
                .any(|n| n.element().kind.role() == RuleNodeRole::RecoveryError),
            !report.errors.is_empty()
        );
    }
}

#[test]
fn ascii_caseless_literals_preserve_spelling_and_use_explicit_boundaries() {
    let expr = parse_rule_expression("i`a | π`");
    assert_eq!(expr, RuleExpression::ascii_caseless_literal("a | π"));
    assert_eq!(alloc::format!("{expr}"), "i`a | π`");
    let g = CompiledGrammar::compile(parse_grammar_source(
        "rule word = i`return` ![A-Za-z_0-9] `-`? [0-9]\nrule raw raw = i`a | π`\nrule exact = `if`",
    ));
    let input = "  ReTuRn-1";
    let syntax = g
        .parser()
        .parse_syntax("word", input, 9)
        .into_result()
        .unwrap();
    let root = syntax.root();
    let keyword = root
        .leaves()
        .find(|n| n.element().kind.literal() == Some("return"))
        .unwrap();
    assert_eq!(
        (keyword.text(), keyword.span()),
        ("ReTuRn", Span::new(11, 17))
    );
    assert!(interpret_region_compiled(&g, "word", "return1", 0).is_err());
    assert!(interpret_region_compiled(&g, "raw", "A | π", 0).is_ok());
    for text in [" A | π", "a | Π", "a | 🌲"] {
        assert!(interpret_region_compiled(&g, "raw", text, 0).is_err());
    }
    assert!(interpret_region_compiled(&g, "exact", "IF", 0).is_err());
}

#[test]
fn region_replay_preserves_ordered_expectations_and_offsets() {
    let rules = parse_grammar_source("rule value = `a` `b` | `a` `c` | `x`");
    let g = CompiledGrammar::compile(rules);
    let error = g
        .parser()
        .parse_syntax("value", "a d", 90)
        .into_result()
        .unwrap_err();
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
    let g = CompiledGrammar::compile(parse_grammar_source(
        "rule trivia raw = [ ]+ #space | [!] #comment\nrule root = child `x` | part:child empty #chosen\nrule child = i`cat`\nrule empty = ![0-9]",
    ));
    let source = "! CaT !";
    let syntax = g
        .parser()
        .parse_syntax("root", source, 30)
        .into_result()
        .unwrap();
    let tree = syntax.root();
    let mut nodes = tree.walk();
    let mut depth = 0;
    let mut output = alloc::string::String::new();
    visit_region_lossless(&g, "root", source, 30, |event| {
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
            RuleNodeKind::Trivia { rule: Some(name) } => g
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
            visit_region_lossless(&g, "root", bad, 30, |_| panic!("premature output")).is_err()
        );
    }
}

#[test]
fn recovery_diagnoses_only_winning_fallbacks_and_preserves_surrounding_trivia() {
    let g = CompiledGrammar::compile(parse_grammar_source(
        "rule root = (bad `!` | group)*\nrule group = `(` (item | bad)* `)`\nrule item = [a-z] `;`\nrule bad @recover=item = [^;)]+ `;`",
    ));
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
        .filter(|n| n.element().kind == RuleNodeKind::RecoveryError)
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
    let (rules, errors) = parse_grammar_source_with_diagnostics(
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
fn named_tokens_keep_spans_actions_bindings_and_surrounding_trivia() {
    let g = CompiledGrammar::compile(parse_grammar_source(
        "rule root = value:word => use(value: value)
         rule word token = [a-z]+ => read()
         rule trivia raw = [_]+ #space",
    ));
    let text = "__abc_";
    let parsed = g
        .parser()
        .parse_syntax("root", text, 10)
        .into_result()
        .unwrap();
    let root = parsed.root().find_rule("root").unwrap();
    let word = root
        .captures(root.action(&g).unwrap(), "value")
        .unwrap()
        .next()
        .unwrap();
    assert_eq!(word.span(), Span::new(12, 15));
    assert_eq!(word.action(&g).unwrap().name, "read");
    assert!(word.is_rule("word") && word.children().next().is_none());
    let owned = g
        .parser()
        .parse("root", text, 10)
        .into_result()
        .unwrap()
        .root
        .to_owned_tree();
    let copy = owned.walk().find(|n| n.is_rule("word")).unwrap();
    assert!(matches!(copy.kind, OwnedRuleNodeKind::Token { .. }));
    assert_eq!(copy.action(&g), word.action(&g));
    let mut leaves = Vec::new();
    let metrics = visit_region_lossless(&g, "root", text, 10, |event| {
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
    let long = inspect_region_compiled(&g, "root", "__abcdefghij_", 0);
    assert_eq!(metrics.nodes_recorded, long.metrics.nodes_recorded);
}

#[test]
fn inline_groups_replay_child_links_with_the_callers_binding() {
    let rules = parse_grammar_source(
        "rule root = left:pair [x] | right:pair [y]
         rule pair inline = part part
         rule part token = [ab]",
    );
    let g = CompiledGrammar::compile(rules.clone());
    let report = inspect_region_compiled(&g, "root", "aby", 0);
    assert_eq!(report.metrics.memo_hits, 1);
    let parsed = report.into_result().unwrap();
    assert_eq!(parsed, interpret_region(&rules, "root", "aby", 0).unwrap());
    assert_eq!(parsed.root.children.len(), 3);
    for child in &parsed.root.children[..2] {
        assert!(child.is_rule("part"));
        assert_eq!(child.binding_name, Some("right"));
    }
    // Explicit entry points retain their named root.
    assert!(
        interpret_region_compiled(&g, "pair", "ab", 0)
            .unwrap()
            .root
            .is_rule("pair")
    );
}

#[test]
fn collapsing_keeps_operators_labels_actions_and_inner_bindings() {
    let g = CompiledGrammar::compile(parse_grammar_source(
        "rule root = expr
         rule expr collapse = expr [*] atom | atom
         rule atom inline = annotated | labeled | bound | digit
         rule annotated collapse = [a] => emit()
         rule labeled inline = [b] #letter
         rule bound collapse = inner:[c]
         rule digit token = [0-9]",
    ));
    let parse = interpret_region_compiled(&g, "root", "a*b*c*1", 0).unwrap();
    assert_eq!(parse.root.find_rules("expr").len(), 3);
    assert!(parse.root.find_rule("atom").is_none());
    assert_eq!(
        parse
            .root
            .find_rule("annotated")
            .unwrap()
            .action(&g)
            .unwrap()
            .name,
        "emit"
    );
    assert_eq!(
        parse.root.find_rule("labeled").unwrap().alternative_name,
        Some("letter")
    );
    assert_eq!(
        parse.root.find_rule("bound").unwrap().children[0].binding_name,
        Some("inner")
    );
    assert!(parse.root.find_rule("digit").is_some());
}

#[test]
fn token_alternatives_do_not_hide_memoized_helpers_from_later_calls() {
    let g = CompiledGrammar::compile(parse_grammar_source(
        "rule root = wrapped [x] | helper [y]
         rule wrapped token = helper
         rule helper raw = [a] [b]",
    ));
    let parsed = g
        .parser()
        .parse_syntax("root", "aby", 0)
        .into_result()
        .unwrap();
    let helper = parsed.root().find_rule("helper").unwrap();
    assert_eq!(helper.children().count(), 2);
    assert_eq!(helper.text(), "ab");
}

#[test]
fn edited_shapes_and_token_runs_follow_the_effective_rules() {
    let g = CompiledGrammar::compose(
        parse_grammar_source_full(
            "grammar base
             rule root = item+
             rule item inline = word
             rule word raw token = [a] rest*
             rule rest raw = [a-z]
             end",
        ),
        [parse_grammar_source_full(
            "grammar child extends base
             rule item += digit
             rule digit token = [0-9]
             rule rest raw := [é]
             end",
        )],
    )
    .unwrap();
    let parsed = interpret_region_compiled(&g, "root", "aé7", 5).unwrap();
    assert_eq!(parsed.root.children.len(), 2);
    assert_eq!(parsed.root.children[0].span, Span::new(5, 8));
    assert!(parsed.root.children[1].is_rule("digit"));
    let recovered = interpret_region_recovering(&g, "root", "aé?7", 5);
    assert_eq!(recovered.errors.len(), 1);
    let root = recovered.root.unwrap();
    assert_eq!(root.children[0], parsed.root.children[0]);
    assert!(root.children[2].is_rule("digit"));
}

#[test]
fn token_applications_preserve_grammar_arguments_and_diagnostics() {
    let g = CompiledGrammar::compile(parse_grammar_source(
        "rule root = run<[a]> run<[b]>
         rule run<part> token = part+",
    ));
    let parsed = g
        .parser()
        .parse_syntax("root", "aaabb", 0)
        .into_result()
        .unwrap();
    assert_eq!(
        parsed.root().leaves().map(|n| n.text()).collect::<Vec<_>>(),
        ["aaa", "bb"]
    );
    assert_eq!(
        interpret_region_compiled(&g, "root", "aaac", 9)
            .unwrap_err()
            .span
            .start,
        12
    );
}

#[test]
fn first_sets_skip_misses_but_preserve_diagnostic_replay() {
    let rules = parse_grammar_source(
        "rule root = bad [x] | word
         rule bad = digit | punctuation
         rule digit = [0-9]
         rule punctuation = [!] #bang | [?] #question
         rule word = ![q] [a-z]+",
    );
    let g = CompiledGrammar::compile(rules.clone());
    let parsed = inspect_region_compiled(&g, "root", "abc", 0);
    assert!(parsed.is_success());
    assert_eq!(parsed.metrics.memo_entries, 2);
    for text in ["", "q", "!", "5", " // note\n#", "λ"] {
        assert_eq!(
            interpret_region_compiled(&g, "root", text, 12),
            interpret_region(&rules, "root", text, 12),
        );
    }
}

#[test]
fn first_sets_respect_super_dynamic_dispatch_and_local_bindings() {
    let grammar = CompiledGrammar::compose(
        parse_grammar_source_full(
            "grammar base
             rule root = wrapper | helper
             rule wrapper = word
             rule helper local = [l]
             rule word = [a]
             end",
        ),
        [parse_grammar_source_full(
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
        assert!(interpret_region_compiled(&grammar, rule, "b", 0).is_ok());
    }
    assert!(interpret_region_compiled(&grammar, "root", "l", 0).is_ok());
    assert!(interpret_region_compiled(&grammar, "root", "c", 0).is_err());
}

#[test]
fn first_sets_allow_nullable_unicode_and_trivia_switches() {
    let rules = parse_grammar_source(
        "rule root raw = word tail?
         rule word = &[A-Za-z] i`abc` | [é] | [0-9]?
         rule tail raw = [!]
         rule trivia raw = [_]+ #spaces",
    );
    let g = CompiledGrammar::compile(rules.clone());
    for text in ["__AbC!", "__é", "_4", "", "!", "___"] {
        let syntax = g
            .parser()
            .parse_syntax("root", text, 7)
            .into_result()
            .unwrap();
        let tree = syntax.root();
        assert_eq!(
            tree.leaves()
                .map(|leaf| leaf.text())
                .collect::<alloc::string::String>(),
            text
        );
        assert_eq!(
            interpret_region_compiled(&g, "root", text, 7),
            interpret_region(&rules, "root", text, 7)
        );
    }
}

#[test]
fn name_index_collisions_keep_the_first_declaration() {
    // These names share the same low hash bits, including the missing name.
    let g = CompiledGrammar::compile(
        [("a", "first"), ("i", "second"), ("a", "ignored")]
            .into_iter()
            .map(|(name, text)| SourceAuthoredRule::new(name, RuleExpression::Literal(text)))
            .collect(),
    );
    assert!(interpret_region_compiled(&g, "a", "first", 0).is_ok());
    assert!(interpret_region_compiled(&g, "i", "second", 0).is_ok());
    assert!(g.rule("q").is_none());
}
