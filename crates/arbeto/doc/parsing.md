# Choosing the output

Pass a fixed name such as `"list"` directly. For a name supplied at runtime,
call [`Grammar::root_rule`](crate::Grammar::root_rule) once to check the name
and argument count. Pass the returned name to any parser method or document.

- Use [`Parser::parse`](crate::Parser::parse) for a tree you can explore and revisit.
- Use [`Parser::visit`](crate::Parser::visit) to feed a Rowan builder or rewrite tokens
  while preserving comments and whitespace. Your visitor sees only the
  final syntax and receives nothing if parsing fails.
- Use [`Parser::reduce`](crate::Parser::reduce) to build your own values from named rules.
  [`CollectInto`](crate::CollectInto) handles rollback for a vector, as in this reference index.

```rust
use arbeto::{CollectInto, Grammar, Span};

let grammar = Grammar::compile(r"
    rule list = reference (`,` reference)*
    rule reference token = `#` [0-9]+
").unwrap();

let mut spans = Vec::new();
let mut references = CollectInto::new(&mut spans, |m| {
    (m.rule == "reference").then_some(m.span)
});
grammar.parser().reduce("list", "#3, #42", 10, &mut references).unwrap();
assert_eq!(spans, [Span::new(10, 12), Span::new(14, 17)]);
```

For a nested index, implement [`Reducer`](crate::Reducer) to combine children when their
parent finishes. The matcher handles direct left recursion and decides
which results it can reuse. Backtracking may repeat callbacks, so keep
effects reversible until success. A [work limit](crate::Parser::set_reduction_limit)
guards against excessive retries.

## Choosing a parser

For a fixed grammar, a build script can generate Rust for one entry rule.
Enable `codegen` on the build dependency and `generated` on the target.
Both parsers produce the same [syntax](crate::SyntaxNode) for a successful
match. Keep the original grammar to resolve actions, compile selectors or
[explain a failure](crate::Parser::explain).

| Task | Runtime grammar | Generated module |
| --- | --- | --- |
| Build syntax or values | `parse`, `reduce` | `parse`, `reduce` |
| Stream only committed events | [`visit`](crate::Parser::visit) | Walk the returned tree |
| Parse incomplete input | [`inspect`](crate::Parser::inspect), [`parse_recovering`](crate::Parser::parse_recovering) | Use the runtime grammar for recovery |
| Reuse syntax across edits | [`Document`](crate::Document) | Use the runtime grammar for edits |

# Parsing independent records

For a file of independent records, create one [`Parser`](crate::Parser) with
[`Grammar::parser`](crate::Grammar::parser). Each record gets fresh matching state and its
own byte offset. The parser reuses its allocation capacity. Returned trees
can stay live while you parse later records.

```rust
use arbeto::{Grammar};

let grammar = Grammar::compile(
    "rule item = name `;`
     rule name token = [a-z]+",
).unwrap();
let mut parser = grammar.parser();
let file = "oak;pine;";
let first = parser.parse("item", &file[..4], 0).unwrap();
let second = parser.parse("item", &file[4..], 4).unwrap();
assert_eq!(first.root().span().end, second.root().span().start);
```

Use [`Parser::parse`](crate::Parser::parse) for a strict match, [`Parser::inspect`](crate::Parser::inspect) to
inspect partial results, or [`Parser::visit`](crate::Parser::visit) to drive an external
builder. Drop the parser or call `parser.release_storage()` to free buffers.

# Matching and memory

Syntax parsing and lossless visits use selective packrat memoization.
Rules shared by alternatives are cached immediately. A rule used in one
alternative can run directly until the parser calls it again at the same
or an earlier byte. Simple tokens can run as one scan.

A visit normally holds the matches until the region succeeds. For a long
list like `rule file = entry+`, [`parser.set_visit_batch_size(Some(1024))`](crate::Parser::set_visit_batch_size)
allows the parser to recycle storage after roughly 1,024 match nodes.
When it does, it matches the region again to deliver events. Choose this
when peak memory matters more than the cost of a second pass.

Reduction keeps at most one recent result per declaration. It can reuse a result
when the match left the output unchanged and the reducer is still in
the same state. Repeating a match that produced values rebuilds them.

The parser keeps suspended rule calls,
parameter substitutions and left-recursive choices in reusable buffers.
Input nesting grows those buffers without adding a Rust stack frame per
call. [`Parser::release_storage`](crate::Parser::release_storage) releases their capacity. This applies
to matching and syntax traversal. Grammar construction and any recursive
visitors supplied by a host have their own stack requirements.

Supported direct left recursion uses
seed-and-grow matching. Write the recursive alternatives before the base case,
as in ``expr = expr `+` term | term``.
An earlier successful base case takes priority over later recursive alternatives.
Cuts apply during both seeding and growth. Inert transforms can wrap the
choice or its alternatives without changing matching.

Indirect left recursion is unsupported. When an ordinary rule revisits
the same declaration and position on the active path, syntax parsing
rejects that path and may try another alternative. Reduction stops with
[`ReduceError::Cycle`](crate::ReduceError::Cycle) because the result would depend on the active path.

Parametric applications take exactly the declared arguments. They inline
their children unless a matched branch has a label or action. They respect
the target rule's trivia mode, excluded text and
cut boundary. Argument expressions resolve in the caller's grammar. Re-entering
the same application site without consuming input on a chain of calls fails
that path. Forwarding a parameter returns to its original caller, so finite
nesting such as `id<id<digit>>` works.

Packrat tables last for one parse. [`Document`](crate::Document) and [`AppendSession`](crate::AppendSession)
reuse syntax across changes by tracking which bytes a successful call read.
The parser borrows its [`Grammar`](crate::Grammar). A returned [`Parse`](crate::Parse) can outlive the
parser and borrows the grammar source and input. To retain the input
independently, use [`Parse::into_tree`](crate::Parse::into_tree).
