# Parse Errors

Failures return a [`ParseError`](crate::ParseError) with a [`Span`](crate::Span) and a list of expected
fragments. The span points at the unexpected source fragment when one exists,
or at a zero-width expectation point at EOF. It uses the `source_offset`
supplied to [`Parser::parse`](crate::Parser::parse), so callers can parse embedded regions while
preserving coordinates in the larger source file.

```rust
use arbeto::{
    ExpectedFragment, Span, Grammar,
};

let grammar = Grammar::compile(r"
    grammar digits
        rule digits = [0-9]+
    end
").unwrap();

let error = grammar.parser().parse("digits", "", 30)
    .expect_err("empty source is not digits");

assert_eq!(error.span, Span::new(30, 30));
assert_eq!(error.expected, vec![ExpectedFragment::CharacterClass("0-9")]);
```

For tooling, [`Parser::inspect`](crate::Parser::inspect) preserves a partial root when the root rule
matched a prefix and left trailing input.

```rust
use arbeto::{Span, Grammar};

let grammar = Grammar::compile(r"
    grammar one
        rule root = `ok`
    end
").unwrap();

let report = grammar.parser().inspect("root", "ok nope", 5);

assert!(!report.errors.is_empty());
assert_eq!(report.matched().map(|root| root.text()), Some("ok"));
assert_eq!(report.errors.first().map(|error| error.span), Some(Span::new(8, 12)));
```

Use [`Parser::explain`](crate::Parser::explain) to show which rules led
to the error. A frame’s `declaration` identifies the effective rule, which
may be the last edit in a dialect. Use [`origin`](crate::RuleContext::origin)
to open the actual branch in its author’s source. When there is no branch,
such as trailing input after a complete match, `origin` can be `None`.

```rust
use arbeto::{Grammar, parse_grammar_source};

let base = "grammar base
    rule item = `v` number #vector
    rule number = [0-9]+";
let child = "grammar child extends base
    rule item += `flag` #flag";
let grammar = Grammar::compose(parse_grammar_source(base), [parse_grammar_source(child)])?;
let report = grammar.parser().explain("item", "v ?", 0).unwrap();
let origin = report.context[0].origin.unwrap();
let rule = grammar.declaration(origin.declaration).unwrap();
let span = rule.alternative_span(origin.index).unwrap();
assert_eq!(&base[span.start..span.end], "`v` number #vector");
# Ok::<(), Box<dyn std::error::Error>>(())
```

For editor positions, build a
[`LineIndex`](crate::LineIndex) for each source and convert its byte spans
with the editor's position encoding. After each edit, pass the old byte span
and the inserted text to [`LineIndex::replace`](crate::LineIndex::replace).
For a batch of edits, use the coordinates of the text immediately before
each replacement.

Indexed parses also expose [`ParseMetrics`](crate::ParseMetrics).
The counters show memo hits, misses and entries compared during lookups.
Each lookup searches only the entries for one input position. A memo hit
shares the recorded match. If the root fails, the parser repeats the match
to collect expectations. Work counters include both passes, and
`memo_entries` describes the final table.

```rust
use arbeto::{Grammar};

let grammar = Grammar::compile(r"
    grammar tiny
        // Both alternatives request item at the same input byte.
        rule root = item `x` | item `y`
        rule item = [a]
    end
").unwrap();

let report = grammar.parser().inspect("root", "ay", 0);

assert!(report.errors.is_empty());
assert_eq!(report.metrics.memo_hits, 1);
```

## Inspecting lookahead

[`Parser::inspect_with_reads`](crate::Parser::inspect_with_reads) reports what each rule evaluation examined,
including failed alternatives. Here `name` consumes three bytes and probes
the opening parenthesis to decide where to stop. Replacing that parenthesis
with a letter could change the name.

```rust
use arbeto::{Grammar, Span};

let grammar = Grammar::compile(r"
    rule root = name `(` `)`
    rule name raw token = [a-z]+
").unwrap();

let mut calls = Vec::new();
let tree = grammar.parser().inspect_with_reads("root", "foo()", 10, |call| {
    calls.push(call);
});

assert!(tree.errors.is_empty());
assert_eq!(calls[0].matched_end, Some(13));
assert_eq!(calls[0].examined, Span::new(10, 14));
assert!(!calls[0].read_eof);
```

A rule that probes the end of the source sets [`RuleRead::read_eof`](crate::RuleRead::read_eof).
Appending text can change that result even when every byte in the range
stays the same.

# Recovery

Use [`Parser::parse_repetition`](crate::Parser::parse_repetition) to skip damaged items and continue with
the next match. Use [`Parser::parse_recovering`](crate::Parser::parse_recovering) to diagnose explicit
fallbacks using the winning declaration. To combine both strategies,
[`Parser::parse_repetition_with`](crate::Parser::parse_repetition_with) retries skipped runs with an editing
layer and preserves the original diagnostic on partial repairs.

## Decide which syntax to use after recovery

Use [`SyntaxNode::is_recovered`](crate::SyntaxNode::is_recovered) to
identify a recovery leaf. A `Missing` leaf represents absent syntax and a
`RecoveryError` covers rejected input. Check
[`contains_recovery`](crate::SyntaxNode::contains_recovery) on the
particular declaration you want to lower. A damaged sibling leaves that
declaration intact.

```rust
use arbeto::Grammar;

let grammar = Grammar::compile("
    rule file = (property | damaged)*
    rule property = [a-z] `=` [0-9] `;`
    rule damaged @recover=property = [^;]+ `;`
")?;
let tree = grammar.parser().parse_recovering("file", "x=?; y=2;", 40);
assert!(tree.root().contains_recovery());
let intact = tree.root().find_rule("property").unwrap();
assert_eq!(intact.text(), "y=2;");
assert!(!intact.contains_recovery());
# Ok::<(), Box<dyn std::error::Error>>(())
```

The parser route matters too. A generated document sets
[`RecoveryReport::editing_root`](crate::RecoveryReport::editing_root)
when it retries a region with the editing grammar, even when that grammar
accepts the region without a marker. For repairs of individual runs,
[`from_editing_layer`](crate::SyntaxNode::from_editing_layer) identifies
nodes contributed by the temporary layer. A consumer that requires strict
recognition should check the route as well as the diagnostics.

## Give expectations a public name

Use `@expect` on a rule to add a label when it fails at its first byte.
The label stands for that rule alone. With ``expr | `return` expr``, labeling
`expr` as `expression` still leaves `return` in the message. Once the rule
makes progress, the diagnostic points to what was missing inside it.

For localization, translate the labels in [`ParseError::primary`](crate::ParseError::primary).
This slice is what the default display uses. The full `expected` list also
includes the structural details behind each label.

```rust
use arbeto::{ExpectedFragment, Grammar};

let grammar = Grammar::compile("
    rule declaration = name `=` number
    rule name lexical token @expect=identifier = [a-z]+
    rule number lexical token @expect=integer = [0-9]+
")?;
let error = grammar.diagnose("declaration", "x=?", 0, 20);
assert!(error.expected.contains(&ExpectedFragment::Label("integer")));
assert!(!error.expected.contains(&ExpectedFragment::Label("identifier")));
assert!(error.to_string().ends_with("expected integer"));
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Limiting recovery work

By default the parser searches the whole region. An editor can limit how
often it tries another item, retries a skipped run with an editing grammar,
or asks the grammar for detailed expectations. The allowance resets on
every call. It bounds extra attempts, not the cost of an individual match.

```rust
use arbeto::Grammar;

let grammar = Grammar::compile(
    "rule file = item*
     rule item = [0-9]",
).unwrap();
let mut parser = grammar.parser();
parser.set_recovery_limit(2);

let tree = parser.parse_repetition("file", "?1?2", 0);
assert_eq!(tree.recovery.diagnostic_replays, 1);
assert_eq!(tree.recovery.resync_attempts, 1);
assert!(tree.recovery.limited);
assert_eq!(tree.root().leaves().last().unwrap().text(), "?2");
```

Check [`Parse::recovery`](crate::Parse::recovery) for work and configuration failures.
A rejected editing layer leaves the original source errors in `tree.errors`.
Inspect [`RecoveryReport::layer_error`](crate::RecoveryReport::layer_error) for the separate grammar error.
When storing a [`GrammarSourceDiagnostic`](crate::GrammarSourceDiagnostic), use `GrammarSourceDiagnostic<'g>`
to retain the offending call name from [`GrammarSourceDiagnostic::reference`](crate::GrammarSourceDiagnostic::reference).

## Recovering within a rule

Use [`Parser::parse_recovering`](crate::Parser::parse_recovering) with an editing grammar to retain
fallbacks as error leaves in indexed syntax. Add each fallback after the
valid alternatives. The matching declaration determines whether `@recover`
applies, even when another layer adds branches to the same rule.

Check `tree.errors.is_empty()` or use `tree.into_result()?` for strict parsing.
Use `tree.root()` to inspect partial or recovered syntax. Moving the cursor
with `root_at` leaves diagnostics at the original offset.

A fallback names the rule to retry for diagnostics
and consumes a bounded piece of input. Here a closing brace belongs to
the enclosing block, so a damaged item cannot swallow it.

```rust
use arbeto::{Grammar, parse_grammar_source};

let base = parse_grammar_source(r"
    grammar records
        rule block = `{` item* `}`
        rule item = [0-9] `;`
    end
");

let editing = parse_grammar_source(r"
    grammar editing extends records
        // Try a valid item first.
        rule block := `{` (item | bad)* `}`

        // Stop at the semicolon and leave the closing brace for block.
        rule bad @recover=item = [^;}]+ `;`
    end
");

let grammar = Grammar::compose(base, [editing]).unwrap();
let source = "{1; x; 3;}";
let tree = grammar.parser().parse_recovering("block", source, 0);
let block = tree.root().find_rule("block").unwrap();

assert_eq!(tree.errors.len(), 1);
assert_eq!(block.named_children().filter(|n| n.is_rule("item")).count(), 2);
assert_eq!(block.leaves().map(|n| n.text()).collect::<String>(), source);
```
