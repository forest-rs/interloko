use super::{PositionEncoding::*, *};
use alloc::string::String;

fn compare(text: &str, index: &LineIndex) {
    let reference = LineIndex::new(text);
    assert_eq!(index.line_count(), reference.line_count());
    for line in 0..=reference.line_count() {
        let span = reference.line_span(line);
        assert_eq!(index.line_span(line), span);
        for encoding in [Utf8, Utf16, Utf32] {
            for column in 0..=span.map_or(0, |s| s.end - s.start) + 1 {
                let pos = Position { line, column };
                assert_eq!(
                    index.offset(pos, encoding),
                    reference.offset(pos, encoding),
                    "{encoding:?} {pos:?}"
                );
            }
        }
    }
    for byte in 0..=text.len() + 1 {
        for encoding in [Utf8, Utf16, Utf32] {
            assert_eq!(
                index.position(byte, encoding),
                reference.position(byte, encoding),
                "{encoding:?} byte {byte}"
            );
        }
    }
}

#[test]
fn every_splice_matches_a_fresh_snapshot() {
    for original in ["", "\r\n", "a\r🌲\n木é\r\nz"] {
        let mut index = LineIndex::new(original);
        for start in 0..=original.len() {
            for end in start..=original.len() {
                let removed = Span::new(start, end);
                let Some(old) = original.get(start..end) else {
                    assert_eq!(index.replace(removed, "new"), None);
                    compare(original, &index);
                    continue;
                };
                for insert in ["", "\r", "\n", "\r\n", "🌳a\nβ", "\n\r"] {
                    let mut text = String::from(original);
                    index.replace(removed, insert).unwrap();
                    text.replace_range(start..end, insert);
                    compare(&text, &index);
                    index
                        .replace(Span::new(start, start + insert.len()), old)
                        .unwrap();
                    compare(original, &index);
                }
            }
        }
    }
}

#[test]
fn edits_cross_pages_and_rejoin_terminators() {
    // Equal-width scalars coalesce. Alternate widths so the CR is the
    // last run of the first page and the LF lives in its neighbor.
    let mut text: String = "πa".chars().cycle().take(PAGE * TARGET - 1).collect();
    text.push_str("\r!\n");
    text.push_str(&"🦀\r\na\n".repeat(TARGET));
    let mut index = LineIndex::new(&text);
    let seam = text.find('!').unwrap();
    assert_eq!(index.blocks.locate(|s| s.bytes > seam).0, PAGE);
    for (from, to, insert) in [
        (seam, seam + 1, ""),
        (seam, seam, "x"),
        (seam, seam + 1, "\r\n"),
        (0, seam - 1, "🍂"),
        (0, 4, ""),
    ] {
        index.replace(Span::new(from, to), insert).unwrap();
        text.replace_range(from..to, insert);
        compare(&text, &index);
    }
    let large = "📦\r\n".repeat(3 * TARGET);
    index.replace(Span::new(0, 0), &large).unwrap();
    text.insert_str(0, &large);
    compare(&text, &index);
    index.replace(Span::new(0, text.len()), "").unwrap();
    compare("", &index);
}

#[test]
fn merging_a_full_snapshot_page_keeps_only_usable_capacity() {
    let lines = PAGE * TARGET / 2;
    let left = LineIndex::new(&"x\n".repeat(lines));
    let right = LineIndex::new("y\n");
    let merged = Tree::join(left.blocks, right.blocks);
    let Body::Leaf(rows) = merged.body else {
        panic!("the extra block fits in the page");
    };
    assert_eq!(rows.len(), PAGE + 1);
    assert_eq!(merged.sum.breaks, lines + 1);
    assert!(rows.capacity() <= Block::CAPACITY);
}

#[test]
fn repeated_local_splits_grow_pages_then_undo_back_to_one_block() {
    let mut index = LineIndex::new("a🦀");
    let paste = "x\n".repeat(100);
    let at = Span::new(1, 1);
    let undo = Span::new(1, 1 + paste.len());
    for i in 1..=100 {
        index.replace(at, &paste).unwrap();
        assert_eq!(index.line_count(), 100 * i + 1);
        let end = Position {
            line: 100 * i,
            column: 2,
        };
        assert_eq!(index.offset(end, Utf16), Some(5 + paste.len() * i));
    }
    assert!(index.blocks.len() > Block::CAPACITY);
    for i in (0..100).rev() {
        index.replace(undo, "").unwrap();
        assert_eq!(index.line_count(), 100 * i + 1);
    }
    assert_eq!(index.blocks.len(), 1);
    compare("a🦀", &index);
}

#[test]
fn large_pastes_and_deletions_preserve_coordinates_across_pages() {
    // Cross multiple pages per paste. Vary the seams so cuts can fall
    // between CR and LF, inside long lines, and at either end of the tree.
    let chunk = "aβ\r\n🙂木\r".repeat(PAGE * TARGET / 2);
    let mut text = chunk.repeat(3);
    let mut index = LineIndex::new(&text);
    for step in 0..72 {
        let byte = match step % 5 {
            0 => 0,
            1 => text.len(),
            _ => text.floor_char_boundary((step * 7919) % text.len()),
        };
        let (from, to, inserted) = if step % 2 == 0 {
            (byte, byte, chunk.as_str())
        } else {
            let start = byte.min(text.len() - chunk.len());
            (
                text.floor_char_boundary(start),
                text.ceil_char_boundary(start + chunk.len()),
                "",
            )
        };
        index.replace(Span::new(from, to), inserted).unwrap();
        text.replace_range(from..to, inserted);
        let fresh = LineIndex::new(&text);
        assert_eq!(index.line_count(), fresh.line_count());
        for byte in (0..text.len())
            .step_by(997)
            .chain([from, from + inserted.len(), text.len()])
        {
            for encoding in [Utf8, Utf16, Utf32] {
                let expected = fresh.position(byte, encoding);
                assert_eq!(index.position(byte, encoding), expected);
                if let Some(pos) = expected {
                    assert_eq!(index.offset(pos, encoding), Some(byte));
                    assert_eq!(index.line_span(pos.line), fresh.line_span(pos.line));
                }
            }
        }
    }
    // An invalid far endpoint must not commit the valid prefix.
    let middle = text.rfind('β').unwrap() + 1;
    assert_eq!(index.replace(Span::new(0, middle), "x"), None);
    assert_eq!(index.blocks.sum.bytes, text.len());
    index.replace(Span::new(0, text.len()), "").unwrap();
    compare("", &index);
    index.replace(Span::new(0, 0), "🦀\n").unwrap();
    compare("🦀\n", &index);
}

#[test]
fn editing_a_long_line_keeps_exact_positions() {
    let mut text = "a".repeat(255 * TARGET + 1);
    let mut index = LineIndex::new(&text);
    let byte = 255 * TARGET;
    index.replace(Span::new(byte, byte), "🦀").unwrap();
    text.insert(byte, '🦀');
    let span = Span::new(byte, byte + 4);
    let range = index.range(span, Utf16).unwrap();
    assert_eq!(range.end.column, byte + 2);
    assert_eq!(index.span(range.clone(), Utf16), Some(span));
    assert_eq!(
        index.offset(
            Position {
                line: 0,
                column: byte + 1
            },
            Utf16
        ),
        None
    );
    assert_eq!(index.span(range.end..range.start, Utf16), None);
    assert_eq!(index.replace(Span::new(2, 1), "x"), None);
    assert_eq!(index.replace(Span::new(0, usize::MAX), "x"), None);
    assert_eq!(
        index.offset(
            Position {
                line: 0,
                column: usize::MAX
            },
            Utf16
        ),
        None
    );
    assert_eq!(index.position(usize::MAX, Utf8), None);
    assert_eq!(index.line_span(usize::MAX), None);
    assert_eq!(index.line_span(0), Some(Span::new(0, text.len())));
}

#[test]
fn repeated_replacements_preserve_all_four_prefix_sums() {
    let mut text = "aβ\r\n🙂木\r".repeat(100);
    let mut index = LineIndex::new(&text);
    let replacements = ["", "🦀", "\r", "a\n", "β⛺\r\n🌳", "\n", "e\u{301}"];
    for i in 0..500 {
        let start = text.floor_char_boundary((i * 37) % (text.len() + 1));
        let end = text.floor_char_boundary((start + i % 8).min(text.len()));
        let replacement = replacements[i % replacements.len()];
        index.replace(Span::new(start, end), replacement).unwrap();
        text.replace_range(start..end, replacement);
        if i % 50 == 0 {
            compare(&text, &index);
        }
    }
    compare(&text, &index);
}

#[test]
fn round_trips_every_boundary_across_long_lines_and_mixed_breaks() {
    let long = "a\t🦀e\u{301}木".repeat(100);
    let source = alloc::format!("\r\n{long}\rπ\n{long}\r\n");
    let index = LineIndex::new(&source);
    assert_eq!(index.line_count(), 5);
    for (line, text) in ["", long.as_str(), "π", long.as_str(), ""]
        .into_iter()
        .enumerate()
    {
        let span = index.line_span(line).unwrap();
        assert_eq!(&source[span.start..span.end], text);
        for i in 0..=text.len() {
            for encoding in [Utf8, Utf16, Utf32] {
                let pos = index.position(span.start + i, encoding);
                let Some(prefix) = text.get(..i) else {
                    assert_eq!(pos, None);
                    continue;
                };
                let column = match encoding {
                    Utf8 => i,
                    Utf16 => prefix.encode_utf16().count(),
                    Utf32 => prefix.chars().count(),
                };
                let expected = Position { line, column };
                assert_eq!(pos, Some(expected));
                assert_eq!(index.offset(expected, encoding), Some(span.start + i));
            }
        }
    }
}

#[test]
fn invalid_editor_coordinates_never_round_or_clamp() {
    let index = LineIndex::new("🦀\r\nx");
    let one = Position { line: 0, column: 1 };
    assert_eq!(index.offset(one, Utf16), None);
    assert_eq!(index.offset(one, Utf8), None);
    assert_eq!(index.position(5, Utf8), None);
    assert_eq!(index.position(8, Utf16), None);
    assert_eq!(index.offset(Position { line: 0, column: 3 }, Utf16), None);
    assert_eq!(index.line_span(2), None);
    assert_eq!(index.range(Span::new(7, 0), Utf16), None);
    let all = index.range(Span::new(0, 7), Utf16).unwrap();
    assert_eq!(index.span(all.end..all.start, Utf16), None);
    assert_eq!(index.span(all, Utf16), Some(Span::new(0, 7)));
    assert_eq!(
        LineIndex::new("").position(0, Utf16),
        Some(Position::default())
    );
}

#[test]
fn same_width_runs_obey_scalar_boundaries_across_edits() {
    for ch in ['a', 'é', '木', '🌳'] {
        let mut text = String::from(ch).repeat(600);
        let mut index = LineIndex::new(&text);
        for n in [0, 1, 254, 255, 256, 510, 599] {
            let from = ch.len_utf8() * n;
            let to = from + ch.len_utf8();
            for mid in from + 1..to {
                assert_eq!(index.replace(Span::new(mid, to), "x"), None);
                assert_eq!(index.replace(Span::new(from, mid), "x"), None);
            }
            index.replace(Span::new(from, to), "\r\n").unwrap();
            text.replace_range(from..to, "\r\n");
            compare(&text, &index);
            index
                .replace(Span::new(from, from + 2), &String::from(ch))
                .unwrap();
            text.replace_range(from..from + 2, &String::from(ch));
        }
        for i in 0..=600 {
            let pos = Position {
                line: 0,
                column: i * ch.len_utf16(),
            };
            assert_eq!(index.position(i * ch.len_utf8(), Utf16), Some(pos));
            assert_eq!(index.offset(pos, Utf16), Some(i * ch.len_utf8()));
        }
    }
}
