use super::Trace;
use super::alloc;
use crate::json;
use arbeto::{ParseLimits, ReduceError};

mod direct {
    include!(concat!(env!("OUT_DIR"), "/direct_nest.rs"));
}
mod predicate {
    include!(concat!(env!("OUT_DIR"), "/test_nest.rs"));
}
mod retry {
    include!(concat!(env!("OUT_DIR"), "/retry_nest.rs"));
}
mod cut {
    include!(concat!(env!("OUT_DIR"), "/cut_nest.rs"));
}

fn limit(n: usize) -> ParseLimits {
    ParseLimits::default().with_nesting(n)
}

#[test]
fn depth_counts_open_containers_and_restores_the_prefix_on_cancellation() {
    let mut parser = json::Parser::default();
    let mut output = Trace::default();
    parser.reduce("true", 0, &mut output).unwrap();
    let before = output.0.clone();
    let input = r#" [1,{"[":[2]}]false"#;
    let mut rest = input;
    let offset = 37 + input.find("[2]").unwrap();
    assert_eq!(
        parser.reduce_prefix_with_limits(&mut rest, 37, &mut output, limit(2)),
        Err(ReduceError::NestingLimit { offset }),
    );
    assert_eq!(rest, input);
    assert_eq!(output.0, before);
    parser
        .reduce_prefix_with_limits(&mut rest, 37, &mut output, limit(3))
        .unwrap();
    assert_eq!(rest, "false");
    parser
        .reduce_with_limits(rest, 37, &mut (), limit(0))
        .unwrap();
    let flat = alloc::format!("[{}[]]", "[],".repeat(10_000));
    parser
        .reduce_with_limits(&flat, 0, &mut (), limit(2))
        .unwrap();
    let deep = "[".repeat(10_000);
    assert_eq!(
        parser.parse_with_limits(&deep, 20, limit(8)).unwrap_err(),
        ReduceError::NestingLimit { offset: 28 }
    );
}

#[test]
fn direct_scopes_rewind_even_without_output_and_locate_utf8_openers() {
    let mut parser = direct::Parser::default();
    parser
        .reduce_with_limits("«y» «x»", 0, &mut (), limit(1))
        .unwrap();
    assert_eq!(
        parser.reduce_with_limits("  «x»", 10, &mut (), limit(0)),
        Err(ReduceError::NestingLimit { offset: 12 })
    );
    assert!(matches!(
        parser.reduce_with_limits("  x", 10, &mut (), limit(0)),
        Err(ReduceError::NoMatch { .. })
    ));
    assert_eq!(
        parser.reduce_with_limits("«x»", 10, &mut (), limit(0).with_work(0)),
        Err(ReduceError::WorkLimit { offset: 10 })
    );
    assert_eq!(
        predicate::reduce_with_limits("((x))", 37, &mut (), limit(1)),
        Err(ReduceError::NestingLimit { offset: 38 })
    );
}

#[test]
fn cuts_skip_group_scopes_and_still_commit_the_enclosing_choice() {
    for source in ["(x)", "([x])"] {
        assert!(matches!(
            cut::parse_with_limits(source, 0, limit(2)),
            Err(ReduceError::NoMatch { .. })
        ));
        let full = alloc::format!("{source}!");
        let tree = cut::parse_with_limits(&full, 0, limit(2)).unwrap();
        assert_eq!(tree.root(), cut::parse(&full, 0).unwrap().root());
    }
}

#[test]
fn replay_cannot_hide_a_deeper_attempt_at_the_same_byte() {
    // The first arm parses the child at depth zero, then fails on '!'.
    // The second retries that same child inside a counted group.
    let mut parser = retry::Parser::default();
    let input = "((x))";
    assert!(parser.parse(input, 37).unwrap().metrics.memo_hits > 0);
    let mut rest = input;
    assert_eq!(
        parser.reduce_prefix_with_limits(&mut rest, 37, &mut (), limit(1)),
        Err(ReduceError::NestingLimit { offset: 38 })
    );
    assert_eq!(rest, input);
    assert_eq!(
        parser.parse_with_limits(input, 37, limit(1)).unwrap_err(),
        ReduceError::NestingLimit { offset: 38 }
    );
    // A failed child must also be tried again at the deeper level.
    assert_eq!(
        parser.parse_with_limits("((x]", 37, limit(1)).unwrap_err(),
        ReduceError::NestingLimit { offset: 38 }
    );
    let tree = parser.parse_with_limits(input, 37, limit(2)).unwrap();
    assert_eq!(tree.metrics.memo_entries, 0);
    assert_eq!(tree.root(), parser.parse(input, 37).unwrap().root());
}
