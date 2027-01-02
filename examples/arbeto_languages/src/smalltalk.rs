//! Read one Smalltalk method and report its declaration and message sends.

mod ast;
mod format;
#[cfg(test)]
mod pharo;

use arbeto::{ExpectedFragment, Grammar, Parse};
use ast::Method;

pub const SAMPLE: &str = include_str!("../select.st");
pub const DAMAGED: &str = include_str!("../recover.st");
const GRAMMAR: &str = include_str!("../smalltalk.arbeto");
const EDITING: &str = include_str!("../smalltalk-recover.arbeto");

fn method_error(
    grammar: &Grammar<'static>,
    source: &str,
    error: arbeto::ParseError<'static>,
) -> String {
    // Only pay for farthest-failure tracking after an unsuccessful parse.
    let detail = grammar.diagnose("method", source, 0, 0);
    let error = if detail.span.start > error.span.start {
        detail
    } else {
        error
    };
    let label = if error
        .expected
        .contains(&ExpectedFragment::Label("expression"))
    {
        Some("an expression")
    } else if error.expected == [ExpectedFragment::NegativeLookahead] {
        Some("end of method")
    } else {
        None
    };
    super::diagnostic(source, &error, label)
}

fn highlight_rules(grammar: &Grammar<'_>) -> Result<arbeto::Selectors<'static>, String> {
    arbeto::Selectors::highlights(
        grammar,
        &[("smalltalk", include_str!("../smalltalk/highlight.arbeto"))],
    )
    .map_err(|error| error.to_string())
}

/// Mark declarations and sends one selector part at a time.
pub fn highlight(source: &str) -> Result<String, String> {
    let grammar = super::compile(GRAMMAR, &[]);
    if let Ok(scopes) =
        arbeto::highlight::render(&grammar, "method", source, &highlight_rules(&grammar)?)
    {
        return Ok(scopes);
    }
    let grammar = super::compile(GRAMMAR, &[EDITING]);
    let rules = highlight_rules(&grammar)?;
    let tree = grammar.parser().parse_recovering("method", source, 0);
    Ok(arbeto::highlight::render_tree(tree.root(), &rules))
}

/// Format sends and cascades in a complete method, preserving token spellings.
pub fn format(source: &str, width: usize) -> Result<String, String> {
    let grammar = super::compile(GRAMMAR, &[]);
    let rules = format::rules(&grammar)?;
    let mut parser = grammar.parser();
    let parsed = parser
        .parse("method", source, 0)
        .map_err(|error| method_error(&grammar, source, error))?;
    match arbeto::format::render(&mut parser, "method", &parsed, width, |root| {
        format::document(&rules, root)
    }) {
        Err(arbeto::format::Error::LayoutLimit { .. }) => Ok(source.to_owned()),
        result => result.map_err(|e| e.to_string()),
    }
}

fn method<'s>(grammar: &Grammar<'static>, source: &'s str) -> Result<Method<'s>, String> {
    let tree = grammar
        .parser()
        .parse("method", source, 0)
        .map_err(|error| method_error(grammar, source, error))?;
    Method::lower(grammar, tree)
}

pub fn round_trip(source: &str) -> Result<String, String> {
    let method = method(&super::compile(GRAMMAR, &[]), source)?;
    Ok(method.syntax.root().leaves().map(|n| n.text()).collect())
}

pub fn parse(source: &str) -> Result<String, String> {
    let method = method(&super::compile(GRAMMAR, &[]), source)?;
    let mut out = String::new();
    let mut label = "method ";
    method.visit_messages(|msg| {
        out.push_str(label);
        label = "send ";
        for part in &msg.selector {
            out.push_str(method.text(*part));
        }
        out.push('\n');
    });
    Ok(out)
}

/// Replace selector tokens in the declaration and matching sends.
/// Receivers are dynamically dispatched, so this is a spelling-based edit.
pub fn rename(source: &str, old: &str, new: &str) -> Result<String, String> {
    let grammar = super::compile(GRAMMAR, &[]);
    if shape(&grammar, old)? != shape(&grammar, new)? {
        return Err("a rename must preserve selector kind and argument count".into());
    }
    let method = method(&grammar, source)?;
    let mut edits = Vec::new();
    method.visit_messages(|message| {
        let parts = message.selector.iter().map(|span| method.text(*span));
        if parts.eq(old.split_inclusive(':')) {
            edits.extend(
                message
                    .selector
                    .iter()
                    .copied()
                    .zip(new.split_inclusive(':')),
            );
        }
    });
    if edits.is_empty() {
        return Err(format!("no declaration or send of {old:?}"));
    }
    // A nested send can sit between two parts of the outer selector.
    edits.sort_unstable_by_key(|(span, _)| span.start);
    let mut out = String::with_capacity(source.len());
    let mut cursor = 0;
    for (span, replacement) in edits {
        out.push_str(&source[cursor..span.start]);
        out.push_str(replacement);
        cursor = span.end;
    }
    out.push_str(&source[cursor..]);
    Ok(out)
}

#[derive(PartialEq)]
enum Shape {
    Unary,
    Binary,
    Keyword(usize),
}

fn shape(grammar: &Grammar<'static>, name: &str) -> Result<Shape, String> {
    // The grammar already recognizes complete selectors in symbol literals.
    let tree = super::recognize(grammar, "symbol-name", name)
        .map_err(|_| format!("invalid Smalltalk selector {name:?}"))?;
    Ok(if name.ends_with(':') {
        Shape::Keyword(name.matches(':').count())
    } else if tree.root().find_rule("operator-text").is_some() {
        Shape::Binary
    } else {
        Shape::Unary
    })
}

#[test]
fn parses_methods_and_assembles_selectors() {
    assert_eq!(
        parse(SAMPLE).unwrap(),
        "method select:thenCollect:\nsend new:\nsend size\nsend do:\nsend value:\nsend ifTrue:\nsend add:\nsend value:\nsend asArray\n"
    );
    assert_eq!(
        parse("at: i put: value ^ items at: i put: value").unwrap(),
        "method at:put:\nsend at:put:\n"
    );
    assert_eq!(
        parse("+ other ^ self value + other value").unwrap(),
        "method +\nsend value\nsend +\nsend value\n"
    );
    assert_eq!(
        parse("printOn: s s nextPutAll: 'it''s'; space; nextPut: $!").unwrap(),
        "method printOn:\nsend nextPutAll:\nsend space\nsend nextPut:\n"
    );
    assert!(parse("values <primitive: 42> ^ { #(a 2 (b c)). #at:put:. 16rFF. #[1 2] }").is_ok());
    assert!(parse("try: x <primitive: 123 error: code> ^ self failed: code").is_ok());
    assert!(parse("fast | tmp | <primitive: 1> tmp := 0. ^ tmp").is_ok());
}

#[test]
fn chained_assignment_folds_to_the_right_and_keeps_each_target_span() {
    use ast::Kind;
    let m = method(&super::compile(GRAMMAR, &[]), "set a := b := 42").unwrap();
    let Kind::Assign { target, value } = &m.body[0].kind else {
        panic!("outer assignment")
    };
    assert_eq!(m.text(*target), "a");
    assert_eq!(m.text(value.span), "b := 42");
    let Kind::Assign { target, value } = &value.kind else {
        panic!("inner assignment")
    };
    assert_eq!(m.text(*target), "b");
    assert_eq!(m.text(value.span), "42");
}

#[test]
fn diagnostics_point_to_missing_operands_inside_optional_statements() {
    assert_eq!(
        parse("bad ^ [ :x | x + ]").unwrap_err(),
        "1:18: expected an expression"
    );
    assert_eq!(
        parse("bad\r\n  ^ self foo:").unwrap_err(),
        "2:14: expected an expression"
    );
    assert_eq!(
        parse("bad ^ 1. ^ 2").unwrap_err(),
        "1:10: expected end of method"
    );
}

#[test]
fn comments_and_selector_parts_refer_to_the_original_bytes() {
    let source = "\"π\"\r\nat: i \"middle\" put: v\r\n  ^ { '\"'. $\". v }\r\n\"end\"  ";
    let m = method(&super::compile(GRAMMAR, &[]), source).unwrap();
    assert_eq!(
        m.syntax
            .root()
            .leaves()
            .map(|n| n.text())
            .collect::<String>(),
        source
    );
    let comments = m
        .syntax
        .root()
        .leaves()
        .filter(|n| n.element().alternative_name == Some("comment"))
        .map(|n| n.text());
    assert!(comments.eq(["\"π\"", "\"middle\"", "\"end\""]));
    assert!(
        m.header
            .selector
            .iter()
            .map(|s| m.text(*s))
            .eq(["at:", "put:"])
    );
    assert_eq!(
        m.header
            .arguments
            .iter()
            .map(|e| m.text(e.span))
            .collect::<Vec<_>>(),
        ["i", "v"]
    );
}

#[test]
fn keyword_arguments_preserve_precedence_and_cascade_receivers() {
    use ast::Kind;
    let m = method(
        &super::compile(GRAMMAR, &[]),
        "build ^ List new add: a size + b put: c; yourself",
    )
    .unwrap();
    let Kind::Return(result) = &m.body[0].kind else {
        panic!("expected return")
    };
    let Kind::Cascade { receiver, arms } = &result.kind else {
        panic!("expected cascade")
    };
    assert_eq!(m.text(receiver.span), "List new");
    assert_eq!(m.text(arms[1][0].span), "yourself");
    let message = &arms[0][0];
    assert_eq!(m.text(message.span), "add: a size + b put: c");
    assert_eq!(m.text(message.arguments[1].span), "c");
    let Kind::Send { receiver, message } = &message.arguments[0].kind else {
        panic!("expected binary send")
    };
    assert_eq!(m.text(receiver.span), "a size");
    assert_eq!(m.text(message.selector[0]), "+");
    assert_eq!(m.text(message.arguments[0].span), "b");
}

#[test]
fn rename_edits_only_complete_selectors_including_interleaved_sends() {
    let source = "at: i\r\n  \"ĝ\" put: x\r\n\t^ self at: (self at: i put: x) put: #at:put:.\r\n";
    let expected =
        "store: i\r\n  \"ĝ\" as: x\r\n\t^ self store: (self store: i as: x) as: #at:put:.\r\n";
    let edited = rename(source, "at:put:", "store:as:").unwrap();
    assert_eq!(edited, expected);
    assert_eq!(rename(&edited, "store:as:", "at:put:").unwrap(), source);

    let source = "size \"size\" | size | size := 'size'. ^ self size; size: size; size";
    assert_eq!(
        rename(source, "size", "count").unwrap(),
        "count \"size\" | size | size := 'size'. ^ self count; size: size; count"
    );
    assert_eq!(
        rename("+ x ^ self + x", "+", "++").unwrap(),
        "++ x ^ self ++ x"
    );
}

#[test]
fn rename_requires_a_valid_matching_selector_with_the_same_shape() {
    for new in ["", "1abc", "size:", "two words", "size ", "+"] {
        assert!(rename("size", "size", new).is_err(), "{new:?}");
    }
    assert!(rename("at: i", "at:", "at:put:").is_err());
    assert!(rename("other ^ #size", "size", "count").is_err());
    assert!(rename("bad ^ [", "bad", "good").is_err());
}

pub fn recover(source: &str) -> Parse<'static, '_> {
    let g = super::compile(GRAMMAR, &[EDITING]);
    g.parser().parse_recovering("method", source, 0)
}

#[test]
fn highlight_and_format_intact_statements_during_an_edit() {
    use arbeto::{Document, Span, format::FormatEdits};

    let grammar = super::compile(GRAMMAR, &[EDITING]);
    let colors = highlight_rules(&grammar).unwrap();
    let rules = format::rules(&grammar).unwrap();
    let mut doc =
        Document::recovering_with_subtrees(grammar.parser(), "method", "terminated").unwrap();
    let mut parser = grammar.parser();
    let mut reused = 0;
    for inner in [
        "(x first)",
        "(x first",
        "(x ",
        "(x last",
        "(x last)",
        "(x first)",
    ] {
        let source = format!("example\r\n self log:1. \"π\" self log: {inner}. self log:2. ^self");
        let delta = doc
            .update(doc.revision(), &source, &[Span::new(0, source.len())])
            .unwrap();
        reused += delta.reused_subtrees;
        let region = doc.region(0).unwrap();
        let fresh = parser.parse_recovering("method", &source, 0);
        assert_eq!(region.root(), fresh.root());
        assert!(region.errors().eq(&fresh.errors));
        assert_eq!(region.recovery(), &fresh.recovery);
        assert_eq!(
            arbeto::highlight::render_tree(region.root(), &colors),
            arbeto::highlight::render_tree(fresh.root(), &colors)
        );
        let mut edits = FormatEdits::new(&source);
        for node in region.root().walk().filter(|n| n.is_rule("terminated")) {
            let result =
                edits.format_node(&mut parser, node, 80, |root| format::document(&rules, root));
            if node
                .walk()
                .any(|n| n.element().kind.role() == arbeto::SyntaxRole::RecoveryError)
            {
                assert_eq!(result, Err(arbeto::format::Error::BoundOrDamaged));
            } else {
                result.unwrap();
            }
        }
        let formatted = edits.apply();
        assert!(formatted.contains("self log: 1."), "{formatted}");
        assert!(formatted.contains("self log: 2."));
        assert!(formatted.contains("\r\n"));
        assert!(formatted.contains("\"π\""));
        if region.has_errors() {
            assert!(formatted.contains(&format!("self log: {inner}.")));
        }
    }
    assert!(reused > 0);
}

#[test]
fn a_period_inside_a_nested_block_does_not_end_the_outer_expression() {
    for text in [
        "example ^[self ready ifTrue: [self first. self last]]",
        "example ^{self ready ifTrue: [self first. self last]}",
    ] {
        let parsed = recover(text);
        assert!(parsed.errors.is_empty(), "{text}: {:?}", parsed.errors);
        assert_eq!(
            parsed.root().find_rule("return").unwrap().text(),
            text.strip_prefix("example ").unwrap()
        );
    }
}

#[test]
fn missing_parentheses_keep_statement_and_block_boundaries() {
    let text = "example\n self log: (x size. [ (x first ]. self flush. ^(x last";
    assert!(
        super::compile(GRAMMAR, &[])
            .parser()
            .parse("method", text, 0)
            .is_err()
    );
    let parsed = recover(text);
    let root = parsed.root();
    let expected = [text.find('.').unwrap(), text.find(']').unwrap(), text.len()];
    let holes = root
        .leaves()
        .filter(|n| {
            matches!(
                n.element().kind,
                arbeto::SyntaxKind::Missing {
                    rule: "close-paren"
                }
            )
        })
        .map(|node| node.span())
        .collect::<Vec<_>>();
    assert_eq!(holes, expected.map(|pos| arbeto::Span::new(pos, pos)));
    assert_eq!(parsed.errors.len(), holes.len());
    for (error, hole) in parsed.errors.iter().zip(holes) {
        assert_eq!(error.span, hole);
        assert!(error.expected.contains(&ExpectedFragment::Literal(")")));
    }
    assert_eq!(
        root.leaves().map(|node| node.text()).collect::<String>(),
        text
    );
    assert!(
        root.walk()
            .any(|n| n.is_rule("unary-send") && n.text() == "flush")
    );
    assert_eq!(root.find_rule("return").unwrap().text(), "^(x last");
    assert!(recover("example ^(x first)").errors.is_empty());
}

#[test]
fn damaged_expression_retains_following_send_and_return() {
    let text = "example\n x := 'a.b' + . self next. ^x";
    let recovery = recover(text);
    assert_eq!(recovery.errors.len(), 1);
    let tree = recovery.root();
    assert_eq!(tree.find_rule("unary-send").unwrap().text(), "next");
    assert_eq!(tree.find_rule("return").unwrap().text(), "^x");
    assert_eq!(tree.leaves().map(|n| n.text()).collect::<String>(), text);
}

#[test]
fn multiple_errors_stay_local_to_the_method_block_and_array() {
    let report = recover(DAMAGED);
    let tree = report.root();
    let failures = report
        .errors
        .iter()
        .map(|e| e.span.start)
        .collect::<Vec<_>>();
    assert_eq!(
        failures,
        ["1 + .", "record: .", "2 + ."].map(|s| DAMAGED.find(s).unwrap() + s.len() - 1)
    );
    let damaged = |n: arbeto::SyntaxNode<'_, '_, '_>| {
        n.walk()
            .filter(|n| n.element().kind == arbeto::SyntaxKind::RecoveryError)
            .count()
    };
    assert_eq!(damaged(tree), 3);
    assert_eq!(damaged(tree.find_rule("block").unwrap()), 1);
    assert_eq!(damaged(tree.find_rule("dynamic-array").unwrap()), 1);
    assert_eq!(
        tree.walk()
            .filter(|n| n.is_rule("unary-send"))
            .map(|n| n.text())
            .collect::<Vec<_>>(),
        ["price", "flush"]
    );
    assert_eq!(tree.find_rule("return").unwrap().text(), "^prices");
    assert_eq!(tree.leaves().map(|n| n.text()).collect::<String>(), DAMAGED);
}

#[test]
fn missing_return_operand_recovers_at_the_closing_bracket_or_eof() {
    let text = "broken [ ^ ] value. self flush. ^";
    let report = recover(text);
    assert_eq!(report.errors.len(), 2);
    let tree = report.root();
    assert!(
        tree.walk()
            .filter(|n| n.is_rule("unary-send"))
            .any(|n| n.text() == "flush")
    );
    assert_eq!(tree.leaves().map(|n| n.text()).collect::<String>(), text);
    assert!(recover(SAMPLE).errors.is_empty());
}

#[test]
fn lexical_references_follow_shadowed_block_arguments() {
    use arbeto::{Selectors, locals};
    let grammar = Grammar::compile(GRAMMAR).unwrap();
    let roles = Selectors::compile(
        &grammar,
        "locals",
        &[("smalltalk", include_str!("../smalltalk/locals.arbeto"))],
        locals::accepts,
    )
    .unwrap();
    let text = "m: x | y | y := x. [:x | y := x] value: Global. ^x";
    let tree = grammar.parser().parse("method", text, 10).unwrap();
    let refs: Vec<_> = locals::references(tree.root(), &roles)
        .map(|(n, d)| (n.text(), d.map(|n| n.span().start - 10)))
        .collect();
    let block_arg = text.find(":x").unwrap() + 1;
    assert_eq!(
        refs,
        [
            ("y", Some(7)),
            ("x", Some(3)),
            ("y", Some(7)),
            ("x", Some(block_arg)),
            ("Global", None),
            ("x", Some(3))
        ]
    );
}

#[test]
fn tags_keep_the_whole_method_name_when_the_viewport_is_in_the_body() {
    use arbeto::{Selectors, Span};
    let grammar = Grammar::compile(GRAMMAR).unwrap();
    let query = Selectors::compile(
        &grammar,
        "tags",
        &[("smalltalk", include_str!("../smalltalk/tags.arbeto"))],
        |role| matches!(role, "definition.method" | "reference.method" | "name"),
    )
    .unwrap();
    let text = "put: x at: y ^self at: y put: x";
    let tree = grammar.parser().parse("method", text, 0).unwrap();
    let tags: Vec<_> = query
        .matches_in(tree.root(), Span::new(text.len() - 1, text.len()))
        .map(|m| {
            (
                m.role,
                m.captures().map(|(_, n)| n.text()).collect::<String>(),
            )
        })
        .collect();
    assert_eq!(
        tags,
        [
            ("definition.method", String::from("put:at:")),
            ("reference.method", String::from("at:put:"))
        ]
    );
}
