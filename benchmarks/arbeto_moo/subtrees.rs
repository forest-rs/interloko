//! Edit every LambdaCore verb inside its frame, then undo every edit.

mod fixture;
mod measure;

use arbeto::{Document, DocumentChange, Grammar, Span};
use measure::measure_batch;
use std::hint::black_box;

#[derive(Default)]
struct Snapshot {
    file: String,
    spans: Vec<Span>,
}

impl Snapshot {
    fn new(verbs: &[(&str, &str)], edit: impl Fn(&mut String)) -> Self {
        let mut snapshot = Self::default();
        for &(_, body) in verbs {
            let mut changed = body.to_owned();
            edit(&mut changed);
            let start = snapshot.file.len();
            snapshot.file.push_str(&changed);
            snapshot.spans.push(Span::new(start, snapshot.file.len()));
        }
        snapshot
    }

    fn apply(&self, doc: &mut Document<'_, 'static>) -> DocumentChange {
        doc.update(doc.revision(), &self.file, &self.spans).unwrap()
    }

    fn check(&self, label: &str, doc: &mut Document<'_, 'static>, grammar: &Grammar<'static>) {
        let change = self.apply(doc);
        assert_eq!(change.parsed, 0..self.spans.len());
        let mut parser = grammar.parser();
        let mut fresh_attempts = 0;
        let mut attempts = 0;
        let mut damaged = 0;
        assert_eq!(doc.regions().len(), self.spans.len());
        for (i, (region, span)) in doc.regions().zip(&self.spans).enumerate() {
            let body = &self.file[span.start..span.end];
            let fresh = parser.inspect("verb", body, span.start);
            assert!(
                region.root() == fresh.root(),
                "syntax differs for verb {i} in {body:?}"
            );
            assert!(region.errors().eq(&fresh.errors), "verb {i}");
            assert_eq!(region.recovery(), &fresh.recovery);
            damaged += usize::from(!fresh.errors.is_empty());
            attempts += region.metrics().rule_attempts;
            fresh_attempts += fresh.metrics.rule_attempts;
        }
        if label == "edit" || label == "undo edit" {
            assert_eq!(damaged, 0);
            assert!(change.reused_subtrees > 0 && attempts < fresh_attempts);
        }
        println!(
            "{label}: {} subtrees, {} reused elements, {attempts}/{fresh_attempts} rule attempts, {damaged} damaged verbs",
            change.reused_subtrees, change.reused_nodes
        );
    }
}

// Only the old edit span, inserted length and new file come from the editor.
fn apply_edit(
    doc: &mut Document<'_, 'static>,
    removed: Span,
    inserted: usize,
    file: &str,
) -> DocumentChange {
    let index = doc.region_for_edit(removed).unwrap();
    let old = doc.region(index).unwrap().root().span();
    let end = old.end - (removed.end - removed.start) + inserted;
    doc.replace_region(doc.revision(), index, &file[old.start..end])
        .unwrap()
}

fn one_verb(grammar: &Grammar<'static>, verbs: &[(&str, &str)], original: &Snapshot) {
    let middle = verbs.len() / 2;
    let mut body = verbs[middle].1.to_owned();
    let pos = body.find(';').unwrap();
    let comment = "/*π*/ ";
    body.insert_str(pos, comment);
    let mut edited = verbs.to_vec();
    edited[middle].1 = &body;
    let changed = Snapshot::new(&edited, |_| {});
    let start = original.spans[middle].start + pos;
    let edits = [
        (&changed, Span::new(start, start), comment.len()),
        (original, Span::new(start, start + comment.len()), 0),
    ];
    let mut full = Document::with_subtrees(grammar.parser(), "verb", "statement").unwrap();
    let mut indexed = Document::with_subtrees(grammar.parser(), "verb", "statement").unwrap();
    original.apply(&mut full);
    original.apply(&mut indexed);
    for (new, removed, inserted) in edits {
        assert_eq!(
            new.apply(&mut full),
            apply_edit(&mut indexed, removed, inserted, &new.file)
        );
        assert_eq!(full.regions().len(), indexed.regions().len());
        for (a, b) in full.regions().zip(indexed.regions()) {
            assert!(a.root() == b.root());
            assert!(a.errors().eq(b.errors()));
            assert_eq!(a.recovery(), b.recovery());
            assert_eq!(a.metrics(), b.metrics());
        }
    }
    measure_batch("one verb by snapshot (1000 pairs)", || {
        for _ in 0..1000 {
            for (new, _, _) in edits {
                black_box(new.apply(&mut full));
            }
        }
    });
    measure_batch("one verb by byte range (1000 pairs)", || {
        for _ in 0..1000 {
            for (new, removed, inserted) in edits {
                black_box(apply_edit(&mut indexed, removed, inserted, &new.file));
            }
        }
    });
}

fn main() {
    let file = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
    let verbs = fixture::verbs(&file);
    let grammar = fixture::grammar();
    let original = Snapshot::new(&verbs, |_| {});
    let changed = Snapshot::new(&verbs, |body| {
        // Choose a position near the middle, preserving all statement text.
        let middle = body.floor_char_boundary(body.len() / 2);
        let pos = body[middle..].find(';').map_or(body.len(), |i| middle + i);
        body.insert_str(pos, "/* π */ ");
    });
    if !cfg!(feature = "stats_alloc") {
        let damaged = Snapshot::new(&verbs, |body| {
            if let Some(pos) = body.rfind(';') {
                body.remove(pos);
            } else {
                body.push('?');
            }
        });
        let prefixed = Snapshot::new(&verbs, |body| body.insert_str(0, "return foo();\n"));
        let mut doc = Document::with_subtrees(grammar.parser(), "verb", "statement").unwrap();
        for (label, next) in [
            ("load", &original),
            ("edit", &changed),
            ("undo edit", &original),
            ("damage", &damaged),
            ("repair", &original),
            ("prepend", &prefixed),
            ("undo prepend", &original),
        ] {
            next.check(label, &mut doc, &grammar);
        }
    }
    for (label, reuse) in [("whole verb", false), ("statement reuse", true)] {
        let load = || {
            let mut doc = if reuse {
                Document::with_subtrees(grammar.parser(), "verb", "statement").unwrap()
            } else {
                Document::new(grammar.parser(), "verb")
            };
            original.apply(&mut doc);
            doc
        };
        measure_batch(&format!("{label} load"), || {
            black_box(load());
        });
        #[cfg(feature = "stats_alloc")]
        {
            // Check live requested bytes at fixed document states. All
            // source snapshots and the grammar precede the allocation region.
            let region = stats_alloc::Region::new(&stats_alloc::INSTRUMENTED_SYSTEM);
            let live = || {
                let delta = region.change();
                delta.bytes_allocated - delta.bytes_deallocated
            };
            let mut doc = load();
            let initial = live();
            let before = region.change();
            changed.apply(&mut doc);
            original.apply(&mut doc);
            let first = region.change() - before;
            for _ in 1..4 {
                changed.apply(&mut doc);
                original.apply(&mut doc);
            }
            let after = live();
            doc.compact();
            let compact = live();
            drop(doc);
            assert_eq!(live(), 0);
            println!(
                "{label} first pair: {} alloc, {} realloc, {} bytes",
                first.allocations, first.reallocations, first.bytes_allocated
            );
            println!(
                "{label} retained bytes: {initial} loaded, {after} after four pairs, {compact} compacted"
            );
        }
        let mut doc = load();
        measure_batch(&format!("{label} edit pair"), || {
            black_box(changed.apply(&mut doc));
            black_box(original.apply(&mut doc));
        });
    }
    one_verb(&grammar, &verbs, &original);
}
