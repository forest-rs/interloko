extern crate alloc;

use super::*;
use alloc::{format, string::ToString};

const TRIANGLE: &str = "facet normal 0 -0 1
    outer loop
        vertex 0 0 0
        vertex 1 0 0
        vertex 0 1 0
    endloop endfacet";

fn read(text: &str) -> Solid<'_> {
    Solid::read(text.as_bytes(), Limits::default()).unwrap()
}

#[test]
fn names_are_line_oriented_and_the_trailer_is_checked_on_drain() {
    for text in [
        "solid\nendsolid",
        " \tsolid part 42 \r\nendsolid\r",
        "solid part 42\nendsolid part 42",
    ] {
        assert!(read(text).facets().next().is_none());
    }
    for name in ["solidarity", "solid a\tb", "solid α", "solid\x0btab"] {
        assert!(Solid::read(name.as_bytes(), Limits::default()).is_err());
    }
    for tail in [
        "",
        "endsolid other",
        "endsolid part 42\nsolid two",
        "endsolid!",
    ] {
        let text = format!(" solid part 42\r\n{TRIANGLE}\n{tail}");
        let doc = read(&text);
        assert_eq!(doc.name(), "part 42");
        let mut iter = doc.facets();
        assert!(iter.next().unwrap().is_ok());
        let err = iter.next().unwrap().unwrap_err();
        assert_eq!(err.facet, None);
        assert!(iter.next().is_none());
    }
}

#[test]
fn exact_limits_and_finite_values() {
    let triangle = TRIANGLE
        .replace("1 0 0", "-1E+2 1e-45 3.4028235e38")
        .replace(' ', "\x0c\t");
    let text = format!("solid\n{triangle} {TRIANGLE}\nendsolid");
    let mut limits = Limits {
        bytes: text.len(),
        facets: 1,
    };
    let doc = Solid::read(text.as_bytes(), limits).unwrap();
    let mut iter = doc.facets();
    let first = iter.next().unwrap().unwrap();
    assert!(first.normal[1].is_sign_negative());
    assert_eq!(first.vertices[1], [-100., f32::from_bits(1), f32::MAX]);
    let error = iter.next().unwrap().unwrap_err();
    assert_eq!(error.facet, Some(1));
    assert!(matches!(error.problem, Problem::Limit("facet")));
    assert!(iter.next().is_none());
    limits.bytes -= 1;
    let error = Solid::read(text.as_bytes(), limits).unwrap_err();
    assert!(matches!(error.problem, Problem::Limit("byte")));
    assert!(Solid::read(b"solid \xff", Limits::default()).is_err());
}

#[test]
fn coordinate_errors_identify_the_exact_word_and_leave_earlier_facets_intact() {
    for word in ["?", "1e+", "1e999", "NaN", "inf", "π"] {
        let bad = TRIANGLE.replace("1 0 0", &format!("1 {word} 0"));
        let text = format!("solid\n{TRIANGLE}\n{bad}\n{TRIANGLE}\nendsolid");
        let mut iter = read(&text).facets();
        assert!(iter.next().unwrap().is_ok());
        let err = iter.next().unwrap().unwrap_err();
        assert_eq!(err.facet, Some(1));
        assert_eq!(&text[err.span.start..err.span.end], word);
        assert!(matches!(
            err.problem,
            Problem::Coordinate(CoordinateError { index: 7, .. })
        ));
        assert!(err.to_string().contains("axis Y of vertex 2"));
        assert!(iter.next().is_none());
    }
}

#[test]
fn syntax_replay_preserves_the_rule_path_and_absolute_location() {
    let bad = TRIANGLE.replace("vertex 1", "corner 1");
    let text = format!("solid\n{TRIANGLE}\n{bad}\nendsolid");
    let err = read(&text).facets().nth(1).unwrap().unwrap_err();
    assert_eq!(err.span.start, text.find("corner").unwrap());
    let Problem::Syntax(report) = err.problem else {
        panic!("{err}")
    };
    assert_eq!(report.context.last().unwrap().rule, "second");
    assert!(
        report
            .error
            .expected
            .contains(&arbeto::ExpectedFragment::Literal("vertex"))
    );
}

#[test]
fn every_keyword_and_number_needs_an_ascii_separator() {
    for sep in ["", "\u{a0}", "\x0b", "// comment\n", " // comment\n"] {
        let bad = TRIANGLE.replace("normal ", &format!("normal{sep}"));
        let text = format!("solid\n{bad}\nendsolid");
        assert!(read(&text).facets().next().unwrap().is_err());
    }
    for suffix in ["!", "π", "endsolid"] {
        let text = format!("solid\n{TRIANGLE}{suffix}\nendsolid");
        assert!(read(&text).facets().next().unwrap().is_err());
    }
}
