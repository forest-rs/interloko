//! Opt-in check against six pinned Pharo 15 Tonel files, without vendoring them.

use std::process::Command;

use arbeto::{Span, SyntaxRole};
use arbeto_example_tools::{Affinity, FormatEdits};

use super::{GRAMMAR, Method};

// Keep the Tonel brackets in the parse so every byte offset stays file-relative.
const TONEL: &str = "grammar tonel extends smalltalk\nrule in-file = pattern `[` body `]`";
const REVISION: &str = "ca6890ad99ddd74af1bedb47d648ac645a0188e5";

fn fetch(package: &str, class: &str) -> String {
    if let Some(src) = std::env::var_os("PHARO_SOURCE_DIR") {
        let path = std::path::PathBuf::from(src)
            .join(package)
            .join(format!("{class}.class.st"));
        return std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    }
    let url = format!(
        "https://raw.githubusercontent.com/pharo-project/pharo/{REVISION}/src/{package}/{class}.class.st"
    );
    let output = Command::new("curl")
        .args(["-fsS", "--max-time", "60", &url])
        .output()
        .expect("Pharo check requires curl");
    assert!(
        output.status.success(),
        "{url}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
#[ignore = "downloads pinned Pharo 15 sources with curl"]
fn pharo_methods_keep_file_coordinates() {
    let grammar = crate::compile(GRAMMAR, &[TONEL]);
    let scopes = super::highlight_rules(&grammar).unwrap();
    let layouts = super::format::rules(&grammar).unwrap();
    let mut widths = [(40, 0), (80, 0)];
    let mut parser = grammar.parser();
    let editing = crate::compile(GRAMMAR, &[TONEL, super::EDITING]);
    let recovered_scopes = super::highlight_rules(&editing).unwrap();
    let mut editor = editing.parser();
    let mut nodes = 0;
    let mut parts = 0;
    let mut messages = 0;
    for (package, class, expected) in [
        ("Collections-Sequenceable", "OrderedCollection", 75),
        ("Collections-Sequenceable", "Array", 30),
        ("Collections-Abstract", "Collection", 114),
        ("Kernel", "Object", 182),
        ("Collections-Strings", "String", 216),
        ("Collections-Sequenceable", "SequenceableCollection", 189),
    ] {
        let file = fetch(package, class);
        let mut count = 0;
        let mut batches = widths.map(|_| FormatEdits::new(&file));
        let mut selectors = Vec::new();
        let mut signatures = Vec::new();
        let spans = method_spans(&file, class);
        check_edit(&editing, &file, class, &spans);
        for Span { start, end } in spans {
            let input = &file[start..end];
            let syntax = parser
                .parse("in-file", input, start)
                .unwrap_or_else(|error| panic!("{class} at {start}: {error:?}"));
            // A recovery alternative must never displace a valid method.
            let recovered = editor.parse_recovering("in-file", input, start);
            assert!(
                recovered.errors.is_empty(),
                "{class} at {start}: {:?}",
                recovered.errors
            );
            assert_eq!(
                recovered
                    .root()
                    .leaves()
                    .map(|n| n.text())
                    .collect::<String>(),
                input
            );
            let method = Method::lower(&grammar, syntax).unwrap();
            let tree = method.syntax.root();
            assert_eq!(tree.span(), Span::new(start, end));
            assert_eq!(tree.leaves().map(|n| n.text()).collect::<String>(), input);
            let header = input.split_once(" [").unwrap().0;
            let words = header.split_whitespace();
            let first = words.clone().next().unwrap();
            let expected_name = if first.ends_with(':') {
                words.step_by(2).collect::<String>()
            } else {
                first.to_owned()
            };
            let selector: String = method
                .header
                .selector
                .iter()
                .map(|s| method.text(*s))
                .collect();
            assert_eq!(selector, expected_name, "{class} >> {header}");

            let local = parser.parse("in-file", input, 0).unwrap();
            assert_eq!(local.root_at(start).unwrap(), tree);
            for node in tree.walk() {
                nodes += 1;
                if matches!(
                    node.element().kind.role(),
                    SyntaxRole::Region | SyntaxRole::Trivia
                ) {
                    continue;
                }
                assert_eq!(&file[node.span().start..node.span().end], node.text());
                let mut next = node.span().start;
                for child in node.children() {
                    assert_eq!(next, child.span().start);
                    next = child.span().end;
                }
                if node.children().next().is_some() {
                    assert_eq!(next, node.span().end);
                }
            }
            // Nested sends can separate two parts of the outer selector.
            // Match the visitor's source order against the semantic messages.
            let mut expected_parts = Vec::new();
            let mut declaration = true;
            let mut actions = tree
                .walk()
                .filter_map(|node| node.action(&grammar).map(|a| (node, a)));
            method.visit_messages(|message| {
                let (node, action) = actions.next().unwrap();
                assert_eq!(message.span, node.span());
                assert!(
                    message.arguments.iter().map(|e| e.span).eq(node
                        .captures(action, "arguments")
                        .into_iter()
                        .flatten()
                        .map(|n| n.span()))
                );
                assert!(
                    message
                        .selector
                        .iter()
                        .copied()
                        .eq(node.captures(action, "selector").unwrap().map(|n| n.span()))
                );
                for part in &message.selector {
                    assert!(tree.path_to_offset(part.start).any(|n| n.span() == *part));
                    expected_parts.push((*part, declaration));
                    parts += 1;
                }
                messages += 1;
                declaration = false;
            });
            expected_parts.sort_by_key(|(span, _)| span.start);
            let mut highlighted = Vec::new();
            arbeto_example_tools::visit_highlights(
                &grammar,
                "in-file",
                input,
                start,
                &scopes,
                |e, scope| {
                    assert_eq!(e.text, &file[e.span.start..e.span.end]);
                    if matches!(scope, "method.declaration" | "method.send") {
                        highlighted.push((e.span, scope == "method.declaration"));
                    }
                },
            )
            .unwrap();
            let mut retained = Vec::new();
            arbeto_example_tools::visit_tree_highlights(
                recovered.root(),
                &recovered_scopes,
                |e, scope| {
                    if matches!(scope, "method.declaration" | "method.send") {
                        retained.push((e.span, scope == "method.declaration"));
                    }
                },
            );
            assert_eq!(retained, highlighted, "{class} >> {header}");
            assert_eq!(highlighted, expected_parts, "{class} >> {header}");
            assert!(actions.next().is_none());
            selectors.extend(expected_parts.into_iter().map(|(span, _)| span));
            signatures.push(messages_in(&method));
            for ((width, changed), edits) in widths.iter_mut().zip(&mut batches) {
                let before = edits.edits().len();
                edits
                    .format(&mut parser, "in-file", &method.syntax, *width, |root| {
                        super::format::document(&layouts, root)
                    })
                    .unwrap_or_else(|e| panic!("{class} >> {header} at width {width}: {e}"));
                *changed += usize::from(edits.edits().len() > before);
            }
            count += 1;
        }
        // Apply every method's edits together. Offsets of later methods
        // include all the preceding insertions and deletions in this file.
        for edits in batches {
            let formatted = edits.apply();
            let mut mapped = selectors.iter().map(|part| {
                Span::new(
                    edits.map_cursor(part.start, Affinity::After).unwrap(),
                    edits.map_cursor(part.end, Affinity::Before).unwrap(),
                )
            });
            let spans = method_spans(&formatted, class);
            assert_eq!(spans.len(), signatures.len(), "{class}");
            for (span, signature) in spans.into_iter().zip(&signatures) {
                let text = &formatted[span.start..span.end];
                let tree = parser.parse("in-file", text, span.start).unwrap();
                let method = Method::lower(&grammar, tree).unwrap();
                assert_eq!(
                    &messages_in(&method),
                    signature,
                    "{class} at {}",
                    span.start
                );
                let mut parts = Vec::new();
                method.visit_messages(|msg| parts.extend_from_slice(&msg.selector));
                parts.sort_by_key(|s| s.start);
                for part in parts {
                    assert_eq!(mapped.next(), Some(part), "{class}");
                }
            }
            assert!(mapped.next().is_none());
        }
        assert_eq!(count, expected, "{class}");
        println!("{class}: {count} methods");
    }
    println!("{nodes} nodes, {messages} declarations and sends, {parts} selector parts");
    assert_eq!((messages, parts), (806 + 4308, 6275));
    for (width, changed) in widths {
        assert!(changed > 0);
        println!("width {width}: {changed} methods changed");
    }
}

fn messages_in<'s>(method: &Method<'s>) -> Vec<(Vec<&'s str>, usize)> {
    let mut result = Vec::new();
    method.visit_messages(|message| {
        let parts = message
            .selector
            .iter()
            .map(|&span| method.text(span))
            .collect();
        result.push((parts, message.arguments.len()));
    });
    result
}

fn method_spans(file: &str, class: &str) -> Vec<Span> {
    let mut spans = Vec::new();
    // These fixtures put the receiver at column one and the closing
    // bracket on a line of its own. This is not a general Tonel reader.
    for (line_start, _) in file.match_indices(class) {
        if line_start > 0 && file.as_bytes()[line_start - 1] != b'\n' {
            continue;
        }
        let rest = &file[line_start + class.len()..];
        let Some(region) = rest
            .strip_prefix(" >> ")
            .or_else(|| rest.strip_prefix(" class >> "))
        else {
            continue;
        };
        let start = file.len() - region.len();
        let end = start + region.find("\n]\n").expect("method terminator") + 2;
        spans.push(Span::new(start, end));
    }
    spans
}

// A malformed method remains inside its Tonel frame. Its neighbors can
// move without invalidating the syntax or losing their selector spans.
fn check_edit(grammar: &arbeto::Grammar<'static>, file: &str, class: &str, spans: &[Span]) {
    let mut doc = arbeto::Document::recovering(grammar.parser(), "in-file");
    doc.update(0, file, spans).unwrap();
    let middle = spans.len() / 2;
    let mut edited = file.to_owned();
    edited.insert_str(spans[middle].start, ") λ ");
    let mut parser = grammar.parser();
    for (source, damaged) in [(edited.as_str(), true), (file, false)] {
        let current = method_spans(source, class);
        let change = doc.update(doc.revision(), source, &current).unwrap();
        assert_eq!(change.parsed, middle..middle + 1);
        assert_eq!(doc.regions()[middle].errors.is_empty(), !damaged);
        for (region, span) in doc.regions().iter().zip(current) {
            let text = &source[span.start..span.end];
            let fresh = parser.parse_recovering("in-file", text, span.start);
            assert_eq!(region.root(), fresh.root());
            assert_eq!(region.errors, fresh.errors);
            assert_eq!(region.recovery, fresh.recovery);
        }
    }
}

#[test]
fn changing_a_method_relocates_the_next_method() {
    let grammar = crate::compile(GRAMMAR, &[TONEL, super::EDITING]);
    let file = "Leaf >> first [ ^ 1\n]\nLeaf >> second [ ^ 2\n]\nLeaf >> third [ ^ 3\n]\n";
    check_edit(&grammar, file, "Leaf", &method_spans(file, "Leaf"));
}
