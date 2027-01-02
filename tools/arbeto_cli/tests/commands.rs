//! Exercise the CLI against the same grammars as the example hosts.
use std::{
    io::Write,
    process::{Command, Stdio},
};

const JSON: &str = "../../examples/arbeto_codegen/json.arbeto";
const SMALLTALK: &str = "../../examples/arbeto_languages/smalltalk.arbeto";
const METHOD: &str = "../../examples/arbeto_languages/select.st";

fn run(args: &[&str], input: &str, success: bool) -> (String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_arbeto"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let result = child.wait_with_output().unwrap();
    let err = String::from_utf8(result.stderr).unwrap();
    assert_eq!(result.status.success(), success, "{args:?} {err}");
    (String::from_utf8(result.stdout).unwrap(), err)
}

#[test]
fn check_parse_and_generate_from_the_same_grammar() {
    let (out, _) = run(&["check", JSON], "", true);
    assert!(out.contains("rules"));
    let (tree, _) = run(&["parse", JSON, "--root", "document"], "[true]", true);
    assert!(tree.contains("0..6 value #array"));
    assert!(tree.contains("1..5 literal:true \"true\""));
    let (code, _) = run(&["codegen", "--root", "document", JSON], "", true);
    assert!(code.contains("pub struct Parser"));
}

#[test]
fn group_repeated_captures_and_highlight_the_same_input() {
    let (groups, _) = run(
        &[
            "query",
            SMALLTALK,
            "--root",
            "method",
            "--selectors",
            "tests/sends.arbeto",
            "--input",
            METHOD,
        ],
        "",
        true,
    );
    assert!(groups.starts_with(
        "0..40 @definition\n  0..7 @selector \"select:\"\n  18..30 @selector \"thenCollect:\"\n"
    ));
    let (scopes, _) = run(
        &[
            "highlight",
            SMALLTALK,
            "--root",
            "method",
            "--selectors",
            "../../examples/arbeto_languages/smalltalk/highlight.arbeto",
            "--input",
            METHOD,
        ],
        "",
        true,
    );
    assert!(scopes.contains("18..30 method.declaration \"thenCollect:\""));
}

#[test]
fn diagram_and_trace_the_composed_dialect() {
    let grammar = [
        "../../examples/arbeto_moo/numbers.arbeto",
        "../../examples/arbeto_moo/verb.arbeto",
        "../../examples/arbeto_moo/maps.arbeto",
    ];
    let mut args = vec!["railroad"];
    args.extend(grammar);
    let (page, _) = run(&args, "", true);
    assert!(page.contains("A map loop can bind"));
    args.extend(["--rule", "loop"]);
    let (image, _) = run(&args, "", true);
    assert!(image.starts_with("<svg ") && image.contains("#pair"));
    args.truncate(4);
    args.extend(["--root", "verb"]);
    let (trace, _) = run(&args, "for v, k in (m) endfor", true);
    assert!(trace.contains("1× · first 0..22"));
}

#[test]
fn rejected_samples_still_produce_a_linked_report() {
    let (page, err) = run(&["railroad", JSON, "--root", "document"], "[true,?]", false);
    assert!(page.contains("href=\"#rule-array\""));
    assert!(page.contains("parse error at 5..6"));
    assert!(err.contains("document → value → array"));
    assert!(!page.contains("× · first"));
}

#[test]
fn reject_unused_or_conflicting_flags() {
    for args in [
        vec!["railroad", JSON, "--rule", "value", "--root", "document"],
        vec!["check", JSON, "--input", "-"],
        vec!["parse", JSON, "--root", "value", "--root", "document"],
        vec!["query", JSON, "--root", "value"],
    ] {
        let (out, err) = run(&args, "", false);
        assert!(out.is_empty() && !err.is_empty());
    }
}

#[test]
fn profile_prints_work_even_for_a_rejected_sample() {
    let args = ["profile", JSON, "--root", "document"];
    for (input, success) in [("[true]", true), ("[true,]", false)] {
        let (report, error) = run(&args, input, success);
        assert!(report.starts_with("failed_bytes"));
        assert!(report.lines().any(|line| line.ends_with("  document")));
        assert!(report.lines().any(|line| line.ends_with("  value")));
        assert_eq!(error.is_empty(), success);
    }
}
