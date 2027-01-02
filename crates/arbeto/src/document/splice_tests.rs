use super::*;
use crate::Grammar;
use alloc::{string::String, vec};

#[test]
fn rejects_partial_neighbors_bad_indices_and_invalid_local_boundaries() {
    let grammar = Grammar::compile("rule word = [a-z]+").unwrap();
    let mut doc = Document::new(grammar.parser(), "word");
    let source = "one ? three";
    let spans = [Span::new(0, 3), Span::new(4, 5), Span::new(6, 11)];
    doc.update(0, source, &spans).unwrap();
    for (start, end, a, b) in [
        (1, 2, 2, 5),
        (1, 2, 5, 5),
        (1, 2, 4, 7),
        (0, 0, 1, 1),
        (3, 3, 12, 12),
        (1, 4, 4, 11),
        (2, 1, 4, 5),
        (1, 1, 4, 3),
    ] {
        assert!(matches!(
            doc.splice_regions(1, start..end, Span::new(a, b), "", &[]),
            Err(DocumentError::InvalidSplice { .. })
        ));
    }
    for bad in [Span::new(0, 1), Span::new(0, 3), Span::new(2, 0)] {
        assert!(matches!(
            doc.splice_regions(1, 1..2, spans[1], "π", &[bad]),
            Err(DocumentError::InvalidRegion { .. })
        ));
    }
    assert!(matches!(
        doc.splice_regions(0, 1..2, spans[1], "", &[]),
        Err(DocumentError::StaleRevision { .. })
    ));
    assert_eq!(doc.revision(), 1);
    tests::compare(&doc, source, &spans);
    let change = doc
        .splice_regions(
            1,
            1..2,
            spans[1],
            "a|b",
            &[Span::new(0, 1), Span::new(2, 3)],
        )
        .unwrap();
    assert_eq!(
        (
            change.replaced,
            change.parsed,
            change.parsed_bytes,
            change.reused_bytes
        ),
        (1..2, 1..3, 2, 8)
    );
    tests::compare(
        &doc,
        "one a|b three",
        &[spans[0], Span::new(4, 5), Span::new(6, 7), Span::new(8, 13)],
    );
}

#[test]
fn gaps_and_empty_records_can_move_without_parsing() {
    let grammar = Grammar::compile("rule item = [a-z]+").unwrap();
    let mut doc = Document::with_subtrees(grammar.parser(), "item", "item").unwrap();
    doc.splice_regions(
        0,
        0..0,
        Span::new(0, 0),
        "a?",
        &[Span::new(0, 1), Span::new(1, 1), Span::new(1, 2)],
    )
    .unwrap();
    let change = doc
        .splice_regions(1, 1..1, Span::new(1, 1), "π\r\n", &[])
        .unwrap();
    assert_eq!(change.parsed_bytes, 0);
    tests::compare(
        &doc,
        "aπ\r\n?",
        &[Span::new(0, 1), Span::new(5, 5), Span::new(5, 6)],
    );
    doc.splice_regions(2, 1..2, Span::new(1, 5), "", &[])
        .unwrap();
    tests::compare(&doc, "a?", &[Span::new(0, 1), Span::new(1, 2)]);
    doc.splice_regions(3, 0..2, Span::new(0, 2), "  ", &[])
        .unwrap();
    assert_eq!(doc.regions().len(), 0);
    doc.splice_regions(4, 0..0, Span::new(1, 1), "z", &[Span::new(0, 1)])
        .unwrap();
    tests::compare(&doc, " z ", &[Span::new(1, 2)]);
}

#[test]
fn viewport_uses_byte_overlap_and_errors_include_empty_regions() {
    let grammar = Grammar::compile("rule word = [a-z]+").unwrap();
    let mut doc = Document::new(grammar.parser(), "word");
    let source = "  oneπ?  two";
    let spans = [
        Span::new(2, 5),
        Span::new(7, 7),
        Span::new(7, 8),
        Span::new(10, 13),
    ];
    doc.update(0, source, &spans).unwrap();
    let visible = |a, b| doc.regions_in(Span::new(a, b)).map(|r| r.root().span());
    assert!(visible(0, 2).next().is_none());
    assert!(visible(5, 7).next().is_none());
    assert!(visible(3, 3).next().is_none());
    assert!(visible(10, 2).next().is_none());
    assert!(visible(6, 10).eq([spans[2]]));
    assert!(visible(4, 11).eq([spans[0], spans[2], spans[3]]));
    assert!(visible(8, usize::MAX).eq([spans[3]]));
    assert!(visible(13, usize::MAX).next().is_none());
    assert_eq!(doc.error_regions().nth(1).unwrap().root().span(), spans[2]);
    let mut errors = doc.error_regions();
    assert_eq!(errors.len(), 2);
    assert_eq!(errors.next().unwrap().root().span(), spans[1]);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors.next().unwrap().root().span(), spans[2]);
}

#[test]
fn queries_follow_subtree_replacement_and_gap_only_shifts() {
    let grammar = Grammar::compile("rule item = [a-z]+").unwrap();
    let mut doc = Document::with_subtrees(grammar.parser(), "item", "item").unwrap();
    let spans = [Span::new(0, 1), Span::new(2, 3)];
    doc.update(0, "a b", &spans).unwrap();
    doc.splice_regions(1, 0..2, Span::new(0, 3), "a ?", &spans)
        .unwrap();
    doc.splice_regions(2, 1..1, Span::new(1, 2), "π  ", &[])
        .unwrap();
    let moved = Span::new(5, 6);
    assert!(doc.error_regions().map(|r| r.root().span()).eq([moved]));
    assert!(doc.regions_in(moved).next().unwrap().has_errors());
    doc.update(3, "? b", &spans).unwrap();
    assert!(doc.error_regions().map(|r| r.root().span()).eq([spans[0]]));
    doc.replace_region(4, 0, "abc").unwrap();
    assert_eq!(doc.error_regions().len(), 0);
}

#[test]
fn changing_page_boundaries_agrees_with_an_independent_flat_snapshot() {
    let grammar = Grammar::compile("rule item = [a-z]+").unwrap();
    let mut doc = Document::recovering(grammar.parser(), "item");
    let mut flat = vec!["one"; 1025];
    let frame = |rows: &[&str]| {
        let mut text = String::new();
        let mut spans = Vec::new();
        for s in rows {
            let start = text.len();
            text.push_str(s);
            spans.push(Span::new(start, text.len()));
            text.push('|');
        }
        (text, spans)
    };
    let (source, spans) = frame(&flat);
    doc.update(0, &source, &spans).unwrap();
    let mut seed = 1_u32;
    let mut draw = |n| {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        seed as usize % n
    };
    for step in 0..1600 {
        let at = match step % 5 {
            0 => 0,
            1 => flat.len(),
            _ => draw(flat.len() + 1),
        };
        let remove = draw(33).min(flat.len() - at);
        let added: Vec<_> = (0..draw(26))
            .map(|_| ["", "π", "a", "longer"][draw(4)])
            .collect();
        let (text, spans) = frame(&added);
        let width = |s: &&str| s.len() + 1;
        let start = flat[..at].iter().map(width).sum::<usize>();
        let end = start + flat[at..at + remove].iter().map(width).sum::<usize>();
        let change = doc
            .splice_regions(
                doc.revision(),
                at..at + remove,
                Span::new(start, end),
                &text,
                &spans,
            )
            .unwrap();
        assert_eq!(change.parsed, at..at + added.len());
        flat.splice(at..at + remove, added);
        if step % 37 == 0 {
            let (source, spans) = frame(&flat);
            assert_eq!(doc.regions().len(), flat.len());
            for (i, (region, span)) in doc.regions().zip(&spans).enumerate() {
                assert_eq!(region.root().span(), *span);
                assert_eq!(doc.region(i).unwrap().root(), region.root());
                assert_eq!(doc.region_for_edit(*span), Some(i));
            }
            let errors = doc.regions().filter(|r| r.has_errors());
            assert_eq!(doc.error_regions().len(), errors.count());
            assert!(
                doc.error_regions()
                    .map(|r| r.root())
                    .eq(doc.regions().filter(|r| r.has_errors()).map(|r| r.root()))
            );
            let window = Span::new(start.saturating_sub(5), start + text.len() + 3);
            assert!(
                doc.regions_in(window).map(|r| r.root().span()).eq(spans
                    .iter()
                    .copied()
                    .filter(|s| s.intersect(window).is_some()))
            );
            if step % 185 == 0 {
                tests::compare(&doc, &source, &spans);
                doc.compact();
                assert_eq!(
                    doc.update(doc.revision(), &source, &spans)
                        .unwrap()
                        .parsed_bytes,
                    0
                );
            }
        }
    }
}

#[test]
fn late_budget_stops_preserve_the_snapshot_and_indexed_siblings() {
    use crate::WorkBudget;
    let grammar = crate::Grammar::compile("rule file = item+\nrule item = [a-z]+ `;`").unwrap();
    let spans = [Span::new(1, 5), Span::new(6, 10)];
    for mut doc in [
        Document::new(grammar.parser(), "file"),
        Document::with_subtrees(grammar.parser(), "file", "item").unwrap(),
    ] {
        let original = "|a;b;|c;d;";
        doc.update_with_budget(0, original, &spans, &WorkBudget::new(5000))
            .unwrap();
        let first = doc.anchor_region(0).unwrap();
        let text = "z;y;|w;x;";
        let relative = [Span::new(0, 4), Span::new(5, 9)];
        let mut success = false;
        for limit in 0..500 {
            let work = WorkBudget::new(limit);
            match doc.splice_regions_with_budget(1, 0..2, Span::new(1, 10), text, &relative, &work)
            {
                Err(DocumentError::WorkLimit { offset }) => {
                    assert!((1..=10).contains(&offset));
                    assert_eq!(doc.resolve(&first).unwrap().root().text(), "a;b;");
                    assert_eq!(doc.region(1).unwrap().root().text(), "c;d;");
                }
                Ok(_) => {
                    success = true;
                    break;
                }
                Err(error) => panic!("{error:?}"),
            }
        }
        assert!(success);
        let cancel = || true;
        let work = WorkBudget::new(999).with_cancellation(1, &cancel);
        assert_eq!(
            doc.replace_region_with_budget(2, 1, "w;u;", &work),
            Err(DocumentError::Cancelled { offset: 6 })
        );
        assert_eq!(doc.region(1).unwrap().root().text(), "w;x;");
        doc.replace_region_with_budget(2, 1, "w;u;", &WorkBudget::new(999))
            .unwrap();
        assert_eq!(doc.region(1).unwrap().root().span(), Span::new(6, 10));
        assert_eq!(doc.region(1).unwrap().root().text(), "w;u;");
    }
}
