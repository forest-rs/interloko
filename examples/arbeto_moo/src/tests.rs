use super::*;

fn parse(source: &str) -> Verb<'_> {
    let v = Verb::parse(&grammar(), source, 0).unwrap();
    v.ast.check(v.syntax.root());
    v
}

#[test]
fn dialect_extensions_join_the_expression_cycle() {
    for flag in ["--moor", "--toaststunt"] {
        let g = dialect(Some(flag));
        let graph = g.analyze();
        let id = |name| g.effective_rule(name).unwrap().declaration_id;
        let cycles = graph.cycles();
        let expressions = cycles.iter().find(|c| c.contains(&id("expr"))).unwrap();
        // Both dialects inherit the maps layer. Its entry calls expr,
        // which can in turn select a map through the edited atom rule.
        for name in ["atom", "map", "entry"] {
            assert!(expressions.contains(&id(name)));
        }
        assert!(!expressions.contains(&id("block")));
        if flag == "--toaststunt" {
            assert!(expressions.contains(&id("bitwise")));
        }
    }
}

#[test]
fn ids_connect_the_verb_to_statements_and_operands() {
    let v = parse("if (ready) return #42:ping(); endif");
    let a = &v.ast;
    let only = |id| {
        let [child] = a.children(id) else {
            panic!("expected one child of {id}")
        };
        *child
    };
    let block = only(a.root());
    assert_eq!(a[block].kind, Kind::Block);
    let branch = only(block);
    assert_eq!(a[branch].kind, Kind::If);
    let &[condition, body] = a.children(branch) else {
        panic!()
    };
    assert_eq!(v.text(only(condition)), "ready");
    let ret = only(body);
    assert_eq!(a[ret].kind, Kind::Return);
    let call = only(ret);
    assert_eq!(a[call].kind, Kind::Call);
    let &[receiver, member, args] = a.children(call) else {
        panic!()
    };
    assert_eq!((v.text(receiver), v.text(member)), ("#42", "ping"));
    assert_eq!(a[args].kind, Kind::Arguments);
    assert!(a.children(args).is_empty());
}

#[test]
fn operator_folds_preserve_precedence_and_associativity() {
    let v = parse("x = y = 1 - 2 - 3 ^ 4 ^ 5;");
    let operands: Vec<_> = v
        .ast
        .ids()
        .filter(|&id| matches!(v.ast[id].kind, Kind::Assign | Kind::Binary))
        .map(|id| {
            v.ast
                .children(id)
                .iter()
                .map(|&id| v.text(id))
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(
        operands,
        [
            ["1", "-", "2"],
            ["4", "^", "5"],
            ["3", "^", "4 ^ 5"],
            ["1 - 2", "-", "3 ^ 4 ^ 5"],
            ["y", "=", "1 - 2 - 3 ^ 4 ^ 5"],
            ["x", "=", "y = 1 - 2 - 3 ^ 4 ^ 5"],
        ]
    );
}

#[test]
fn trivia_case_and_non_ascii_text_survive_embedding() {
    let source = " /* π */\r\n\"note\"; return2 = 1; ReTuRn-1;\t";
    let v = Verb::parse(&grammar(), source, 50).unwrap();
    v.ast.check(v.syntax.root());
    assert_eq!(
        v.syntax
            .root()
            .leaves()
            .map(|n| n.text())
            .collect::<String>(),
        source
    );
    for (kind, text) in [
        (Kind::String, "\"note\""),
        (Kind::Name, "return2"),
        (Kind::Return, "ReTuRn-1;"),
    ] {
        let id = v.ast.ids().find(|&id| v.ast[id].kind == kind).unwrap();
        assert_eq!(v.text(id), text);
        assert_eq!(v.ast[id].span.start, 50 + source.find(text).unwrap());
    }
}

#[test]
fn references_distinguish_static_computed_and_system_members() {
    let v = parse("#42:(verb)(@args); return $player.name;");
    assert_eq!(
        v.references(),
        "0..3 object #42\n4..10 computed verb (verb)\n27..33 system property player\n34..38 property name\n"
    );
    let refs = parse("$say(length(this.(prop)));").references();
    for label in [
        "system verb say",
        "builtin length",
        "computed property (prop)",
    ] {
        assert!(refs.contains(label), "{refs}");
    }
}

#[test]
fn nested_control_flow_and_scatter_have_indexed_children() {
    parse(SAMPLE);
    parse(
        "fork task (0) try for i in [1..3] continue i; endfor except e (ANY) return e; endtry endfork",
    );
    parse("try while (x) break; endwhile finally return `this.x ! E_PROPNF => 0'; endtry");
    let v = parse("{first, ?second = 2, @rest} = args; obj.v[1][2..$] = rest;");
    let scatter = v
        .ast
        .ids()
        .find(|&id| v.ast[id].kind == Kind::Scatter)
        .unwrap();
    let kinds = v
        .ast
        .children(scatter)
        .iter()
        .map(|&id| v.ast[id].kind)
        .collect::<Vec<_>>();
    assert_eq!(kinds, [Kind::Required, Kind::Optional, Kind::Rest]);
    assert!(v.ast.ids().any(|id| v.ast[id].kind == Kind::Slice));
}

#[test]
fn pass_is_special_only_in_call_position_and_errors_are_constants() {
    let v = parse("pass = e_perM; E_PERM_2 = pass; this:pass(); PaSs(@args);");
    assert!(
        v.ast
            .ids()
            .any(|id| v.ast[id].kind == Kind::Error && v.text(id) == "e_perM")
    );
    assert!(v.references().contains(" verb pass\n"));
    assert!(v.references().contains(" inherited verb PaSs\n"));
}

#[test]
fn rejects_invalid_syntax_and_unwritable_targets() {
    let g = grammar();
    for text in [
        "return $;",
        "E_INVARG = 1;",
        "if (1) return;",
        "return \"unfinished;",
        "/* unfinished",
        "1 + 2 = 3;",
        "make()[1] = x;",
        "{1}[1] = 2;",
        "a[1..2][1] = 2;",
        "{@a, @b} = args;",
        "RETURN = 1;",
    ] {
        assert!(Verb::parse(&g, text, 0).is_err(), "accepted {text}");
    }
}

#[test]
fn dialects_share_maps_and_paired_loops_but_isolate_extensions() {
    let classic = grammar();
    let moor = dialect(Some("--moor"));
    let toast = dialect(Some("--toaststunt"));
    let shared = r#"for value, key in (["a" -> 1, "b" -> []]) player:tell(key, value); endfor"#;
    assert!(Verb::parse(&classic, shared, 0).is_err());
    for g in [&moor, &toast] {
        let v = Verb::parse(g, shared, 21).unwrap();
        v.ast.check(v.syntax.root());
        assert_eq!(
            v.ast
                .ids()
                .filter(|&id| v.ast[id].kind == Kind::Entry)
                .count(),
            2
        );
    }
    let declarations = "let {x, @rest} = args; const y = x; global z; let = 3;";
    let v = Verb::parse(&moor, declarations, 0).unwrap();
    v.ast.check(v.syntax.root());
    assert!(v.ast.ids().any(|id| v.ast[id].kind == Kind::Let));
    assert!(Verb::parse(&toast, declarations, 0).is_err());
    let bits = "return data[^..$] &. ~1 << 2 + 3;";
    let v = Verb::parse(&toast, bits, 0).unwrap();
    v.ast.check(v.syntax.root());
    assert!(v.ast.ids().any(|id| v.text(id) == "~1 << 2 + 3"));
    assert!(Verb::parse(&moor, bits, 0).is_err());
    assert!(Verb::parse(&toast, "return ^;", 0).is_err());
}

#[test]
fn recovery_retains_nested_blocks_and_skips_delimiters_inside_strings() {
    let text = "if (ready) x = \";\" + /* ; */ ; player:tell(1); else y = ; return 2; endif";
    assert!(Verb::parse(&grammar(), text, 0).is_err());
    let report = recover(grammar(), text);
    let root = report.root();
    assert_eq!(report.errors.len(), 2);
    assert_eq!(root.find_rule("call").unwrap().text(), ":tell(1)");
    assert_eq!(root.find_rule("return").unwrap().text(), "return 2;");
    assert_eq!(root.leaves().map(|n| n.text()).collect::<String>(), text);
}

#[test]
fn return_has_one_identifier_token_and_only_real_operators_create_branches() {
    let verb = parse("return foo;");
    let syntax = verb.syntax.root();
    let names = |root: arbeto::SyntaxCursor<'_, 'static, '_>| {
        root.walk().filter_map(|n| n.name()).collect::<Vec<_>>()
    };
    assert_eq!(
        names(syntax),
        ["verb", "block", "return", "kw-return", "identifier"]
    );
    let leaves: Vec<_> = syntax.leaves().map(|n| n.text()).collect();
    assert_eq!(leaves, ["return", " ", "foo", ";"]);
    let id = syntax.find_rule("identifier").unwrap();
    assert!(matches!(
        id.element().kind,
        arbeto::RuleNodeKind::Token { .. }
    ));
    assert_eq!(id.span(), arbeto::Span::new(7, 10));

    let binary = parse("return foo + bar * baz;");
    let sum = binary.syntax.root().find_rule("sum").unwrap();
    assert_eq!(
        names(sum),
        [
            "sum",
            "identifier",
            "add-op",
            "product",
            "identifier",
            "mul-op",
            "identifier"
        ]
    );
    assert_eq!(sum.find_rule("product").unwrap().text(), "bar * baz");
}
