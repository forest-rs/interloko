# Editing a statement

When the host already knows the boundaries of independent records, use
[`Document`](crate::Document) to keep their syntax across revisions. [`Document::update`](crate::Document::update)
checks the new span map, compares complete records and parses the changed
window. Reused records keep their syntax and shift their errors to the new
file offsets. Include delimiters that the grammar inspects, such as the
line containing `.` after a LambdaMOO verb. An incomplete record needs a
new boundary from the host before it can be parsed safely in isolation.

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
assert_eq!(doc.regions()[0].root().text(), after);
```

[`Document::region_for_edit`](crate::Document::region_for_edit) looks up an edit by its old byte range.
An insertion between adjacent records is ambiguous. Use the host's
framing rules to resolve it or supply an updated region map.
[`Document::replace_region`](crate::Document::replace_region) accepts the new text of one existing record.
A length change shifts later spans and diagnostics automatically. Continue
using [`Document::update`](crate::Document::update) when inserting or removing records, changing
gaps, or when an edit might change where the next record starts in the grammar.

For input arriving one chunk at a time, use [`AppendSession`](crate::AppendSession).
