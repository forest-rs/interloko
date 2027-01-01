//! Editing and formatting with fresh trees, retained trees and mutable documents.

#[path = "../../examples/arbeto_languages/src/turtle/format.rs"]
mod format;
#[path = "../arbeto_moo/measure.rs"]
mod measure;

use arbeto::Selectors;
use arbeto::format::{Affinity, FormatEdits};
use arbeto::{Document, Grammar, Span, parse_grammar_source};
use measure::measure_batch;
use std::hint::black_box;

const WIDTH: usize = 22;
const LINE: &str = "<s><p>[<q>1,2,3;<z>\"π\"].\n";

fn main() {
    smalltalk_edits();
    turtle_regions();
    turtle_positions();
    line_index_edits();
    turtle_formatting();
}

fn smalltalk_edits() {
    let grammar = Grammar::compose(
        parse_grammar_source(include_str!(
            "../../examples/arbeto_languages/smalltalk.arbeto"
        )),
        [parse_grammar_source(include_str!(
            "../../examples/arbeto_languages/smalltalk-recover.arbeto"
        ))],
    )
    .unwrap();
    for count in [16, 256, 1024] {
        let side = "self value: 1. ".repeat(count / 2);
        let [before, damaged] = ["(x first)", "(x first"]
            .map(|s| format!("example {side} self log: {s}. {side} ^self"));
        println!("Smalltalk, {count} intact neighbors");
        for (label, mut doc) in [
            (
                "recover edit + undo x10",
                Document::recovering(grammar.parser(), "method"),
            ),
            (
                "indexed recovery edit + undo x10",
                Document::recovering_with_subtrees(grammar.parser(), "method", "terminated")
                    .unwrap(),
            ),
        ] {
            doc.update(0, &before, &[Span::new(0, before.len())])
                .unwrap();
            measure_batch(label, || {
                for _ in 0..10 {
                    for (text, errors) in [(&damaged, 1), (&before, 0)] {
                        let change = doc
                            .replace_region(doc.revision(), 0, black_box(text))
                            .unwrap();
                        assert_eq!(doc.region(0).unwrap().errors().len(), errors);
                        black_box(change);
                    }
                }
            });
        }
    }
}

fn turtle_regions() {
    const RECORD: &str = "<s><p>1.";
    let grammar = Grammar::compile(include_str!(
        "../../examples/arbeto_languages/turtle.arbeto"
    ))
    .unwrap();
    for count in [1, 100, 1_000, 10_000, 50_000] {
        println!("Turtle, {count} independent records");
        let mut source = String::new();
        let mut spans = Vec::with_capacity(count);
        for i in 0..count {
            source.push_str("\r\n");
            let start = source.len();
            // Distinguish the first record so removing it reuses the suffix.
            source.push_str(if i == 0 { "<s><p>0." } else { RECORD });
            spans.push(Span::new(start, source.len()));
        }
        if count >= 100 {
            turtle_open(&source, &spans);
        }
        let mut doc = Document::new(grammar.parser(), "triple-statement");
        doc.update(0, &source, &spans).unwrap();
        assert!(doc.regions().all(|r| !r.has_errors()));
        for (label, index) in [("front", 0), ("middle", count / 2), ("end", count - 1)] {
            let number = spans[index].end - 2;
            let edit = Span::new(number, number + 1);
            let original = &source[spans[index].start..spans[index].end];
            measure_batch(&format!("{label} grow + undo x100"), || {
                for _ in 0..100 {
                    let i = doc.region_for_edit(black_box(edit)).unwrap();
                    for text in ["<s><p>12.", original] {
                        let change = doc.replace_region(doc.revision(), i, text).unwrap();
                        assert_eq!(change.parsed_bytes, text.len());
                        let end = doc.region(count - 1).unwrap().root().span().end;
                        assert_eq!(end, source.len() + text.len() - original.len());
                        black_box(change);
                    }
                }
            });
            let at = spans[index].start;
            let inserted = "<s><p>2.\r\n";
            let record = [Span::new(0, inserted.len() - 2)];
            measure_batch(&format!("{label} splice + undo x100"), || {
                for _ in 0..100 {
                    let add = doc
                        .splice_regions(
                            doc.revision(),
                            index..index,
                            Span::new(at, at),
                            inserted,
                            &record,
                        )
                        .unwrap();
                    assert_eq!(add.parsed_bytes, RECORD.len());
                    let remove = doc
                        .splice_regions(
                            doc.revision(),
                            index..index + 1,
                            Span::new(at, at + inserted.len()),
                            "",
                            &[],
                        )
                        .unwrap();
                    assert_eq!(remove.parsed_bytes, 0);
                }
            });
            if count == 1 {
                break;
            }
        }
        measure_batch("walk spans x10", || {
            for _ in 0..10 {
                for region in doc.regions() {
                    black_box(region.root().span());
                }
            }
        });
        let first_visible = count.saturating_sub(40);
        let window = Span::new(spans[first_visible].start - 1, source.len());
        measure_batch("last viewport x1000", || {
            for _ in 0..1000 {
                let mut visible = 0;
                for region in doc.regions_in(black_box(window)) {
                    black_box(region.root().span());
                    visible += 1;
                }
                assert_eq!(visible, count - first_visible);
            }
        });
        let last = spans[count - 1];
        doc.replace_region(doc.revision(), count - 1, "?").unwrap();
        assert_eq!(doc.error_regions().len(), 1);
        measure_batch("find damaged record x1000", || {
            for _ in 0..1000 {
                let error = black_box(&doc).error_regions().next().unwrap();
                assert_eq!(black_box(error.root().span()).start, last.start);
            }
        });
        doc.replace_region(doc.revision(), count - 1, &source[last.start..last.end])
            .unwrap();
        assert_eq!(doc.error_regions().len(), 0);
        // Removing the first record changes the framing. The host presents
        // the remaining records at their original offsets, then restores it.
        measure_batch("remove first record + undo", || {
            for map in [&spans[1..], &spans[..]] {
                black_box(doc.update(doc.revision(), &source, map).unwrap());
            }
        });
        assert!(doc.regions().map(|r| r.root().span()).eq(spans));
    }
}

fn turtle_open(source: &str, spans: &[Span]) {
    let language = arbeto_codegen_example::turtle::Language::new().unwrap();
    for workers in [1, 4, 8] {
        measure_batch(&format!("generated open, workers={workers}"), || {
            let mut doc = language.document();
            if workers == 1 {
                doc.update(0, source, spans).unwrap();
            } else {
                doc.load_with(0, source, spans, workers, |batches| {
                    std::thread::scope(|scope| {
                        for batch in batches {
                            scope.spawn(|| batch.parse());
                        }
                    });
                })
                .unwrap();
            }
            assert_eq!(doc.regions().len(), spans.len());
            assert_eq!(doc.error_regions().len(), 0);
            let last = spans.len() - 1;
            assert_eq!(doc.region(last).unwrap().root().span(), spans[last]);
            black_box(doc)
        });
    }
}

fn turtle_formatting() {
    let grammar = Grammar::compose(
        parse_grammar_source(include_str!(
            "../../examples/arbeto_languages/turtle.arbeto"
        )),
        [parse_grammar_source(include_str!(
            "../../examples/arbeto_languages/sparql.arbeto"
        ))],
    )
    .unwrap();
    let mut editing = grammar.clone();
    editing
        .push_layer(parse_grammar_source(include_str!(
            "../../examples/arbeto_languages/turtle-recover.arbeto"
        )))
        .unwrap();
    let scopes = Selectors::highlights(
        &grammar,
        &[
            (
                "turtle",
                include_str!("../../examples/arbeto_languages/turtle/highlight.arbeto"),
            ),
            (
                "sparql-directives",
                include_str!("../../examples/arbeto_languages/sparql/highlight.arbeto"),
            ),
        ],
    )
    .unwrap();
    let rules = format::rules(&grammar).unwrap();
    let mut parser = grammar.parser();
    for count in [100, 1000, 10_000] {
        let source = LINE.repeat(count);
        let mid = count / 2;
        let byte = mid * LINE.len() + 3;
        let caret = Span::new(byte, byte);
        println!("{count} statements, {} bytes", source.len());
        measure_batch("fresh parse + index + format", || {
            let tree = editing.parser().parse_recovering("document", &source, 0);
            let index = format::StatementIndex::new(&tree);
            black_box(
                index
                    .edits(&mut parser, &rules, WIDTH, Some(caret))
                    .unwrap(),
            );
        });
        let tree = editing.parser().parse_recovering("document", &source, 0);
        assert!(tree.errors.is_empty());
        let metrics = tree.metrics;
        println!(
            "memo: {} hits, {} misses, {} retained entries",
            metrics.memo_hits, metrics.memo_misses, metrics.memo_entries
        );
        measure_batch("index only", || {
            black_box(format::StatementIndex::new(&tree));
        });
        let index = format::StatementIndex::new(&tree);
        let mut highlights = Vec::new();
        arbeto::highlight::visit_tree(tree.root(), &scopes, |e, _| highlights.push(e.span));
        assert!(!highlights.is_empty());
        measure_batch("UTF-16 highlight ranges", || {
            let mut range = arbeto::highlight::utf16_ranges(black_box(&source));
            for &span in &highlights {
                black_box(range(span).unwrap());
            }
        });
        let mut select = || {
            index
                .edits(&mut parser, &rules, WIDTH, Some(black_box(caret)))
                .unwrap()
        };
        let expected = select();
        assert_eq!(expected.edits().len(), 11);
        measure_batch("retained selection x1000", || {
            for _ in 0..1000 {
                black_box(select());
            }
        });
        measure_batch("map cursor x10000", || {
            for _ in 0..10000 {
                black_box(
                    expected
                        .map_cursor(black_box(byte), Affinity::After)
                        .unwrap(),
                );
            }
        });
        measure_batch("materialize file x100", || {
            for _ in 0..100 {
                black_box(expected.apply());
            }
        });

        // The fixture generator supplies independent records. Real Turtle
        // can contain newlines inside terms. Never split arbitrary input by line.
        let spans: Vec<_> = (0..count)
            .map(|i| Span::new(i * LINE.len(), (i + 1) * LINE.len() - 1))
            .collect();
        let mut doc = Document::new(grammar.parser(), "triple-statement");
        doc.update(0, &source, &spans).unwrap();
        measure_batch("highlight retained region x1000", || {
            for _ in 0..1000 {
                let i = doc.region_for_edit(black_box(caret)).unwrap();
                arbeto::highlight::visit_tree(
                    doc.region(i).unwrap().root(),
                    &scopes,
                    |e, scope| {
                        black_box((e.span, scope));
                    },
                );
            }
        });
        let original = LINE.trim_end();
        let mut cycle = || {
            let i = doc.region_for_edit(caret).unwrap();
            let region = doc.region(i).unwrap();
            let root = region.root().named_children().next().unwrap();
            let mut edits = FormatEdits::new(&source);
            edits
                .format_node(&mut parser, root, WIDTH, |n| {
                    format::document(&rules, n, false)
                })
                .unwrap();
            let mut text = original.to_owned();
            let start = root.span().start;
            for (span, content) in edits.edits().rev() {
                text.replace_range(span.start - start..span.end - start, content);
            }
            let mapped = edits.map_cursor(byte, Affinity::After).unwrap();
            let change = doc.replace_region(doc.revision(), i, &text).unwrap();
            let undo = doc.replace_region(doc.revision(), i, original).unwrap();
            (mapped, text, change.parsed_bytes, undo.parsed_bytes)
        };
        let (mapped, text, changed, undone) = cycle();
        assert_eq!(mapped, expected.map_cursor(byte, Affinity::After).unwrap());
        assert_eq!(changed, text.len());
        assert_eq!(undone, original.len());
        let mut check = source.clone();
        check.replace_range(spans[mid].start..spans[mid].end, &text);
        assert_eq!(check, expected.apply());
        measure_batch("format + apply region + undo x1000", || {
            for _ in 0..1000 {
                black_box(cycle());
            }
        });
        assert_eq!(doc.region(mid).unwrap().root().text(), original);
        assert_eq!(
            doc.region(count - 1).unwrap().root().span(),
            *spans.last().unwrap()
        );
    }
}

fn line_index_edits() {
    use arbeto::{LineIndex, Position, PositionEncoding::Utf16};

    const ROW: &str = "abcdefghij\n";
    let paste = "abc\n".repeat(100);
    let large = "abc\n".repeat(2000);
    for count in [10_000, 100_000, 1_000_000] {
        println!("Line index, {count} short lines");
        let source = ROW.repeat(count);
        measure_batch("build", || LineIndex::new(black_box(&source)));
        let mut index = LineIndex::new(&source);
        measure_batch("UTF-16 positions x4096", || {
            for i in 0..4096 {
                let at = (i * 7919 % count) * ROW.len() + 3;
                black_box(index.position(black_box(at), Utf16).unwrap());
            }
        });
        measure_batch("type at front x1000", || {
            for _ in 0..1000 {
                index.replace(black_box(Span::new(2, 3)), "x").unwrap();
            }
        });
        for (label, line, text) in [
            ("front", 0, &paste),
            ("middle", count / 2, &paste),
            ("end", count - 1, &paste),
            ("middle multi-page", count / 2, &large),
        ] {
            let at = line * ROW.len() + 1;
            measure_batch(&format!("{label} paste + undo x100"), || {
                for _ in 0..100 {
                    index.replace(Span::new(at, at), black_box(text)).unwrap();
                    index.replace(Span::new(at, at + text.len()), "").unwrap();
                }
            });
            assert_eq!(index.line_count(), count + 1);
            assert_eq!(
                index.position(source.len(), Utf16),
                Some(Position {
                    line: count,
                    column: 0
                })
            );
        }
    }
}

// The host owns record framing. An edit inside a quoted string leaves it
// intact. The malformed final record supplies a diagnostic that must move.
fn turtle_positions() {
    use arbeto::{LineIndex, PositionEncoding::Utf16};
    const RECORD: &str = "<s><p>\"🍂\".";
    let language = arbeto_codegen_example::turtle::Language::new().unwrap();
    for count in [1_000, 50_000] {
        let mut source = String::new();
        let mut spans = Vec::with_capacity(count);
        for i in 0..count {
            let start = source.len();
            source.push_str(if i == count - 1 { "<s><p>?" } else { RECORD });
            spans.push(Span::new(start, source.len()));
            source.push_str("\r\n");
        }
        println!("Turtle editor, {count} CRLF records");
        measure_batch("rebuild line index", || {
            black_box(LineIndex::new(black_box(&source)));
        });
        for backend in ["interpreted", "generated"] {
            let open = || {
                let mut doc = if backend == "generated" {
                    language.document()
                } else {
                    Document::new(language.grammar().parser(), "triple-statement")
                };
                doc.update(0, &source, &spans).unwrap();
                doc
            };
            measure_batch(&format!("{backend} open + drop"), || {
                black_box(open());
            });
            let mut doc = open();
            assert_eq!(doc.regions().filter(|r| r.has_errors()).count(), 1);
            let mut lines = LineIndex::new(&source);
            let mut first = RECORD.to_owned();
            let at = first.find('🍂').unwrap();
            let mut range = lines.range(Span::new(at, at + 4), Utf16).unwrap();
            let diagnostic = |doc: &Document<'_, '_>| {
                doc.region(count - 1).unwrap().errors().next().unwrap().span
            };
            let expected = LineIndex::new(&source)
                .range(diagnostic(&doc), Utf16)
                .unwrap();
            measure_batch(
                &format!("{backend} UTF-16 edit + diagnostic + undo x100"),
                || {
                    for _ in 0..100 {
                        for value in ["木🌲", "🍂"] {
                            let edit = lines.span(range.clone(), Utf16).unwrap();
                            let i = doc.region_for_edit(edit).unwrap();
                            first.replace_range(edit.start..edit.end, value);
                            doc.replace_region(doc.revision(), i, &first).unwrap();
                            lines.replace(edit, value).unwrap();
                            range.end.column = range.start.column + value.encode_utf16().count();
                            let moved = lines.range(diagnostic(&doc), Utf16).unwrap();
                            assert_eq!(black_box(moved), expected);
                        }
                    }
                },
            );
            assert_eq!(first, RECORD);
            assert!(!doc.region(0).unwrap().has_errors());
        }
    }
}
