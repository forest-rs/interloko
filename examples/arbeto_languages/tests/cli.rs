//! Exercise the bundled syntax tools through the public command line.

use std::io::Write;
use std::process::{Command, Stdio};

fn run(args: &[&str], source: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_arbeto_languages"))
        .args(args)
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(source.as_bytes())
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap()
}

fn highlight(language: &str, source: &str) -> String {
    run(&[language, "--highlight"], source)
}

#[test]
fn preview_edits_only_in_the_selected_intact_statement() {
    let file = "<a><b>, .\n<s><p>1,2.\n<x><y>3.\n";
    assert_eq!(
        run(
            &["turtle", "--format", "--edits", "--range", "13..13"],
            file
        ),
        "13..13 \" \"\n16..16 \" \"\n18..18 \" \"\n19..19 \" \"\n"
    );
    assert_eq!(
        run(&["turtle", "--format", "--range", "13..13"], file),
        "<a><b>, .\n<s> <p> 1, 2 .\n<x><y>3.\n"
    );
}

#[test]
fn keyword_parts_have_separate_declaration_and_send_spans() {
    let source = r#"at: i put: v "π" ^ self at: i put: v"#;
    assert_eq!(
        highlight("smalltalk", source),
        r#"0..3 method.declaration "at:"
4..5 variable "i"
6..10 method.declaration "put:"
11..12 variable "v"
13..17 comment "\"π\""
20..24 variable "self"
25..28 method.send "at:"
29..30 variable "i"
31..35 method.send "put:"
36..37 variable "v"
"#
    );
}

#[test]
fn smalltalk_literals_and_sends_keep_their_complete_spelling() {
    let text = highlight("smalltalk", "size ^ self size + 12");
    assert!(text.contains("0..4 method.declaration \"size\""));
    assert!(text.contains("12..16 method.send \"size\""));
    assert!(text.contains("17..18 method.send \"+\""));
    assert!(text.contains("19..21 number \"12\""));
}

#[test]
fn turtle_and_sparql_directives_share_term_scopes() {
    let source = "@prefix x: <x> .\nPREFIX y: <y>\nx:a x:a x:a .";
    assert_eq!(
        highlight("turtle", source),
        r#"0..7 keyword.directive "@prefix"
8..10 namespace "x:"
11..14 iri "<x>"
17..23 keyword.sparql "PREFIX"
24..26 namespace "y:"
27..30 iri "<y>"
31..34 subject "x:a"
35..38 predicate "x:a"
39..42 iri "x:a"
"#
    );
}

#[test]
fn collections_and_property_lists_keep_nested_comments_and_terms_visible() {
    let text = highlight("turtle", "(<a> # π\n <b>) <p> [ <q> \"è\"@fr ] .");
    assert!(text.contains("5..9 comment \"# π\""));
    assert!(text.contains("22..25 predicate \"<q>\""));
    assert!(text.contains("26..30 string \"\\\"è\\\"\""));
    assert!(text.contains("30..33 string.language \"@fr\""));
}

#[test]
fn retain_scopes_on_both_sides_of_a_broken_triple() {
    let output = highlight("turtle", "<π><p>1. <x><p>\"a.b\", . # here\n<y><q>2.");
    assert_eq!(
        output,
        r##"0..4 subject "<π>"
4..7 predicate "<p>"
7..8 number "1"
10..24 error "<x><p>\"a.b\", ."
25..31 comment "# here"
32..35 subject "<y>"
35..38 predicate "<q>"
38..39 number "2"
"##
    );
}

#[test]
fn multiple_damaged_statements_keep_later_sends_and_skip_zero_width_holes() {
    let output = highlight("smalltalk", include_str!("../recover.st"));
    assert_eq!(output.matches(" error ").count(), 3);
    assert!(output.contains("method.send \"price\""));
    assert!(output.contains("method.send \"flush\""));
    let missing = highlight("smalltalk", "m ^(self size");
    assert!(missing.contains("9..13 method.send \"size\""));
    assert!(!missing.contains(" error "));
}
