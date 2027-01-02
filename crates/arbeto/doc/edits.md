# Editing a statement

When the host already knows the boundaries of independent records, use
[`Document`](crate::Document) to keep their syntax across revisions. [`Document::update`](crate::Document::update)
checks the new span map, compares complete records and parses the changed
window. Include delimiters that the grammar inspects, such as the
line containing `.` after a LambdaMOO verb. An incomplete record needs a
new boundary from the host before it can be parsed safely in isolation.

For a fixed grammar, `codegen::document` generates a `Language` whose
`document()` returns this same type. The generated parser handles changed
records and the runtime grammar supplies diagnostics on mismatches.

For large files with many independent records,
[`load_with`](crate::Document::load_with) lets the host open one document
using scoped threads or a worker pool. The host supplies the complete
source and spans. Each batch shares the grammar and has its own parser
scratch space. Arbeto balances batches by the bytes in whole records,
excluding gaps. A single large record still runs on one worker.
Use `update` for small files where starting workers can cost more than parsing.

When a single region contains many statements, [`Document::with_subtrees`](crate::Document::with_subtrees)
can reuse statements inside the region too. Pick a rule that normally
produces a single subtree. The parser checks the input it examined,
including failed choices and lookahead, before skipping the rule body.

```rust
use arbeto::{Document, Grammar, Span};

let grammar = Grammar::compile(r"
    rule block = statement*
    rule statement = name `;`
    rule name token = [a-z]+
").unwrap();

let mut doc = Document::with_subtrees(grammar.parser(), "block", "statement").unwrap();
let before = "one; two; three;";
let after = "one; longer; three;";
doc.update(0, before, &[Span::new(0, before.len())]).unwrap();
// The editor replaced "two". The block still has the same boundaries.
let index = doc.region_for_edit(Span::new(5, 8)).unwrap();
let change = doc.replace_region(1, index, after).unwrap();

assert_eq!(change.reused_subtrees, 2);
assert_eq!(doc.region(0).unwrap().root().text(), after);
```

Choose an update based on what the host knows. All three move later
spans and diagnostics automatically.

- For one record with stable boundaries, use [`region_for_edit`](crate::Document::region_for_edit)
  to find it and [`replace_region`](crate::Document::replace_region) to supply its complete text.
- To insert, remove, split or join records or change gaps, use
  [`splice_regions`](crate::Document::splice_regions). Supply the old region
  range and byte window, then the replacement text and spans relative to it.
  A rope only needs to supply that window.
- If the host cannot tell where framing stabilizes, or already has a full
  snapshot, pass the whole file and its spans to [`update`](crate::Document::update).

An insertion between adjacent records is ambiguous. Use the host's framing
rules to decide which records it affects.

To decide whether to rerun a lowering pass, use
[`replace_region_with_diff`](crate::Document::replace_region_with_diff)
for a single edit. It reports the changed text ranges and whether trivia,
leaf spelling or tree structure changed. The extra comparison walks both
versions of that record. A spelling change can still affect semantics.
Check recovery markers before using the new value.

For cached results tied to a retained record, create a
[`RegionAnchor`](crate::RegionAnchor) and advance it through each edit.
Replacements retire that record. A new full snapshot retires all anchors,
even if the parser reused some syntax.

Use `doc.region(i)` for one record and `doc.regions()` for a full walk.
For a viewport, [`regions_in`](crate::Document::regions_in) visits only
records overlapping the visible byte range, even when it starts in a gap.
For a diagnostics panel, [`error_regions`](crate::Document::error_regions)
skips clean subtrees and includes errors on empty records.

Each [view](crate::RegionView) gives you syntax and diagnostics in the
current file's byte coordinates. The document keeps
positions relative to each record and resolves them as you read. Changing a
record's length costs a logarithmic number of index updates, even if many
later records have errors. To keep a diagnostic across revisions, copy it
with [`ParseError::from`](crate::ParseError::from). Its span then refers to
the revision you copied it from.

## Bound an edit

For a large paste, use [`splice_regions_with_budget`](crate::Document::splice_regions_with_budget).
The allowance covers all incoming records, including runtime diagnostics
after a generated mismatch. The document stages the new records so a stop
on the last one leaves the previous revision intact.

```rust
use arbeto::{Document, DocumentError, Grammar, Span, WorkBudget};

let grammar = Grammar::compile("rule word = [a-z]+")?;
let mut doc = Document::new(grammar.parser(), "word");
doc.update(0, "elm", &[Span::new(0, 3)])?;
let work = WorkBudget::new(50_000).with_cancellation(512, &|| true);
let result = doc.replace_region_with_budget(1, 0, "oak", &work);
assert_eq!(result, Err(DocumentError::Cancelled { offset: 0 }));
assert_eq!(doc.region(0).unwrap().root().text(), "elm");
# Ok::<(), Box<dyn std::error::Error>>(())
```

The budget covers parser work. File framing, snapshot comparison, copying
retained storage and position maintenance can take additional time.
[`load_with`](crate::Document::load_with) schedules independent workers.
Use [`update_with_budget`](crate::Document::update_with_budget) for a
sequential open with one shared allowance.

## Keep diagnostics while typing

Use [`Document::recovering_with_subtrees`](crate::Document::recovering_with_subtrees)
with a grammar that marks fallback rules with `@recover`. A damaged item
is parsed again on each edit. Intact neighbors can still be reused.

```rust
use arbeto::{Document, Grammar, Span};

let grammar = Grammar::compile(r"
    rule file = pair+
    rule pair = `(` [a-z] (close | missing)
    rule close = `)`
    rule missing @recover=close = &`(`
")?;
let mut doc = Document::recovering_with_subtrees(
    grammar.parser(), "file", "pair",
).unwrap();
let input = "(a)(b(c)";
doc.update(0, input, &[Span::new(0, input.len())])?;
assert_eq!(doc.region(0).unwrap().errors().len(), 1);

let change = doc.replace_region(1, 0, "(a)(b)(c)")?;
assert!(change.reused_subtrees > 0);
assert!(!doc.region(0).unwrap().has_errors());
# Ok::<(), Box<dyn std::error::Error>>(())
```

Use [`highlight::visit_tree`](crate::highlight::visit_tree) on the region
root to color the intact tokens. With the `format` feature, pass independent
statements to `FormatEdits::format_node` in source order. It rejects a
statement containing a recovery leaf, so its original bytes stay in place.

For input arriving one chunk at a time, use [`AppendSession`](crate::AppendSession).
