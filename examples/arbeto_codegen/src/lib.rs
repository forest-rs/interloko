//! Parse, reduce and edit fixed input formats with generated parsers.
#![no_std]
#![deny(clippy::allow_attributes_without_reason)]

pub mod stl;

/// Reduce an expression without retaining syntax. The grammar extends
/// arithmetic with subtraction. A capture can refer to the last value
/// of its operand even when the other operand has already been reduced.
///
/// ```rust
/// use arbeto_codegen_example::arithmetic::{self, Binding, Capture, Label, Reducer, Reduction, Root, Rule};
///
/// #[derive(Default)]
/// struct Eval(Vec<i64>);
///
/// impl<'s> Reducer<'s> for Eval {
///     type Error = std::num::ParseIntError;
///     fn mark(&self) -> usize { self.0.len() }
///     fn rollback(&mut self, mark: usize) { self.0.truncate(mark) }
///
///     fn capture(&mut self, field: Capture<'s>) -> Result<(), Self::Error> {
///         if field.binding == Binding::Lhs {
///             // A growing left operand is reported last.
///             self.0.push(*self.0[field.marks].last().unwrap());
///         }
///         Ok(())
///     }
///
///     fn finish(&mut self, item: Reduction<'s>, _: usize) -> Result<(), Self::Error> {
///         match (item.rule, item.label) {
///             (Rule::Number, _) => self.0.push(item.text.parse()?),
///             (Rule::Sum, Some(Label::Subtract)) => {
///                 let lhs = self.0[self.0.len() - 1];
///                 let rhs = self.0[self.0.len() - 2];
///                 self.0.push(lhs - rhs);
///             }
///             _ => {}
///         }
///         Ok(())
///     }
/// }
///
/// let mut out = Eval::default();
/// arithmetic::reduce(Root::Expr, "10 - 2 - 3", 0, &mut out)?;
/// assert_eq!(out.0.last(), Some(&5));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub mod arithmetic {
    include!(concat!(env!("OUT_DIR"), "/typed.rs"));
}

/// A generated Turtle statement parser and an editor document.
///
/// ```rust
/// use arbeto::Span;
/// use arbeto_codegen_example::turtle::Language;
///
/// let language = Language::new()?;
/// let mut doc = language.document();
/// doc.update(0, "<s><p>1.\n<t><q>?.", &[Span::new(0, 8), Span::new(9, 17)])?;
/// assert!(doc.region(1).unwrap().has_errors());
/// let change = doc.replace_region(doc.revision(), 1, "<t><q>2.")?;
/// assert_eq!(change.reused_bytes, 8);
/// assert!(!doc.region(1).unwrap().has_errors());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub mod turtle {
    include!(concat!(env!("OUT_DIR"), "/turtle.rs"));
}

/// A small list grammar with empty and nonempty alternatives.
pub mod list {
    include!(concat!(env!("OUT_DIR"), "/list.rs"));
}

/// Checked views of every list alternative and the optional dotted tail.
///
/// ```rust
/// use arbeto_codegen_example::{list, lists::List};
/// let parsed = list::parse("(a . b)", 0)?;
/// let length = match List::cast(parsed.matched().unwrap()).unwrap() {
///     List::Empty(_) => 0,
///     List::Cons(items) => {
///         let tail = items.tail_view().unwrap();
///         assert_eq!(tail.syntax().span(), arbeto::Span::new(3, 6));
///         assert_eq!(tail.cdr().text(), "b");
///         1 + items.rest().count()
///     }
/// };
/// assert_eq!(length, 1);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub mod lists {
    include!(concat!(env!("OUT_DIR"), "/lists.rs"));
}

/// Direct captures from the nonempty branch of a list.
///
/// Extract borrowed text while reusing the parser's tree storage.
///
/// ```rust
/// use arbeto_codegen_example::{cons::Bindings, list};
/// let mut parser = list::Parser::default();
/// let first = parser.parse_scoped("(a b c)", 0, |parsed| {
///     Bindings::cast(parsed.matched().unwrap()).unwrap().first().text()
/// })?;
/// assert_eq!(first, "a");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// Keep the parse when you need to revisit nodes later.
///
/// ```rust
/// use arbeto_codegen_example::{cons::Bindings, list};
/// let tree = list::parse("(a (b c) d . e)", 12)?;
/// let list = Bindings::cast(tree.matched().unwrap()).unwrap();
/// assert_eq!(list.first().text(), "a");
/// assert_eq!(list.rest().map(|n| n.text()).collect::<Vec<_>>(), ["(b c)", "d"]);
/// assert_eq!(list.tail().unwrap().text(), ". e");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub mod cons {
    pub use super::lists::ListCons as Bindings;
}

/// Recursive JSON syntax. The reducer receives annotated values with
/// original source spans. Decoding escapes and numbers is up to the caller.
///
/// ```
/// use arbeto::{CollectInto, Span};
/// use arbeto_codegen_example::json;
///
/// let mut parser = json::Parser::default();
/// let mut numbers = Vec::new();
/// for (record, offset) in [(r#"{"x":12}"#, 0), (r#"{"x":-7}"#, 9)] {
///     let mut out = CollectInto::new(&mut numbers, |item| {
///         (item.rule == "number").then_some((item.text, item.span))
///     });
///     parser.reduce(record, offset, &mut out).unwrap();
/// }
/// assert_eq!(numbers, [("12", Span::new(5, 7)), ("-7", Span::new(14, 16))]);
/// ```
///
/// Objects and arrays share one nesting limit. On failure, the next
/// record and all previously committed output remain available.
///
/// ```rust
/// use arbeto::{ParseLimits, ReduceError};
/// use arbeto_codegen_example::json;
///
/// let limits = ParseLimits::default().with_nesting(1);
/// let mut rest = "[[1]] [2]";
/// let result = json::reduce_prefix_with_limits(&mut rest, 20, &mut (), limits);
/// assert_eq!(result, Err(ReduceError::NestingLimit { offset: 21 }));
/// assert_eq!(rest, "[[1]] [2]");
/// json::reduce_prefix_with_limits(&mut rest, 20, &mut (), limits.with_nesting(2))?;
/// assert_eq!(rest, "[2]");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub mod json {
    include!(concat!(env!("OUT_DIR"), "/json.rs"));
}

/// One ASCII STL facet. The reducer must validate the numeric lexemes.
pub mod facet {
    include!(concat!(env!("OUT_DIR"), "/facet.rs"));
}

/// Decode the normal and three vertices of one facet in source order.
///
/// The grammar locates each number. This reducer validates its value and
/// writes to a fixed-size buffer. Only the prefix ending at the current
/// mark is live, so rollback just restores the length.
///
/// ```
/// let source = "facet normal 0 0 1
///     outer loop
///         vertex 0 0 0
///         vertex 1 0 0
///         vertex 0 1 0
///     endloop
/// endfacet";
/// let values = arbeto_codegen_example::coordinates(source, 0).unwrap();
/// assert_eq!(&values[..3], &[0.0, 0.0, 1.0]);
/// ```
pub fn coordinates(
    text: &str,
    offset: usize,
) -> Result<[f32; 12], arbeto::ReduceError<stl::CoordinateError>> {
    let mut out = Coordinates::default();
    facet::reduce(text, offset, &mut out)?;
    Ok(out.values)
}

#[derive(Default)]
struct Coordinates {
    values: [f32; 12],
    len: usize,
}

impl arbeto::Reducer<'_, '_> for Coordinates {
    type Error = stl::CoordinateError;

    fn mark(&self) -> usize {
        self.len
    }

    fn rollback(&mut self, mark: usize) {
        self.len = mark;
    }

    // Let generated callers discard callbacks for non-numeric rules.
    #[inline]
    fn finish(&mut self, item: arbeto::Reduction<'_, '_>, _: usize) -> Result<(), Self::Error> {
        if item.rule == "number" {
            let issue = |reason| stl::CoordinateError {
                index: self.len,
                reason,
            };
            let value = item
                .text
                .parse::<f32>()
                .map_err(|_| issue("invalid coordinate"))?;
            if !value.is_finite() {
                return Err(issue("non-finite coordinate"));
            }
            self.values[self.len] = value;
            self.len += 1;
        }
        Ok(())
    }
}

/// A sequence of punctuated messages, including a dialect extension.
pub mod messages {
    include!(concat!(env!("OUT_DIR"), "/messages.rs"));
}

#[cfg(test)]
#[path = "../messages.rs"]
mod dialect;

#[cfg(test)]
#[path = "../languages.rs"]
mod languages;

#[cfg(test)]
mod tests {
    extern crate alloc;

    use super::{dialect, facet, messages};
    use alloc::vec::Vec;
    use arbeto::{Grammar, ReduceError, Reducer, Reduction, Span};

    #[derive(Default, Debug, PartialEq)]
    struct Trace<'s>(Vec<(Reduction<'static, 's>, usize)>);

    impl<'s> Reducer<'static, 's> for Trace<'s> {
        type Error = &'static str;

        fn mark(&self) -> usize {
            self.0.len()
        }

        fn rollback(&mut self, mark: usize) {
            self.0.truncate(mark);
        }

        fn finish(&mut self, item: Reduction<'static, 's>, from: usize) -> Result<(), Self::Error> {
            self.0.push((item, from));
            if item.text == "stop" {
                return Err("cancel");
            }
            Ok(())
        }
    }

    fn compare<'s>(
        grammar: &Grammar<'static>,
        root: &'static str,
        text: &'s str,
        generated: impl Fn(&'s str, usize, &mut Trace<'s>) -> Result<usize, ReduceError<&'static str>>,
    ) {
        let mut parser = grammar.parser();
        for offset in [0, 20, usize::MAX - text.len()] {
            let mut expected = Trace::default();
            let mut actual = Trace::default();
            let result = parser.reduce(root, text, offset, &mut expected);
            let direct = generated(text, offset, &mut actual);
            match (result, direct) {
                (Ok(_), Ok(_))
                | (Err(ReduceError::NoMatch { .. }), Err(ReduceError::NoMatch { .. })) => {}
                (a, b) => panic!("unexpected results for {text:?} at {offset}: {a:?}, {b:?}"),
            }
            assert_eq!(expected, actual, "{text:?} at {offset}");
        }
    }

    mod document;
    mod language_tests;
    mod nesting;
    mod recursive_tests;
    mod typed;

    mod probe {
        include!(concat!(env!("OUT_DIR"), "/probe.rs"));
    }

    #[test]
    fn prefixes_commit_only_nonempty_records_and_rewind_lookahead() {
        let mut trace = Trace::default();
        let mut rest = " a; b; end;";
        probe::reduce_prefix(&mut rest, 20, &mut trace).unwrap();
        assert_eq!(rest, " b; end;");
        assert_eq!(trace.0.len(), 2);
        assert_eq!(trace.0[0].0.span, Span::new(21, 22));
        let saved = trace.0.clone();
        let mut copy = rest;
        let work = probe::reduce_prefix(&mut copy, 23, &mut ()).unwrap();
        for limit in 0..work {
            assert!(matches!(
                probe::reduce_prefix_with_limit(&mut rest, 23, &mut trace, limit),
                Err(ReduceError::WorkLimit { .. })
            ));
            assert_eq!(rest, " b; end;");
            assert_eq!(trace.0, saved);
        }
        probe::reduce_prefix_with_limit(&mut rest, 23, &mut trace, work).unwrap();
        assert_eq!(rest, " end;");
        assert_eq!(trace.0[2].0.span, Span::new(24, 25));
        let saved = trace.0.clone();
        for input in [rest, "", "  ", "broken", "stop;"] {
            let mut cursor = input;
            let error = probe::reduce_prefix(&mut cursor, 26, &mut trace).unwrap_err();
            if input == "stop;" {
                assert!(matches!(error, ReduceError::Output { .. }));
            } else {
                assert!(matches!(error, ReduceError::NoMatch { .. }));
            }
            assert_eq!(trace.0, saved);
            assert_eq!(cursor, input);
        }
    }

    #[test]
    fn coordinates_and_truncated_facets() {
        let grammar = Grammar::compile(include_str!("../facet.arbeto")).unwrap();
        let input = "facet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 1 0 0\nvertex 0 1 0\nendloop\nendfacet\n";
        for (value, error) in [
            ("1.2.3", "invalid coordinate"),
            ("1e999", "non-finite coordinate"),
        ] {
            let edited = input.replacen('1', value, 1);
            let start = input.find('1').unwrap() + 20;
            assert_eq!(
                super::coordinates(&edited, 20),
                Err(ReduceError::Output {
                    span: Span::new(start, start + value.len()),
                    error: super::stl::CoordinateError {
                        index: 2,
                        reason: error
                    }
                })
            );
        }
        for i in 0..=input.len() {
            compare(&grammar, "facet", &input[..i], facet::reduce);
            if i < input.len() {
                let mut edited = alloc::string::String::from(input);
                edited.replace_range(i..i + 1, "?");
                compare(&grammar, "facet", &edited, facet::reduce);
            }
        }
        for number in ["-1.2e3", "// y\r\n1", "\u{a0}1"] {
            compare(
                &grammar,
                "facet",
                &input.replacen('1', number, 1),
                facet::reduce,
            );
        }
    }

    #[test]
    fn speculative_rows_keep_only_winning_origins_and_children() {
        let grammar = dialect::grammar();
        for text in [
            "",
            "!",
            "a",
            "a!",
            "αβ?",
            "aβγδ!",
            "a β!",
            "OK! Ok? OK, hi.",
            "a, b.! cat; δ!",
            "b! x,",
            "a! // ok\r\n  b.  ",
            "a ! ?",
        ] {
            compare(&grammar, "file", text, messages::reduce);
        }
        let mut out = Trace::default();
        messages::reduce("α, b. hi!", 20, &mut out).unwrap();
        assert_eq!(out.0.len(), 6);
        assert_eq!(out.0[2].0.alternative_name, Some("period"));
        assert_eq!(out.0[4].0.alternative_name, Some("bang"));
        assert_ne!(out.0[2].0.origin.declaration, out.0[4].0.origin.declaration);
    }

    #[test]
    fn generated_syntax_keeps_outer_trivia_and_dialect_origins() {
        let grammar = dialect::grammar();
        for text in ["// header\n αβ, hi. OK! // note\n", "a; ok?", "αβ!"] {
            let tree = messages::parse(text, 20).unwrap();
            let expected = grammar.parser().parse("file", text, 20).unwrap();
            assert_eq!(tree.root(), expected.root());
        }
    }

    #[test]
    fn every_failure_restores_preexisting_output() {
        let mut out = Trace::default();
        messages::reduce("hi?", 0, &mut out).unwrap();
        let saved = out.0.clone();
        assert_eq!(
            messages::reduce("ok! stop?", 20, &mut out),
            Err(ReduceError::Output {
                span: Span::new(24, 28),
                error: "cancel"
            })
        );
        assert_eq!(out.0, saved);
        assert_eq!(
            messages::reduce("a!", usize::MAX, &mut out),
            Err(ReduceError::OffsetOverflow)
        );
        assert_eq!(out.0, saved);
        assert!(matches!(
            messages::reduce("a! b", 20, &mut out),
            Err(ReduceError::NoMatch { .. })
        ));
        assert_eq!(out.0, saved);

        let text = "αβ, γ.! // comment\n hi?";
        let work = messages::reduce(text, 20, &mut ()).unwrap();
        for limit in 0..work {
            assert!(
                matches!(
                    messages::reduce_with_limit(text, 20, &mut out, limit),
                    Err(ReduceError::WorkLimit { .. })
                ),
                "limit {limit}"
            );
            assert_eq!(out.0, saved);
        }
        assert_eq!(
            messages::reduce_with_limit(text, 20, &mut out, work),
            Ok(work)
        );
    }
}
