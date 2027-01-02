mod records {
    include!(concat!(env!("OUT_DIR"), "/records.rs"));
}

use crate::{json, turtle};
use arbeto::{DocumentError, ParseLimits, ReduceError, Span};

#[test]
fn work_stops_at_the_absolute_offset_before_opening_a_document() {
    let language = json::Language::new().unwrap();
    let mut doc = language.document_with_limits(ParseLimits::default().with_work(0));
    let spans = [Span::new(1, 2)];
    assert_eq!(
        doc.update(0, " 1", &spans),
        Err(DocumentError::Generated(ReduceError::WorkLimit {
            offset: 1
        }))
    );
    assert_eq!(
        doc.load_with(0, " 1 2", &[Span::new(1, 2), Span::new(3, 4)], 2, |jobs| {
            jobs.iter_mut().rev().for_each(arbeto::RegionBatch::parse);
        }),
        Err(DocumentError::Generated(ReduceError::WorkLimit {
            offset: 1
        }))
    );
    assert_eq!(doc.revision(), 0);
    assert_eq!(doc.regions().len(), 0);
    assert_eq!(
        doc.update(1, " 1", &spans),
        Err(DocumentError::StaleRevision {
            supplied: 1,
            current: 0
        })
    );
}

#[test]
fn a_late_limit_failure_cannot_commit_an_earlier_region_or_move_its_neighbors() {
    let language = json::Language::new().unwrap();
    let limits = ParseLimits::default().with_nesting(1);
    let mut doc = language.document_with_limits(limits);
    doc.update(0, "1 ?", &[Span::new(0, 1), Span::new(2, 3)])
        .unwrap();
    let before = doc.region(1).unwrap().errors().next().unwrap().span;
    let rejected = doc.update(1, "null π [[]]", &[Span::new(0, 4), Span::new(8, 12)]);
    assert_eq!(
        rejected,
        Err(DocumentError::Generated(ReduceError::NestingLimit {
            offset: 9
        }))
    );
    assert_eq!(doc.region(0).unwrap().root().text(), "1");
    assert_eq!(doc.region(1).unwrap().errors().next().unwrap().span, before);
    assert_eq!(
        doc.replace_region(1, 1, " [[]]"),
        Err(DocumentError::Generated(ReduceError::NestingLimit {
            offset: 4
        }))
    );
    assert_eq!(doc.revision(), 1);
    doc.replace_region(1, 0, "true").unwrap();
    assert_eq!(doc.region(1).unwrap().root().span(), Span::new(5, 6));
    doc.compact();
    assert_eq!(
        doc.replace_region(2, 1, "[[]]"),
        Err(DocumentError::Generated(ReduceError::NestingLimit {
            offset: 6
        }))
    );
    doc.replace_region(2, 1, "[4]").unwrap();
    assert!(!doc.region(1).unwrap().has_errors());
}

#[test]
fn generated_records_match_fresh_inspection_through_damage_repair_and_reframing() {
    let language = turtle::Language::new().unwrap();
    let mut fresh = language.grammar().parser();
    let mut doc = language.document();
    let input = "<s><p>1.\r\n<t><q>2.";
    let spans = [Span::new(0, 8), Span::new(10, 18)];
    doc.update(0, input, &spans).unwrap();
    for (i, text) in [(1, "<t><q>?."), (0, "<tree><p>\"🍂\"."), (1, "<t><q>3.")] {
        let change = doc.replace_region(doc.revision(), i, text).unwrap();
        assert_eq!(change.parsed, i..i + 1);
        assert!(
            doc.error_regions()
                .map(|r| r.root())
                .eq(doc.regions().filter(|r| r.has_errors()).map(|r| r.root()))
        );
        for region in doc.regions() {
            let root = region.root();
            let parsed = fresh.inspect("triple-statement", root.text(), root.span().start);
            assert_eq!(root, parsed.root());
            assert!(region.errors().eq(&parsed.errors));
            assert_eq!(region.recovery(), &parsed.recovery);
        }
    }
    doc.update(doc.revision(), input, &spans).unwrap();
    let unchanged = doc.update(doc.revision(), input, &spans).unwrap();
    assert_eq!(unchanged.parsed_bytes, 0);
}

#[test]
fn shrinking_then_rejecting_a_larger_edit_keeps_the_last_success() {
    let language = json::Language::new().unwrap();
    let mut doc = language.document_with_limits(ParseLimits::default().with_nesting(1));
    doc.update(0, "[1,2,3] 4", &[Span::new(0, 7), Span::new(8, 9)])
        .unwrap();
    let changed = doc.replace_region(1, 0, "[1]").unwrap();
    assert_eq!(changed.parsed_bytes, 3);
    assert_eq!(changed.reused_bytes, 1);
    assert_eq!(
        doc.replace_region(2, 0, "[2,[3]]"),
        Err(DocumentError::Generated(ReduceError::NestingLimit {
            offset: 3
        }))
    );
    assert_eq!(doc.revision(), 2);
    assert_eq!(doc.region(0).unwrap().root().text(), "[1]");
    assert_eq!(doc.region(1).unwrap().root().span(), Span::new(4, 5));
    let unchanged = doc.replace_region(2, 0, "[1]").unwrap();
    assert_eq!(unchanged.parsed_bytes, 0);
    assert_eq!(unchanged.reused_bytes, 4);
}

#[test]
fn a_generated_splice_is_atomic_even_when_its_last_record_stops() {
    let language = json::Language::new().unwrap();
    let mut doc = language.document_with_limits(ParseLimits::default().with_nesting(1));
    doc.update(0, "1 ?", &[Span::new(0, 1), Span::new(2, 3)])
        .unwrap();
    let spans = [Span::new(0, 1), Span::new(2, 6)];
    let err = doc
        .splice_regions(1, 1..1, Span::new(2, 2), "2 [[]] ", &spans)
        .unwrap_err();
    assert_eq!(
        err,
        DocumentError::Generated(ReduceError::NestingLimit { offset: 5 })
    );
    assert_eq!(doc.revision(), 1);
    assert_eq!(doc.regions().len(), 2);
    assert_eq!(doc.error_regions().len(), 1);
    let damaged = doc.error_regions().next().unwrap();
    assert_eq!(damaged.errors().next().unwrap().span, Span::new(2, 3));
    let changed = doc
        .splice_regions(1, 1..1, Span::new(2, 2), "2 true ", &spans)
        .unwrap();
    assert_eq!(changed.reused_bytes, 2);
    assert_eq!(doc.region(2).unwrap().root().text(), "true");
    assert_eq!(
        doc.region(3).unwrap().errors().next().unwrap().span,
        Span::new(9, 10)
    );
}

#[test]
fn independent_document_roots_share_a_dialect_and_respect_their_own_limits() {
    use records::{Language, Root};
    let language = Language::new().unwrap();
    let mut outline = language.document(Root::Record);
    let mut properties =
        language.document_with_limits(Root::Property, ParseLimits::default().with_nesting(0));
    let source = "Box{x=Y;z=?;}";
    let spans = [Span::new(4, 8), Span::new(8, 12)];
    outline
        .update(0, source, &[Span::new(0, source.len())])
        .unwrap();
    properties
        .load_with(0, source, &spans, 2, |jobs| {
            jobs.iter_mut().rev().for_each(arbeto::RegionBatch::parse);
        })
        .unwrap();
    assert!(outline.region(0).unwrap().has_errors());
    let mut parser = language.grammar().parser();
    for region in properties.regions() {
        let node = region.root();
        let reference = parser.inspect("property", node.text(), node.span().start);
        assert_eq!(node, reference.root());
        assert!(region.errors().eq(&reference.errors));
    }
    properties.replace_region(1, 1, "z=Z;").unwrap();
    assert!(!properties.region(1).unwrap().has_errors());
    assert_eq!(outline.revision(), 1);
    outline.replace_region(1, 0, "Box{x=Y;z=Z;}").unwrap();
    assert!(!outline.region(0).unwrap().has_errors());
    let mut bounded =
        language.document_with_limits(Root::Record, ParseLimits::default().with_nesting(0));
    assert_eq!(
        bounded.update(0, "Box{}", &[Span::new(0, 5)]),
        Err(DocumentError::Generated(ReduceError::NestingLimit {
            offset: 3
        }))
    );
    assert_eq!(bounded.revision(), 0);
}

#[test]
fn a_parallel_load_returns_the_first_limit_in_source_order_and_keeps_the_old_document() {
    extern crate std;
    let language = json::Language::new().unwrap();
    let mut doc = language.document_with_limits(ParseLimits::default().with_nesting(1));
    doc.update(0, "?", &[Span::new(0, 1)]).unwrap();
    let source = "1 [[]] 2 [[]]";
    let spans = [
        Span::new(0, 1),
        Span::new(2, 6),
        Span::new(7, 8),
        Span::new(9, 13),
    ];
    let result = doc.load_with(1, source, &spans, 2, |jobs| {
        // The later failure is already known. The caller must still check
        // the unscheduled earlier batch before reporting a stop.
        jobs.reverse();
        jobs[0].parse();
    });
    assert_eq!(
        result,
        Err(DocumentError::Generated(ReduceError::NestingLimit {
            offset: 3
        }))
    );
    assert_eq!(doc.revision(), 1);
    assert_eq!(doc.source_len(), 1);
    assert_eq!(doc.error_regions().next().unwrap().root().text(), "?");
    let repaired = "1 [23] ? null";
    let change = doc
        .load_with(1, repaired, &spans, 2, |jobs| {
            std::thread::scope(|scope| {
                for job in jobs {
                    scope.spawn(|| job.parse());
                }
            });
        })
        .unwrap();
    assert_eq!(change.replaced, 0..1);
    assert_eq!(change.parsed, 0..4);
    assert_eq!(doc.error_regions().next().unwrap().root().span(), spans[2]);
    doc.replace_region(2, 0, "true").unwrap();
    assert_eq!(doc.region(3).unwrap().root().span(), Span::new(12, 16));
    assert_eq!(
        doc.error_regions()
            .next()
            .unwrap()
            .errors()
            .next()
            .unwrap()
            .span,
        Span::new(10, 11)
    );
}

#[test]
fn generated_documents_recover_only_mismatched_regions() {
    use records::{Language, Root};
    let language = Language::new().unwrap();
    let limits = ParseLimits::default();
    assert!(
        language
            .recovering_document(Root::Record, "typo", limits, 2)
            .is_err()
    );
    let mut doc = language
        .recovering_document(Root::Record, "editing", limits, 2)
        .unwrap();
    let source = "a{x=y;} b{x=y;?;z=w;}";
    let spans = [Span::new(0, 7), Span::new(8, source.len())];
    doc.load_with(0, source, &spans, 2, |jobs| jobs.reverse())
        .unwrap();
    assert!(doc.region(0).unwrap().root().find_rule("record").is_some());
    let bad = doc.error_regions().next().unwrap();
    assert_eq!(bad.recovery().limit, 2);
    assert_eq!(bad.recovery().editing_root, Some("editing"));
    assert_eq!(doc.region(0).unwrap().recovery().editing_root, None);
    assert!(bad.root().contains_recovery());
    assert_eq!(
        bad.root()
            .leaves()
            .find(|n| n.is_recovered())
            .unwrap()
            .text(),
        "?;"
    );
    assert!(
        !bad.root()
            .find_rule("property")
            .unwrap()
            .contains_recovery()
    );
    assert_eq!(
        bad.errors().next().unwrap().span.start,
        source.find('?').unwrap()
    );
    assert_eq!(
        bad.root().walk().filter(|n| n.is_rule("property")).count(),
        2
    );
    doc.replace_region(1, 1, "b{}").unwrap();
    assert_eq!(doc.region(1).unwrap().recovery().editing_root, None);
    assert_eq!(doc.error_regions().len(), 0);
    doc.replace_region(2, 0, "a{?;x=y;}").unwrap();
    assert_eq!(doc.error_regions().len(), 1);
    assert!(
        doc.region(0)
            .unwrap()
            .root()
            .find_rule("property")
            .is_some()
    );
    let mut stopped = language
        .recovering_document(Root::Record, "editing", limits.with_work(0), 2)
        .unwrap();
    assert!(matches!(
        stopped.update(0, source, &spans),
        Err(DocumentError::Generated(ReduceError::WorkLimit { .. }))
    ));
    assert_eq!(stopped.revision(), 0);
}

#[test]
fn a_permissive_editing_root_does_not_imply_strict_recognition() {
    use records::{Language, Root};
    let language = Language::new().unwrap();
    let mut doc = language
        .recovering_document(Root::Record, "property", ParseLimits::default(), 2)
        .unwrap();
    doc.update(0, "x=y;", &[Span::new(0, 4)]).unwrap();
    let region = doc.region(0).unwrap();
    assert!(!region.has_errors());
    assert!(!region.root().contains_recovery());
    assert_eq!(region.recovery().editing_root, Some("property"));
    doc.replace_region(1, 0, "a{x=y;}").unwrap();
    assert_eq!(doc.region(0).unwrap().recovery().editing_root, None);
}

#[test]
fn generated_changes_compare_scratch_before_overwrite_and_survive_limits() {
    use arbeto::{SyntaxChange, SyntaxChangeKind};
    let language = json::Language::new().unwrap();
    let mut doc = language.document_with_limits(ParseLimits::default().with_nesting(1));
    doc.update(0, "a[1]", &[Span::new(1, 4)]).unwrap();
    let (_, value) = doc.replace_region_with_diff(1, 0, "[22]").unwrap();
    assert_eq!(
        value,
        Some(SyntaxChange {
            old: Span::new(2, 3),
            new: Span::new(2, 4),
            kind: SyntaxChangeKind::Spelling,
        })
    );
    let anchor = doc.anchor_region(0).unwrap();
    assert!(doc.replace_region_with_diff(2, 0, "[[]]").is_err());
    assert_eq!(doc.resolve(&anchor).unwrap().root().text(), "[22]");
    let (_, damaged) = doc.replace_region_with_diff(2, 0, "[22").unwrap();
    assert_eq!(damaged.unwrap().kind, SyntaxChangeKind::Structure);
    assert!(doc.region(0).unwrap().root().contains_recovery());
    let (_, fixed) = doc.replace_region_with_diff(3, 0, "[22]").unwrap();
    assert_eq!(fixed.unwrap().kind, SyntaxChangeKind::Structure);
}

#[test]
fn editing_fallback_consumes_the_same_budget_before_publishing() {
    use arbeto::WorkBudget;
    let language = records::Language::new().unwrap();
    let open = || {
        let mut doc = language
            .recovering_document(records::Root::Record, "editing", ParseLimits::default(), 4)
            .unwrap();
        doc.update(0, "...a{x=y;}", &[Span::new(3, 10)]).unwrap();
        doc
    };
    let damaged = "b{x=y;?;z=w;}";
    let mut success = open();
    let allowance = WorkBudget::new(10_000);
    success
        .replace_region_with_budget(1, 0, damaged, &allowance)
        .unwrap();
    let expected = success.region(0).unwrap();
    assert!(expected.has_errors());
    assert_eq!(
        expected.errors().next().unwrap().span.start,
        3 + damaged.find('?').unwrap()
    );
    let mut doc = open();
    let anchor = doc.anchor_region(0).unwrap();
    for limit in 0..10_000 - allowance.remaining() {
        let work = WorkBudget::new(limit);
        let Err(DocumentError::WorkLimit { offset }) =
            doc.replace_region_with_budget(1, 0, damaged, &work)
        else {
            panic!("accepted with {limit}")
        };
        assert!((3..=3 + damaged.len()).contains(&offset));
        assert_eq!(doc.resolve(&anchor).unwrap().root().text(), "a{x=y;}");
        assert_eq!(doc.revision(), 1);
    }
    doc.replace_region(1, 0, damaged).unwrap();
    assert_eq!(doc.region(0).unwrap().root(), expected.root());
    assert!(doc.region(0).unwrap().errors().eq(expected.errors()));
}
