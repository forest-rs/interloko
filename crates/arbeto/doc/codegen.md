
Use this when the grammar is known at build time. If your program loads
or composes grammars at runtime, use [`Grammar::parser`](crate::Grammar::parser).

## Generate a parser in a Cargo project

Use the same Arbeto version for both dependencies. The build script runs
on the host. The runtime also works on `no_std` targets with `alloc`.
Choose [one entry rule](parser) or [several](parser_roots) per module.
Regenerate whenever the grammar or Arbeto changes.

```toml
[build-dependencies]
arbeto = { version = "0.1", features = ["codegen"] }

[dependencies]
arbeto = { version = "0.1", features = ["generated"] }
```

**build.rs** compiles the grammar and chooses one entry rule. A build
error identifies the first unsupported construct reachable from that rule.
See [`parser`] for supported grammar features.

```rust,no_run
use arbeto::{Grammar, codegen};
use std::{env, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let grammar = Grammar::compile("
        rule vector = number number number
        rule number token = [0-9]+
    ")?;
    let dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(dir.join("vector.rs"), codegen::parser(&grammar, "vector")?)?;
    Ok(())
}
```

**src/main.rs** includes the generated file inside its own module. Run
`cargo run` from the project root. This example collects the three
numbers with their absolute byte spans.

```rust,ignore
use arbeto::{CollectInto, Span};

mod vector {
    include!(concat!(env!("OUT_DIR"), "/vector.rs"));
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let parsed = vector::parse("1 23 4", 20)?;
    assert_eq!(parsed.root().find_rule("number").unwrap().text(), "1");

    let mut parser = vector::Parser::default();
    let first = parser.parse_scoped("5 6 7", 0, |tree| {
        tree.root().find_rule("number").unwrap().text()
    })?;
    assert_eq!(first, "5");

    let mut numbers = Vec::new();
    let mut out = CollectInto::new(&mut numbers, |item| {
        (item.rule == "number").then_some((item.text, item.span))
    });
    vector::reduce("1 23 4", 20, &mut out)?;
    assert_eq!(numbers[1], ("23", Span::new(22, 24)));
    Ok(())
}
```

## Lower into your own data types

Use [`typed_parser`] to match enum variants in a reducer. This is useful
when the compiler and grammar ship together. The grammar determines the
variants, so a removed or renamed rule can break the build at the match
that needs updating.

```rust
use arbeto::{codegen, Grammar};
let grammar = Grammar::compile("
    rule item = name `=` value:number #assignment | name #reference
    rule name lexical token = [a-z]+
    rule number lexical token = [0-9]+
")?;
let module = codegen::typed_parser(&grammar, &["item", "number"], |_| true)?;
# assert!(module.contains("pub enum Rule"));
# Ok::<(), Box<dyn std::error::Error>>(())
```

Include that module as `language`. Each entry takes a `Root`, even with
one entry rule. The reducer owns its output. For an append-only buffer,
save the length and truncate when the parser abandons a branch.

```rust,ignore
use language::{Label, Reducer, Reduction, Root, Rule};

#[derive(Default)]
struct Definitions(Vec<arbeto::Span>);

impl<'s> Reducer<'s> for Definitions {
    type Error = core::convert::Infallible;

    fn mark(&self) -> usize { self.0.len() }
    fn rollback(&mut self, mark: usize) { self.0.truncate(mark) }

    fn finish(&mut self, item: Reduction<'s>, _from: usize) -> Result<(), Self::Error> {
        if let (Rule::Item, Some(Label::Assignment)) = (item.rule, item.label) {
            self.0.push(item.span);
        }
        Ok(())
    }
}

let mut definitions = Definitions::default();
language::reduce(Root::Item, "a = 42", 100, &mut definitions)?;
assert_eq!(definitions.0, [arbeto::Span::new(100, 106)]);
```

`item.text` borrows the input. `item.origin` identifies the original
declaration and alternative even when multiple layers contribute to one
rule. Use `Rule::from_name` and `Rule::name` at boundaries with runtime
grammars. Reduction dispatch itself uses numeric IDs.

### Capture a field without building a tree

Override `Reducer::capture` to receive a named expression when it succeeds.
For example, `value:number` above produces `Binding::Value`. Each capture
carries the exact input consumed by the expression, including any leading
trivia it skipped. Rule reductions exclude their own leading trivia.

The two endpoints of `capture.marks` are the reducer's marks before and
after the expression. For a reducer that appends values to a vector, the
range selects the values produced by the field. A binding around a repeated
expression gives one range. A binding inside the repetition fires per match.
For left recursion, the previous left operand is reported after the new tail
succeeds, with marks that exclude the tail.

Only bindings in selected rules are reported. Token interiors stay opaque.
Treat captures as speculative, just like rule callbacks. Keep the default
`supports_replay` setting when using captures.

## Share a parser between a compiler and a REPL

Use [`parser_roots`] when several entry rules share a grammar. The build
script emits their common rules once. For example, a compiler can read
numbered lines while its REPL reads a list of statements directly.

```rust
use arbeto::{Grammar, codegen};

let grammar = Grammar::compile("
    rule line = number stmt-list
    rule stmt-list = stmt (`:` stmt)*
    rule stmt = `print` number
    rule number lexical token = [0-9]+
")?;
let module = codegen::parser_roots(&grammar, &["line", "stmt-list"])?;
# assert!(module.contains("pub enum Root"));
# Ok::<(), Box<dyn std::error::Error>>(())
```

Write `module` to the output directory and include it as above. Every
parse and reduction function takes the generated `Root` first. Reuse
one parser across calls, even when switching entries.

```rust,ignore
use basic::{Parser, Root};

let mut parser = Parser::default();
let line = parser.parse(Root::Line, "10 print 1", 0)?;
let root = Root::StmtList;
let immediate = parser.parse(root, "print 2:print 3", 0)?;
assert_eq!(root.name(), "stmt-list");
```

Use `root.name()` when requesting a diagnostic for the same entry.
To restrict reducer callbacks across all entries, generate the module with
[`parser_roots_with_reductions`] and a predicate over rule names.

## Highlight without a runtime grammar

Compile the scope file in `build.rs` with [`Selectors::highlights`](crate::Selectors::highlights).
Append the result of [`selectors()`] to the parser module before writing it.

```rust
use arbeto::{Grammar, Selectors, codegen};
let grammar = Grammar::compile("rule name lexical token = [a-z]+")?;
let scopes = Selectors::highlights(&grammar, &[("", "name @variable")])?;
let module = codegen::parser(&grammar, "name")? + &codegen::selectors(&scopes)?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

The target needs only the `generated` feature. Include the module as `names`
and pass its static table to [`visit_tree`](crate::highlight::visit_tree).

```rust,ignore
let tree = names::parse("alice", 0)?;
arbeto::highlight::visit_tree(tree.root(), &names::SELECTORS, |item, role| {
    println!("{role} at {:?}", item.span);
});
```

Use the same generator for queries and formatting. Put each additional
table in its own module. Rebuild them together when the grammar changes.

### Highlight incomplete input

For a generated editor, try a whole declaration before falling back to
one token. Each iteration gets another chance to recognize a declaration.
Keep the compiler entry strict.

```rust
use arbeto::{Grammar, codegen};
let grammar = Grammar::compile(r"
    rule file = declaration*
    rule editing = (declaration | name | number | `=` | [\s\S])*
    rule declaration = key:name `=` number `;`
    rule name lexical token = [a-z]+
    rule number lexical token = [0-9]+
")?;
let module = codegen::parser_roots(&grammar, &["file", "editing"])?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

Parse `Root::Editing` directly for coloring. Given `a=1;broken=;b=2;`,
`declaration:key` still selects `a` and `b`, while `name` selects `broken`.
Match comments and strings before the catch-all character. This permissive
entry accepts damaged input, so use `Root::File` for validation. If you
already have a recovered tree, [`visit_recovered`](crate::highlight::visit_recovered)
can limit the extra work to skipped regions.

## Read a tree with typed views

Use [`views_from`] to follow calls from entry rules or [`views()`] to
choose the rules yourself. Both generate typed child accessors when the
module contains the parent and the direct target of a binding. The raw
accessor remains available even when you omit the child type.

For the list grammar in [`views()`], generate from `["list"]` with
`views_from` or select `["list", "dotted-tail"]` with `views`. Write the
module to `lists.rs` and include it alongside the parser.

```rust,ignore
mod lists {
    include!(concat!(env!("OUT_DIR"), "/lists.rs"));
}

use lists::List;

let list = List::cast(parsed.matched()?)?;
let span = list.syntax().span();
match list {
    List::Empty(_) => println!("empty at {span:?}"),
    List::Cons(items) => {
        println!("first item: {}", items.first().text());
        for item in items.rest() {
            println!("next item: {}", item.text());
        }
        if let Some(tail) = items.tail_view() {
            println!("tail: {}", tail.cdr().text());
        }
    }
}
```

Call `syntax()` on any view to inspect its full source span, text or
unbound children. For example, `items.tail_view()?.syntax()` returns
the same node as `items.tail()?`. A labeled branch without bindings
carries the node itself. The names `syntax` and `cast` are reserved for
view methods.

[`bindings()`] emits a single `Bindings` struct for one rule or labeled
alternative. All three generators work on trees from a runtime grammar,
even when a rule uses an operation the parser generator cannot emit.
For an occasional lookup, use
[`child_by_rule`](crate::SyntaxNode::child_by_rule) or
[`children_by_binding`](crate::SyntaxNode::children_by_binding) directly.

## Choose a generated entry point

- Use `vector::parse(source, offset)` for a lossless [`Parse`](crate::Parse).
  The tree works with the same cursors, bindings and highlighting as
  [`Parser::parse`](crate::Parser::parse). Keep the original grammar
  composition to resolve actions or compile new selectors at runtime. A generated parser
  returns a [`ReduceError`](crate::ReduceError) on failure. Use the
  interpreter for recovery and detailed diagnostics.
- For independent records that change over time, generate a
  [document](document()) and keep its syntax between edits.
- Use `vector::reduce(source, offset, &mut ())` to check a complete input.
  Supply a [`Reducer`](crate::Reducer) to build values instead.
- If the reducer only needs coordinates, generate the module with
  [`parser_with_reductions`] and select `|name| name == "number"`.
  The reducer can then handle every callback as a number. The generated
  `parse` still returns the entire vector tree.
- Use `vector::reduce_prefix(&mut rest, offset, &mut out)` to consume
  one nonempty match. Advance the offset by the change in `rest.len()`.
  A failed match leaves both the slice and the output unchanged.
- For repeated inputs, keep a `vector::Parser::default()` and call
  the same methods on it to reuse stack and syntax scratch space.
- If you finish reading each tree before parsing the next input, use
  `parser.parse_scoped(source, offset, |tree| ...)`. The callback runs once
  on success. Its result can borrow the source text. Nodes stay inside the
  callback so the parser can reuse the tree buffer too. For bounded input
  use `parse_scoped_with_limits(source, offset, limits, callback)`.
  Dropping the parser releases its retained buffers.
- For a work budget, use `parse_with_limit`, `reduce_with_limit` or
  `reduce_prefix_with_limit`. Successful reductions return the work spent.
  [`ReduceError`](crate::ReduceError) distinguishes a mismatch from a work
  limit or cancellation.

## Edit independent records

Use [`document()`] in `build.rs` when the host knows where each record
begins and ends. It emits the parser above and embeds the grammar sources.
For example, generate `vector.rs` with the following call.

```rust
let source = "
    rule vector = number number number
    rule number token = [0-9]+
";
let module = arbeto::codegen::document(source, &[], "vector")?;
# assert!(module.contains("pub struct Language"));
# Ok::<(), arbeto::codegen::GenerateError>(())
```

Include the module as above. Create one `Language` per dialect. Use
`language.grammar()` for highlighting and formatting selectors. Each
document has its own parser scratch space and revision.

```rust,ignore
use arbeto::Span;

let language = vector::Language::new()?;
let mut doc = language.document();
let input = "1 2 3\n4 ? 6";
doc.update(0, input, &[Span::new(0, 5), Span::new(6, 11)])?;
assert!(doc.region(1).unwrap().has_errors());
let change = doc.replace_region(doc.revision(), 1, "4 5 6")?;
assert_eq!(change.parsed, 1..2);
assert_eq!(change.reused_bytes, 5);
```

The generated parser handles each changed record. On a mismatch the
runtime parser inspects that record to explain the error. Use
`language.document_with_limits(limits)` to bound generated recognition
per record. Exceeding a limit rejects the whole update. To include
runtime diagnostics and recovery, use a [`WorkBudget`](crate::WorkBudget)
with [`Document::update_with_budget`](crate::Document::update_with_budget),
[`replace_region_with_budget`](crate::Document::replace_region_with_budget)
or [`splice_regions_with_budget`](crate::Document::splice_regions_with_budget).

For multiple independent kinds of region, [`document_roots`] generates
one module. For example, call `language.document(Root::Record)` for an
outline and `language.document(Root::Property)` for the selected record.
Use [`splice_regions`](crate::Document::splice_regions) when an edit
changes the number of records. The host owns boundaries and keeps any
overlapping indexes in sync.

## Limit nested groups

Mark the groups that count toward depth in your grammar. For example, a
list reader could generate a parser named `list` from these rules.

```text
rule list = nest(`[`, (value (`,` value)*)?, `]`)
rule value = list | [0-9]+
```

For an operation spanning multiple calls, pass the same
[`WorkBudget`](crate::WorkBudget) to `parse_with_budget`, `reduce_with_budget`
or `reduce_prefix_with_budget` after the per-call `ParseLimits`. A generated
mismatch and its explanation can then share an allowance.

```rust,ignore
let work = arbeto::WorkBudget::new(50_000).with_cancellation(512, &cancelled);
let limits = arbeto::ParseLimits::default().with_nesting(64);
if let Err(error) = list::parse_with_budget(source, offset, limits, &work) {
    if !error.is_mismatch() {
        return Err(error);
    }
    let report = grammar.parser().explain_with_budget("list", source, offset, &work)?;
    // Display the mismatch at its original file offset.
}
```

A local limit stops that call. The shared allowance counts work across
failed calls, callbacks and retries. A cancellation or exhausted shared
budget stays stopped. Start a fresh budget for the next operation.

The caller can set separate work and nesting limits for each generated
`parse_with_limits`, `reduce_with_limits` or `reduce_prefix_with_limits` call.

```rust,ignore
use arbeto::{ParseLimits, ReduceError};

let limits = ParseLimits::default().with_work(50_000).with_nesting(1);
let mut rest = "[[1]] [2]";
let result = list::reduce_prefix_with_limits(&mut rest, 20, &mut (), limits);
assert_eq!(result, Err(ReduceError::NestingLimit { offset: 21 }));
assert_eq!(rest, "[[1]] [2]");
```

The second opener exceeds the limit. Siblings such as `[1, 2]` share one
level. Only a matched opener counts. Delimiters inside strings or comments
do not count unless those rules also use `nest`.

An excess opener cancels the whole call, even during lookahead or a failed
alternative. The error points to the first byte of the opener, after trivia.
The input and output roll back as on work exhaustion. With a nesting limit,
the parser checks every opener again instead of replaying matches saved at
a different depth. The interpreter matches the same syntax without a depth
limit. Only retry an ordinary mismatch for diagnostics.

## Recursion and shared prefixes

For left-associative expressions, write the recursive alternative first.
With `` rule sum = lhs:sum `-` rhs:number #sub | number #atom ``, parsing
`9-4-2` yields a `#sub` whose `lhs` spans `9-4`. A reducer sees the
`sum` prefixes `9`, `9-4` and `9-4-2` in that order, each with the same
starting mark. By default, `reduce_prefix` accepts `9` from `9-` and leaves
the minus for the caller. Write `` lhs:sum ^`-` rhs:number `` to require
an operand once the minus matches. This cut commits the choice inside
`sum`. An enclosing rule may still try its own alternatives. See
[`parser`] for the supported forms.

When several alternatives start with the same recursive call, try
[sharing the prefix](crate::ParsedGrammarSource#sharing-a-prefix) in the
grammar. Sometimes the overlap is indirect. In `` atom `:=` expr | sum ``,
the first operand of `sum` may itself be an `atom`. Generated parsers can
reuse a match or mismatch when the second alternative reaches that rule
at the same byte, even through left-recursive precedence rules.

The parser selects up to eight rules and remembers one outcome per rule
until the next input. For `parse`, a slot holds up to 512 syntax entries
and can share larger subtrees by reference. [`CollectInto`](crate::CollectInto)
can replay up to 512 recent output-producing callbacks. Recognition with
`()` needs only the outcome. Prefixes that do not fit can run again.
Setting a nesting limit disables reuse so the parser checks each opener
at the current depth.

Custom reducers run every speculative callback by default, including
those that can cancel a parse. Deeply nested retries can exhaust the
allowance even when `parse` succeeds. Factor out the shared prefix,
set a budget or, for an infallible append-only reducer, check the
[`supports_replay`](crate::Reducer::supports_replay) contract.

## Report a failed match

Use [`ReduceError::is_mismatch`](crate::ReduceError::is_mismatch) before
calling [`Parser::explain`](crate::Parser::explain). The interpreter can
locate a syntax error more precisely than the generated parser's offset,
which may come from an abandoned alternative. Use the same grammar, root,
input and base offset.

For example, handle an error from `vector::parse(text, base)` as follows.
The grammar can be compiled lazily on the first mismatch.

```rust
use arbeto::{Grammar, ReduceError, Span};
use std::{convert::Infallible, sync::LazyLock};

static GRAMMAR: LazyLock<Grammar<'static>> = LazyLock::new(|| {
    Grammar::compile("
        rule vector = number number number
        rule number token = [0-9]+
    ").unwrap()
});

fn diagnostic(error: ReduceError<Infallible>, text: &str, base: usize) -> (Span, String) {
    if error.is_mismatch()
        && let Some(report) = GRAMMAR.parser().explain("vector", text, base)
    {
        return (report.error.span, report.error.to_string());
    }
    let at = error.offset().unwrap_or(base);
    (Span::new(at, at), error.to_string())
}
# let bad = ReduceError::NoMatch { offset: 20 };
# assert_eq!(diagnostic(bad, "1 ? 3", 20).0, Span::new(22, 23));
# let stop = ReduceError::WorkLimit { offset: 21 };
# assert_eq!(diagnostic(stop, "1 ? 3", 20).0, Span::new(21, 21));
```

Per-call limits apply only to generated recognition. Pass one
[`WorkBudget`](crate::WorkBudget) through recognition and
[`Parser::explain_with_budget`](crate::Parser::explain_with_budget)
to include diagnostics. Only replay a mismatch. Retrying every failure
with `.or_else(|_| ...)` can bypass limits or discard cancellation.
