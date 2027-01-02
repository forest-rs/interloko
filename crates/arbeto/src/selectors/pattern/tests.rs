use super::*;
use crate::highlight;
#[test]
fn paths_bind_the_exact_field_and_capture_across_the_viewport() {
    let grammar = Grammar::compile(
        "
    rule call = callee:expr `(` args `)`
    rule expr = name `.` field:name #member | name #plain
    rule args = arg:name
    rule name token = [a-z]+
    ",
    )
    .unwrap();
    let tree = grammar.parser().parse("call", "a.foo(bar)", 12).unwrap();
    let rules = Selectors::highlights(
        &grammar,
        &[(
            "",
            "name @variable
        call:callee > expr#member:field @function.method
        call >> args:arg @parameter",
        )],
    )
    .unwrap();
    let mut out = Vec::new();
    highlight::visit_tree(tree.root(), &rules, |e, r| out.push((e.text, r)));
    assert_eq!(
        out,
        [
            ("a", "variable"),
            ("foo", "function.method"),
            ("bar", "parameter")
        ]
    );
    let query = Selectors::highlights(
        &grammar,
        &[(
            "",
            "call @definition
        call:callee > expr#member:field @name
        call >> args:arg @parameter",
        )],
    )
    .unwrap();
    let hit = query
        .matches_in(tree.root(), Span::new(13, 14))
        .next()
        .unwrap();
    assert_eq!(hit.capture("name").unwrap().text(), "foo");
    assert_eq!(hit.capture("parameter").unwrap().text(), "bar");
    for invalid in [
        "call > name @wrong",
        "call:callee > args @wrong",
        "name >> args @wrong",
        "expr#plain > args @wrong",
    ] {
        assert!(
            Selectors::highlights(&grammar, &[("", invalid)]).is_err(),
            "{invalid}"
        );
    }
}
#[test]
fn full_text_guards_specialize_defaults() {
    let g =
        Grammar::compile("rule file = name*\nrule name lexical token = [a-zA-Z0-9_π]+").unwrap();
    let s = Selectors::highlights(
        &g,
        &[(
            "",
            "name @variable
    name if `self` | `super` @builtin
    name if [A-Z][A-Z0-9_]* @constant
    name if [π]+ @greek",
        )],
    )
    .unwrap();
    let t = g
        .parser()
        .parse("file", "self super selfish X X0_ ππ Aa 42", 0)
        .unwrap();
    let roles: Vec<_> = s.matches(t.root()).map(|m| m.role).collect();
    assert_eq!(
        roles,
        [
            "builtin", "builtin", "variable", "constant", "constant", "greek", "variable",
            "variable"
        ]
    );
    for invalid in ["name if name @x", "name if [a]* [b] @x", "name if [ @x"] {
        assert!(
            Selectors::highlights(&g, &[("", invalid)]).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn paths_follow_local_and_parent_calls_through_spliced_helpers() {
    let g = Grammar::compose(
        crate::parse_grammar_source(
            "
        grammar base
        rule base-call = local-name
        rule local-name local = `a`
        rule atom = `+`
        end
    ",
        ),
        [crate::parse_grammar_source(
            "
        grammar child extends base
        rule atom := `-`
        rule helper inline = super.atom
        rule file = helper base-call
        end
    ",
        )],
    )
    .unwrap();
    let s = Selectors::highlights(
        &g,
        &[("child", "file > base.atom @old\nfile >> local-name @local")],
    )
    .unwrap();
    let t = g.parser().parse("file", "+a", 0).unwrap();
    assert!(s.matches(t.root()).map(|m| m.role).eq(["old", "local"]));
    assert!(Selectors::highlights(&g, &[("child", "file > atom @wrong")]).is_err());
    assert!(Selectors::highlights(&g, &[("child", "base-call > atom @wrong")]).is_err());
}

#[test]
fn paths_preserve_empty_children_and_do_not_leak_into_siblings() {
    let g = Grammar::compile(
        "
        rule file = pair maybe
        rule pair = value:maybe
        rule maybe = [a]?
    ",
    )
    .unwrap();
    let s = Selectors::highlights(
        &g,
        &[(
            "",
            "file @file\nfile > pair:value @hole\npair > maybe @inner",
        )],
    )
    .unwrap();
    let t = g.parser().parse("file", "", 15).unwrap();
    let mut matches = s.matches(t.root());
    assert_eq!(
        matches.next().unwrap().capture("hole").unwrap().span(),
        Span::new(15, 15)
    );
    assert_eq!(matches.next().unwrap().role, "inner");
    assert!(matches.next().is_none());
}

#[test]
fn paths_match_implicit_comment_trivia() {
    let g = Grammar::compile(
        r"
        rule method = name name
        rule pair raw = [a] [b]
        rule key lexical = [c] [d]
        rule wrapped raw = [a] name
        rule outer = child:method
        rule name lexical token = [a-z]+
        rule trivia raw = [\s]+ #space | comment #comment
        rule comment raw = `//` [^\n]*
    ",
    )
    .unwrap();
    let t = g.parser().parse("method", "a //doc\n b", 12).unwrap();
    for path in [
        "method >> trivia#comment @comment.doc",
        "method > trivia#comment @comment.doc",
    ] {
        let s = Selectors::highlights(&g, &[("", path)]).unwrap();
        let mut out = Vec::new();
        highlight::visit_tree(t.root(), &s, |e, r| out.push((e.text, r)));
        assert_eq!(out, [("//doc", "comment.doc")]);
        assert!(s.matches(t.root()).map(|m| m.role).eq(["comment.doc"]));
    }
    for invalid in [
        "name >> trivia#comment @x",
        "pair > trivia @x",
        "key >> trivia @x",
        "outer:child > trivia @x",
    ] {
        assert!(
            Selectors::highlights(&g, &[("", invalid)]).is_err(),
            "{invalid}"
        );
    }
    for (root, path) in [
        ("wrapped", "wrapped > trivia#comment @x"),
        ("outer", "outer:child >> trivia#comment @x"),
    ] {
        let tree = g.parser().parse(root, "a //doc\n b", 0).unwrap();
        let s = Selectors::highlights(&g, &[("", path)]).unwrap();
        assert!(s.matches(tree.root()).map(|m| m.role).eq(["x"]));
    }
}

#[test]
fn dialect_defaults_leave_inherited_guards_intact() {
    let g = Grammar::compose(
        crate::parse_grammar_source("grammar base\nrule name = [a-z]+\nend"),
        [crate::parse_grammar_source(
            "grammar child extends base\nrule file = name*\nend",
        )],
    )
    .unwrap();
    let tree = g.parser().parse("file", "self super other", 0).unwrap();
    let s = Selectors::highlights(
        &g,
        &[
            ("child", "name @variable\nname if `super` @keyword"),
            ("base", "name if `self` | `super` @builtin"),
        ],
    )
    .unwrap();
    assert!(
        s.matches(tree.root())
            .map(|m| m.role)
            .eq(["builtin", "keyword", "variable"])
    );
}
