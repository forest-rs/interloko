//! Compare complete postorder output, including spans around custom trivia.
use super::{Trace, compare};
use crate::languages;
use arbeto::ReduceError;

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
fn moo_block_comments_and_ordered_keyword_choices() {
    let grammar = languages::moo();
    for source in [
        include_str!("../../../arbeto_moo/sample.moo"),
        "/*π*/ if (a) /* λ */ RETURN /*x*/ #22; endif /**/",
        "returning = 1; return returning;",
    ] {
        moo::reduce(source, 0, &mut ()).unwrap();
        compare(&grammar, "verb", source, moo::reduce);
    }
    for source in ["/*", "return /* unfinished", "return /*α*/ +;", "//"] {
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
