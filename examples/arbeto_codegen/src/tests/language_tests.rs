//! Compare complete postorder output, including spans around custom trivia.
extern crate alloc;

use super::{Trace, compare};
use crate::languages;
use arbeto::ReduceError;

mod roots {
    include!(concat!(env!("OUT_DIR"), "/roots.rs"));
}

#[test]
fn one_parser_switches_between_recursive_inline_and_raw_entries() {
    use roots::Root;
    let grammar = languages::shapes();
    let mut parser = roots::Parser::default();
    for (root, text) in [
        (Root::Root, " (new) "),
        (Root::Item, " ((abc)) "),
        (Root::Hex, "#xF"),
        (Root::Hex, " #xF"),
        (Root::Hex, "#xF "),
        (Root::WordChar, "x"),
        (Root::Item, "(bad"),
        (Root::Root, "(#x12)"),
    ] {
        let expected = grammar.parser().parse(root.name(), text, 10);
        let actual = parser.parse(root, text, 10);
        assert_eq!(
            actual.as_ref().ok().map(|t| t.root()),
            expected.as_ref().ok().map(|t| t.root()),
            "{root:?} {text}"
        );
        compare(&grammar, root.name(), text, |text, offset, out| {
            roots::reduce(root, text, offset, out)
        });
    }
    assert_eq!(Root::WordChar.name(), "word-char");
    let mut rest = "(abc)!";
    assert!(matches!(
        parser.reduce_prefix_with_limit(Root::Item, &mut rest, 3, &mut (), 0),
        Err(ReduceError::WorkLimit { offset: 3 })
    ));
    assert_eq!(rest, "(abc)!");
    parser
        .reduce_prefix(Root::Item, &mut rest, 3, &mut ())
        .unwrap();
    assert_eq!(rest, "!");
    let span = parser
        .parse_scoped(Root::Hex, "#xF", 21, |t| t.matched().unwrap().span())
        .unwrap();
    assert_eq!(span, arbeto::Span::new(21, 24));
}

mod lexical {
    include!(concat!(env!("OUT_DIR"), "/lexical.rs"));
}

#[test]
fn lexical_rules_skip_at_entry_and_match_internal_literals_exactly() {
    let grammar = languages::lexical();
    for (source, accepted) in [
        ("(_12.3_a-b_c/d_)", true),
        ("(12.3a-bc)", true),
        ("(12_.3_a-b_c/d)", false),
        ("(12.3_a_-b_c/d)", false),
        ("(12.3_a-b_c_/d)", false),
    ] {
        let expected = grammar.parser().parse("file", source, 7);
        assert_eq!(expected.is_ok(), accepted, "{source}");
        let actual = lexical::parse(source, 7);
        assert_eq!(
            actual.as_ref().ok().map(|t| t.root()),
            expected.as_ref().ok().map(|t| t.root()),
            "{source}"
        );
        compare(&grammar, "file", source, lexical::reduce);
    }
}

mod interloko {
    include!(concat!(env!("OUT_DIR"), "/interloko.rs"));
}

#[test]
fn interloko_lists_and_reserved_words() {
    let grammar = languages::interloko();
    let mut parser = interloko::Parser::default();
    for source in [
        "define function f(a, b) g(a, b,) end;",
        "define constant x = #[a, b, c];",
        "define function f(if) end;",
        "define constant end = 1;",
        "define function f(a,,b) end;",
    ] {
        let expected = grammar.parser().parse("source-file", source, 19);
        let generated = parser.parse(source, 19);
        assert_eq!(
            expected.as_ref().ok().map(|t| t.root()),
            generated.as_ref().ok().map(|t| t.root()),
            "{source}"
        );
        compare(&grammar, "source-file", source, interloko::reduce);
    }
}

#[test]
fn generated_interloko_reuses_nested_assignment_prefixes_only_within_one_input() {
    let grammar = languages::interloko();
    let mut parser = interloko::Parser::default();
    for name in ["a", "b"] {
        let source = alloc::format!("define constant x = f(g(h(i(j(k(l(m({name}))))))));");
        let parsed = parser.parse(&source, 17).unwrap();
        let expected = grammar.parser().parse("source-file", &source, 17).unwrap();
        assert_eq!(parsed.root(), expected.root());
        assert!(parsed.metrics.memo_hits > 0);
        assert!(matches!(
            parser.parse_with_limit(&source, 17, 12),
            Err(ReduceError::WorkLimit { .. })
        ));
    }
}

#[test]
fn interloko_corpus_and_edits_agree_at_default_limits() {
    extern crate std;
    use std::{fs, path::Path};

    fn check(
        path: &Path,
        parser: &mut interloko::Parser,
        vm: &mut arbeto::Parser<'_, 'static>,
    ) -> usize {
        if path.is_dir() {
            return fs::read_dir(path)
                .unwrap()
                .map(|file| check(&file.unwrap().path(), parser, vm))
                .sum();
        }
        if path.extension().is_none_or(|s| s != "loko") {
            return 0;
        }
        let text = fs::read_to_string(path).unwrap();
        let mid = text.floor_char_boundary(text.len() / 2);
        let damaged = alloc::format!("{}?λ{}", &text[..mid], &text[mid..]);
        for source in [text.as_str(), &text[..mid], &damaged] {
            let expected = vm.parse("source-file", source, 17);
            let actual = parser.parse(source, 17);
            match (expected, actual) {
                (Ok(a), Ok(b)) => {
                    assert_eq!(a.root(), b.root(), "{}", path.display());
                    let mut names = alloc::vec::Vec::new();
                    let mut out = arbeto::CollectInto::new(&mut names, |m| {
                        (m.rule == "name").then_some(m.span)
                    });
                    parser.reduce(source, 17, &mut out).unwrap();
                    assert!(
                        a.root()
                            .walk()
                            .filter(|n| n.is_rule("name"))
                            .map(|n| n.span())
                            .eq(names),
                        "{}",
                        path.display()
                    );
                }
                (Err(_), Err(ReduceError::NoMatch { .. })) => {}
                (a, b) => panic!(
                    "{}: interpreter {:?}, generated {:?}",
                    path.display(),
                    a.err(),
                    b.err()
                ),
            }
        }
        1
    }
    let grammar = languages::interloko();
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus");
    assert!(
        check(
            &corpus,
            &mut interloko::Parser::default(),
            &mut grammar.parser()
        ) > 0
    );
}

mod moo {
    include!(concat!(env!("OUT_DIR"), "/moo.rs"));
}

mod smalltalk {
    include!(concat!(env!("OUT_DIR"), "/smalltalk.rs"));
}

#[test]
fn smalltalk_comments_and_nested_sends() {
    let grammar = languages::smalltalk();
    for source in [
        include_str!("../../../arbeto_languages/select.st"),
        r#""π" build ^ List new add: "a" x; yourself "end""#,
        "nested ^ [ [ [ [ [ [ [ self size ] ] ] ] ] ] ]",
    ] {
        smalltalk::reduce(source, 0, &mut ()).unwrap();
        compare(&grammar, "method", source, smalltalk::reduce);
    }
    compare(&grammar, "method", "bad \"open", smalltalk::reduce);
}

#[test]
fn final_target_alternative_preserves_the_enclosing_retry() {
    let grammar = languages::moo();
    let mut parser = moo::Parser::default();
    // A bare name wins the last alternative of target. Without an equals
    // sign after the brace, the whole scatter must retry as a list.
    for source in ["{a, b} = args;", "return {a, b};", "return {{a}, {b}};"] {
        let tree = parser.parse(source, 20).unwrap();
        let expected = grammar.parser().parse("verb", source, 20).unwrap();
        assert_eq!(tree.root(), expected.root());
        compare(&grammar, "verb", source, moo::reduce);
    }
}

#[test]
fn negative_lookahead_distinguishes_names_from_reserved_words() {
    let grammar = languages::moo();
    // A name rejects both keywords and error constants. A shared initial
    // letter must still test the whole word, including its boundary.
    for (word, accepted) in [
        ("xyz", true),
        ("elsewhere", true),
        ("e_type2", true),
        ("eLse", false),
        ("E_TYPE", false),
    ] {
        let text = alloc::format!("return obj:{word}();");
        let expected = grammar.parser().parse("verb", &text, 7);
        assert_eq!(expected.is_ok(), accepted, "{word}");
        let actual = moo::parse(&text, 7);
        assert_eq!(
            actual.as_ref().ok().map(|t| t.root()),
            expected.as_ref().ok().map(|t| t.root())
        );
        compare(&grammar, "verb", &text, moo::reduce);
    }
}

#[test]
fn moo_block_comments_and_ordered_keyword_choices() {
    let grammar = languages::moo();
    for source in [
        include_str!("../../../arbeto_moo/sample.moo"),
        "/*π*/ if (a) /* λ */ RETURN /*x*/ #22; endif /**/",
        "returning = 1; return returning;",
        r#"return "aλ🦀\"quoted\" after";"#,
    ] {
        moo::reduce(source, 0, &mut ()).unwrap();
        compare(&grammar, "verb", source, moo::reduce);
    }
    for source in [
        "/*",
        "return /* unfinished",
        "return /*α*/ +;",
        "//",
        r#"return "unfinished\"#,
    ] {
        compare(&grammar, "verb", source, moo::reduce);
    }
}

#[test]
fn a_budget_exhausted_inside_trivia_rolls_back_the_record() {
    let mut out = Trace::default();
    let text = "return #1; /* λλ */";
    let work = moo::reduce(text, 0, &mut ()).unwrap();
    let mut parser = moo::Parser::default();
    for limit in 0..work {
        assert!(matches!(
            parser.reduce_with_limit(text, 0, &mut out, limit),
            Err(ReduceError::WorkLimit { .. })
        ));
        assert!(out.0.is_empty());
    }
    parser.reduce_with_limit(text, 0, &mut out, work).unwrap();
    assert!(out.0.iter().all(|(item, _)| item.rule != "trivia"));
}

#[test]
fn smalltalk_queries_group_selector_parts_by_method_and_send() {
    let grammar = languages::smalltalk();
    let query = "
        keyword-pattern @definition
        keyword-pattern:part @selector
        keyword-send @send
        keyword-send:part @selector
    ";
    let selectors =
        arbeto::Selectors::compile(&grammar, "query", &[("smalltalk", query)], |_| true).unwrap();
    let source = "at: key put: value ^self store: key value: (self copy: value)";
    let parsed = grammar.parser().parse("method", source, 20).unwrap();
    let generated = smalltalk::parse(source, 20).unwrap();
    for root in [parsed.root(), generated.root()] {
        let mut groups = selectors.matches(root);
        for (role, parts) in [
            ("definition", &["at:", "put:"][..]),
            ("send", &["store:", "value:"]),
            ("send", &["copy:"]),
        ] {
            let group = groups.next().unwrap();
            assert_eq!(group.role, role);
            assert!(
                group
                    .captures()
                    .map(|(name, node)| (name, node.text()))
                    .eq(parts.iter().map(|&part| ("selector", part)))
            );
        }
        assert!(groups.next().is_none());
    }
}

#[test]
fn generated_syntax_resolves_smalltalk_actions_and_bindings() {
    let source = include_str!("../../../arbeto_languages/select.st");
    let grammar = languages::smalltalk();
    let parsed = smalltalk::parse(source, 20).unwrap();
    let expected = grammar.parser().parse("method", source, 20).unwrap();
    assert_eq!(parsed.root(), expected.root());
    let header = parsed.root().find_rule("keyword-pattern").unwrap();
    let action = header.action(&grammar).unwrap();
    let parts = header
        .captures(action, "selector")
        .unwrap()
        .map(|n| n.text())
        .collect::<alloc::vec::Vec<_>>();
    assert_eq!(parts, ["select:", "thenCollect:"]);
}

#[test]
fn generated_syntax_omits_speculative_inline_and_collapsed_nodes() {
    let grammar = languages::moo();
    let mut parser = moo::Parser::default();
    let mut interpreter = grammar.parser();
    for source in [
        include_str!("../../../arbeto_moo/sample.moo"),
        "/*λ*/ return /*x*/ ((1 + 2) * 3); /**/",
        "if (a) return #1; else return b:call(2); endif",
        "returning = 1; return returning;",
        r#"return "aλ🦀\"quoted\" after";"#,
        "/* empty */",
        "",
    ] {
        let offset = usize::MAX - source.len();
        let tree = parser.parse(source, offset).unwrap();
        assert_eq!(moo::parse(source, offset).unwrap(), tree);
        let expected = interpreter.parse("verb", source, offset).unwrap();
        assert_eq!(tree.root(), expected.root());
        parser
            .parse_scoped(source, offset, |scoped| {
                assert_eq!(scoped, &tree);
            })
            .unwrap();
        let text: alloc::string::String = tree.root().leaves().map(|n| n.text()).collect();
        assert_eq!(text, source);
    }
}

#[test]
fn generated_tree_survives_parser_reuse_and_failures() {
    let mut parser = moo::Parser::default();
    let retained = parser.parse("return #42;", 10).unwrap();
    assert!(matches!(
        parser.parse("return +;", 0),
        Err(ReduceError::NoMatch { .. })
    ));
    assert!(matches!(
        parser.parse(";", usize::MAX),
        Err(ReduceError::OffsetOverflow)
    ));
    let source = "return /* multi-byte λ */ 3;";
    let work = parser.reduce(source, 0, &mut ()).unwrap();
    for limit in 0..work {
        assert!(matches!(
            parser.parse_with_limit(source, 0, limit),
            Err(ReduceError::WorkLimit { .. })
        ));
    }
    let next = parser.parse_with_limit(source, 0, work).unwrap();
    assert_eq!(next.root().find_rule("number").unwrap().text(), "3");
    assert_eq!(retained.root().find_rule("object").unwrap().text(), "#42");
}

#[test]
fn bindings_follow_local_calls_and_recursive_inline_captures() {
    mod pair {
        include!(concat!(env!("OUT_DIR"), "/pair.rs"));
    }
    mod captures {
        include!(concat!(env!("OUT_DIR"), "/captures.rs"));
    }

    let grammar = languages::captures();
    let source = "ab 1 2 3 4";
    let interpreted = grammar.parser().parse("pair", source, 0).unwrap();
    let generated = pair::parse(source, 0).unwrap();
    for node in [interpreted.matched().unwrap(), generated.matched().unwrap()] {
        let view = captures::Bindings::cast(node).unwrap();
        assert_eq!(view.syntax(), node);
        assert!(view.parts().map(|n| n.text()).eq(["a", "b"]));
        assert_eq!(view.head().text(), "1");
        assert!(view.more().map(|n| n.text()).eq(["2", "3", "4"]));
    }
}

#[test]
fn bindings_reject_a_shadowed_branch_with_identical_fields() {
    mod shadow {
        include!(concat!(env!("OUT_DIR"), "/shadow.rs"));
    }
    mod view {
        include!(concat!(env!("OUT_DIR"), "/override.rs"));
    }
    let grammar = languages::captures();
    let source = "1 2 a b";
    let interpreted = grammar.parser().parse("file", source, 0).unwrap();
    let generated = shadow::parse(source, 0).unwrap();
    for node in [interpreted.matched().unwrap(), generated.matched().unwrap()] {
        let mut children = node.named_children();
        assert!(view::Expr::cast(children.next().unwrap()).is_none());
        let view::Expr::Pair(pair) = view::Expr::cast(children.next().unwrap()).unwrap();
        assert_eq!((pair.left().text(), pair.right().text()), ("a", "b"));
    }
}

#[test]
fn selected_views_follow_cut_and_nested_repetition_bindings() {
    mod blocks {
        include!(concat!(env!("OUT_DIR"), "/blocks.rs"));
    }
    let grammar = languages::blocks();
    for tree in [
        grammar.parser().parse("file", "a b c", 10).unwrap(),
        blocks::parse("a b c", 10).unwrap(),
    ] {
        let file = blocks::File::cast(tree.matched().unwrap()).unwrap();
        assert_eq!(file.item_view().unwrap().node().text(), "a");
        let mut items = file.items_views();
        assert_eq!(
            items.next().unwrap().unwrap().syntax().span(),
            arbeto::Span::new(12, 13)
        );
        assert_eq!(items.next().unwrap().unwrap().node().text(), "c");
        assert!(items.next().is_none());
    }
}

#[test]
fn binding_views_work_on_both_backends_without_searching_descendants() {
    use crate::{
        cons::Bindings,
        list,
        lists::{DottedTail, List},
    };
    // The view is temporary. Only the syntax tree needs to stay alive.
    fn rest<'t, 'g, 's>(
        node: arbeto::SyntaxNode<'t, 'g, 's>,
    ) -> Option<impl Iterator<Item = arbeto::SyntaxNode<'t, 'g, 's>>> {
        Some(Bindings::cast(node)?.rest())
    }
    let grammar = languages::lists();
    for source in ["()", "(a)", "(a (b c) d . e)"] {
        let interpreted = grammar.parser().parse("list", source, 23).unwrap();
        let generated = list::parse(source, 23).unwrap();
        for node in [interpreted.matched().unwrap(), generated.matched().unwrap()] {
            let list = List::cast(node).unwrap();
            assert_eq!(list.syntax(), node);
            let view = match list {
                List::Empty(empty) => {
                    assert_eq!(source, "()");
                    assert_eq!(empty, node);
                    assert!(Bindings::cast(node).is_none());
                    continue;
                }
                List::Cons(view) => view,
            };
            assert_eq!(view.syntax(), node);
            assert!(List::cast(view.first()).is_none());
            assert_eq!(view.first().text(), "a");
            assert_eq!(view.first().span().start, 24);
            assert!(Bindings::cast(view.first()).is_none());
            assert_eq!(node.child_by_rule("item"), Some(view.first()));
            assert!(node.child_by_rule("symbol").is_none());
            if source == "(a)" {
                assert_eq!(view.rest().count(), 0);
                assert!(view.tail().is_none());
            } else {
                assert_eq!(
                    rest(node)
                        .unwrap()
                        .map(|n| n.text())
                        .collect::<alloc::vec::Vec<_>>(),
                    ["(b c)", "d"]
                );
                let tail = view.tail().unwrap();
                assert_eq!(tail.text(), ". e");
                assert_eq!(DottedTail::cast(tail).unwrap().cdr().text(), "e");
            }
        }
    }
}

#[test]
fn shared_prefixes_restore_child_marks_and_preserve_cancellation() {
    use alloc::vec::Vec;
    use arbeto::{Reducer, Reduction, Span};

    // Keep the output before each subtree so a replay at a different
    // vector length has to reconstruct the correct parent-child ranges.
    #[derive(Default)]
    struct Index(Vec<(Span, usize)>);
    impl Reducer<'static, '_> for Index {
        type Error = core::convert::Infallible;
        fn supports_replay(&self) -> bool {
            true
        }
        fn mark(&self) -> usize {
            self.0.len()
        }
        fn rollback(&mut self, n: usize) {
            self.0.truncate(n);
        }
        fn finish(&mut self, item: Reduction<'static, '_>, from: usize) -> Result<(), Self::Error> {
            self.0.push((item.span, from));
            Ok(())
        }
    }

    let mut parser = interloko::Parser::default();
    let source = "define constant x = f(g(h(1)), b);";
    let mut trace = Trace::default();
    let ordinary = parser
        .reduce_with_limit(source, 33, &mut trace, usize::MAX)
        .unwrap();
    let mut index = Index::default();
    let work = parser.reduce(source, 33, &mut index).unwrap();
    assert!(work < ordinary);
    assert!(
        trace
            .0
            .iter()
            .map(|(item, from)| (item.span, *from))
            .eq(index.0.iter().copied())
    );

    let before = index.0.clone();
    for limit in [0, work / 2, work - 1] {
        assert!(matches!(
            parser.reduce_with_limit(source, 33, &mut index, limit),
            Err(ReduceError::WorkLimit { .. })
        ));
        assert_eq!(index.0, before);
    }
    parser
        .reduce_with_limit(source, 33, &mut index, work)
        .unwrap();
    assert!(
        index.0[before.len()..].iter().copied().eq(before
            .iter()
            .map(|&(span, from)| (span, from + before.len())))
    );

    let mut cancel = Trace::default();
    assert!(matches!(
        parser.reduce("define constant x = f(stop);", 0, &mut cancel),
        Err(ReduceError::Output {
            error: "cancel",
            ..
        })
    ));
    assert!(cancel.0.is_empty());
}

#[test]
fn output_replay_falls_back_across_the_retention_limit() {
    let source = alloc::format!("define constant x = f({}endname);", "n,".repeat(550));
    let mut parser = interloko::Parser::default();
    let mut names = alloc::vec::Vec::new();
    for _ in 0..2 {
        names.clear();
        let mut out =
            arbeto::CollectInto::new(&mut names, |m| (m.rule == "name").then_some(m.text));
        parser
            .reduce_with_limit(&source, 0, &mut out, usize::MAX)
            .unwrap();
        assert_eq!(names.len(), 553);
        assert_eq!(names[0], "x");
        assert_eq!(names[1], "f");
        assert_eq!(names[552], "endname");
    }
}

mod editor {
    include!(concat!(env!("OUT_DIR"), "/editor.rs"));
}

mod query {
    include!(concat!(env!("OUT_DIR"), "/query.rs"));
}

#[test]
fn generated_context_and_guards_match_the_interpreter() {
    use arbeto::{Selectors, highlight};
    let grammar = languages::editor();
    let live = Selectors::highlights(&grammar, &[("", languages::SCOPES)]).unwrap();
    let text = "self // note\n=001; other=42;";
    let tree = editor::parse(editor::Root::File, text, 20).unwrap();
    let mut output = alloc::vec::Vec::new();
    highlight::visit_tree(tree.root(), &editor::SELECTORS, |e, r| {
        output.push((e.text, r))
    });
    assert_eq!(
        output,
        [
            ("self", "builtin"),
            ("// note", "comment.doc"),
            ("=", "operator"),
            ("001", "number.padded"),
            ("other", "property"),
            ("=", "operator"),
            ("42", "number")
        ]
    );
    let mut expected = alloc::vec::Vec::new();
    highlight::visit(&grammar, "file", text, 20, &live, |e, r| {
        expected.push((e.text, r))
    })
    .unwrap();
    assert_eq!(output, expected);
}

#[test]
fn generated_tables_match_live_scopes_and_preserve_query_captures() {
    use alloc::vec::Vec;
    use arbeto::{Selectors, highlight};
    let grammar = languages::editor();
    let scopes = Selectors::highlights(&grammar, &[("", languages::SCOPES)]).unwrap();
    let source = "// 🦀\nname = 42;";
    let mut expected = Vec::new();
    highlight::visit(&grammar, "file", source, 20, &scopes, |item, role| {
        expected.push((item.span, role));
    })
    .unwrap();
    let parsed = editor::parse(editor::Root::File, source, 20).unwrap();
    let mut actual = Vec::new();
    highlight::visit_tree(parsed.root(), &editor::SELECTORS, |item, role| {
        actual.push((item.span, role));
    });
    assert_eq!(actual, expected);
    assert_eq!(
        actual.iter().map(|p| p.1).collect::<Vec<_>>(),
        ["comment", "property", "operator", "number"]
    );
    let mut matches = query::SELECTORS.matches(parsed.root());
    let first = matches.next().unwrap();
    assert_eq!(first.role, "definition");
    assert_eq!(first.capture("name").unwrap().text(), "name");
    assert_eq!(matches.next().unwrap().role, "punctuation");
    assert!(matches.next().is_none());
}

#[test]
fn generated_editor_falls_back_one_token_at_a_time() {
    use alloc::vec::Vec;
    use editor::{Parser, Root, SELECTORS};
    let source = "a=1;broken=🦀; // note\nb=2;";
    let mut parser = Parser::default();
    let err = parser.parse(Root::File, source, 20).unwrap_err();
    assert!(err.is_mismatch());
    let mut spans = Vec::new();
    parser
        .parse_scoped(Root::Editing, source, 20, |tree| {
            arbeto::highlight::visit_tree(tree.root(), &SELECTORS, |e, role| {
                assert_eq!(&source[e.span.start - 20..e.span.end - 20], e.text);
                spans.push((e.text, role));
            });
        })
        .unwrap();
    assert_eq!(
        spans,
        [
            ("a", "property"),
            ("=", "operator"),
            ("1", "number"),
            ("broken", "variable"),
            ("=", "operator"),
            ("// note", "comment"),
            ("b", "property"),
            ("=", "operator"),
            ("2", "number"),
        ]
    );
}

mod editor_views {
    include!(concat!(env!("OUT_DIR"), "/editor_views.rs"));
}

#[test]
fn reachable_views_keep_repeated_children_and_spans_for_both_parsers() {
    use editor_views::{Declaration, File};
    let grammar = languages::editor();
    let source = "left=1;right=2;";
    for tree in [
        grammar.parser().parse("file", source, 20).unwrap(),
        editor::parse(editor::Root::File, source, 20).unwrap(),
    ] {
        let file = File::cast(tree.matched().unwrap()).unwrap();
        let mut items = file.items_views();
        let decl = items.next().unwrap().unwrap();
        assert_eq!(decl.syntax().span(), arbeto::Span::new(20, 27));
        let Declaration::Assignment(first) = decl;
        assert_eq!(first.syntax(), decl.syntax());
        let Declaration::Assignment(second) = items.next().unwrap().unwrap();
        assert_eq!(first.key().text(), "left");
        assert_eq!(second.key().span(), arbeto::Span::new(27, 32));
        assert!(items.next().is_none());
    }
}

mod basic {
    include!(concat!(env!("OUT_DIR"), "/basic.rs"));
}

#[test]
fn uniform_keyword_case_and_boundary_follow_the_grammar() {
    let grammar = languages::basic();
    for (input, valid) in [
        ("PRINT42", true),
        ("print 42", true),
        (" PRINT foo", true),
        ("PRINTfoo", false),
        ("printX", false),
        ("PrInT 42", false),
    ] {
        let actual = basic::parse(input, 13);
        let expected = grammar.parser().parse("line", input, 13);
        assert_eq!(expected.is_ok(), valid, "{input}");
        assert_eq!(actual.is_ok(), valid, "{input}");
        if valid {
            assert_eq!(actual.unwrap().root(), expected.unwrap().root());
        }
    }
}
