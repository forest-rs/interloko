//! Opt-in check against six pinned Pharo 15 Tonel files, without vendoring them.

use std::process::Command;

use arbeto::{Span, interpret_region_lossless};

use super::{GRAMMAR, Method};

// Keep the Tonel brackets in the parse so every byte offset stays file-relative.
const TONEL: &str = "grammar tonel extends smalltalk\nrule in-file = pattern `[` body `]`";
const REVISION: &str = "ca6890ad99ddd74af1bedb47d648ac645a0188e5";

fn fetch(package: &str, class: &str) -> String {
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
    let mut parser = grammar.parser();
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
            let input = &file[start..end];
            let syntax = parser
                .parse_syntax("in-file", input, start)
                .into_result()
                .unwrap_or_else(|error| panic!("{class} at {start}: {error:?}"));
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

            // Keep the recursive reader as an independent reference only in
            // this test. Semantic lowering above consumes indexed syntax.
            let owned = interpret_region_lossless(&grammar, "in-file", input, start)
                .unwrap()
                .root
                .to_owned_tree();
            assert_eq!(
                owned.leaves().map(|n| n.text.as_str()).collect::<String>(),
                input
            );
            let mut retained = owned.walk();
            for node in tree.walk() {
                let copy = retained.next().unwrap();
                assert_eq!(&file[node.span().start..node.span().end], node.text());
                assert_eq!(copy.span, node.span());
                assert_eq!(copy.text, node.text());
                assert_eq!(copy.name(), node.name());
                assert_eq!(copy.binding_name.as_deref(), node.element().binding_name);
                assert_eq!(
                    copy.alternative_name.as_deref(),
                    node.element().alternative_name
                );
                assert_eq!(copy.action(&grammar), node.action(&grammar));
                let mut next = node.span().start;
                for child in node.children() {
                    assert_eq!(next, child.span().start);
                    next = child.span().end;
                }
                if node.children().next().is_some() {
                    assert_eq!(next, node.span().end);
                }
                nodes += 1;
            }
            assert!(retained.next().is_none());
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
                    assert!(
                        owned
                            .path_to_offset(part.start)
                            .iter()
                            .any(|n| n.span == *part)
                    );
                    parts += 1;
                }
                messages += 1;
            });
            assert!(actions.next().is_none());
            count += 1;
        }
        assert_eq!(count, expected, "{class}");
        println!("{class}: {count} methods");
    }
    println!("{nodes} nodes, {messages} declarations and sends, {parts} selector parts");
    assert_eq!((messages, parts), (806 + 4308, 6275));
}
